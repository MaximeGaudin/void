//! Messages to send later (`scheduled_messages`). See [`crate::scheduled`].
//!
//! The daemon and the commands share the rows. Whoever is about to send a
//! message first *claims* it: one atomic step from `waiting` to `sending`, on
//! disk before the request leaves. Changing and cancelling are such steps too,
//! so only one of them wins. A row whose sender died stays in `sending` until
//! its claim ends and then becomes `unknown`: the message may have left, and
//! nothing here ever sends it again.

use rusqlite::{params, Connection, OptionalExtension, Row};

use super::{in_immediate_tx, Database};
use crate::error::DbError;
use crate::scheduled::ScheduledContent;

/// A claim that is not renewed ends after this long: its process was killed.
pub(crate) const CLAIM_SECS: i64 = 300;

/// Rows are kept this long once the message left or was cancelled.
const KEEP_FINISHED_SECS: i64 = 30 * 86_400;
/// And this long when it did not leave, so that the text can be used again.
const KEEP_UNSENT_SECS: i64 = 90 * 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduledStatus {
    /// Its time has not come, or it is tried again: see
    /// [`ScheduledMessage::retry_at`].
    Waiting,
    /// A process is sending it, or changing it on the service that holds it.
    Sending,
    Sent,
    Cancelled,
    /// The service refused it: it did not leave.
    Failed,
    /// It could not leave in time: it did not leave.
    Missed,
    /// It may have left.
    Unknown,
    /// The service held it and its time has come.
    HandedOver,
}

impl ScheduledStatus {
    const ALL: [Self; 8] = [
        Self::Waiting,
        Self::Sending,
        Self::Sent,
        Self::Cancelled,
        Self::Failed,
        Self::Missed,
        Self::Unknown,
        Self::HandedOver,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Sending => "sending",
            Self::Sent => "sent",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
            Self::Missed => "missed",
            Self::Unknown => "unknown",
            Self::HandedOver => "handed_over",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.as_str() == s)
    }

    /// Whether the user has to look at it.
    pub fn is_problem(self) -> bool {
        matches!(self, Self::Failed | Self::Missed | Self::Unknown)
    }

    /// Whether nothing is left to do or to look at.
    pub fn is_over(self) -> bool {
        matches!(self, Self::Sent | Self::Cancelled | Self::HandedOver)
    }
}

/// Who sends the message when its time comes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldBy {
    /// `void sync`.
    Void,
    /// The service, with void running or not.
    Service,
}

impl HeldBy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Void => "void",
            Self::Service => "service",
        }
    }
}

/// A message to keep until [`Self::send_at`].
#[derive(Debug, Clone)]
pub struct NewScheduled {
    pub id: String,
    pub connection_id: String,
    pub connector: String,
    pub conversation_id: Option<String>,
    /// What the connector is given: a recipient, or the id of a reply.
    pub target: String,
    /// Void id of the message it answers.
    pub reply_to: Option<String>,
    pub in_thread: bool,
    /// The address a reply goes to, for a service that reads it from the
    /// message it answers (Gmail). It was checked: no other is used.
    pub reply_address: Option<String>,
    /// Every name of the recipient, the one to show first.
    pub names: Vec<String>,
    pub content: ScheduledContent,
    pub held_by: HeldBy,
    pub service_id: Option<String>,
    pub unless_reply: bool,
    pub send_at: i64,
}

#[derive(Debug, Clone)]
pub struct ScheduledMessage {
    pub id: String,
    pub connection_id: String,
    pub connector: String,
    pub conversation_id: Option<String>,
    pub target: String,
    pub reply_to: Option<String>,
    pub in_thread: bool,
    pub reply_address: Option<String>,
    pub names: Vec<String>,
    /// An error when this version of void cannot read all of it.
    pub content: Result<ScheduledContent, String>,
    pub held_by: HeldBy,
    pub service_id: Option<String>,
    pub unless_reply: bool,
    /// Unix seconds, like the other times.
    pub created_at: i64,
    pub send_at: i64,
    pub status: ScheduledStatus,
    /// The first attempt did not leave: not tried again before then.
    pub retry_at: Option<i64>,
    pub attempts: u32,
    /// Why it waits, did not leave or was cancelled.
    pub error: Option<String>,
    /// The service's id of each part that left, in order.
    pub sent_ids: Vec<String>,
    pub(crate) claim: Option<String>,
    pub finished_at: Option<i64>,
}

/// What a claim is for.
#[derive(Debug, Clone, Copy)]
pub enum ClaimFor {
    /// Its time has come. It is `missed` more than `max_late` seconds later.
    Due { max_late: i64 },
    /// The user wants it to leave now, even one that did not leave before.
    Now,
    /// Change it on the service that holds it.
    Service,
}

/// Outcome of [`Database::claim_scheduled`].
#[derive(Debug)]
pub enum Claim {
    /// The caller sends it, then tells how it went.
    Claimed(Box<ScheduledMessage>),
    /// Someone answered (`--unless-reply`): it is cancelled.
    Replied(Box<ScheduledMessage>),
    /// Too late: it is missed.
    Missed(Box<ScheduledMessage>),
    /// Another process was first, or its time has not come. The row as it is.
    Not(Option<Box<ScheduledMessage>>),
}

/// Outcome of a change of the user.
#[derive(Debug)]
pub enum Transition {
    Done(Box<ScheduledMessage>),
    /// It was not in a state that allows it. The row as it is, `None` when
    /// there is none.
    Not(Option<Box<ScheduledMessage>>),
}

/// How a claimed message ends.
#[derive(Debug, Clone)]
pub enum ScheduledEnd {
    Sent,
    /// Nothing left: tried again at `retry_at`, unless `max_late` seconds have
    /// passed by then.
    NotSent {
        error: String,
        retry_at: i64,
        max_late: i64,
    },
    Failed(String),
    Unknown(String),
    /// A change on the service is over: back to waiting there.
    Back {
        error: Option<String>,
    },
    /// The service no longer has it: void holds it, claimed again; with `now`,
    /// to leave at once.
    TakenOver {
        now: bool,
    },
    /// The service has it again, under this id.
    HeldByService {
        service_id: String,
    },
    Cancelled(Option<String>),
}

const COLUMNS: &str = "id, connection_id, connector, conversation_id, target, reply_to, in_thread, \
     reply_address, names, content, held_by, service_id, unless_reply, created_at, send_at, status, \
     retry_at, attempts, error, sent_ids, claim, finished_at";

fn from_row(row: &Row) -> rusqlite::Result<ScheduledMessage> {
    let strings = |json: String| serde_json::from_str(&json).unwrap_or_default();
    let held_by: String = row.get(10)?;
    let status: String = row.get(15)?;
    Ok(ScheduledMessage {
        id: row.get(0)?,
        connection_id: row.get(1)?,
        connector: row.get(2)?,
        conversation_id: row.get(3)?,
        target: row.get(4)?,
        reply_to: row.get(5)?,
        in_thread: row.get(6)?,
        reply_address: row.get(7)?,
        names: strings(row.get(8)?),
        content: serde_json::from_str(&row.get::<_, String>(9)?).map_err(|e| e.to_string()),
        held_by: match held_by.as_str() {
            "void" => HeldBy::Void,
            _ => HeldBy::Service,
        },
        service_id: row.get(11)?,
        unless_reply: row.get(12)?,
        created_at: row.get(13)?,
        send_at: row.get(14)?,
        // A status of a newer version: nothing here touches such a row.
        status: ScheduledStatus::parse(&status).unwrap_or(ScheduledStatus::Unknown),
        retry_at: row.get(16)?,
        attempts: row.get(17)?,
        error: row.get(18)?,
        sent_ids: strings(row.get(19)?),
        claim: row.get(20)?,
        finished_at: row.get(21)?,
    })
}

fn get(conn: &Connection, id: &str) -> Result<Option<ScheduledMessage>, DbError> {
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM scheduled_messages WHERE id = ?1"),
        params![id],
        from_row,
    )
    .optional()
    .map_err(Into::into)
}

fn boxed(conn: &Connection, id: &str) -> Result<Option<Box<ScheduledMessage>>, DbError> {
    Ok(get(conn, id)?.map(Box::new))
}

/// The row after a step that found it.
fn changed(conn: &Connection, id: &str) -> Result<Box<ScheduledMessage>, DbError> {
    boxed(conn, id)?.ok_or_else(|| DbError::Other(format!("scheduled message {id} vanished")))
}

/// A write transaction that a power loss cannot undo once it returned: the
/// store otherwise accepts to lose the last commits, and a lost `sending` or
/// `cancelled` would let the message leave again.
fn durable_tx<R>(
    conn: &Connection,
    f: impl FnOnce(&Connection) -> Result<R, DbError>,
) -> Result<R, DbError> {
    let set = |level: &str, full: bool| -> rusqlite::Result<()> {
        conn.pragma_update(None, "synchronous", level)?;
        // On macOS a plain fsync leaves the data in the cache of the disk.
        conn.pragma_update(None, "fullfsync", full)
    };
    set("FULL", true)?;
    let result = in_immediate_tx(conn, f);
    set("NORMAL", false)?;
    result
}

fn finish(
    conn: &Connection,
    id: &str,
    status: ScheduledStatus,
    error: Option<&str>,
    now: i64,
) -> Result<(), DbError> {
    conn.execute(
        "UPDATE main.scheduled_messages SET status = ?2, error = ?3, retry_at = NULL,
            finished_at = ?4 WHERE id = ?1",
        params![id, status.as_str(), error, now],
    )?;
    Ok(())
}

/// Whether someone wrote in the conversation since the message was scheduled.
/// A message whose author is not known does not count.
fn was_answered(conn: &Connection, message: &ScheduledMessage) -> Result<bool, DbError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM messages
         WHERE conversation_id = ?1 AND is_from_me = 0 AND timestamp >= ?2)",
        params![message.conversation_id, message.created_at],
        |row| row.get(0),
    )?)
}

/// See [`Database::rename_connection`].
pub(super) fn rename_connection(conn: &Connection, old: &str, new: &str) -> Result<(), DbError> {
    let rewrite = |value: &str| {
        super::mute_sync::rewrite_connection_in_id(value, old, new).unwrap_or_else(|| value.into())
    };
    let rows = conn
        .prepare(&format!(
            "SELECT {COLUMNS} FROM scheduled_messages WHERE connection_id = ?1"
        ))?
        .query_map(params![old], from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    for row in rows {
        // `conversation:message` for a reply.
        let target = match row.target.split_once(':') {
            Some((conversation, message)) => {
                format!("{}:{}", rewrite(conversation), rewrite(message))
            }
            None => rewrite(&row.target),
        };
        let names: Vec<String> = row.names.iter().map(|n| rewrite(n)).collect();
        conn.execute(
            "UPDATE scheduled_messages SET connection_id = ?2, conversation_id = ?3, target = ?4,
                reply_to = ?5, names = ?6 WHERE id = ?1",
            params![
                row.id,
                new,
                row.conversation_id.as_deref().map(rewrite),
                target,
                row.reply_to.as_deref().map(rewrite),
                serde_json::json!(names).to_string(),
            ],
        )?;
    }
    Ok(())
}

impl Database {
    pub fn insert_scheduled(
        &self,
        new: &NewScheduled,
        now: i64,
    ) -> Result<ScheduledMessage, DbError> {
        let content =
            serde_json::to_string(&new.content).map_err(|e| DbError::Other(e.to_string()))?;
        durable_tx(&*self.conn()?, |conn| {
            conn.execute(
                "INSERT INTO main.scheduled_messages (id, connection_id, connector, conversation_id,
                    target, reply_to, in_thread, reply_address, names, content, held_by, service_id,
                    unless_reply, created_at, send_at, status)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 'waiting')",
                params![
                    new.id,
                    new.connection_id,
                    new.connector,
                    new.conversation_id,
                    new.target,
                    new.reply_to,
                    new.in_thread,
                    new.reply_address,
                    serde_json::json!(new.names).to_string(),
                    content,
                    new.held_by.as_str(),
                    new.service_id,
                    new.unless_reply,
                    now,
                    new.send_at,
                ],
            )?;
            get(conn, &new.id)?.ok_or_else(|| DbError::Other("scheduled message not stored".into()))
        })
    }

    pub fn get_scheduled(&self, id: &str) -> Result<Option<ScheduledMessage>, DbError> {
        get(&*self.conn()?, id)
    }

    /// The scheduled messages in the order they leave; with `all`, those that
    /// left or were cancelled too.
    pub fn list_scheduled(&self, all: bool) -> Result<Vec<ScheduledMessage>, DbError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM scheduled_messages ORDER BY send_at, created_at, id"
        ))?;
        let rows = stmt
            .query_map([], from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .filter(|row| all || !row.status.is_over())
            .collect())
    }

    /// The message of a connection that void should send next, if its time has
    /// come; with `unless_reply` false, only among those that leave whatever
    /// was answered.
    pub fn next_due_scheduled(
        &self,
        connection_id: &str,
        unless_reply: bool,
        now: i64,
    ) -> Result<Option<ScheduledMessage>, DbError> {
        self.conn()?
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM scheduled_messages
                     WHERE status = 'waiting' AND held_by = 'void' AND connection_id = ?1
                       AND send_at <= ?2 AND COALESCE(retry_at, 0) <= ?2
                       AND (?3 OR NOT unless_reply)
                     ORDER BY send_at, created_at, id LIMIT 1"
                ),
                params![connection_id, now, unless_reply],
                from_row,
            )
            .optional()
            .map_err(Into::into)
    }

    /// When the next message of a connection leaves.
    pub fn next_scheduled_time(&self, connection_id: &str) -> Result<Option<i64>, DbError> {
        Ok(self.conn()?.query_row(
            "SELECT MIN(MAX(send_at, COALESCE(retry_at, 0))) FROM scheduled_messages
             WHERE status = 'waiting' AND held_by = 'void' AND connection_id = ?1",
            params![connection_id],
            |row| row.get(0),
        )?)
    }

    /// Take the message for the caller alone, named `owner`. On disk when this
    /// returns.
    pub fn claim_scheduled(
        &self,
        id: &str,
        owner: &str,
        purpose: ClaimFor,
        now: i64,
    ) -> Result<Claim, DbError> {
        use ScheduledStatus::{Cancelled, Failed, Missed, Waiting};
        durable_tx(&*self.conn()?, |conn| {
            let Some(row) = get(conn, id)? else {
                return Ok(Claim::Not(None));
            };
            let allowed = match purpose {
                ClaimFor::Due { .. } => {
                    row.held_by == HeldBy::Void
                        && row.status == Waiting
                        && row.send_at <= now
                        && row.retry_at.is_none_or(|at| at <= now)
                }
                ClaimFor::Now => matches!(row.status, Waiting | Failed | Missed),
                ClaimFor::Service => row.held_by == HeldBy::Service && row.status == Waiting,
            };
            if !allowed {
                return Ok(Claim::Not(Some(Box::new(row))));
            }
            if let ClaimFor::Due { max_late } = purpose {
                if now > row.send_at.saturating_add(max_late) {
                    miss(conn, &row, now)?;
                    return Ok(Claim::Missed(changed(conn, id)?));
                }
                if row.unless_reply && was_answered(conn, &row)? {
                    let why = "a reply came first (--unless-reply)";
                    finish(conn, id, Cancelled, Some(why), now)?;
                    return Ok(Claim::Replied(changed(conn, id)?));
                }
            }
            let send_at = match purpose {
                ClaimFor::Now if row.held_by == HeldBy::Void => now,
                _ => row.send_at,
            };
            conn.execute(
                "UPDATE main.scheduled_messages SET status = 'sending', claim = ?2,
                    claimed_until = ?3, send_at = ?4, error = NULL, finished_at = NULL
                 WHERE id = ?1",
                params![
                    id,
                    format!("{owner}:{}", uuid::Uuid::new_v4()),
                    now + CLAIM_SECS,
                    send_at
                ],
            )?;
            Ok(Claim::Claimed(changed(conn, id)?))
        })
    }

    /// The sender is alive.
    pub fn renew_scheduled_claim(
        &self,
        message: &ScheduledMessage,
        now: i64,
    ) -> Result<(), DbError> {
        self.conn()?.execute(
            "UPDATE main.scheduled_messages SET claimed_until = ?3
             WHERE id = ?1 AND claim = ?2 AND status = 'sending'",
            params![message.id, message.claim, now + CLAIM_SECS],
        )?;
        Ok(())
    }

    /// Before a part leaves: whether the message is still this sender's to
    /// send. It is not once it was cancelled, which is possible when the claim
    /// ended meanwhile (the machine slept).
    pub fn may_send_scheduled(
        &self,
        message: &ScheduledMessage,
        now: i64,
    ) -> Result<bool, DbError> {
        durable_tx(&*self.conn()?, |conn| {
            let updated = conn.execute(
                "UPDATE main.scheduled_messages
                 SET status = 'sending', claimed_until = ?3, error = NULL, finished_at = NULL
                 WHERE id = ?1 AND claim = ?2 AND status IN ('sending', 'unknown')",
                params![message.id, message.claim, now + CLAIM_SECS],
            )?;
            Ok(updated > 0)
        })
    }

    /// One more part of a claimed message left.
    pub fn scheduled_part_sent(
        &self,
        message: &ScheduledMessage,
        sent_ids: &[String],
    ) -> Result<(), DbError> {
        durable_tx(&*self.conn()?, |conn| {
            let updated = conn.execute(
                "UPDATE main.scheduled_messages SET sent_ids = ?3 WHERE id = ?1 AND claim = ?2",
                params![
                    message.id,
                    message.claim,
                    serde_json::json!(sent_ids).to_string()
                ],
            )?;
            match updated {
                0 => Err(DbError::Other(format!(
                    "scheduled message {} is no longer this process's to send",
                    message.id
                ))),
                _ => Ok(()),
            }
        })
    }

    /// Write how a claimed message ended. A sender whose claim ended meanwhile
    /// still knows better than `unknown`.
    pub fn finish_scheduled(
        &self,
        message: &ScheduledMessage,
        end: &ScheduledEnd,
        now: i64,
    ) -> Result<ScheduledMessage, DbError> {
        use ScheduledStatus::{Cancelled, Failed, Missed, Sent, Unknown};
        durable_tx(&*self.conn()?, |conn| {
            let id = message.id.as_str();
            let row = changed(conn, id)?;
            let mine = row.claim.is_some() && row.claim == message.claim;
            if !mine || !matches!(row.status, ScheduledStatus::Sending | Unknown) {
                return Ok(*row);
            }
            let waiting = |error: Option<&str>, retry_at: Option<i64>, failed: u32| {
                conn.execute(
                    "UPDATE main.scheduled_messages SET status = 'waiting', error = ?2,
                        retry_at = ?3, attempts = attempts + ?4, claim = NULL, finished_at = NULL
                     WHERE id = ?1",
                    params![id, error, retry_at, failed],
                )
            };
            match end {
                ScheduledEnd::Sent => finish(conn, id, Sent, None, now)?,
                ScheduledEnd::Failed(error) => finish(conn, id, Failed, Some(error), now)?,
                ScheduledEnd::Unknown(error) => finish(conn, id, Unknown, Some(error), now)?,
                ScheduledEnd::Cancelled(why) => finish(conn, id, Cancelled, why.as_deref(), now)?,
                ScheduledEnd::NotSent {
                    error,
                    retry_at,
                    max_late,
                } => {
                    if *retry_at > row.send_at.saturating_add(*max_late) {
                        let why = format!("it could not leave in time: {error}");
                        finish(conn, id, Missed, Some(&why), now)?;
                    } else {
                        waiting(Some(error), Some(*retry_at), 1)?;
                    }
                }
                ScheduledEnd::Back { error } => {
                    waiting(error.as_deref(), None, 0)?;
                }
                ScheduledEnd::TakenOver { now: leaves_now } => {
                    let send_at = if *leaves_now { now } else { row.send_at };
                    conn.execute(
                        "UPDATE main.scheduled_messages SET held_by = 'void', service_id = NULL,
                            send_at = ?2, status = 'sending', claimed_until = ?3, error = NULL,
                            finished_at = NULL WHERE id = ?1",
                        params![id, send_at, now + CLAIM_SECS],
                    )?;
                }
                ScheduledEnd::HeldByService { service_id } => {
                    waiting(None, None, 0)?;
                    conn.execute(
                        "UPDATE main.scheduled_messages SET held_by = 'service', service_id = ?2
                         WHERE id = ?1",
                        params![id, service_id],
                    )?;
                }
            }
            Ok(*changed(conn, id)?)
        })
    }

    /// Give a message void holds a new content or time. One that did not leave
    /// waits again.
    pub fn edit_scheduled(
        &self,
        id: &str,
        content: Option<&ScheduledContent>,
        send_at: Option<i64>,
    ) -> Result<Transition, DbError> {
        use ScheduledStatus::{Failed, Missed, Waiting};
        durable_tx(&*self.conn()?, |conn| {
            let row = match boxed(conn, id)? {
                Some(row)
                    if row.held_by == HeldBy::Void
                        && (row.status == Waiting
                            || send_at.is_some() && matches!(row.status, Failed | Missed))
                        // The first part left with the text.
                        && (content.is_none() || row.sent_ids.is_empty()) =>
                {
                    row
                }
                other => return Ok(Transition::Not(other)),
            };
            conn.execute(
                "UPDATE main.scheduled_messages SET status = 'waiting', send_at = ?2, error = NULL,
                    retry_at = NULL, attempts = 0, finished_at = NULL WHERE id = ?1",
                params![id, send_at.unwrap_or(row.send_at)],
            )?;
            if let Some(content) = content {
                put_content(conn, id, content)?;
            }
            Ok(Transition::Done(changed(conn, id)?))
        })
    }

    /// The new content and time of a claimed message, kept before the service
    /// is asked to forget the old ones.
    pub fn update_claimed_scheduled(
        &self,
        message: &ScheduledMessage,
        content: &ScheduledContent,
        send_at: i64,
    ) -> Result<(), DbError> {
        durable_tx(&*self.conn()?, |conn| {
            conn.execute(
                "UPDATE main.scheduled_messages SET send_at = ?3 WHERE id = ?1 AND claim = ?2",
                params![message.id, message.claim, send_at],
            )?;
            put_content(conn, &message.id, content)
        })
    }

    /// Cancel a message void holds, or forget one that did not leave or may
    /// have. It never leaves once this returned [`Transition::Done`].
    pub fn cancel_scheduled(&self, id: &str, now: i64) -> Result<Transition, DbError> {
        use ScheduledStatus::{Cancelled, Failed, Missed, Unknown, Waiting};
        durable_tx(&*self.conn()?, |conn| {
            let row = match boxed(conn, id)? {
                Some(row)
                    if matches!(row.status, Failed | Missed | Unknown)
                        || row.status == Waiting && row.held_by == HeldBy::Void =>
                {
                    row
                }
                other => return Ok(Transition::Not(other)),
            };
            finish(conn, id, Cancelled, row.error.as_deref(), now)?;
            Ok(Transition::Done(changed(conn, id)?))
        })
    }

    /// What the service holds now, for a message it holds. `row` is what was
    /// read before the service was asked: nothing changes when the message was
    /// edited since then.
    pub fn refresh_service_scheduled(
        &self,
        row: &ScheduledMessage,
        content: &ScheduledContent,
        send_at: i64,
    ) -> Result<(), DbError> {
        in_immediate_tx(&*self.conn()?, |conn| {
            if !is_unedited(conn, row)? {
                return Ok(());
            }
            let updated = conn.execute(
                "UPDATE main.scheduled_messages SET send_at = ?2, status = 'waiting', error = NULL,
                    claim = NULL, finished_at = NULL
                 WHERE id = ?1 AND held_by = 'service' AND status IN ('waiting', 'unknown')",
                params![row.id, send_at],
            )?;
            if updated > 0 {
                put_content(conn, &row.id, content)?;
            }
            Ok(())
        })
    }

    /// The service no longer has this message, whose time has not come. `row`
    /// as for [`Database::refresh_service_scheduled`].
    pub fn service_lost_scheduled(&self, row: &ScheduledMessage, now: i64) -> Result<(), DbError> {
        in_immediate_tx(&*self.conn()?, |conn| {
            if !is_unedited(conn, row)? {
                return Ok(());
            }
            conn.execute(
                "UPDATE main.scheduled_messages SET status = 'cancelled', finished_at = ?2,
                    error = 'the service no longer has it: it was cancelled or sent from there'
                 WHERE id = ?1 AND held_by = 'service' AND status = 'waiting'",
                params![row.id, now],
            )?;
            Ok(())
        })
    }

    /// Mark what the passing of time decides: messages whose sender died,
    /// messages too late to leave, whatever their connection, and messages
    /// whose service has had to send them. Returns the first two.
    ///
    /// `daemon` is the owner the daemon uses now: a claim of another daemon is
    /// lost at once, since only one runs at a time.
    pub fn sweep_scheduled(
        &self,
        daemon: Option<&str>,
        max_late: i64,
        now: i64,
    ) -> Result<Vec<ScheduledMessage>, DbError> {
        let conn = self.conn()?;
        // Asked every few seconds: do not take the write lock for nothing.
        let ids = |conn: &Connection| -> Result<Vec<String>, DbError> {
            let mut stmt = conn.prepare(
                "SELECT id FROM scheduled_messages
                 WHERE (status = 'sending' AND (claimed_until <= ?1
                        OR (?2 IS NOT NULL AND claim LIKE 'daemon-%'
                            AND substr(claim, 1, length(?2) + 1) != ?2 || ':')))
                    OR (status = 'waiting' AND held_by = 'void' AND send_at < ?1 - ?3)
                    OR (status = 'waiting' AND held_by = 'service' AND send_at < ?1 - 60)",
            )?;
            let rows = stmt.query_map(params![now, daemon, max_late], |row| row.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        };
        if ids(&conn)?.is_empty() {
            return Ok(Vec::new());
        }
        durable_tx(&conn, |conn| {
            let mut problems = Vec::new();
            for id in ids(conn)? {
                let row = changed(conn, &id)?;
                match (row.status, row.held_by) {
                    (ScheduledStatus::Sending, _) => {
                        let why = "void was stopped while sending it: it may have left";
                        finish(conn, &id, ScheduledStatus::Unknown, Some(why), now)?;
                    }
                    (_, HeldBy::Void) => miss(conn, &row, now)?,
                    (_, HeldBy::Service) => {
                        finish(conn, &id, ScheduledStatus::HandedOver, None, now)?;
                        continue;
                    }
                }
                problems.push(*changed(conn, &id)?);
            }
            Ok(problems)
        })
    }

    /// Delete the rows nobody needs any more.
    pub fn prune_scheduled(&self, now: i64) -> Result<usize, DbError> {
        Ok(self.conn()?.execute(
            "DELETE FROM main.scheduled_messages
             WHERE (status IN ('sent', 'cancelled', 'handed_over') AND finished_at < ?1)
                OR (status IN ('failed', 'missed', 'unknown') AND finished_at < ?2)",
            params![now - KEEP_FINISHED_SECS, now - KEEP_UNSENT_SECS],
        )?)
    }
}

fn miss(conn: &Connection, row: &ScheduledMessage, now: i64) -> Result<(), DbError> {
    let why = match &row.error {
        Some(error) => format!("it could not leave in time: {error}"),
        None if row.unless_reply => "void sync was not running or connected when it had to leave, \
             or could not read whether a reply came"
            .to_string(),
        None => "void sync was not running, or not connected, when it had to leave".to_string(),
    };
    finish(conn, &row.id, ScheduledStatus::Missed, Some(&why), now)
}

/// Whether the message is still the one of `row`: Slack gives another id to one
/// that is edited, Telegram does not.
fn is_unedited(conn: &Connection, row: &ScheduledMessage) -> Result<bool, DbError> {
    Ok(get(conn, &row.id)?.is_some_and(|now| {
        now.service_id == row.service_id && now.send_at == row.send_at && now.content == row.content
    }))
}

fn put_content(conn: &Connection, id: &str, content: &ScheduledContent) -> Result<(), DbError> {
    let json = serde_json::to_string(content).map_err(|e| DbError::Other(e.to_string()))?;
    conn.execute(
        "UPDATE main.scheduled_messages SET content = ?2 WHERE id = ?1",
        params![id, json],
    )?;
    Ok(())
}
