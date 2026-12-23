//! Delivery and read status of the user's own messages.
//!
//! Kept in the message's metadata ([`DELIVERY`]). It only moves forward, only
//! on a message with `is_from_me`, and never on a tombstone. A change fires no
//! hook.
//!
//! A receipt can arrive before its message: [`Database::apply_receipt`] then
//! keeps it, with the bounds of `message_changes`, in `sync_state` under
//! `<connection>/pending-receipt`. The insert of the message takes it.

use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::message_changes::{drop_expired, ChangeOutcome};
use super::row::{row_to_message, MESSAGE_COLUMNS};
use super::Database;
use crate::error::DbError;
use crate::models::{Delivery, DeliveryStatus, Message, DELIVERY};

/// The message a receipt is about, and the conversations it can be in.
#[derive(Debug, Clone)]
pub struct ReceiptTarget<'a> {
    pub connection_id: &'a str,
    pub external_id: &'a str,
    /// Every id the conversation can be stored under.
    pub conversation_ids: &'a [String],
    /// Accept any direct conversation: the service named the person by an id
    /// that is not linked to a conversation yet.
    pub any_direct: bool,
}

#[derive(Serialize, Deserialize)]
struct Waiting {
    conversation_ids: Vec<String>,
    any_direct: bool,
    delivery: Delivery,
    queued_at: i64,
}

fn waiting_namespace(connection_id: &str) -> String {
    format!("{connection_id}/pending-receipt")
}

fn is_in(
    conn: &Connection,
    conversation_id: &str,
    ids: &[String],
    any_direct: bool,
) -> Result<bool, DbError> {
    if ids.iter().any(|id| id == conversation_id) {
        return Ok(true);
    }
    if !any_direct {
        return Ok(false);
    }
    let direct = conn
        .prepare_cached("SELECT 1 FROM conversations WHERE id = ?1 AND kind = 'dm'")?
        .exists([conversation_id])?;
    Ok(direct)
}

fn find(
    conn: &Connection,
    connection_id: &str,
    external_id: &str,
) -> Result<Option<Message>, DbError> {
    Ok(conn
        .prepare_cached(&format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages WHERE connection_id = ?1 AND external_id = ?2"
        ))?
        .query_row(params![connection_id, external_id], row_to_message)
        .optional()?)
}

/// The status of `msg` once `received` is added, `None` when nothing changes.
fn advanced(msg: &Message, received: &Delivery) -> Option<Delivery> {
    if msg.is_from_me != Some(true) || msg.is_deleted() {
        return None;
    }
    let Some(mut delivery) = msg.delivery() else {
        return Some(received.clone());
    };
    delivery.absorb(received).then_some(delivery)
}

fn put(metadata: &mut Option<Value>, delivery: &Delivery) {
    let Ok(delivery) = serde_json::to_value(delivery) else {
        return;
    };
    if !matches!(metadata, Some(Value::Object(_))) {
        *metadata = Some(Value::Object(Map::new()));
    }
    if let Some(Value::Object(metadata)) = metadata {
        metadata.insert(DELIVERY.into(), delivery);
    }
}

fn write(conn: &Connection, msg: &Message, delivery: &Delivery) -> Result<(), DbError> {
    let mut metadata = msg.metadata.clone();
    put(&mut metadata, delivery);
    conn.prepare_cached("UPDATE main.messages SET metadata = ?2 WHERE id = ?1")?
        .execute(params![msg.id, metadata.map(|m| m.to_string())])?;
    Ok(())
}

/// Add to the stored `msg` what a version of it that is not kept says.
pub(super) fn advance(conn: &Connection, msg: &Message, fresh: &Message) -> Result<(), DbError> {
    if let Some(delivery) = fresh.delivery().and_then(|d| advanced(msg, &d)) {
        write(conn, msg, &delivery)?;
    }
    Ok(())
}

/// The status a message synced again ends up with: the furthest one.
pub(super) fn merge_on_upsert(fresh: &mut Option<Value>, stored: Option<&Value>) {
    let of = |metadata: Option<&Value>| crate::models::delivery_of(metadata?);
    if let Some(mut delivery) = of(stored) {
        if let Some(fresh) = of(fresh.as_ref()) {
            delivery.absorb(&fresh);
        }
        put(fresh, &delivery);
    }
}

/// Give the message just inserted, sent by the user, the receipts that waited
/// for it.
pub(super) fn apply_waiting(conn: &Connection, inserted: &Message) -> Result<(), DbError> {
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
        return Ok(());
    }
    conn.execute(
        "DELETE FROM main.sync_state WHERE connection_id = ?1 AND key >= ?2 AND key < ?3",
        params![namespace, from, to],
    )?;
    for row in rows {
        let Ok(waiting) = serde_json::from_str::<Waiting>(&row) else {
            continue;
        };
        let conversation = &inserted.conversation_id;
        if !is_in(
            conn,
            conversation,
            &waiting.conversation_ids,
            waiting.any_direct,
        )? {
            continue;
        }
        let Some(msg) = super::messages::get_exact(conn, &inserted.id)? else {
            continue;
        };
        if let Some(delivery) = advanced(&msg, &waiting.delivery) {
            write(conn, &msg, &delivery)?;
        }
    }
    Ok(())
}

/// Keep a receipt for the message to come, one row per message.
fn wait(conn: &Connection, target: &ReceiptTarget, received: &Delivery) -> Result<(), DbError> {
    let namespace = waiting_namespace(target.connection_id);
    let conversation = target.conversation_ids.first().map_or("", String::as_str);
    let key = format!("{}\u{1}{conversation}", target.external_id);
    let known: Option<Waiting> = conn
        .query_row(
            "SELECT value FROM sync_state WHERE connection_id = ?1 AND key = ?2",
            params![namespace, key],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .and_then(|v| serde_json::from_str(&v).ok());
    let now = chrono::Utc::now().timestamp();
    let waiting = match known {
        Some(mut known) => {
            if !known.delivery.absorb(received) {
                return Ok(());
            }
            known
        }
        None => Waiting {
            conversation_ids: target.conversation_ids.to_vec(),
            any_direct: target.any_direct,
            delivery: received.clone(),
            queued_at: now,
        },
    };
    let value = serde_json::to_string(&waiting).map_err(|e| DbError::Other(e.to_string()))?;
    conn.execute(
        "INSERT INTO main.sync_state (connection_id, key, value) VALUES (?1, ?2, ?3)
         ON CONFLICT(connection_id, key) DO UPDATE SET value = excluded.value",
        params![namespace, key, value],
    )?;
    drop_expired(conn, &namespace, now)
}

impl Database {
    /// Apply a receipt to the user's own message it names, or keep it until
    /// that message arrives. Refused when the message is someone else's or in
    /// another conversation. The same receipt again writes nothing.
    pub fn apply_receipt(
        &self,
        target: &ReceiptTarget<'_>,
        received: &Delivery,
    ) -> Result<ChangeOutcome, DbError> {
        // `None`: something is to be written.
        let without_write = |conn: &Connection, msg: &Message| {
            let ids = target.conversation_ids;
            if msg.is_from_me != Some(true)
                || !is_in(conn, &msg.conversation_id, ids, target.any_direct)?
            {
                return Ok::<_, DbError>(Some(ChangeOutcome::Refused));
            }
            let unchanged = advanced(msg, received).is_none();
            Ok(unchanged.then_some(ChangeOutcome::Unchanged))
        };
        let conn = self.conn()?;
        // Most receipts of a large group change nothing: no write lock.
        if let Some(msg) = find(&conn, target.connection_id, target.external_id)? {
            if let Some(outcome) = without_write(&conn, &msg)? {
                return Ok(outcome);
            }
        }
        super::in_immediate_tx(&conn, |conn| {
            let Some(msg) = find(conn, target.connection_id, target.external_id)? else {
                wait(conn, target, received)?;
                return Ok(ChangeOutcome::Waiting);
            };
            if let Some(outcome) = without_write(conn, &msg)? {
                return Ok(outcome);
            }
            if let Some(delivery) = advanced(&msg, received) {
                write(conn, &msg, &delivery)?;
            }
            Ok(ChangeOutcome::Applied)
        })
    }

    /// Store the status the service shows now for these messages, by external
    /// id. Those that are not stored or not the user's are left out. `Sent`
    /// replaces `Failed` here: the message was sent again. Returns the number
    /// of messages changed.
    pub fn update_deliveries(
        &self,
        connection_id: &str,
        current: &[(String, Delivery)],
    ) -> Result<usize, DbError> {
        let next = |conn: &Connection, external_id: &str, now: &Delivery| {
            let Some(msg) = find(conn, connection_id, external_id)? else {
                return Ok::<_, DbError>(None);
            };
            let resent = now.status == DeliveryStatus::Sent
                && msg.is_from_me == Some(true)
                && msg
                    .delivery()
                    .is_some_and(|d| d.status == DeliveryStatus::Failed);
            let delivery = if resent {
                Some(now.clone())
            } else {
                advanced(&msg, now)
            };
            Ok(delivery.map(|delivery| (msg, delivery)))
        };
        let conn = self.conn()?;
        let mut stale = Vec::new();
        for (external_id, now) in current {
            if next(&conn, external_id, now)?.is_some() {
                stale.push((external_id, now));
            }
        }
        if stale.is_empty() {
            return Ok(0);
        }
        super::in_immediate_tx(&conn, |conn| {
            let mut changed = 0;
            for (external_id, now) in stale {
                if let Some((msg, delivery)) = next(conn, external_id, now)? {
                    write(conn, &msg, &delivery)?;
                    changed += 1;
                }
            }
            Ok(changed)
        })
    }

    /// Give each of the user's `limit` latest messages of a conversation the
    /// status `status_of` returns for it: a service can say "read up to here".
    /// Returns the number of messages changed.
    pub fn advance_own_messages(
        &self,
        conversation_id: &str,
        limit: usize,
        status_of: impl Fn(&Message) -> Option<Delivery>,
    ) -> Result<usize, DbError> {
        super::in_immediate_tx(&*self.conn()?, |conn| {
            let own: Vec<Message> = conn
                .prepare_cached(&format!(
                    "SELECT {MESSAGE_COLUMNS} FROM messages
                     WHERE conversation_id = ?1 AND is_from_me = 1
                     ORDER BY timestamp DESC LIMIT ?2"
                ))?
                .query_map(params![conversation_id, limit as i64], row_to_message)?
                .collect::<Result<_, _>>()?;
            let mut changed = 0;
            for msg in &own {
                let delivery = status_of(msg).and_then(|d| advanced(msg, &d));
                if let Some(delivery) = delivery {
                    write(conn, msg, &delivery)?;
                    changed += 1;
                }
            }
            Ok(changed)
        })
    }

    /// The name one of `senders` had in the latest messages of a conversation.
    pub fn recent_sender_name(
        &self,
        conversation_id: &str,
        senders: &[String],
    ) -> Result<Option<String>, DbError> {
        const LATEST: usize = 500;
        let sql = format!(
            "SELECT sender_name FROM (
                 SELECT sender, sender_name, timestamp FROM messages WHERE conversation_id = ?
                 ORDER BY timestamp DESC LIMIT {LATEST})
             WHERE sender_name != '' AND sender IN ({})
             ORDER BY timestamp DESC LIMIT 1",
            vec!["?"; senders.len()].join(", ")
        );
        let values = std::iter::once(conversation_id).chain(senders.iter().map(String::as_str));
        Ok(self
            .conn()?
            .query_row(&sql, params_from_iter(values), |r| r.get(0))
            .optional()?)
    }
}
