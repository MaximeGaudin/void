//! Who the user is on each connection, and which stored messages are theirs.
//!
//! The identity is kept in `sync_state` ([`IDENTITY_KEY`]) under the
//! `connection_id` of the messages: the CLI and the daemon read it without
//! network, and it follows a connection that is renamed, removed or hidden
//! from a hook.

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use tracing::debug;

use super::Database;
use crate::error::DbError;
use crate::models::{ConversationKind, Identity, Message};

/// `sync_state` key of a connection's [`Identity`].
pub const IDENTITY_KEY: &str = "own_identity";

/// Messages looked at per transaction: other writers get their turn.
const FILL_BATCH: usize = 2_000;

#[derive(Serialize, Deserialize)]
struct Stored {
    connector: String,
    #[serde(flatten)]
    identity: Identity,
}

/// A connection of the store, as `void me` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionIdentity {
    pub connection_id: String,
    pub connector: String,
    /// `None` until the connector knows the user's own ids.
    pub identity: Option<Identity>,
}

/// A message [`Database::fill_is_from_me`] asks about.
pub struct Unattributed<'a> {
    pub external_id: &'a str,
    pub sender: &'a str,
}

/// What the connector says about `msg`, in the field or in the metadata.
pub(super) fn said_from_me(msg: &Message) -> Option<bool> {
    let flag = || msg.metadata.as_ref()?.get("is_from_me")?.as_bool();
    msg.is_from_me.or_else(flag)
}

/// What the connector says, else what the sender tells.
pub(super) fn resolve(conn: &Connection, msg: &Message) -> Result<Option<bool>, DbError> {
    if let Some(said) = said_from_me(msg) {
        return Ok(Some(said));
    }
    let identity = stored(conn, &msg.connection_id)?.map(|s| s.identity);
    Ok(identity.and_then(|me| sender_is_me(&me, &msg.connection_id, &msg.sender)))
}

/// WhatsApp files the user's messages under the connection id until it knows
/// better.
fn sender_is_me(me: &Identity, connection_id: &str, sender: &str) -> Option<bool> {
    if sender == connection_id && !me.ids.is_empty() {
        return Some(true);
    }
    me.is_sender(sender)
}

/// Whether a conversation is the user's notes to self. `None` when that cannot
/// be told yet (see [`Identity::is_sender`]).
///
/// Not on iMessage: Messages keeps a received copy of each note, which comes to
/// the inbox like any received message.
pub(super) fn is_self_chat(
    conn: &Connection,
    conversation_id: &str,
) -> Result<Option<bool>, DbError> {
    let row: Option<(String, String, String, String, Option<String>)> = conn
        .prepare_cached(
            "SELECT connection_id, connector, external_id, kind,
                    CASE WHEN json_valid(metadata)
                         THEN json_extract(metadata, '$.slack.user') END
             FROM main.conversations WHERE id = ?1",
        )?
        .query_row(params![conversation_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .optional()?;
    let Some((connection_id, connector, external_id, kind, slack_user)) = row else {
        return Ok(Some(false));
    };
    if kind == ConversationKind::SelfChat.to_string() {
        return Ok(Some(true));
    }
    // Who the chat is with: these services name a direct chat by that id.
    let peer = match connector.as_str() {
        "slack" => slack_user,
        "telegram" => external_id
            .strip_prefix(&format!("telegram_{connection_id}_"))
            .map(str::to_string),
        "whatsapp" => Some(external_id),
        _ => None,
    };
    let Some(peer) = peer else {
        // A direct chat stored without the Slack fields may be any.
        let unknown = connector == "slack" && kind == ConversationKind::Dm.to_string();
        return Ok((!unknown).then_some(false));
    };
    let me = stored(conn, &connection_id)?.map(|s| s.identity);
    Ok(me.and_then(|me| me.is_sender(&peer)))
}

fn stored(conn: &Connection, connection_id: &str) -> Result<Option<Stored>, DbError> {
    let json: Option<String> = conn
        .prepare_cached("SELECT value FROM sync_state WHERE connection_id = ?1 AND key = ?2")?
        .query_row(params![connection_id, IDENTITY_KEY], |row| row.get(0))
        .optional()?;
    Ok(json.and_then(|json| serde_json::from_str(&json).ok()))
}

impl Database {
    /// The user's own ids on a connection, `None` until they are known.
    pub fn identity(&self, connection_id: &str) -> Result<Option<Identity>, DbError> {
        Ok(stored(&*self.conn()?, connection_id)?.map(|s| s.identity))
    }

    /// Whether the user sent `msg`; `None` when void does not know.
    pub fn is_from_me(&self, msg: &Message) -> Result<Option<bool>, DbError> {
        resolve(&*self.conn()?, msg)
    }

    /// `msg` with its `is_from_me` and `is_read` as they are stored.
    pub(super) fn with_is_from_me(&self, msg: &Message) -> Message {
        Message {
            is_from_me: self.is_from_me(msg).ok().flatten(),
            is_read: self.is_read(&msg.id).ok().flatten(),
            ..msg.clone()
        }
    }

    /// Remember the user's own ids, and say of the messages stored before they
    /// were known who sent them. Cheap when there is nothing new: connectors
    /// call it at each start.
    pub fn learn_identity(
        &self,
        connection_id: &str,
        connector: &str,
        identity: &Identity,
    ) -> Result<(), DbError> {
        let me = self.record_identity(connection_id, connector, identity)?;
        self.fill_is_from_me(connection_id, |m| {
            sender_is_me(&me, connection_id, m.sender)
        })?;
        Ok(())
    }

    /// Remember the user's own ids, without [`fill_is_from_me`]: for a
    /// connector whose senders alone do not tell. Returns what is stored.
    ///
    /// Ids are added to those of the same account (WhatsApp learns two, one
    /// after the other); another account replaces them.
    ///
    /// [`fill_is_from_me`]: Self::fill_is_from_me
    pub fn record_identity(
        &self,
        connection_id: &str,
        connector: &str,
        identity: &Identity,
    ) -> Result<Identity, DbError> {
        super::in_immediate_tx(&*self.conn()?, |conn| {
            let before = stored(conn, connection_id)?.map(|s| s.identity);
            let mut me = identity.clone();
            if let Some(before) = &before {
                if before.ids.iter().any(|id| identity.has_id(id)) {
                    me = before.clone();
                    me.add_ids(identity.ids.iter().cloned());
                    me.name = identity.name.clone().or(me.name);
                    me.avatar_url = identity.avatar_url.clone().or(me.avatar_url);
                }
            }
            if before.as_ref() == Some(&me) {
                return Ok(me);
            }
            let value = Stored {
                connector: connector.to_string(),
                identity: me.clone(),
            };
            let value = serde_json::to_string(&value).map_err(|e| DbError::Other(e.to_string()))?;
            conn.execute(
                "INSERT INTO main.sync_state (connection_id, key, value) VALUES (?1, ?2, ?3)
                 ON CONFLICT(connection_id, key) DO UPDATE SET value = excluded.value",
                params![connection_id, IDENTITY_KEY, value],
            )?;
            Ok(me)
        })
    }

    /// Set `is_from_me` on the messages of a connection that lack it, as `who`
    /// says; those it cannot tell (`None`) keep null. Never changes a message
    /// that has one, and fires no hook. Returns the number of messages set.
    pub fn fill_is_from_me(
        &self,
        connection_id: &str,
        who: impl Fn(&Unattributed<'_>) -> Option<bool>,
    ) -> Result<usize, DbError> {
        let mut after = i64::MIN;
        let mut filled = 0;
        loop {
            let last = super::in_immediate_tx(&*self.conn()?, |conn| {
                let rows = conn
                    .prepare_cached(
                        "SELECT rowid, external_id, sender FROM main.messages
                         WHERE connection_id = ?1 AND is_from_me IS NULL AND rowid > ?2
                         ORDER BY rowid LIMIT ?3",
                    )?
                    .query_map(params![connection_id, after, FILL_BATCH as i64], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                let mut update = conn
                    .prepare_cached("UPDATE main.messages SET is_from_me = ?2 WHERE rowid = ?1")?;
                for (rowid, external_id, sender) in &rows {
                    if let Some(mine) = who(&Unattributed {
                        external_id,
                        sender,
                    }) {
                        filled += update.execute(params![rowid, mine])?;
                    }
                }
                let more = rows.len() == FILL_BATCH;
                Ok(rows.last().map(|r| r.0).filter(|_| more))
            })?;
            match last {
                Some(rowid) => after = rowid,
                None => break,
            }
        }
        if filled > 0 {
            debug!(connection_id, filled, "said who sent the stored messages");
        }
        // Now that void knows whose they are, and which chat is with oneself.
        self.file_own_messages(connection_id)?;
        Ok(filled)
    }

    /// When the oldest message without `is_from_me` was sent.
    pub fn oldest_unattributed(&self, connection_id: &str) -> Result<Option<i64>, DbError> {
        Ok(self.conn()?.query_row(
            "SELECT MIN(timestamp) FROM messages WHERE connection_id = ?1 AND is_from_me IS NULL",
            params![connection_id],
            |row| row.get(0),
        )?)
    }

    /// The senders of the user's own stored messages, most used first.
    pub fn own_senders(&self, connection_id: &str) -> Result<Vec<String>, DbError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT sender FROM messages WHERE connection_id = ?1 AND is_from_me = 1
             GROUP BY sender ORDER BY COUNT(*) DESC, sender",
        )?;
        let rows = stmt.query_map(params![connection_id], |row| row.get(0))?;
        rows.collect::<Result<_, _>>().map_err(Into::into)
    }

    /// Every connection of the store with the user's identity on it. A name
    /// and a picture the connector does not give are those of the user's
    /// latest message that has them.
    pub fn list_identities(&self) -> Result<Vec<ConnectionIdentity>, DbError> {
        let conn = self.conn()?;
        let mut connections: Vec<(String, String)> = conn
            .prepare(
                "SELECT connection_id, connector FROM conversations
                 UNION SELECT connection_id, connector FROM messages
                 UNION SELECT connection_id, connector FROM events",
            )?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let known: Vec<(String, String)> = conn
            .prepare("SELECT connection_id, value FROM sync_state WHERE key = ?1")?
            .query_map([IDENTITY_KEY], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let known: std::collections::HashMap<String, Stored> = known
            .into_iter()
            .filter_map(|(id, json)| Some((id, serde_json::from_str(&json).ok()?)))
            .collect();
        connections.extend(
            known
                .iter()
                .map(|(id, s)| (id.clone(), s.connector.clone())),
        );
        connections.sort();
        connections.dedup();

        let latest = |column: &str, connection_id: &str, connector: &str| {
            conn.prepare_cached(&format!(
                "SELECT {column} FROM messages
                 WHERE connection_id = ?1 AND connector = ?2 AND is_from_me = 1
                   AND {column} != '' AND {column} != sender
                 ORDER BY timestamp DESC LIMIT 1"
            ))?
            .query_row(params![connection_id, connector], |row| row.get(0))
            .optional()
        };
        connections
            .into_iter()
            .map(|(connection_id, connector)| {
                let mut identity = known
                    .get(&connection_id)
                    .filter(|s| s.connector == connector)
                    .map(|s| s.identity.clone());
                if let Some(me) = identity.as_mut().filter(|me| !me.ids.is_empty()) {
                    if me.name.is_none() {
                        me.name = latest("sender_name", &connection_id, &connector)?;
                    }
                    if me.avatar_url.is_none() {
                        me.avatar_url = latest("sender_avatar_url", &connection_id, &connector)?;
                    }
                }
                Ok(ConnectionIdentity {
                    connection_id,
                    connector,
                    identity,
                })
            })
            .collect()
    }
}
