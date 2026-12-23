//! Changes a service could not take yet (`remote_changes`): what the user
//! wants there, one row per conversation. See [`crate::remote_changes`].
//!
//! The CLI and the daemon share the rows. A process *claims* a row before it
//! sends its change, so that no other sends the same one, and names both its
//! claim and the wish (`rev`) when it writes the result: a wish that changed
//! meanwhile is left as it is.

use rusqlite::{params, Connection, OptionalExtension, Row};

use super::{in_immediate_tx, Database};
use crate::error::DbError;

/// A claim ends by itself after this long: its process was killed. Longer than
/// a request can last, with the wait for its turn.
const CLAIM_SECS: i64 = 600;

/// What to do on the service. The last two answer an invitation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Archive,
    Unarchive,
    Accept,
    Ignore,
}

impl ChangeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Archive => "archive",
            Self::Unarchive => "unarchive",
            Self::Accept => "accept",
            Self::Ignore => "ignore",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        [Self::Archive, Self::Unarchive, Self::Accept, Self::Ignore]
            .into_iter()
            .find(|k| k.as_str() == s)
    }

    pub fn is_answer(self) -> bool {
        matches!(self, Self::Accept | Self::Ignore)
    }
}

/// A wish of the user.
#[derive(Debug, Clone)]
pub struct NewChange {
    pub conversation_id: String,
    pub connection_id: String,
    /// The connector's id of the conversation.
    pub external_id: String,
    pub kind: ChangeKind,
    /// What else the connector needs.
    pub data: Option<serde_json::Value>,
    /// For an archive: the date of the newest archived message. A newer one in
    /// the inbox means that the conversation is not archived any more.
    pub archived_up_to: i64,
    /// For an archive: whether the conversation was in the inbox until now.
    /// Taking the archive back before it is sent then leaves nothing to do.
    pub from_inbox: bool,
}

/// A stored change.
#[derive(Debug, Clone)]
pub struct RemoteChange {
    pub conversation_id: String,
    pub connection_id: String,
    pub external_id: String,
    pub kind: ChangeKind,
    pub data: Option<serde_json::Value>,
    /// Unix seconds, like the other times.
    pub queued_at: i64,
    /// Not tried before then; `None`: once the user has logged in again.
    pub retry_at: Option<i64>,
    /// Failed requests.
    pub attempts: u32,
    /// Why it waits, or why it was given up.
    pub error: Option<String>,
    /// The service refused it for good.
    pub given_up_at: Option<i64>,
    /// Changes with the wish.
    rev: String,
    /// See [`NewChange::from_inbox`]. False once a request may have been made.
    undoable: bool,
    claim: Option<String>,
    claimed_until: i64,
}

impl RemoteChange {
    pub fn is_waiting(&self) -> bool {
        self.given_up_at.is_none()
    }
}

/// What became of a wish.
#[derive(Debug)]
pub enum Requested {
    /// It takes back an archive that was never sent.
    NothingToDo,
    /// A new message brought the conversation back before its archive.
    Overtaken,
    /// The caller has to send it, then tell how it went.
    Claimed(RemoteChange),
    /// Stored for later, or another process is sending the wish before it.
    Waiting(RemoteChange),
}

const COLUMNS: &str = "conversation_id, connection_id, external_id, kind, data, queued_at, \
     retry_at, attempts, error, given_up_at, rev, undoable, claim, claimed_until";

fn from_row(row: &Row) -> rusqlite::Result<RemoteChange> {
    let kind: String = row.get(3)?;
    let data: Option<String> = row.get(4)?;
    Ok(RemoteChange {
        conversation_id: row.get(0)?,
        connection_id: row.get(1)?,
        external_id: row.get(2)?,
        kind: ChangeKind::parse(&kind).ok_or(rusqlite::Error::InvalidQuery)?,
        data: data.and_then(|d| serde_json::from_str(&d).ok()),
        queued_at: row.get(5)?,
        retry_at: row.get(6)?,
        attempts: row.get(7)?,
        error: row.get(8)?,
        given_up_at: row.get(9)?,
        rev: row.get(10)?,
        undoable: row.get(11)?,
        claim: row.get(12)?,
        claimed_until: row.get(13)?,
    })
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn get(conn: &Connection, conversation_id: &str) -> Result<Option<RemoteChange>, DbError> {
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM remote_changes WHERE conversation_id = ?1"),
        params![conversation_id],
        from_row,
    )
    .optional()
    .map_err(Into::into)
}

fn put(conn: &Connection, c: &RemoteChange) -> Result<(), DbError> {
    conn.execute(
        &format!(
            // Not REPLACE: the row would lose its turn among those of a second.
            "INSERT INTO main.remote_changes ({COLUMNS})
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT (conversation_id) DO UPDATE SET
                connection_id = ?2, external_id = ?3, kind = ?4, data = ?5, queued_at = ?6,
                retry_at = ?7, attempts = ?8, error = ?9, given_up_at = ?10, rev = ?11,
                undoable = ?12, claim = ?13, claimed_until = ?14"
        ),
        params![
            c.conversation_id,
            c.connection_id,
            c.external_id,
            c.kind.as_str(),
            c.data.as_ref().map(|d| d.to_string()),
            c.queued_at,
            c.retry_at,
            c.attempts,
            c.error,
            c.given_up_at,
            c.rev,
            c.undoable,
            c.claim,
            c.claimed_until,
        ],
    )?;
    Ok(())
}

/// Claim `change`. The stored row can no longer be undone without a request;
/// the returned one remembers whether it could.
fn claim(conn: &Connection, mut change: RemoteChange, now: i64) -> Result<RemoteChange, DbError> {
    change.claim = Some(new_id());
    change.claimed_until = now + CLAIM_SECS;
    put(
        conn,
        &RemoteChange {
            undoable: false,
            ..change.clone()
        },
    )?;
    Ok(change)
}

/// A message of the conversation is back in the inbox: forget its archive. One
/// being sent right now has to be taken back afterwards.
pub(super) fn cancel_archive(
    conn: &Connection,
    conversation_id: &str,
    now: i64,
) -> Result<(), DbError> {
    let deleted = conn.execute(
        "DELETE FROM main.remote_changes
         WHERE conversation_id = ?1 AND kind = 'archive' AND claimed_until <= ?2",
        params![conversation_id, now],
    )?;
    if deleted == 0 {
        conn.execute(
            "UPDATE main.remote_changes SET kind = 'unarchive', rev = ?3, queued_at = ?2,
                retry_at = ?2, attempts = 0, error = NULL
             WHERE conversation_id = ?1 AND kind = 'archive'",
            params![conversation_id, now, new_id()],
        )?;
    }
    Ok(())
}

impl Database {
    /// Store a wish, in place of the one the conversation had. It is claimed
    /// for the caller to send at once, unless `hold_until` is in the future or
    /// another process is sending the wish before it.
    pub fn request_change(
        &self,
        new: &NewChange,
        hold_until: Option<i64>,
        now: i64,
    ) -> Result<Requested, DbError> {
        in_immediate_tx(&*self.conn()?, |conn| {
            let archive = new.kind == ChangeKind::Archive;
            if archive {
                // Stored since the caller archived the others.
                let newer: bool = conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM messages
                     WHERE conversation_id = ?1 AND is_archived = 0 AND timestamp >= ?2)",
                    params![new.conversation_id, new.archived_up_to],
                    |row| row.get(0),
                )?;
                if newer {
                    cancel_archive(conn, &new.conversation_id, now)?;
                    return Ok(Requested::Overtaken);
                }
            }
            let stored = get(conn, &new.conversation_id)?;
            let (known, claim_id, claimed_until) = match &stored {
                Some(c) => (true, c.claim.clone(), c.claimed_until),
                None => (false, None, 0),
            };
            let waiting = stored.filter(RemoteChange::is_waiting);
            if new.kind == ChangeKind::Unarchive
                && waiting
                    .as_ref()
                    .is_some_and(|c| c.kind == ChangeKind::Archive && c.undoable)
            {
                conn.execute(
                    "DELETE FROM main.remote_changes WHERE conversation_id = ?1",
                    params![new.conversation_id],
                )?;
                return Ok(Requested::NothingToDo);
            }
            let mut change = match waiting.filter(|c| c.kind == new.kind) {
                Some(same) => RemoteChange {
                    data: new.data.clone().or(same.data),
                    ..same
                },
                None => RemoteChange {
                    conversation_id: new.conversation_id.clone(),
                    connection_id: new.connection_id.clone(),
                    external_id: new.external_id.clone(),
                    kind: new.kind,
                    data: new.data.clone(),
                    queued_at: now,
                    retry_at: Some(now),
                    attempts: 0,
                    error: None,
                    given_up_at: None,
                    rev: new_id(),
                    // With a row before it, the service may already have the
                    // conversation in another state.
                    undoable: archive && new.from_inbox && !known,
                    claim: claim_id,
                    claimed_until,
                },
            };
            if claimed_until > now {
                put(conn, &change)?;
                return Ok(Requested::Waiting(change));
            }
            if let Some(until) = hold_until.filter(|until| *until > now) {
                change.retry_at = Some(until);
                put(conn, &change)?;
                return Ok(Requested::Waiting(change));
            }
            Ok(Requested::Claimed(claim(conn, change, now)?))
        })
    }

    /// Claim the oldest change of a connection that is due, `archives` or not.
    pub fn claim_next_change(
        &self,
        connection_id: &str,
        archives: bool,
        now: i64,
    ) -> Result<Option<RemoteChange>, DbError> {
        in_immediate_tx(&*self.conn()?, |conn| {
            let next = conn
                .query_row(
                    &format!(
                        "SELECT {COLUMNS} FROM remote_changes
                         WHERE connection_id = ?1 AND given_up_at IS NULL
                           AND (retry_at IS NULL OR retry_at <= ?2) AND claimed_until <= ?2
                           AND (?3 OR kind <> 'archive')
                         ORDER BY queued_at, rowid LIMIT 1"
                    ),
                    params![connection_id, now, archives],
                    from_row,
                )
                .optional()?;
            next.map(|c| claim(conn, c, now)).transpose()
        })
    }

    /// The service took a claimed change: forget it, unless the user wants
    /// something else since.
    pub fn change_done(&self, change: &RemoteChange) -> Result<(), DbError> {
        in_immediate_tx(&*self.conn()?, |conn| {
            let deleted = conn.execute(
                "DELETE FROM main.remote_changes
                 WHERE conversation_id = ?1 AND rev = ?2 AND claim IS ?3",
                params![change.conversation_id, change.rev, change.claim],
            )?;
            release_unless(conn, change, deleted > 0)
        })
    }

    /// Keep a claimed change for later. `sent`: the service may have got it.
    pub fn change_waits(
        &self,
        change: &RemoteChange,
        retry_at: Option<i64>,
        attempts: u32,
        error: &str,
        sent: bool,
    ) -> Result<(), DbError> {
        in_immediate_tx(&*self.conn()?, |conn| {
            let updated = conn.execute(
                "UPDATE main.remote_changes SET retry_at = ?4, attempts = ?5, error = ?6,
                    undoable = ?7, claim = NULL, claimed_until = 0
                 WHERE conversation_id = ?1 AND rev = ?2 AND claim IS ?3",
                params![
                    change.conversation_id,
                    change.rev,
                    change.claim,
                    retry_at,
                    attempts,
                    error,
                    change.undoable && !sent,
                ],
            )?;
            release_unless(conn, change, updated > 0)
        })
    }

    /// The service refused a claimed change for good: keep it to say so.
    pub fn change_given_up(
        &self,
        change: &RemoteChange,
        error: &str,
        now: i64,
    ) -> Result<(), DbError> {
        in_immediate_tx(&*self.conn()?, |conn| {
            let updated = conn.execute(
                "UPDATE main.remote_changes SET given_up_at = ?4, error = ?5,
                    claim = NULL, claimed_until = 0
                 WHERE conversation_id = ?1 AND rev = ?2 AND claim IS ?3",
                params![change.conversation_id, change.rev, change.claim, now, error],
            )?;
            release_unless(conn, change, updated > 0)
        })
    }

    /// Try no waiting change of a connection before `until`.
    pub fn delay_changes(&self, connection_id: &str, until: i64) -> Result<(), DbError> {
        self.conn()?.execute(
            "UPDATE main.remote_changes SET retry_at = ?2
             WHERE connection_id = ?1 AND given_up_at IS NULL
               AND (retry_at IS NULL OR retry_at < ?2)",
            params![connection_id, until],
        )?;
        Ok(())
    }

    /// Changes waiting or given up, oldest first.
    pub fn remote_changes(&self, connection_id: &str) -> Result<Vec<RemoteChange>, DbError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM remote_changes WHERE connection_id = ?1
             ORDER BY queued_at, rowid"
        ))?;
        let rows = stmt.query_map(params![connection_id], from_row)?;
        rows.collect::<Result<_, _>>().map_err(Into::into)
    }

    /// The change of a conversation, waiting or given up.
    pub fn remote_change(&self, conversation_id: &str) -> Result<Option<RemoteChange>, DbError> {
        get(&*self.conn()?, conversation_id)
    }

    /// Forget the changes given up before `before`.
    pub fn forget_given_up_changes(&self, connection_id: &str, before: i64) -> Result<(), DbError> {
        self.conn()?.execute(
            "DELETE FROM main.remote_changes WHERE connection_id = ?1 AND given_up_at < ?2",
            params![connection_id, before],
        )?;
        Ok(())
    }
}

/// The wish changed while the former one was sent: it may be sent in turn.
fn release_unless(conn: &Connection, change: &RemoteChange, written: bool) -> Result<(), DbError> {
    if !written {
        conn.execute(
            "UPDATE main.remote_changes SET claim = NULL, claimed_until = 0
             WHERE conversation_id = ?1 AND claim IS ?2",
            params![change.conversation_id, change.claim],
        )?;
    }
    Ok(())
}
