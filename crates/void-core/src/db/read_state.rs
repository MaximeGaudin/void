//! What the user has read: `messages.is_read`, `conversations.unread_count`,
//! and `conversations.read_up_to`. Every change of them is made here.
//!
//! A service tells it in one of three ways:
//!
//! - message by message (Gmail, iMessage): [`Database::set_message_read`];
//! - with the last message read (Slack, WhatsApp, Telegram):
//!   [`Database::mark_read_up_to`], [`Database::follow_read_up_to`];
//! - with a number of unread messages (Telegram, LinkedIn, the WhatsApp
//!   history): [`Database::set_unread_count`].
//!
//! `NULL` is "void does not know", in the three columns.
//!
//! `read_up_to` is the place of the newest message read. Events can arrive
//! late, so it only moves forward, except when the service, or the user, says
//! that something is unread. A message stored later is read or not by its
//! place, whatever the order of arrival.

use rusqlite::{params, Connection, OptionalExtension};

use super::row::{self, not_deleted, MESSAGE_COLUMNS};
use super::{in_immediate_tx, Database};
use crate::error::DbError;
use crate::models::Message;

/// Most messages named to a service in one request.
const MAX_NAMED: i64 = 500;

/// Where a message is in its conversation.
#[derive(Debug, Clone, Copy)]
pub struct ReadPlace<'a> {
    pub external_id: &'a str,
    /// Unix seconds. Not used for Slack and Telegram, whose ids are in order.
    pub timestamp: i64,
}

impl<'a> From<&'a Message> for ReadPlace<'a> {
    fn from(msg: &'a Message) -> Self {
        Self {
            external_id: &msg.external_id,
            timestamp: msg.timestamp,
        }
    }
}

/// Whether the ids of a connector's messages follow their order. They are then
/// more precise than the timestamp, which is in seconds.
fn ids_are_ordered(connector: &str) -> bool {
    matches!(connector, "slack" | "telegram")
}

/// Whether what comes at a place already read is read. Not for a service that
/// tells it of each message: old mail can arrive unread.
fn keeps_a_place(connector: &str) -> bool {
    !matches!(connector, "gmail" | "imessage")
}

/// Places compare as numbers do: by length, then by text.
fn key_of(connector: &str, place: ReadPlace<'_>) -> String {
    if ids_are_ordered(connector) {
        place.external_id.to_string()
    } else {
        place.timestamp.to_string()
    }
}

fn order(key: &str) -> (usize, &str) {
    (key.len(), key)
}

/// [`key_of`] in SQL.
fn key_sql(connector: &str) -> &'static str {
    if ids_are_ordered(connector) {
        "external_id"
    } else {
        "CAST(timestamp AS TEXT)"
    }
}

/// SQL condition: a message that a service counts as unread until it is read.
/// The replies of a Slack thread have their own read state, which Slack does
/// not give.
fn counted() -> String {
    format!(
        "messages.is_from_me IS NOT 1
         AND NOT (messages.connector = 'slack' AND messages.reply_to_id IS NOT NULL
                  AND messages.reply_to_id != messages.id)
         AND {}",
        not_deleted("messages")
    )
}

fn is_counted(msg: &Message, is_from_me: Option<bool>) -> bool {
    let in_thread =
        msg.connector == "slack" && msg.reply_to_id.as_ref().is_some_and(|id| *id != msg.id);
    is_from_me != Some(true) && !in_thread && !msg.is_deleted()
}

struct State {
    connector: String,
    unread_count: Option<i64>,
    read_up_to: Option<String>,
}

fn state(conn: &Connection, conversation_id: &str) -> Result<Option<State>, DbError> {
    conn.query_row(
        "SELECT connector, unread_count, read_up_to FROM conversations WHERE id = ?1",
        params![conversation_id],
        |row| {
            Ok(State {
                connector: row.get(0)?,
                unread_count: row.get(1)?,
                read_up_to: row.get(2)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

fn set_count(
    conn: &Connection,
    conversation_id: &str,
    count: Option<i64>,
) -> Result<bool, DbError> {
    Ok(conn.execute(
        "UPDATE main.conversations SET unread_count = ?2
         WHERE id = ?1 AND unread_count IS NOT ?2",
        params![conversation_id, count],
    )? > 0)
}

fn set_up_to(conn: &Connection, conversation_id: &str, key: Option<&str>) -> Result<(), DbError> {
    conn.execute(
        "UPDATE main.conversations SET read_up_to = ?2
         WHERE id = ?1 AND read_up_to IS NOT ?2",
        params![conversation_id, key],
    )?;
    Ok(())
}

fn add_to_count(conn: &Connection, conversation_id: &str, by: i64) -> Result<(), DbError> {
    conn.execute(
        "UPDATE main.conversations SET unread_count = MAX(unread_count + ?2, 0)
         WHERE id = ?1 AND unread_count IS NOT NULL",
        params![conversation_id, by],
    )?;
    Ok(())
}

/// Whether a message about to be stored is read.
pub(super) fn of_new_message(
    conn: &Connection,
    msg: &Message,
    is_from_me: Option<bool>,
) -> Result<Option<bool>, DbError> {
    if msg.is_deleted() {
        return Ok(None);
    }
    if !is_counted(msg, is_from_me) {
        // Mail to oneself is unread in Gmail until it is opened.
        return Ok(msg
            .is_read
            .or_else(|| (is_from_me == Some(true)).then_some(true)));
    }
    let Some(state) = state(conn, &msg.conversation_id)? else {
        return Ok(msg.is_read);
    };
    let key = key_of(&msg.connector, msg.into());
    let covered = state.read_up_to.as_deref().is_some_and(|up_to| {
        // In the same second, a message that came later was not seen.
        order(&key) < order(up_to) || ids_are_ordered(&msg.connector) && key == up_to
    });
    if covered {
        return Ok(Some(true));
    }
    let known = state.read_up_to.is_some() || state.unread_count.is_some();
    Ok(msg.is_read.or(known.then_some(false)))
}

/// The message was just stored as `is_read`.
pub(super) fn stored(
    conn: &Connection,
    conversation_id: &str,
    is_read: Option<bool>,
) -> Result<(), DbError> {
    if is_read == Some(false) {
        add_to_count(conn, conversation_id, 1)?;
    }
    Ok(())
}

/// The message is deleted: it is neither read nor unread any more. To call
/// before its row is changed.
pub(super) fn forget(conn: &Connection, message_id: &str) -> Result<(), DbError> {
    let unread: Option<String> = conn
        .query_row(
            "SELECT conversation_id FROM messages WHERE id = ?1 AND is_read = 0",
            params![message_id],
            |row| row.get(0),
        )
        .optional()?;
    conn.execute(
        "UPDATE main.messages SET is_read = NULL WHERE id = ?1",
        params![message_id],
    )?;
    if let Some(conversation_id) = unread {
        add_to_count(conn, &conversation_id, -1)?;
    }
    Ok(())
}

/// A message moves to another conversation. To call before.
pub(super) fn moved(conn: &Connection, message_id: &str, into: &str) -> Result<(), DbError> {
    let from: Option<String> = conn
        .query_row(
            "SELECT conversation_id FROM messages
             WHERE id = ?1 AND is_read = 0 AND conversation_id != ?2",
            params![message_id, into],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(from) = from {
        add_to_count(conn, &from, -1)?;
        add_to_count(conn, into, 1)?;
    }
    Ok(())
}

/// Conversation `from` is merged into `into`, whose messages moved already.
pub(super) fn merged(conn: &Connection, from: &str, into: &str) -> Result<(), DbError> {
    let (Some(old), Some(new)) = (state(conn, from)?, state(conn, into)?) else {
        return Ok(());
    };
    let count = match (old.unread_count, new.unread_count) {
        (Some(a), Some(b)) => Some(a + b),
        (a, b) => a.or(b),
    };
    set_count(conn, into, count)?;
    let up_to = [old.read_up_to, new.read_up_to]
        .into_iter()
        .flatten()
        .max_by(|a, b| order(a).cmp(&order(b)));
    set_up_to(conn, into, up_to.as_deref())
}

/// Messages of the conversation known to be unread.
fn count_unread(conn: &Connection, conversation_id: &str) -> Result<i64, DbError> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM messages WHERE conversation_id = ?1 AND is_read = 0",
        params![conversation_id],
        |row| row.get(0),
    )?)
}

/// Everything up to `key` is read. `rest_is_unread`: the service says so of
/// what comes after, and counts that many. Otherwise what void does not know
/// stays so.
fn read_up_to(
    conn: &Connection,
    conversation_id: &str,
    connector: &str,
    key: &str,
    rest_is_unread: Option<i64>,
) -> Result<bool, DbError> {
    let place = key_sql(connector);
    let counted = counted();
    let mut changed = conn.execute(
        &format!(
            "UPDATE main.messages SET is_read = 1
             WHERE id IN (SELECT id FROM messages
                WHERE conversation_id = ?1 AND is_read IS NOT 1 AND {counted}
                  AND (length({place}), {place}) <= (length(?2), ?2))"
        ),
        params![conversation_id, key],
    )?;
    let after = format!(
        "conversation_id = ?1 AND is_read IS NULL AND {counted}
         AND (length({place}), {place}) > (length(?2), ?2)"
    );
    let mut unknown = false;
    if rest_is_unread.is_some() {
        changed += conn.execute(
            &format!(
                "UPDATE main.messages SET is_read = 0
                 WHERE id IN (SELECT id FROM messages WHERE {after})"
            ),
            params![conversation_id, key],
        )?;
    } else {
        unknown = conn.query_row(
            &format!("SELECT EXISTS (SELECT 1 FROM messages WHERE {after})"),
            params![conversation_id, key],
            |row| row.get(0),
        )?;
    }
    if keeps_a_place(connector) {
        set_up_to(conn, conversation_id, Some(key))?;
    }
    let count = if unknown {
        None
    } else {
        let stored = count_unread(conn, conversation_id)?;
        Some(stored.max(rest_is_unread.unwrap_or(0)))
    };
    let counted = set_count(conn, conversation_id, count)?;
    Ok(changed > 0 || counted)
}

/// Everything from `key` on is unread.
fn unread_from(
    conn: &Connection,
    conversation_id: &str,
    connector: &str,
    key: &str,
) -> Result<bool, DbError> {
    let place = key_sql(connector);
    let changed = conn.execute(
        &format!(
            "UPDATE main.messages SET is_read = 0
             WHERE id IN (SELECT id FROM messages
                WHERE conversation_id = ?1 AND is_read IS NOT 0 AND {}
                  AND (length({place}), {place}) >= (length(?2), ?2))",
            counted()
        ),
        params![conversation_id, key],
    )?;
    let before: Option<String> = conn
        .query_row(
            &format!(
                "SELECT {place} FROM messages
             WHERE conversation_id = ?1 AND (length({place}), {place}) < (length(?2), ?2)
             ORDER BY length({place}) DESC, {place} DESC LIMIT 1"
            ),
            params![conversation_id, key],
            |row| row.get(0),
        )
        .optional()?;
    if keeps_a_place(connector) {
        set_up_to(conn, conversation_id, before.as_deref())?;
    }
    let count = count_unread(conn, conversation_id)?;
    Ok(set_count(conn, conversation_id, Some(count))? || changed > 0)
}

/// Whether a change asked by the user still has to reach the service, whose
/// state is then older than what void has.
fn is_waiting(conn: &Connection, conversation_id: &str) -> Result<bool, DbError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM remote_changes
         WHERE conversation_id = ?1 AND kind = 'read' AND given_up_at IS NULL)",
        params![conversation_id],
        |row| row.get(0),
    )?)
}

impl Database {
    /// The user has read a conversation up to a message. Nothing changes when
    /// it was known to be read further. Returns whether something changed.
    pub fn mark_read_up_to(
        &self,
        conversation_id: &str,
        place: ReadPlace<'_>,
    ) -> Result<bool, DbError> {
        in_immediate_tx(&*self.conn()?, |conn| {
            let Some(state) = state(conn, conversation_id)? else {
                return Ok(false);
            };
            let key = key_of(&state.connector, place);
            // Read again even when the place is known: the message may have
            // been marked unread by itself, or be of the same second.
            if state
                .read_up_to
                .as_deref()
                .is_some_and(|k| order(k) > order(&key))
            {
                return Ok(false);
            }
            read_up_to(conn, conversation_id, &state.connector, &key, None)
        })
    }

    /// The user marked a message and those after it as unread.
    pub fn mark_unread_from(
        &self,
        conversation_id: &str,
        place: ReadPlace<'_>,
    ) -> Result<bool, DbError> {
        in_immediate_tx(&*self.conn()?, |conn| {
            let Some(state) = state(conn, conversation_id)? else {
                return Ok(false);
            };
            let key = key_of(&state.connector, place);
            unread_from(conn, conversation_id, &state.connector, &key)
        })
    }

    /// The place [`Self::follow_read_up_to`] compares with. To read before the
    /// service is asked.
    pub fn known_read_up_to(&self, conversation_id: &str) -> Result<Option<String>, DbError> {
        Ok(state(&*self.conn()?, conversation_id)?.and_then(|s| s.read_up_to))
    }

    /// The service says that the last message read is this one, and that
    /// those after it are not. An older place than the known one means that
    /// the user marked messages as unread there, unless the known one changed
    /// since `before`: then the answer is out of date. `unread`: how many the
    /// service counts, as void may not have them all.
    pub fn follow_read_up_to(
        &self,
        conversation_id: &str,
        place: ReadPlace<'_>,
        before: Option<&str>,
        unread: i64,
    ) -> Result<bool, DbError> {
        in_immediate_tx(&*self.conn()?, |conn| {
            let Some(state) = state(conn, conversation_id)? else {
                return Ok(false);
            };
            let key = key_of(&state.connector, place);
            let known = state.read_up_to.as_deref();
            if known.is_some_and(|k| order(k) > order(&key)) {
                if known != before {
                    return Ok(false);
                }
                let place = key_sql(&state.connector);
                conn.execute(
                    &format!(
                        "UPDATE main.messages SET is_read = 0
                         WHERE id IN (SELECT id FROM messages
                            WHERE conversation_id = ?1 AND is_read = 1 AND {}
                              AND (length({place}), {place}) > (length(?2), ?2))",
                        counted()
                    ),
                    params![conversation_id, key],
                )?;
            }
            read_up_to(conn, conversation_id, &state.connector, &key, Some(unread))
        })
    }

    /// The service counts `count` unread messages: the newest ones received.
    /// Nothing changes while a read mark of the user waits for the service.
    pub fn set_unread_count(&self, conversation_id: &str, count: i64) -> Result<bool, DbError> {
        in_immediate_tx(&*self.conn()?, |conn| {
            let Some(state) = state(conn, conversation_id)? else {
                return Ok(false);
            };
            if is_waiting(conn, conversation_id)? {
                return Ok(false);
            }
            let count = count.max(0);
            let place = key_sql(&state.connector);
            let counted = counted();
            let newest = format!(
                "SELECT id FROM messages WHERE conversation_id = ?1 AND {counted}
                 ORDER BY timestamp DESC, length({place}) DESC, {place} DESC, rowid DESC LIMIT ?2"
            );
            let read = conn.execute(
                &format!(
                    "UPDATE main.messages SET is_read = 1
                     WHERE id IN (SELECT id FROM messages
                        WHERE conversation_id = ?1 AND is_read IS NOT 1 AND {counted})
                       AND id NOT IN ({newest})"
                ),
                params![conversation_id, count],
            )?;
            let unread = conn.execute(
                &format!(
                    "UPDATE main.messages SET is_read = 0
                     WHERE id IN ({newest}) AND is_read IS NOT 0"
                ),
                params![conversation_id, count],
            )?;
            let oldest_unread: Option<i64> = conn.query_row(
                "SELECT MIN(timestamp) FROM messages WHERE conversation_id = ?1 AND is_read = 0",
                params![conversation_id],
                |row| row.get(0),
            )?;
            let up_to: Option<String> = conn
                .query_row(
                    &format!(
                        "SELECT {place} FROM messages
                         WHERE conversation_id = ?1 AND timestamp < ?2
                         ORDER BY timestamp DESC, length({place}) DESC, {place} DESC LIMIT 1"
                    ),
                    params![conversation_id, oldest_unread.unwrap_or(i64::MAX)],
                    |row| row.get(0),
                )
                .optional()?;
            set_up_to(conn, conversation_id, up_to.as_deref())?;
            Ok(set_count(conn, conversation_id, Some(count))? || read + unread > 0)
        })
    }

    /// The service says whether one message is read.
    pub fn set_message_read(&self, message_id: &str, is_read: bool) -> Result<bool, DbError> {
        in_immediate_tx(&*self.conn()?, |conn| {
            let changed = conn.execute(
                &format!(
                    "UPDATE main.messages SET is_read = ?2
                     WHERE id IN (SELECT id FROM messages WHERE id = ?1 AND {})
                       AND is_read IS NOT ?2",
                    not_deleted("messages")
                ),
                params![message_id, is_read],
            )? > 0;
            if changed {
                conn.execute(
                    "UPDATE main.conversations SET unread_count = (SELECT COUNT(*) FROM messages
                        WHERE conversation_id = conversations.id AND is_read = 0)
                     WHERE id = (SELECT conversation_id FROM messages WHERE id = ?1)",
                    params![message_id],
                )?;
            }
            Ok(changed)
        })
    }

    /// Count the messages of a conversation known to be unread, for a service
    /// that tells it of each message.
    pub fn recount_unread(&self, conversation_id: &str) -> Result<bool, DbError> {
        in_immediate_tx(&*self.conn()?, |conn| {
            if state(conn, conversation_id)?.is_none() {
                return Ok(false);
            }
            let count = count_unread(conn, conversation_id)?;
            set_count(conn, conversation_id, Some(count))
        })
    }

    pub(super) fn is_read(&self, message_id: &str) -> Result<Option<bool>, DbError> {
        let is_read = self
            .conn()?
            .query_row(
                "SELECT is_read FROM messages WHERE id = ?1",
                params![message_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(is_read.flatten())
    }

    /// Messages received up to a place and known to be unread, with the one at
    /// that place when it is not known to be read. Oldest first.
    pub fn messages_to_read(&self, up_to: &Message) -> Result<Vec<Message>, DbError> {
        let place = key_sql(&up_to.connector);
        let sql = format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages
             WHERE conversation_id = ?1 AND {}
               AND (is_read = 0 OR id = ?3 AND is_read IS NULL)
               AND (length({place}), {place}) <= (length(?2), ?2)
             ORDER BY timestamp DESC, rowid DESC LIMIT {MAX_NAMED}",
            counted()
        );
        self.places(&sql, up_to)
    }

    /// Messages received from a place on. Oldest first.
    pub fn messages_to_unread(&self, from: &Message) -> Result<Vec<Message>, DbError> {
        let place = key_sql(&from.connector);
        let sql = format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages
             WHERE conversation_id = ?1 AND {} AND ?3 = ?3
               AND (length({place}), {place}) >= (length(?2), ?2)
             ORDER BY timestamp DESC, rowid DESC LIMIT {MAX_NAMED}",
            counted()
        );
        self.places(&sql, from)
    }

    fn places(&self, sql: &str, msg: &Message) -> Result<Vec<Message>, DbError> {
        let conn = self.conn()?;
        let key = key_of(&msg.connector, msg.into());
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(
            params![msg.conversation_id, key, msg.id],
            row::row_to_message,
        )?;
        let mut messages = rows.collect::<Result<Vec<_>, _>>()?;
        messages.reverse();
        Ok(messages)
    }

    /// Newest message of a conversation; `received`: that the user did not
    /// write and that counts as unread until it is read.
    pub fn newest_message(
        &self,
        conversation_id: &str,
        received: bool,
    ) -> Result<Option<Message>, DbError> {
        let kept = if received {
            counted()
        } else {
            // A reply in a Slack thread is not in the channel.
            format!(
                "NOT (messages.connector = 'slack' AND messages.reply_to_id IS NOT NULL
                      AND messages.reply_to_id != messages.id) AND {}",
                not_deleted("messages")
            )
        };
        self.conn()?
            .query_row(
                &format!(
                    "SELECT {MESSAGE_COLUMNS} FROM messages
                     WHERE conversation_id = ?1 AND {kept}
                     ORDER BY timestamp DESC, length(external_id) DESC, external_id DESC LIMIT 1"
                ),
                params![conversation_id],
                row::row_to_message,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Row id and external id of the messages received on a connection that
    /// are not read. `unknown`: those void does not know about instead.
    pub fn unread_message_ids(
        &self,
        connection_id: &str,
        unknown: bool,
    ) -> Result<Vec<(String, String)>, DbError> {
        let conn = self.conn()?;
        let state = if unknown { "IS NULL" } else { "= 0" };
        let mut stmt = conn.prepare(&format!(
            "SELECT id, external_id FROM messages
             WHERE connection_id = ?1 AND is_read {state} AND {}",
            counted()
        ))?;
        let rows = stmt.query_map(params![connection_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<Result<_, _>>().map_err(Into::into)
    }

    /// Active conversations of a connection since `since`, those with
    /// something unread, or not known to be read, first.
    pub fn conversations_to_follow(
        &self,
        connection_id: &str,
        since: i64,
        limit: i64,
    ) -> Result<Vec<crate::models::Conversation>, DbError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM conversations
             WHERE connection_id = ?1 AND last_message_at >= ?2 AND unread_count IS NOT 0
             ORDER BY last_message_at DESC LIMIT ?3",
            row::CONVERSATION_COLUMNS
        ))?;
        let rows = stmt.query_map(
            params![connection_id, since, limit],
            row::row_to_conversation,
        )?;
        rows.collect::<Result<_, _>>().map_err(Into::into)
    }
}
