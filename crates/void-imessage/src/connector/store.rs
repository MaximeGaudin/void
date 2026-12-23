//! Read side of the Messages store.
//!
//! The store is a plain SQLite file at `~/Library/Messages/chat.db`, protected
//! by Full Disk Access. Void opens it read-only and never writes to it: the
//! Messages app owns that file and is usually holding it open.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};

use super::typedstream;

/// Apple's epoch (2001-01-01) offset from the Unix epoch, in seconds.
pub const APPLE_EPOCH_OFFSET: i64 = 978_307_200;

/// Default location of the Messages store for the current user.
///
/// Uses `dirs::home_dir()` rather than reading `HOME` directly, to match the
/// rest of the workspace (`void_core::config::paths`) and to keep working when
/// the variable is absent from the daemon's environment.
pub fn default_db_path() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join("Library").join("Messages").join("chat.db"))
}

/// Why the store could not be read.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("the Messages database does not exist at {0}")]
    Missing(PathBuf),
    /// macOS denied the read. This is the common case and it needs an
    /// actionable message: the file is there, the bytes are refused.
    #[error(
        "macOS denied access to the Messages database at {0}.\n\
         Grant Full Disk Access to the binary running void:\n\
         System Settings > Privacy & Security > Full Disk Access.\n\
         Note that the file's size is readable without the grant, so an\n\
         existence check is not enough to tell the two cases apart."
    )]
    AccessDenied(PathBuf),
    #[error("the Messages database path {0} is a directory, not a database file")]
    NotAFile(PathBuf),
    /// Unix permissions (not macOS privacy protection) refuse the read.
    #[error(
        "the Messages database at {0} is not readable by this user (file permissions refuse it).\n\
         Check its owner and mode; if they look right, grant Full Disk Access as well:\n\
         System Settings > Privacy & Security > Full Disk Access."
    )]
    Unreadable(PathBuf),
    #[error("could not open the Messages database at {path}: {source}")]
    Open {
        path: PathBuf,
        #[source]
        source: rusqlite::Error,
    },
}

/// Anything past this magnitude cannot be a number of seconds: it would sit
/// tens of thousands of years in the future.
pub const NANOSECOND_THRESHOLD: i64 = 1_000_000_000_000;

/// Convert a Unix time in seconds to Apple nanoseconds.
pub fn unix_to_apple_ns(unix: i64) -> i64 {
    unix.saturating_sub(APPLE_EPOCH_OFFSET)
        .saturating_mul(1_000_000_000)
}

/// Convert an Apple nanosecond timestamp to Unix seconds.
///
/// Messages has used two encodings: seconds since 2001 in older databases, and
/// nanoseconds since 2001 since macOS 10.13. Both appear in the same column of
/// a long-lived store, so the magnitude decides. Applying the nanosecond rule
/// to a seconds value yields a date in 1970; applying the seconds rule to a
/// nanosecond value yields a year far in the future.
pub fn apple_time_to_unix(raw: i64) -> i64 {
    if raw == 0 {
        return 0;
    }
    if raw.abs() > NANOSECOND_THRESHOLD {
        raw / 1_000_000_000 + APPLE_EPOCH_OFFSET
    } else {
        raw + APPLE_EPOCH_OFFSET
    }
}

/// Resolve the body of a message row, preferring `text` and falling back to
/// decoding `attributedBody`.
///
/// Recent macOS leaves `text` NULL and stores the body only in
/// `attributedBody`, so a connector that reads `text` alone silently indexes
/// empty messages.
pub fn resolve_body(text: Option<&str>, attributed_body: Option<&[u8]>) -> Option<String> {
    if let Some(text) = text {
        if !text.is_empty() {
            return Some(text.to_string());
        }
    }
    match attributed_body {
        Some(blob) => match typedstream::decode_text(blob) {
            Ok(decoded) => decoded,
            Err(err) => {
                tracing::warn!("could not decode attributedBody: {err}");
                text.map(str::to_string)
            }
        },
        None => text.map(str::to_string),
    }
}

/// Open the store read-only, mapping a TCC denial to an actionable error.
pub fn open_read_only(path: &Path) -> Result<rusqlite::Connection, StoreError> {
    if !path.exists() {
        return Err(StoreError::Missing(path.to_path_buf()));
    }
    if path.is_dir() {
        return Err(StoreError::NotAFile(path.to_path_buf()));
    }

    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
        | rusqlite::OpenFlags::SQLITE_OPEN_URI
        | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;

    let conn = rusqlite::Connection::open_with_flags(path, flags)
        .map_err(|source| classify_open_error(path, source))?;

    // Opening can succeed lazily; the first real read is what actually trips
    // the sandbox. Force it here so health_check reports the truth.
    match conn.query_row("SELECT 1 FROM message LIMIT 1", [], |_| Ok(())) {
        Ok(()) => Ok(conn),
        // An empty table is a perfectly healthy store.
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(conn),
        Err(source) => Err(classify_open_error(path, source)),
    }
}

/// Map an open/read failure to "grant Full Disk Access" only when that is
/// the actual cause.
///
/// `SQLITE_CANTOPEN` on an existing path is also what a directory or a file
/// closed by ordinary Unix permissions gives. Opening the file directly tells
/// them apart: macOS privacy protection refuses with `EPERM`, Unix
/// permissions with `EACCES`. (A directory is refused before opening.)
fn classify_open_error(path: &Path, source: rusqlite::Error) -> StoreError {
    if !is_access_denied(&source) {
        return StoreError::Open {
            path: path.to_path_buf(),
            source,
        };
    }
    match std::fs::File::open(path) {
        Err(e)
            if e.kind() == std::io::ErrorKind::PermissionDenied && e.raw_os_error() == Some(13) =>
        {
            StoreError::Unreadable(path.to_path_buf())
        }
        _ => StoreError::AccessDenied(path.to_path_buf()),
    }
}

/// Whether a SQLite error is macOS refusing the read rather than a real fault.
///
/// TCC surfaces as `SQLITE_AUTH` ("authorization denied") or as `SQLITE_CANTOPEN`
/// on a file that demonstrably exists, which is why the caller checks existence
/// first.
fn is_access_denied(err: &rusqlite::Error) -> bool {
    use rusqlite::ffi::ErrorCode;
    match err {
        rusqlite::Error::SqliteFailure(ffi, msg) => {
            matches!(
                ffi.code,
                ErrorCode::AuthorizationForStatementDenied | ErrorCode::CannotOpen
            ) || msg
                .as_deref()
                .is_some_and(|m| m.contains("authorization denied"))
        }
        _ => false,
    }
}

/// What a row of the `attachment` table is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentKind {
    /// A file the sender attached.
    File,
    Sticker,
    /// Data Messages keeps for a link preview or an iMessage app.
    AppData,
}

/// Extension of the files behind link previews and iMessage apps.
const APP_DATA_EXTENSION: &str = ".pluginPayloadAttachment";

/// A file Messages stores with a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub guid: Option<String>,
    pub kind: AttachmentKind,
    /// Path on this Mac (`~/Library/Messages/Attachments/...`); NULL while
    /// the file has not been downloaded.
    pub filename: Option<String>,
    pub mime_type: Option<String>,
    pub transfer_name: Option<String>,
    pub total_bytes: i64,
}

/// What the store says of a message the user sent. A column this macOS does
/// not have counts as 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct OutgoingState {
    pub error: i64,
    pub is_sent: bool,
    pub is_delivered: bool,
    /// Unix times, 0 when it did not happen or is unknown.
    pub date_delivered_unix: i64,
    pub date_read_unix: i64,
}

impl OutgoingState {
    /// From the columns of [`OUTGOING_COLUMNS`], the first one at `first`.
    fn from_row(row: &rusqlite::Row, first: usize) -> rusqlite::Result<Self> {
        let value = |i: usize| -> rusqlite::Result<i64> {
            Ok(row.get::<_, Option<i64>>(first + i)?.unwrap_or(0))
        };
        Ok(Self {
            error: value(0)?,
            is_sent: value(1)? != 0,
            is_delivered: value(2)? != 0,
            date_delivered_unix: apple_time_to_unix(value(3)?),
            date_read_unix: apple_time_to_unix(value(4)?),
        })
    }
}

/// One message as Void sees it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImessageRow {
    pub rowid: i64,
    pub guid: String,
    pub body: Option<String>,
    pub handle: Option<String>,
    pub chat_guid: Option<String>,
    /// `chat.style`: 43 for a group, 45 for a 1:1 chat.
    pub chat_style: Option<i64>,
    pub chat_display_name: Option<String>,
    /// Handles of the chat's participants, comma-separated.
    pub chat_participants: Option<String>,
    pub service: Option<String>,
    pub is_from_me: bool,
    pub date_unix: i64,
    /// `associated_message_type`: 2000-2007 add a tapback, 3000-3007 remove one.
    pub associated_type: i64,
    /// Target of a tapback, as stored (`p:0/<guid>`, `bp:<guid>`).
    pub associated_guid: Option<String>,
    /// The emoji of a custom reaction (types 2006 and 3006), macOS 15+.
    pub associated_emoji: Option<String>,
    /// GUID of the message an inline reply answers.
    pub thread_originator_guid: Option<String>,
    /// Unix time of the last edit, 0 when never edited (or unknown).
    pub date_edited_unix: i64,
    /// Unix time the sender unsent the message, 0 when not unsent.
    pub date_retracted_unix: i64,
    /// The later of the edit and the unsend, as stored by Messages
    /// (nanoseconds since 2001), 0 for neither.
    pub changed_apple_ns: i64,
    pub outgoing: OutgoingState,
    /// `cache_has_attachments`.
    pub has_attachments: bool,
    /// Whether the user read it. `None` on a store without the column.
    pub is_read: Option<bool>,
    /// Files attached by the sender, without stickers and link previews.
    pub attachments: Vec<Attachment>,
    /// The first sticker, link preview or app data left out of `attachments`.
    pub decoration: Option<AttachmentKind>,
}

impl ImessageRow {
    /// Whether this row is a tapback (reaction) rather than a message.
    pub fn is_tapback(&self) -> bool {
        (2000..=2007).contains(&self.associated_type)
            || (3000..=3007).contains(&self.associated_type)
    }
}

/// Columns of `message` that only some macOS versions have. A missing one
/// is read as NULL, so an older store still syncs.
const OPTIONAL_MESSAGE_COLUMNS: &[&str] = &[
    "associated_message_type",
    "associated_message_guid",
    "thread_originator_guid",
    "date_edited",
    "date_retracted",
    "cache_has_attachments",
    "associated_message_emoji",
    "is_read",
];

/// Column names of `table`, empty when it does not exist.
fn columns(conn: &rusqlite::Connection, table: &str) -> Result<std::collections::HashSet<String>> {
    let mut stmt = conn.prepare("SELECT name FROM pragma_table_info(?1)")?;
    let names = stmt.query_map([table], |row| row.get::<_, String>(0))?;
    Ok(names.collect::<Result<_, _>>()?)
}

/// Recent messages read by [`own_handles`].
const OWN_HANDLE_ROWS: i64 = 20_000;

/// Phone numbers and addresses the user's recent messages were sent from.
/// Empty on a store that does not say.
pub fn own_handles(conn: &rusqlite::Connection) -> Result<Vec<String>> {
    if !columns(conn, "message")?.contains("destination_caller_id") {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT DISTINCT destination_caller_id FROM message
         WHERE ROWID > (SELECT COALESCE(MAX(ROWID), 0) FROM message) - ?1
           AND is_from_me = 1 AND destination_caller_id != ''
         ORDER BY 1",
    )?;
    let handles = stmt.query_map([OWN_HANDLE_ROWS], |row| row.get(0))?;
    Ok(handles.collect::<Result<_, _>>()?)
}

/// Columns of `message` read by [`OutgoingState::from_row`].
const OUTGOING_COLUMNS: &[&str] = &[
    "error",
    "is_sent",
    "is_delivered",
    "date_delivered",
    "date_read",
];

/// Latest rows of the store whose status is followed.
const OUTGOING_ROWS: i64 = 5_000;

/// A message the user sent: its GUID, date (Unix time) and state.
pub type Outgoing = (String, i64, OutgoingState);

/// The user's messages among the latest rows up to `max_rowid`. Reads that
/// range of the primary key only.
pub fn fetch_outgoing(conn: &rusqlite::Connection, max_rowid: i64) -> Result<Vec<Outgoing>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT m.guid, m.date, {} FROM message m
         WHERE m.ROWID > ?1 AND m.ROWID <= ?2 AND m.is_from_me = 1
         ORDER BY m.ROWID",
        select_list(conn, OUTGOING_COLUMNS)?
    ))?;
    let rows = stmt.query_map([max_rowid - OUTGOING_ROWS, max_rowid], |row| {
        let date = row.get::<_, Option<i64>>(1)?.unwrap_or(0);
        let state = OutgoingState::from_row(row, 2)?;
        Ok((row.get(0)?, apple_time_to_unix(date), state))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn message_select_list(conn: &rusqlite::Connection) -> Result<String> {
    select_list(conn, OPTIONAL_MESSAGE_COLUMNS)
}

/// `m.<column>` for each of `names`, or NULL when `message` lacks it.
fn select_list(conn: &rusqlite::Connection, names: &[&str]) -> Result<String> {
    let present = columns(conn, "message")?;
    Ok(names
        .iter()
        .map(|col| {
            if present.contains(*col) {
                format!("m.{col}")
            } else {
                "NULL".to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(", "))
}

/// `a.<column>`, or NULL on macOS versions whose `attachment` lacks it.
fn attachment_column(present: &std::collections::HashSet<String>, column: &str) -> String {
    if present.contains(column) {
        format!("a.{column}")
    } else {
        "NULL".to_string()
    }
}

/// Everything Messages stores with message `rowid`, stickers and link
/// previews included.
pub fn fetch_attachments(conn: &rusqlite::Connection, rowid: i64) -> Result<Vec<Attachment>> {
    let present = columns(conn, "attachment")?;
    let mut stmt = conn.prepare(&format!(
        "SELECT a.filename, a.mime_type, a.transfer_name, COALESCE(a.total_bytes, 0),
                {}, COALESCE({}, 0)
         FROM message_attachment_join maj
         JOIN attachment a ON a.ROWID = maj.attachment_id
         WHERE maj.message_id = ?1
         ORDER BY a.ROWID",
        attachment_column(&present, "guid"),
        attachment_column(&present, "is_sticker"),
    ))?;
    let rows = stmt.query_map([rowid], |row| {
        let filename: Option<String> = row.get(0)?;
        let transfer_name: Option<String> = row.get(2)?;
        let app_data = [&filename, &transfer_name]
            .into_iter()
            .flatten()
            .any(|name| name.ends_with(APP_DATA_EXTENSION));
        Ok(Attachment {
            guid: row.get(4)?,
            kind: if row.get::<_, i64>(5)? != 0 {
                AttachmentKind::Sticker
            } else if app_data {
                AttachmentKind::AppData
            } else {
                AttachmentKind::File
            },
            filename,
            mime_type: row.get(1)?,
            transfer_name,
            total_bytes: row.get(3)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// ROWID of the message with this GUID.
pub fn find_rowid(conn: &rusqlite::Connection, guid: &str) -> Result<Option<i64>> {
    use rusqlite::OptionalExtension;
    Ok(conn
        .query_row("SELECT ROWID FROM message WHERE guid = ?1", [guid], |r| {
            r.get(0)
        })
        .optional()?)
}

/// Messages with `after_rowid < ROWID <= max_rowid` that carry a sticker or
/// a link preview, oldest first.
pub fn fetch_decorated(
    conn: &rusqlite::Connection,
    after_rowid: i64,
    max_rowid: i64,
    limit: usize,
) -> Result<Vec<ImessageRow>> {
    let present = columns(conn, "attachment")?;
    if present.is_empty() {
        return Ok(Vec::new());
    }
    fetch_where(
        conn,
        &format!(
            "m.ROWID > ?1 AND m.ROWID <= ?2 AND m.ROWID IN (
                 SELECT maj.message_id FROM message_attachment_join maj
                 JOIN attachment a ON a.ROWID = maj.attachment_id
                 WHERE COALESCE({}, 0) != 0
                    OR a.filename LIKE '%{APP_DATA_EXTENSION}'
                    OR a.transfer_name LIKE '%{APP_DATA_EXTENSION}')
             ORDER BY m.ROWID ASC LIMIT ?3",
            attachment_column(&present, "is_sticker")
        ),
        rusqlite::params![after_rowid, max_rowid, limit as i64],
    )
}

/// `chat.style` of a group chat.
pub const CHAT_STYLE_GROUP: i64 = 43;
/// `chat.style` of a 1:1 chat.
pub const CHAT_STYLE_DIRECT: i64 = 45;

/// Whether a chat is a group, from its style, else from its GUID
/// (`<service>;+;<id>` for groups, `<service>;-;<handle>` for 1:1 chats).
pub fn is_group_chat(style: Option<i64>, chat_guid: &str) -> bool {
    match style {
        Some(CHAT_STYLE_GROUP) => true,
        Some(CHAT_STYLE_DIRECT) => false,
        _ => chat_guid.contains(";+;"),
    }
}

/// Handles of the people in a chat, without the user. `None` when the store
/// has no such chat.
pub fn chat_members(conn: &rusqlite::Connection, chat_guid: &str) -> Result<Option<Vec<String>>> {
    use rusqlite::OptionalExtension;
    let chat: Option<i64> = conn
        .query_row("SELECT ROWID FROM chat WHERE guid = ?1", [chat_guid], |r| {
            r.get(0)
        })
        .optional()?;
    let Some(chat) = chat else {
        return Ok(None);
    };
    let mut stmt = conn.prepare(
        "SELECT DISTINCT h.id FROM chat_handle_join chj JOIN handle h ON h.ROWID = chj.handle_id
         WHERE chj.chat_id = ?1 ORDER BY h.ROWID",
    )?;
    let handles = stmt.query_map([chat], |row| row.get(0))?;
    Ok(Some(handles.collect::<Result<_, _>>()?))
}

/// Cursor for a first sync: just before the first message of the last
/// `backfill_days`, or the end of the store when nothing is that recent.
///
/// Picks the first recent row rather than the last old one: Messages in
/// iCloud can insert old messages with high ROWIDs, and starting after them
/// would skip recent rows. Rows written in the legacy seconds encoding are
/// old by construction and compare below any nanosecond cutoff.
pub fn initial_cursor(
    conn: &rusqlite::Connection,
    now_unix: i64,
    backfill_days: u64,
) -> Result<i64> {
    let window = i64::try_from(backfill_days.saturating_mul(86_400)).unwrap_or(i64::MAX);
    let cutoff_apple_ns = unix_to_apple_ns(now_unix.saturating_sub(window));
    let first_recent: Option<i64> = conn
        .query_row(
            "SELECT MIN(ROWID) FROM message WHERE date >= ?1",
            [cutoff_apple_ns],
            |row| row.get(0),
        )
        .context("finding the first message of the backfill window")?;
    match first_recent {
        Some(rowid) => Ok(rowid - 1),
        None => conn
            .query_row("SELECT COALESCE(MAX(ROWID), 0) FROM message", [], |row| {
                row.get(0)
            })
            .context("finding the end of the Messages store"),
    }
}

/// Fetch messages with `ROWID` greater than `after_rowid`, oldest first.
///
/// A message joined to several chats comes back once.
pub fn fetch_since(
    conn: &rusqlite::Connection,
    after_rowid: i64,
    limit: usize,
) -> Result<Vec<ImessageRow>> {
    fetch_where(
        conn,
        "m.ROWID > ?1 ORDER BY m.ROWID ASC LIMIT ?2",
        rusqlite::params![after_rowid, limit as i64],
    )
}

/// Messages up to `max_rowid` edited or unsent after `after_apple_ns`, so rows
/// already synced pick up their new text. Empty on stores without the
/// `date_edited` / `date_retracted` columns.
pub fn fetch_changed_since(
    conn: &rusqlite::Connection,
    after_apple_ns: i64,
    max_rowid: i64,
    limit: usize,
) -> Result<Vec<ImessageRow>> {
    let select = message_select_list(conn)?;
    if !select.contains("m.date_edited") || !select.contains("m.date_retracted") {
        return Ok(Vec::new());
    }
    fetch_where(
        conn,
        "m.ROWID <= ?1 AND (m.date_edited > ?2 OR m.date_retracted > ?2)
         ORDER BY MAX(COALESCE(m.date_edited, 0), COALESCE(m.date_retracted, 0)) ASC LIMIT ?3",
        rusqlite::params![max_rowid, after_apple_ns, limit as i64],
    )
}

/// Whether each of these messages is read. Those the store no longer has are
/// left out, and so are all when it does not say.
pub fn read_states(conn: &rusqlite::Connection, guids: &[&str]) -> Result<Vec<(String, bool)>> {
    if !columns(conn, "message")?.contains("is_read") {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare("SELECT is_read FROM message WHERE guid = ?1")?;
    let mut states = Vec::new();
    for guid in guids {
        let mut rows = stmt.query([guid])?;
        if let Some(is_read) = rows.next()?.map(|row| row.get::<_, Option<i64>>(0)) {
            states.extend(is_read?.map(|v| (guid.to_string(), v != 0)));
        }
    }
    Ok(states)
}

/// The newest messages received that are not read.
pub fn newest_unread(conn: &rusqlite::Connection, limit: usize) -> Result<Vec<String>> {
    if !columns(conn, "message")?.contains("is_read") {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT guid FROM message WHERE is_read = 0 AND is_from_me = 0
         ORDER BY ROWID DESC LIMIT ?1",
    )?;
    let guids = stmt.query_map([limit as i64], |row| row.get(0))?;
    Ok(guids.collect::<Result<_, _>>()?)
}

fn fetch_where(
    conn: &rusqlite::Connection,
    condition: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<ImessageRow>> {
    let optional = message_select_list(conn)?;
    let outgoing = select_list(conn, OUTGOING_COLUMNS)?;
    let sql = format!(
        "SELECT m.ROWID, m.guid, m.text, m.attributedBody, h.id, c.guid,
                m.service, m.is_from_me, m.date, c.style, c.display_name, {optional},
                (SELECT group_concat(ph.id, ', ')
                   FROM chat_handle_join chj JOIN handle ph ON ph.ROWID = chj.handle_id
                  WHERE chj.chat_id = c.ROWID),
                {outgoing}
         FROM message m
         LEFT JOIN handle h ON m.handle_id = h.ROWID
         LEFT JOIN chat_message_join cmj ON cmj.message_id = m.ROWID
         LEFT JOIN chat c ON c.ROWID = cmj.chat_id
         WHERE {}",
        condition.replacen("ORDER BY", "GROUP BY m.ROWID ORDER BY", 1)
    );
    let mut stmt = conn.prepare(&sql).context("preparing the message query")?;

    let rows = stmt
        .query_map(params, |row| {
            let text: Option<String> = row.get(2)?;
            let blob: Option<Vec<u8>> = row.get(3)?;
            let edited: i64 = row.get::<_, Option<i64>>(14)?.unwrap_or(0);
            let retracted: i64 = row.get::<_, Option<i64>>(15)?.unwrap_or(0);
            Ok(ImessageRow {
                rowid: row.get(0)?,
                guid: row.get(1)?,
                body: resolve_body(text.as_deref(), blob.as_deref()),
                handle: row.get(4)?,
                chat_guid: row.get(5)?,
                service: row.get(6)?,
                is_from_me: row.get::<_, i64>(7)? != 0,
                date_unix: apple_time_to_unix(row.get::<_, Option<i64>>(8)?.unwrap_or(0)),
                chat_style: row.get(9)?,
                chat_display_name: row.get(10)?,
                associated_type: row.get::<_, Option<i64>>(11)?.unwrap_or(0),
                associated_guid: row.get(12)?,
                thread_originator_guid: row.get(13)?,
                date_edited_unix: apple_time_to_unix(edited),
                date_retracted_unix: apple_time_to_unix(retracted),
                changed_apple_ns: edited.max(retracted),
                has_attachments: row.get::<_, Option<i64>>(16)?.unwrap_or(0) != 0,
                associated_emoji: row.get(17)?,
                is_read: row.get::<_, Option<i64>>(18)?.map(|v| v != 0),
                chat_participants: row.get(19)?,
                outgoing: OutgoingState::from_row(row, 20)?,
                // Filled below for the rows that have attachments.
                attachments: Vec::new(),
                decoration: None,
            })
        })
        .context("running the message query")?;

    let mut rows = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| anyhow!("reading message rows: {err}"))?;
    for row in &mut rows {
        if row.has_attachments {
            let (files, others): (Vec<_>, Vec<_>) = fetch_attachments(conn, row.rowid)?
                .into_iter()
                .partition(|a| a.kind == AttachmentKind::File);
            row.attachments = files;
            row.decoration = others.first().map(|a| a.kind);
        }
    }
    Ok(rows)
}
