//! Changes a service could not take yet (`remote_changes`): what the user
//! wants there. A conversation has one row for its place in the inbox (or the
//! answer to its invitation), one for its read state, and one per emoji of a
//! message for the user's reactions. See [`crate::remote_changes`].
//!
//! The CLI and the daemon share the rows. A process *claims* a row before it
//! sends its change, so that no other sends the same one, and names both its
//! claim and the wish (`rev`) when it writes the result: a wish that changed
//! meanwhile is left as it is.

use rusqlite::{params, Connection, OptionalExtension, Row};

use super::{in_immediate_tx, Database};
use crate::error::DbError;
use crate::reactions::{self, ReactionChange};

/// A claim ends by itself after this long: its process was killed. Longer than
/// a request can last, with the wait for its turn.
const CLAIM_SECS: i64 = 600;

/// What to do on the service. `Accept` and `Ignore` answer an invitation,
/// `React` and `Unreact` are about one emoji on one message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Archive,
    Unarchive,
    Accept,
    Ignore,
    React,
    Unreact,
    Read,
}

impl ChangeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Archive => "archive",
            Self::Unarchive => "unarchive",
            Self::Accept => "accept",
            Self::Ignore => "ignore",
            Self::React => "react",
            Self::Unreact => "unreact",
            Self::Read => "read",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        [
            Self::Archive,
            Self::Unarchive,
            Self::Accept,
            Self::Ignore,
            Self::React,
            Self::Unreact,
            Self::Read,
        ]
        .into_iter()
        .find(|k| k.as_str() == s)
    }

    pub fn is_answer(self) -> bool {
        matches!(self, Self::Accept | Self::Ignore)
    }

    pub fn is_reaction(self) -> bool {
        matches!(self, Self::React | Self::Unreact)
    }
}

/// Which reaction of the user a [`ChangeKind::React`] or
/// [`ChangeKind::Unreact`] is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnReaction {
    /// The void id of the message.
    pub message_id: String,
    /// The emoji character.
    pub emoji: String,
}

/// A wish of the user.
#[derive(Debug, Clone)]
pub struct NewChange {
    pub conversation_id: String,
    pub connection_id: String,
    /// The connector's id of the conversation; of the message for a reaction.
    pub external_id: String,
    pub kind: ChangeKind,
    /// What else the connector needs.
    pub data: Option<serde_json::Value>,
    /// For an archive: the date of the newest archived message. A newer one in
    /// the inbox means that the conversation is not archived any more. For a
    /// read mark: the date of the message read, likewise.
    pub archived_up_to: i64,
    /// For an archive: whether the conversation was in the inbox until now.
    /// Taking the archive back before it is sent then leaves nothing to do.
    pub from_inbox: bool,
    /// Given for a reaction, and only then.
    pub reaction: Option<OwnReaction>,
}

/// A stored change.
#[derive(Debug, Clone)]
pub struct RemoteChange {
    pub conversation_id: String,
    pub connection_id: String,
    pub external_id: String,
    pub kind: ChangeKind,
    pub data: Option<serde_json::Value>,
    /// See [`NewChange::reaction`].
    pub reaction: Option<OwnReaction>,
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
    /// The opposite change leaves nothing to do: see [`NewChange::from_inbox`];
    /// for a reaction, it changes what was there. False once a request may
    /// have been made.
    undoable: bool,
    claim: Option<String>,
    claimed_until: i64,
}

impl RemoteChange {
    pub fn is_waiting(&self) -> bool {
        self.given_up_at.is_none()
    }

    /// The two last columns of the key.
    fn subject(&self) -> (&str, &str) {
        subject(self.kind, self.reaction.as_ref())
    }
}

/// The one of a change of the conversation itself.
const INBOX: (&str, &str) = ("", "");
/// The one of a read mark, which waits next to an archive.
const READ_MARK: (&str, &str) = ("", "read");

fn subject(kind: ChangeKind, reaction: Option<&OwnReaction>) -> (&str, &str) {
    match reaction {
        Some(r) => (&r.message_id, &r.emoji),
        None if kind == ChangeKind::Read => READ_MARK,
        None => INBOX,
    }
}

/// What became of a wish.
#[derive(Debug)]
pub enum Requested {
    /// It takes back a change that was never sent.
    NothingToDo,
    /// A new message came before the archive, or the read mark.
    Overtaken,
    /// The caller has to send it, then tell how it went.
    Claimed(RemoteChange),
    /// Stored for later, or another process is sending the wish before it.
    Waiting(RemoteChange),
}

const COLUMNS: &str = "conversation_id, connection_id, external_id, kind, data, queued_at, \
     retry_at, attempts, error, given_up_at, rev, undoable, claim, claimed_until, message_id, emoji";

fn from_row(row: &Row) -> rusqlite::Result<RemoteChange> {
    let kind: String = row.get(3)?;
    let data: Option<String> = row.get(4)?;
    let message_id: String = row.get(14)?;
    let reaction = if message_id.is_empty() {
        None
    } else {
        let emoji = row.get(15)?;
        Some(OwnReaction { message_id, emoji })
    };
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
        reaction,
    })
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn get(
    conn: &Connection,
    conversation_id: &str,
    (message_id, emoji): (&str, &str),
) -> Result<Option<RemoteChange>, DbError> {
    conn.query_row(
        &format!(
            "SELECT {COLUMNS} FROM remote_changes
             WHERE conversation_id = ?1 AND message_id = ?2 AND emoji = ?3"
        ),
        params![conversation_id, message_id, emoji],
        from_row,
    )
    .optional()
    .map_err(Into::into)
}

fn put(conn: &Connection, c: &RemoteChange) -> Result<(), DbError> {
    let (message_id, emoji) = c.subject();
    conn.execute(
        &format!(
            // Not REPLACE: the row would lose its turn among those of a second.
            "INSERT INTO main.remote_changes ({COLUMNS})
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
             ON CONFLICT (conversation_id, message_id, emoji) DO UPDATE SET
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
            message_id,
            emoji,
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

/// Whether the store has a message with this reaction of the user.
fn has_own_reaction(conn: &Connection, reaction: &OwnReaction) -> Result<bool, DbError> {
    let metadata = stored_metadata(conn, &reaction.message_id)?;
    Ok(metadata.is_some_and(|m| reactions::has_own(&m, &reaction.emoji)))
}

fn stored_metadata(
    conn: &Connection,
    message_id: &str,
) -> Result<Option<serde_json::Value>, DbError> {
    let json: Option<Option<String>> = conn
        .query_row(
            "SELECT metadata FROM messages WHERE id = ?1",
            params![message_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(json.map(|json| {
        json.and_then(|j| serde_json::from_str(&j).ok())
            .unwrap_or_default()
    }))
}

/// Show in the store that the user has this reaction, or not.
fn set_own_reaction(conn: &Connection, reaction: &OwnReaction, added: bool) -> Result<(), DbError> {
    let Some(mut metadata) = stored_metadata(conn, &reaction.message_id)? else {
        return Ok(());
    };
    // A late reaction must not add to a tombstone.
    if crate::models::is_deleted(&metadata) {
        return Ok(());
    }
    let emoji = reaction.emoji.clone();
    ReactionChange::Own { emoji, added }.apply(&mut metadata);
    conn.execute(
        "UPDATE main.messages SET metadata = ?2 WHERE id = ?1",
        params![reaction.message_id, metadata.to_string()],
    )?;
    Ok(())
}

/// A message came that a waiting read mark does not cover. It would mark it
/// read too, on a service that only knows whole conversations: forget it.
pub(super) fn cancel_read(
    conn: &Connection,
    conversation_id: &str,
    timestamp: i64,
    now: i64,
) -> Result<(), DbError> {
    conn.execute(
        "DELETE FROM main.remote_changes
         WHERE conversation_id = ?1 AND kind = 'read' AND claimed_until <= ?3
           AND COALESCE(json_extract(data, '$.up_to'), 0) <= ?2",
        params![conversation_id, timestamp, now],
    )?;
    Ok(())
}

impl Database {
    /// Store a wish, in place of the one the conversation (or the reaction)
    /// had. It is claimed for the caller to send at once, unless `hold_until`
    /// is in the future or another process is sending the wish before it.
    ///
    /// A reaction shows in the store from then on.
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
            if new.kind == ChangeKind::Read {
                // Stored since the caller looked: it would be marked read too.
                let newer: bool = conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM messages
                     WHERE conversation_id = ?1 AND timestamp > ?2
                       AND is_from_me IS NOT 1 AND is_read IS NOT 1)",
                    params![new.conversation_id, new.archived_up_to],
                    |row| row.get(0),
                )?;
                if newer {
                    cancel_read(conn, &new.conversation_id, i64::MAX, now)?;
                    return Ok(Requested::Overtaken);
                }
            }
            let subject = subject(new.kind, new.reaction.as_ref());
            let stored = get(conn, &new.conversation_id, subject)?;
            let (known, claim_id, claimed_until) = match &stored {
                Some(c) => (true, c.claim.clone(), c.claimed_until),
                None => (false, None, 0),
            };
            let waiting = stored.filter(RemoteChange::is_waiting);
            // Whether the service is certain to be in the opposite state.
            let mut opposite = archive && new.from_inbox && !known;
            if let Some(reaction) = new.reaction.as_ref().filter(|_| new.kind.is_reaction()) {
                let wanted = new.kind == ChangeKind::React;
                // The store went back to what it was when one was refused.
                opposite = waiting.is_none()
                    && claimed_until <= now
                    && has_own_reaction(conn, reaction)? != wanted;
                set_own_reaction(conn, reaction, wanted)?;
            }
            let undoes = |c: &RemoteChange| match new.kind {
                ChangeKind::Unarchive => c.kind == ChangeKind::Archive,
                ChangeKind::React => c.kind == ChangeKind::Unreact,
                ChangeKind::Unreact => c.kind == ChangeKind::React,
                _ => false,
            };
            if waiting.as_ref().is_some_and(|c| c.undoable && undoes(c)) {
                let (message_id, emoji) = subject;
                conn.execute(
                    "DELETE FROM main.remote_changes
                     WHERE conversation_id = ?1 AND message_id = ?2 AND emoji = ?3",
                    params![new.conversation_id, message_id, emoji],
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
                    reaction: new.reaction.clone(),
                    queued_at: now,
                    retry_at: Some(now),
                    attempts: 0,
                    error: None,
                    given_up_at: None,
                    rev: new_id(),
                    // With a row before it, the service may already have the
                    // conversation in another state.
                    undoable: opposite,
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
        let (message_id, emoji) = change.subject();
        in_immediate_tx(&*self.conn()?, |conn| {
            let deleted = conn.execute(
                "DELETE FROM main.remote_changes
                 WHERE conversation_id = ?1 AND rev = ?2 AND claim IS ?3
                   AND message_id = ?4 AND emoji = ?5",
                params![
                    change.conversation_id,
                    change.rev,
                    change.claim,
                    message_id,
                    emoji
                ],
            )?;
            if let Some(reaction) = change.reaction.as_ref().filter(|_| deleted > 0) {
                // Again, for its date: what was read before does not have it.
                set_own_reaction(conn, reaction, change.kind == ChangeKind::React)?;
            }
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
        let (message_id, emoji) = change.subject();
        in_immediate_tx(&*self.conn()?, |conn| {
            let updated = conn.execute(
                "UPDATE main.remote_changes SET retry_at = ?4, attempts = ?5, error = ?6,
                    undoable = ?7, claim = NULL, claimed_until = 0
                 WHERE conversation_id = ?1 AND rev = ?2 AND claim IS ?3
                   AND message_id = ?8 AND emoji = ?9",
                params![
                    change.conversation_id,
                    change.rev,
                    change.claim,
                    retry_at,
                    attempts,
                    error,
                    change.undoable && !sent,
                    message_id,
                    emoji,
                ],
            )?;
            release_unless(conn, change, updated > 0)
        })
    }

    /// The service refused a claimed change for good: keep it to say so. A
    /// reaction no longer shows, unless the service may have it from an
    /// earlier request.
    pub fn change_given_up(
        &self,
        change: &RemoteChange,
        error: &str,
        now: i64,
    ) -> Result<(), DbError> {
        let (message_id, emoji) = change.subject();
        in_immediate_tx(&*self.conn()?, |conn| {
            let updated = conn.execute(
                "UPDATE main.remote_changes SET given_up_at = ?4, error = ?5,
                    claim = NULL, claimed_until = 0
                 WHERE conversation_id = ?1 AND rev = ?2 AND claim IS ?3
                   AND message_id = ?6 AND emoji = ?7",
                params![
                    change.conversation_id,
                    change.rev,
                    change.claim,
                    now,
                    error,
                    message_id,
                    emoji
                ],
            )?;
            if let Some(reaction) = change.reaction.as_ref() {
                if updated > 0 && change.undoable {
                    set_own_reaction(conn, reaction, change.kind != ChangeKind::React)?;
                }
            }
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

    /// The archive of a conversation, or the answer to its invitation, waiting
    /// or given up. Not its read mark or its reactions.
    pub fn remote_change(&self, conversation_id: &str) -> Result<Option<RemoteChange>, DbError> {
        get(&*self.conn()?, conversation_id, INBOX)
    }

    /// The read mark of a conversation, waiting or given up.
    pub fn read_change(&self, conversation_id: &str) -> Result<Option<RemoteChange>, DbError> {
        get(&*self.conn()?, conversation_id, READ_MARK)
    }

    /// Store every reaction of a message, as the service listed them at
    /// `read_at` (epoch seconds). What the user asked for since, or that the
    /// service does not have yet, still shows. Returns whether it changed.
    pub fn store_reactions(
        &self,
        message_id: &str,
        fresh: &[serde_json::Value],
        read_at: i64,
    ) -> Result<bool, DbError> {
        let same = |stored: &serde_json::Value, fresh: &[serde_json::Value]| {
            let stored = stored["reactions"].as_array();
            stored.map_or(&[][..], Vec::as_slice) == fresh
        };
        let conn = self.conn()?;
        // Most often nothing changed: no need to lock the database.
        match stored_metadata(&conn, message_id)? {
            Some(stored) if !same(&stored, fresh) => {}
            _ => return Ok(false),
        }
        in_immediate_tx(&conn, |conn| {
            let Some(mut stored) = stored_metadata(conn, message_id)? else {
                return Ok(false);
            };
            let mut merged = Some(serde_json::json!({ "reactions": fresh }));
            reactions::merge_on_upsert(&mut merged, Some(&stored), Some(read_at));
            let mut merged = merged.unwrap_or_default();
            let waiting: Vec<(String, String)> = conn
                .prepare(
                    "SELECT emoji, kind FROM remote_changes
                     WHERE message_id = ?1 AND given_up_at IS NULL ORDER BY queued_at, rowid",
                )?
                .query_map(params![message_id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<_, _>>()?;
            for (emoji, kind) in waiting {
                let added = kind == ChangeKind::React.as_str();
                if reactions::has_own(&merged, &emoji) != added {
                    ReactionChange::Own { emoji, added }.apply(&mut merged);
                }
            }
            let list = merged["reactions"].as_array().cloned().unwrap_or_default();
            if same(&stored, &list) {
                return Ok(false);
            }
            if !stored.is_object() {
                stored = serde_json::json!({});
            }
            stored["reactions"] = list.into();
            conn.execute(
                "UPDATE main.messages SET metadata = ?2 WHERE id = ?1",
                params![message_id, stored.to_string()],
            )?;
            Ok(true)
        })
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
        let (message_id, emoji) = change.subject();
        conn.execute(
            "UPDATE main.remote_changes SET claim = NULL, claimed_until = 0
             WHERE conversation_id = ?1 AND claim IS ?2 AND message_id = ?3 AND emoji = ?4",
            params![change.conversation_id, change.claim, message_id, emoji],
        )?;
    }
    Ok(())
}
