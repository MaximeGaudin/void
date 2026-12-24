//! Synthetic `chat.db` for tests.
//!
//! One schema shared by every test module, with the columns of the real
//! Messages store that void reads or should read (`error`, `is_sent`,
//! `associated_message_type`, `chat.style`, attachments...). The tests never
//! touch anyone's real database: they must run on CI and without Full Disk
//! Access.

use std::path::Path;

/// The subset of the macOS Messages schema (macOS 13+) void relies on.
pub(crate) const CHAT_DB_SCHEMA: &str = "
CREATE TABLE message (
    ROWID INTEGER PRIMARY KEY AUTOINCREMENT,
    guid TEXT UNIQUE NOT NULL,
    text TEXT,
    attributedBody BLOB,
    handle_id INTEGER DEFAULT 0,
    service TEXT,
    error INTEGER DEFAULT 0,
    date INTEGER,
    date_read INTEGER,
    date_delivered INTEGER,
    is_delivered INTEGER DEFAULT 0,
    is_from_me INTEGER DEFAULT 0,
    is_sent INTEGER DEFAULT 0,
    is_read INTEGER DEFAULT 0,
    cache_has_attachments INTEGER DEFAULT 0,
    associated_message_guid TEXT,
    associated_message_type INTEGER DEFAULT 0,
    associated_message_emoji TEXT,
    thread_originator_guid TEXT,
    date_edited INTEGER DEFAULT 0,
    date_retracted INTEGER DEFAULT 0,
    item_type INTEGER DEFAULT 0,
    destination_caller_id TEXT
);
CREATE TABLE handle (ROWID INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL, service TEXT);
CREATE TABLE chat (
    ROWID INTEGER PRIMARY KEY AUTOINCREMENT,
    guid TEXT UNIQUE NOT NULL,
    style INTEGER,
    chat_identifier TEXT,
    service_name TEXT,
    display_name TEXT
);
CREATE TABLE chat_message_join (chat_id INTEGER, message_id INTEGER, message_date INTEGER DEFAULT 0);
CREATE TABLE chat_handle_join (chat_id INTEGER, handle_id INTEGER);
CREATE TABLE attachment (
    ROWID INTEGER PRIMARY KEY AUTOINCREMENT,
    guid TEXT,
    filename TEXT,
    mime_type TEXT,
    transfer_name TEXT,
    total_bytes INTEGER DEFAULT 0,
    is_sticker INTEGER DEFAULT 0
);
CREATE TABLE message_attachment_join (message_id INTEGER, attachment_id INTEGER);
";

/// Create a synthetic store at `path` and return a writable connection.
pub(crate) fn make_chat_db(path: &Path) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(CHAT_DB_SCHEMA).unwrap();
    conn
}
/// Insert a handle and return its ROWID.
pub(crate) fn add_handle(conn: &rusqlite::Connection, id: &str) -> i64 {
    conn.execute(
        "INSERT INTO handle (id, service) VALUES (?1, 'iMessage')",
        [id],
    )
    .unwrap();
    conn.last_insert_rowid()
}

/// Insert a chat (`style` 45 = 1:1, 43 = group) and return its ROWID.
pub(crate) fn add_chat(
    conn: &rusqlite::Connection,
    guid: &str,
    style: i64,
    identifier: &str,
    display_name: Option<&str>,
) -> i64 {
    conn.execute(
        "INSERT INTO chat (guid, style, chat_identifier, service_name, display_name)
         VALUES (?1, ?2, ?3, 'iMessage', ?4)",
        rusqlite::params![guid, style, identifier, display_name],
    )
    .unwrap();
    conn.last_insert_rowid()
}

/// Join a message to a chat.
pub(crate) fn join_chat(conn: &rusqlite::Connection, chat_id: i64, message_id: i64) {
    conn.execute(
        "INSERT INTO chat_message_join (chat_id, message_id) VALUES (?1, ?2)",
        [chat_id, message_id],
    )
    .unwrap();
}

/// Attach a file to a message.
pub(crate) fn add_attachment(
    conn: &rusqlite::Connection,
    message_id: i64,
    filename: Option<&str>,
    transfer_name: &str,
    is_sticker: bool,
) {
    conn.execute(
        "INSERT INTO attachment (guid, filename, transfer_name, total_bytes, is_sticker)
         VALUES (?1, ?2, ?1, 10, ?3)",
        rusqlite::params![transfer_name, filename, is_sticker],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message_attachment_join (message_id, attachment_id) VALUES (?1, ?2)",
        [message_id, conn.last_insert_rowid()],
    )
    .unwrap();
    conn.execute(
        "UPDATE message SET cache_has_attachments = 1 WHERE ROWID = ?1",
        [message_id],
    )
    .unwrap();
}
