use rusqlite::{params, Connection, OptionalExtension};
use tracing::debug;

use crate::db::message_changes::{self, MessageChange};
use crate::db::row::{row_to_message, MESSAGE_COLUMNS};
use crate::db::{delivery, identity, read_state, Database};
use crate::error::DbError;
use crate::models::Message;
use crate::reactions;

struct Upserted {
    is_new: bool,
    /// The stored message, when it is not the one given.
    changed: Option<Message>,
}

const NOT_NEW: Upserted = Upserted {
    is_new: false,
    changed: None,
};

/// Insert or update a message. `is_new` if the row was newly inserted.
///
/// Newness comes from the write itself: the `INSERT ... DO NOTHING` changes one
/// row only when no message with this `(connection_id, external_id)` exists, so
/// a failed read can no longer pass an old message off as new (which fired
/// hooks twice), and two processes storing the same message see `true` once.
///
/// A new message in the inbox cancels the archive its conversation is waiting
/// for, in the same transaction. One of the user does not, and is stored as
/// archived when nobody else's waits next to it: see [`super::archive`].
///
/// A new message that was changed on its service before it arrived comes back
/// as it was stored, for the hooks.
fn upsert_row(conn: &Connection, msg: &Message) -> Result<Upserted, DbError> {
    super::super::in_immediate_tx(conn, |conn| upsert_row_in_tx(conn, msg))
}

fn upsert_row_in_tx(conn: &Connection, msg: &Message) -> Result<Upserted, DbError> {
    debug!(message_id = %msg.id, "upserting message");
    let deleted_at = msg.deleted_at();
    let tombstone = deleted_at.map(|at| message_changes::tombstone_of(msg, at));
    let msg = tombstone.as_ref().unwrap_or(msg);
    let now = chrono::Utc::now().timestamp();
    let said = identity::said_from_me(msg);
    let is_from_me = identity::resolve(conn, msg)?;
    let is_read = read_state::of_new_message(conn, msg, is_from_me)?;
    let own = super::archive::is_own_to_file(conn, msg, is_from_me)?;
    let filed =
        (own && !msg.is_archived && !super::archive::others_wait(conn, msg)?).then(|| Message {
            is_archived: true,
            ..msg.clone()
        });
    let msg = filed.as_ref().unwrap_or(msg);
    let mut metadata = msg.metadata.clone();
    reactions::drop_empty(&mut metadata);
    // Cached: preparing a write compiles its triggers too, which costs more
    // than running it.
    let inserted = conn
        .prepare_cached(
        "INSERT INTO messages (id, conversation_id, connection_id, connector, external_id, sender, sender_name, sender_avatar_url, body, timestamp, synced_at, is_archived, is_saved, reply_to_id, media_type, metadata, context_id, is_from_me, is_read)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)
         ON CONFLICT(connection_id, external_id) DO NOTHING",
        )?
        .execute(params![
            msg.id,
            msg.conversation_id,
            msg.connection_id,
            msg.connector,
            msg.external_id,
            msg.sender,
            msg.sender_name,
            msg.sender_avatar_url,
            msg.body,
            msg.timestamp,
            msg.synced_at.unwrap_or(now),
            msg.is_archived as i32,
            msg.is_saved as i32,
            msg.reply_to_id,
            msg.media_type,
            metadata.map(|v| v.to_string()),
            msg.context_id,
            is_from_me,
            is_read,
        ])?;
    if inserted > 0 {
        read_state::stored(conn, &msg.conversation_id, is_read)?;
        if is_from_me != Some(true) {
            super::super::remote_changes::cancel_read(
                conn,
                &msg.conversation_id,
                msg.timestamp,
                now,
            )?;
        }
        if is_from_me == Some(true) && tombstone.is_none() {
            delivery::apply_waiting(conn, msg)?;
        }
        let changed = message_changes::apply_waiting(conn, msg)?.or_else(|| tombstone.clone());
        if !own && !changed.as_ref().unwrap_or(msg).is_archived {
            super::super::remote_changes::cancel_archive(conn, &msg.conversation_id, now)?;
        }
        return Ok(Upserted {
            is_new: true,
            changed,
        });
    }
    let stored: Option<Message> = conn
        .query_row(
            &format!(
                "SELECT {MESSAGE_COLUMNS} FROM messages WHERE connection_id = ?1 AND external_id = ?2"
            ),
            params![msg.connection_id, msg.external_id],
            row_to_message,
        )
        .optional()?;
    if let Some(stored) = stored
        .as_ref()
        .filter(|s| s.conversation_id == msg.conversation_id)
    {
        if let Some(at) = deleted_at {
            // Files are left to the sync's cleanup.
            let change = MessageChange::Deleted { at };
            let mut stored = stored.clone();
            message_changes::add_kept_metadata(&mut stored, msg);
            message_changes::apply(conn, &stored, &change, &mut Vec::new())?;
            return Ok(NOT_NEW);
        }
        if stored.is_deleted() {
            return Ok(NOT_NEW);
        }
        if stored.edited_at() > msg.edited_at() {
            delivery::advance(conn, stored, msg)?;
            debug!(message_id = %msg.id, "kept the edited message over an older version");
            return Ok(NOT_NEW);
        }
    }
    let (id, context, stored) = match stored {
        Some(s) => (s.id, s.context_id, s.metadata),
        None => (msg.id.clone(), None, None),
    };
    let mut metadata = merge_local_metadata(msg.metadata.as_ref(), stored.as_ref());
    reactions::merge_on_upsert(&mut metadata, stored.as_ref(), msg.synced_at);
    delivery::merge_on_upsert(&mut metadata, stored.as_ref());
    let metadata = metadata.map(|v| v.to_string());
    let updated = conn
        .prepare_cached(
            "UPDATE messages SET
            body = ?3,
            connector = ?4,
            sender_name = COALESCE(?5, sender_name),
            sender_avatar_url = COALESCE(?6, sender_avatar_url),
            media_type = ?7,
            metadata = ?8,
            context_id = COALESCE(?9, context_id),
            is_from_me = COALESCE(?11, is_from_me, ?12)
         WHERE connection_id = ?1 AND external_id = ?2 AND conversation_id = ?10",
        )?
        .execute(params![
            msg.connection_id,
            msg.external_id,
            msg.body,
            msg.connector,
            msg.sender_name,
            msg.sender_avatar_url,
            msg.media_type,
            metadata,
            msg.context_id,
            msg.conversation_id,
            said,
            is_from_me,
        ])?;
    if let Some(to) = msg.context_id.as_deref().filter(|_| updated > 0) {
        if context.as_deref() != Some(to) {
            super::super::snooze::follow_context(conn, &id, context.as_deref(), to)?;
        }
    }
    if updated == 0 {
        // Same native id, other conversation: a connector whose ids are
        // only unique per chat. Overwriting would put this message's text
        // into the other conversation and lose that one's: keep it.
        tracing::warn!(
            message_id = %msg.id,
            external_id = %msg.external_id,
            conversation_id = %msg.conversation_id,
            "message id already stored for another conversation, not overwriting it"
        );
    }
    Ok(NOT_NEW)
}

/// Metadata keys written by void itself (file cache state, replies of a thread
/// that void does not store), never by a connector's server data.
const LOCAL_KEYS: &[&str] = &[
    "local_path",
    "download_skipped",
    "download_skip_reason",
    "download_attempts",
    "replies_not_stored",
];

/// The connector's fresh metadata, with void's local keys carried over from the
/// stored metadata wherever the fresh value does not set them.
///
/// Server data (files, ...) is replaced as before, so removed items disappear;
/// reactions follow [`reactions::merge_on_upsert`]. Objects are merged recursively; array elements are paired by their
/// `id` field, or by position when neither side has ids.
fn merge_local_metadata(
    fresh: Option<&serde_json::Value>,
    stored: Option<&serde_json::Value>,
) -> Option<serde_json::Value> {
    let mut out = fresh?.clone();
    if let Some(stored) = stored {
        carry_local_keys(&mut out, stored);
    }
    Some(out)
}

fn carry_local_keys(fresh: &mut serde_json::Value, stored: &serde_json::Value) {
    use serde_json::Value;
    match (fresh, stored) {
        (Value::Object(new), Value::Object(old)) => {
            for key in LOCAL_KEYS {
                if !new.contains_key(*key) {
                    if let Some(v) = old.get(*key) {
                        new.insert((*key).to_string(), v.clone());
                    }
                }
            }
            for (key, value) in new.iter_mut() {
                if let Some(old_value) = old.get(key) {
                    carry_local_keys(value, old_value);
                }
            }
        }
        (Value::Array(new), Value::Array(old)) => {
            let id_of = |v: &Value| v.get("id").and_then(Value::as_str).map(str::to_owned);
            let has_ids = new.iter().chain(old.iter()).any(|v| id_of(v).is_some());
            let same_len = new.len() == old.len();
            for (i, item) in new.iter_mut().enumerate() {
                let old_item = if has_ids {
                    id_of(item).and_then(|id| old.iter().find(|o| id_of(o).as_deref() == Some(&id)))
                } else if same_len {
                    old.get(i)
                } else {
                    None
                };
                if let Some(old_item) = old_item {
                    carry_local_keys(item, old_item);
                }
            }
        }
        _ => {}
    }
}

impl Database {
    /// Insert or update a message. Returns `true` if the message was newly
    /// inserted, in which case the attached hook runner fires.
    pub fn upsert_message(&self, msg: &Message) -> Result<bool, DbError> {
        let upserted = upsert_row(&*self.conn()?, msg)?;
        if upserted.is_new {
            self.fire_new_message_hooks([upserted.changed.as_ref().unwrap_or(msg)]);
        }
        Ok(upserted.is_new)
    }

    /// Insert or update many messages in one `BEGIN IMMEDIATE` transaction (one
    /// commit instead of one per message). Returns, per message, whether it was
    /// newly inserted. Hooks fire for new messages after the commit.
    pub fn upsert_messages(&self, msgs: &[Message]) -> Result<Vec<bool>, DbError> {
        let upserted = super::super::in_immediate_tx(&*self.conn()?, |conn| {
            msgs.iter()
                .map(|m| upsert_row(conn, m))
                .collect::<Result<Vec<_>, _>>()
        })?;
        self.fire_new_message_hooks(
            msgs.iter()
                .zip(&upserted)
                .filter(|(_, u)| u.is_new)
                .map(|(m, u)| u.changed.as_ref().unwrap_or(m)),
        );
        Ok(upserted.into_iter().map(|u| u.is_new).collect())
    }

    fn fire_new_message_hooks<'a>(&self, msgs: impl IntoIterator<Item = &'a Message>) {
        if let Ok(guard) = self.hook_runner.read() {
            if let Some(ref runner) = *guard {
                for msg in msgs {
                    runner.on_new_message(&self.with_is_from_me(msg));
                }
            }
        }
    }

    /// Returns `true` if a message with this (connection_id, external_id) already exists.
    pub fn message_exists(&self, connection_id: &str, external_id: &str) -> Result<bool, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        Ok(conn
            .query_row(
                "SELECT 1 FROM messages WHERE connection_id = ?1 AND external_id = ?2",
                params![connection_id, external_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }
}
