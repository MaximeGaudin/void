//! Messages edited or deleted on their service after they were stored.
//!
//! The same for every connector:
//!
//! - an **edited** message keeps its row, with the new body and `edited_at`;
//! - a **deleted** one keeps its row as a *tombstone*: no body, no media, no
//!   reactions, and `deleted_at`. It leaves the inbox and the search, fires no
//!   hook, and goes with the retention like any message.
//!
//! Both times are epoch seconds in the message's metadata ([`EDITED_AT`],
//! [`DELETED_AT`]) and top-level fields of its JSON. Once set, the database
//! does not go back: a later upsert with an older version, or with the body of
//! a deleted message, is ignored (see `messages::upsert`).
//!
//! A change can arrive before its message. [`Database::apply_message_change`]
//! then keeps it, and the insert of the message applies it. What waits lives
//! in `sync_state`, under `<connection>/pending-change`, for at most
//! [`MAX_WAIT_SECS`] and [`MAX_WAITING`] per connection.

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tracing::{debug, warn};

use super::row::{self, not_deleted, MESSAGE_COLUMNS};
use super::Database;
use crate::error::DbError;
use crate::hooks::is_own_message;
use crate::mentions::{Mentioned, MENTIONS};
use crate::models::{Message, Snooze, DELETED_AT, EDITED_AT};

/// How long a change waits for its message.
const MAX_WAIT_SECS: i64 = 14 * 86_400;
/// Most changes waiting per connection; the oldest go first. Anyone who can
/// write to the user can send changes of messages that do not exist.
const MAX_WAITING: usize = 500;

/// Metadata a tombstone keeps: what says where the message was and whose it
/// was, never what it said.
const KEPT_KEYS: &[&str] = &[
    "is_from_me",
    "from_me",
    "channel_id",
    "channel_name",
    "channel_kind",
    "is_private",
    "thread_ts",
    "service",
    "retracted",
];

/// What happened to a message. `at`: epoch seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MessageChange {
    Edited {
        body: String,
        at: i64,
        /// Who the new body mentions, for a service that says it apart.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mentions: Option<Vec<Mentioned>>,
    },
    Deleted {
        at: i64,
    },
}

/// Whose messages a change may touch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChangeAuthor {
    /// Anybody's: the service, or the caller, checked who made the change.
    Trusted,
    /// Only the messages this person wrote.
    Person {
        /// Every id the person is known by.
        ids: Vec<String>,
        is_me: bool,
    },
}

impl ChangeAuthor {
    /// Whether the change may touch `msg`.
    pub fn may_change(&self, msg: &Message) -> bool {
        match self {
            Self::Trusted => true,
            Self::Person { ids, is_me } => {
                let own = is_own_message(msg);
                (*is_me && own) || (*is_me || !own) && ids.contains(&msg.sender)
            }
        }
    }

    /// Key of the changes that wait, so that one person's change does not
    /// replace another's.
    fn key(&self) -> &str {
        match self {
            Self::Trusted => "*",
            Self::Person { is_me: true, .. } => "me",
            Self::Person { ids, .. } => ids.first().map_or("", String::as_str),
        }
    }
}

/// A change of a message named by its service's ids.
#[derive(Debug, Clone, Copy)]
pub struct ChangeTarget<'a> {
    pub connection_id: &'a str,
    pub external_id: &'a str,
    /// The change is refused when the message is in another conversation.
    pub conversation_id: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeOutcome {
    Applied,
    /// The message is already so, was edited later, or is deleted.
    Unchanged,
    /// The message belongs to someone else, or to another conversation.
    Refused,
    /// No such message yet: the change waits for it.
    Waiting,
    /// No such message.
    NotFound,
}

#[derive(Serialize, Deserialize)]
struct Waiting {
    conversation_id: String,
    author: ChangeAuthor,
    change: MessageChange,
    queued_at: i64,
}

fn waiting_namespace(connection_id: &str) -> String {
    format!("{connection_id}/pending-change")
}

/// `<external id>\u{1}<author>`: the keys of one message are a range.
fn waiting_key(external_id: &str, author: &ChangeAuthor) -> String {
    format!("{external_id}\u{1}{}", author.key())
}

/// `metadata` of a deleted message.
fn tombstone_metadata(metadata: Option<&Value>, at: i64) -> Value {
    let mut kept: Map<String, Value> = metadata
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(key, _)| KEPT_KEYS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    kept.insert(DELETED_AT.into(), json!(at));
    Value::Object(kept)
}

/// `msg` as it is stored once deleted. Archived and not saved: there is
/// nothing left to handle or to keep.
pub(super) fn tombstone_of(msg: &Message, at: i64) -> Message {
    Message {
        body: None,
        media_type: None,
        metadata: Some(tombstone_metadata(msg.metadata.as_ref(), at)),
        is_archived: true,
        is_saved: false,
        is_read: None,
        ..msg.clone()
    }
}

/// Add to `stored` what a tombstone keeps of its deleted version, `fresh`.
pub(super) fn add_kept_metadata(stored: &mut Message, fresh: &Message) {
    let Some(Value::Object(fresh)) = &fresh.metadata else {
        return;
    };
    let metadata = stored
        .metadata
        .get_or_insert_with(|| Value::Object(Map::new()));
    if let Some(metadata) = metadata.as_object_mut() {
        for key in KEPT_KEYS {
            if let Some(value) = fresh.get(*key) {
                metadata.insert((*key).to_string(), value.clone());
            }
        }
    }
}

/// Apply `change` to the stored `msg`. The downloaded files the message no
/// longer uses are added to `files`.
pub(super) fn apply(
    conn: &Connection,
    msg: &Message,
    change: &MessageChange,
    files: &mut Vec<String>,
) -> Result<ChangeOutcome, DbError> {
    if msg.is_deleted() {
        return Ok(ChangeOutcome::Unchanged);
    }
    match change {
        MessageChange::Edited { body, at, mentions } => {
            let superseded = msg.edited_at().is_some_and(|stored| {
                stored > *at || (stored == *at && msg.body.as_ref() == Some(body))
            });
            if superseded {
                return Ok(ChangeOutcome::Unchanged);
            }
            let mut metadata = match &msg.metadata {
                Some(Value::Object(fields)) => fields.clone(),
                _ => Map::new(),
            };
            metadata.insert(EDITED_AT.into(), json!(at));
            // Those of the former body no longer hold.
            metadata.remove(MENTIONS);
            if let Some(mentions) = mentions {
                metadata.insert(MENTIONS.into(), json!(mentions));
            }
            conn.execute(
                "UPDATE main.messages SET body = ?2, metadata = ?3 WHERE id = ?1",
                params![msg.id, body, Value::Object(metadata).to_string()],
            )?;
        }
        MessageChange::Deleted { at } => {
            if let Some(metadata) = &msg.metadata {
                super::messages::collect_local_paths(metadata, files);
            }
            let deleted = tombstone_of(msg, *at);
            super::read_state::forget(conn, &msg.id)?;
            conn.execute(
                "UPDATE main.messages SET body = NULL, media_type = NULL, metadata = ?2,
                     is_archived = 1, is_saved = 0
                 WHERE id = ?1",
                params![msg.id, deleted.metadata.map(|m| m.to_string())],
            )?;
            // A snooze has nothing to bring back once its whole group is gone.
            conn.execute(
                &format!(
                    "DELETE FROM main.snoozes WHERE group_key = ?1 AND NOT EXISTS (
                         SELECT 1 FROM messages
                         WHERE ((?2 IS NOT NULL AND context_id = ?2) OR (?2 IS NULL AND id = ?3))
                           AND {})",
                    not_deleted("messages")
                ),
                params![
                    Snooze::group_key_for(&msg.id, msg.context_id.as_deref()),
                    msg.context_id,
                    msg.id
                ],
            )?;
        }
    }
    debug!(message_id = %msg.id, "message changed on its service");
    Ok(ChangeOutcome::Applied)
}

/// Apply to the message just inserted the changes that waited for it. Returns
/// the message as it is now, `None` when nothing changed it.
pub(super) fn apply_waiting(
    conn: &Connection,
    inserted: &Message,
) -> Result<Option<Message>, DbError> {
    let namespace = waiting_namespace(&inserted.connection_id);
    let from = format!("{}\u{1}", inserted.external_id);
    let to = format!("{}\u{2}", inserted.external_id);
    let rows: Vec<String> = conn
        .prepare_cached(
            "SELECT value FROM sync_state WHERE connection_id = ?1 AND key >= ?2 AND key < ?3",
        )?
        .query_map(params![namespace, from, to], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    if rows.is_empty() {
        return Ok(None);
    }
    conn.execute(
        "DELETE FROM main.sync_state WHERE connection_id = ?1 AND key >= ?2 AND key < ?3",
        params![namespace, from, to],
    )?;
    let mut changed = false;
    for row in rows {
        let Ok(waiting) = serde_json::from_str::<Waiting>(&row) else {
            continue;
        };
        let allowed = waiting.author.may_change(inserted)
            && waiting.conversation_id == inserted.conversation_id;
        if !allowed {
            warn!(message_id = %inserted.id, "ignored a change made by someone else than the author");
            continue;
        }
        // An earlier change of the loop counts: read the row again.
        if let Some(current) = super::messages::get_exact(conn, &inserted.id)? {
            // A message just inserted has no downloaded file.
            let outcome = apply(conn, &current, &waiting.change, &mut Vec::new())?;
            changed |= outcome == ChangeOutcome::Applied;
        }
    }
    if !changed {
        return Ok(None);
    }
    super::messages::get_exact(conn, &inserted.id)
}

/// Keep `change` for the message to come: the latest edit of each author, or
/// the deletion.
fn wait(
    conn: &Connection,
    target: ChangeTarget<'_>,
    author: &ChangeAuthor,
    change: &MessageChange,
    now: i64,
) -> Result<(), DbError> {
    let namespace = waiting_namespace(target.connection_id);
    let key = waiting_key(target.external_id, author);
    let known: Option<Waiting> = conn
        .query_row(
            "SELECT value FROM sync_state WHERE connection_id = ?1 AND key = ?2",
            params![namespace, key],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .and_then(|v| serde_json::from_str(&v).ok());
    let keep_known = match (known.map(|w| w.change), change) {
        (Some(MessageChange::Deleted { .. }), _) => true,
        (Some(MessageChange::Edited { at: known, .. }), MessageChange::Edited { at, .. }) => {
            known > *at
        }
        _ => false,
    };
    if keep_known {
        return Ok(());
    }
    let waiting = Waiting {
        conversation_id: target.conversation_id.to_string(),
        author: author.clone(),
        change: change.clone(),
        queued_at: now,
    };
    let value = serde_json::to_string(&waiting).map_err(|e| DbError::Other(e.to_string()))?;
    conn.execute(
        "INSERT INTO main.sync_state (connection_id, key, value) VALUES (?1, ?2, ?3)
         ON CONFLICT(connection_id, key) DO UPDATE SET value = excluded.value",
        params![namespace, key, value],
    )?;
    drop_expired(conn, &namespace, now)
}

/// Keep what waits under `namespace` within [`MAX_WAIT_SECS`] and
/// [`MAX_WAITING`].
pub(super) fn drop_expired(conn: &Connection, namespace: &str, now: i64) -> Result<(), DbError> {
    conn.execute(
        "DELETE FROM main.sync_state WHERE connection_id = ?1 AND (
             json_extract(value, '$.queued_at') < ?2
             OR key NOT IN (
                 SELECT key FROM main.sync_state WHERE connection_id = ?1
                 ORDER BY json_extract(value, '$.queued_at') DESC, rowid DESC LIMIT ?3))",
        params![namespace, now - MAX_WAIT_SECS, MAX_WAITING as i64],
    )?;
    Ok(())
}

impl Database {
    /// Give a stored message its new body. Atomic, and the same edit twice
    /// changes nothing. `edited_at`: epoch seconds.
    pub fn mark_message_edited(
        &self,
        id: &str,
        body: &str,
        edited_at: i64,
    ) -> Result<ChangeOutcome, DbError> {
        self.change_stored_message(
            id,
            &MessageChange::Edited {
                body: body.to_string(),
                at: edited_at,
                mentions: None,
            },
        )
    }

    /// Turn a stored message into a tombstone, and delete the files downloaded
    /// for it. Atomic, and deleting twice changes nothing. `deleted_at`: epoch
    /// seconds.
    pub fn mark_message_deleted(
        &self,
        id: &str,
        deleted_at: i64,
    ) -> Result<ChangeOutcome, DbError> {
        self.change_stored_message(id, &MessageChange::Deleted { at: deleted_at })
    }

    /// Apply a change to a stored message whoever made it.
    pub fn change_stored_message(
        &self,
        id: &str,
        change: &MessageChange,
    ) -> Result<ChangeOutcome, DbError> {
        let mut files = Vec::new();
        let outcome = super::in_immediate_tx(&*self.conn()?, |conn| {
            match super::messages::get_exact(conn, id)? {
                Some(msg) => apply(conn, &msg, change, &mut files),
                None => Ok(ChangeOutcome::NotFound),
            }
        })?;
        self.remove_unused_files(&files);
        Ok(outcome)
    }

    /// Apply a change received from the service, or keep it until its message
    /// arrives. Nothing happens when `author` may not change the message.
    pub fn apply_message_change(
        &self,
        target: ChangeTarget<'_>,
        author: &ChangeAuthor,
        change: &MessageChange,
    ) -> Result<ChangeOutcome, DbError> {
        let mut files = Vec::new();
        let outcome = super::in_immediate_tx(&*self.conn()?, |conn| {
            let stored = conn
                .query_row(
                    &format!(
                        "SELECT {MESSAGE_COLUMNS} FROM messages
                         WHERE connection_id = ?1 AND external_id = ?2"
                    ),
                    params![target.connection_id, target.external_id],
                    row::row_to_message,
                )
                .optional()?;
            let Some(msg) = stored else {
                let now = chrono::Utc::now().timestamp();
                wait(conn, target, author, change, now)?;
                return Ok(ChangeOutcome::Waiting);
            };
            if msg.conversation_id != target.conversation_id || !author.may_change(&msg) {
                return Ok(ChangeOutcome::Refused);
            }
            apply(conn, &msg, change, &mut files)
        })?;
        self.remove_unused_files(&files);
        Ok(outcome)
    }

    /// Delete downloaded files no message refers to any more (a file shared
    /// twice has one copy). A failure is logged: the sync cleans up later.
    fn remove_unused_files(&self, files: &[String]) {
        if files.is_empty() {
            return;
        }
        let used = match self.referenced_files() {
            Ok(used) => used,
            Err(e) => {
                warn!(error = %e, "could not look for the files of a deleted message");
                return;
            }
        };
        for path in files.iter().filter(|p| !used.contains(p)) {
            match std::fs::remove_file(path) {
                Ok(()) => debug!(path, "deleted the file of a deleted message"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => warn!(path, error = %e, "could not delete the file of a deleted message"),
            }
        }
    }
}
