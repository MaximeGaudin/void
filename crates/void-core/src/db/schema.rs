//! Database schema and migrations.

use rusqlite::{Connection, OptionalExtension};
use tracing::debug;

use crate::error::DbError;

pub const SCHEMA_VERSION: i32 = 28;

/// One migration step: brings the schema from `version - 1` to `version`.
type Migration = fn(&Connection) -> Result<(), DbError>;

/// Every migration, in order. `MIGRATIONS[i]` produces schema version `i + 1`.
///
/// Rule for new migrations: append a function here and bump `SCHEMA_VERSION`.
/// Migrations run inside the transaction opened by [`run_migrations`]; they must
/// not open their own transaction and must not rely on `PRAGMA foreign_keys`
/// (a no-op inside a transaction; use `PRAGMA defer_foreign_keys = ON`).
pub(crate) const MIGRATIONS: &[Migration] = &[
    migrate_v1,
    migrate_v2,
    migrate_v3,
    migrate_v4,
    migrate_v5,
    migrate_v6,
    migrate_v7,
    migrate_v8,
    migrate_v9,
    migrate_v10,
    migrate_v11,
    migrate_v12,
    migrate_v13,
    migrate_v14,
    migrate_v15,
    migrate_v16,
    migrate_v17,
    migrate_v18,
    migrate_v19,
    migrate_v20,
    migrate_v21,
    migrate_v22,
    migrate_v23,
    migrate_v24,
    migrate_v25,
    migrate_v26,
    migrate_v27,
    migrate_v28,
];

fn read_version(conn: &Connection) -> Result<i32, DbError> {
    let current: Option<i32> = conn
        .query_row(
            "SELECT version FROM schema_version ORDER BY version DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(current.unwrap_or(0))
}

/// Run all pending migrations on the database connection.
///
/// All pending migrations run in one `BEGIN IMMEDIATE` transaction, and the
/// version is read again once the write lock is held: a crash half-way leaves
/// the database at its previous version, and two processes opening an old
/// database at the same time migrate it once. A database written by a newer
/// binary (version above [`SCHEMA_VERSION`]) is refused.
pub fn run_migrations(conn: &Connection) -> Result<(), DbError> {
    debug_assert_eq!(MIGRATIONS.len(), SCHEMA_VERSION as usize);
    conn.execute_batch("CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL);")?;

    // Fast path, no write lock: already current.
    let version = read_version(conn)?;
    check_not_newer(version)?;
    if version == SCHEMA_VERSION {
        return Ok(());
    }

    // The index is filled and kept by functions of void.
    super::search_text::register_functions(conn)?;
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let version = read_version(&tx)?;
    check_not_newer(version)?;
    tracing::info!(
        current_version = version,
        target_version = SCHEMA_VERSION,
        "running migrations"
    );
    for migration in &MIGRATIONS[version.max(0) as usize..] {
        migration(&tx)?;
    }
    tx.commit()?;
    Ok(())
}

/// A read-only database cannot be migrated: refuse one that lacks tables or
/// columns this binary queries, instead of failing with "no such table".
pub(super) fn check_not_older(conn: &Connection) -> Result<(), DbError> {
    let version = read_version(conn)?;
    if version < SCHEMA_VERSION {
        return Err(DbError::Other(format!(
            "the cached copy of the remote database uses schema v{version}, this void expects \
             v{SCHEMA_VERSION}: update void on the server (`void remote update`), restart its \
             daemon, then run `void remote refresh`"
        )));
    }
    Ok(())
}

fn check_not_newer(version: i32) -> Result<(), DbError> {
    if version > SCHEMA_VERSION {
        return Err(DbError::Other(format!(
            "database schema version {version} is newer than this version of void supports \
             ({SCHEMA_VERSION}); upgrade void"
        )));
    }
    Ok(())
}

fn migrate_v1(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v1");
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS conversations (
            id              TEXT PRIMARY KEY,
            account_id      TEXT NOT NULL,
            external_id     TEXT NOT NULL,
            name            TEXT,
            kind            TEXT NOT NULL,
            last_message_at INTEGER,
            unread_count    INTEGER NOT NULL DEFAULT 0,
            metadata        TEXT,
            UNIQUE(account_id, external_id)
        );

        CREATE TABLE IF NOT EXISTS messages (
            id              TEXT PRIMARY KEY,
            conversation_id TEXT NOT NULL REFERENCES conversations(id),
            account_id      TEXT NOT NULL,
            external_id     TEXT NOT NULL,
            sender          TEXT NOT NULL,
            sender_name     TEXT,
            body            TEXT,
            timestamp       INTEGER NOT NULL,
            is_from_me      INTEGER NOT NULL DEFAULT 0,
            reply_to_id     TEXT,
            media_type      TEXT,
            metadata        TEXT,
            UNIQUE(account_id, external_id)
        );

        CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
            body,
            sender_name,
            content=messages,
            content_rowid=rowid
        );

        CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
            INSERT INTO messages_fts(rowid, body, sender_name)
            VALUES (new.rowid, new.body, new.sender_name);
        END;

        CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
            INSERT INTO messages_fts(messages_fts, rowid, body, sender_name)
            VALUES ('delete', old.rowid, old.body, old.sender_name);
        END;

        CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE ON messages BEGIN
            INSERT INTO messages_fts(messages_fts, rowid, body, sender_name)
            VALUES ('delete', old.rowid, old.body, old.sender_name);
            INSERT INTO messages_fts(rowid, body, sender_name)
            VALUES (new.rowid, new.body, new.sender_name);
        END;

        CREATE TABLE IF NOT EXISTS events (
            id              TEXT PRIMARY KEY,
            account_id      TEXT NOT NULL,
            external_id     TEXT NOT NULL,
            title           TEXT NOT NULL,
            description     TEXT,
            location        TEXT,
            start_at        INTEGER NOT NULL,
            end_at          INTEGER NOT NULL,
            all_day         INTEGER NOT NULL DEFAULT 0,
            attendees       TEXT,
            status          TEXT,
            calendar_name   TEXT,
            meet_link       TEXT,
            metadata        TEXT,
            UNIQUE(account_id, external_id)
        );

        CREATE TABLE IF NOT EXISTS sync_state (
            account_id      TEXT NOT NULL,
            key             TEXT NOT NULL,
            value           TEXT NOT NULL,
            PRIMARY KEY(account_id, key)
        );

        INSERT INTO schema_version (version) VALUES (1);
    ",
    )?;
    Ok(())
}

fn migrate_v2(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v2");
    conn.execute_batch(
        "
        ALTER TABLE messages ADD COLUMN synced_at INTEGER;
        ALTER TABLE events ADD COLUMN synced_at INTEGER;

        INSERT OR REPLACE INTO schema_version (version) VALUES (2);
    ",
    )?;
    Ok(())
}

fn migrate_v3(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v3");
    conn.execute_batch(
        "
        ALTER TABLE messages ADD COLUMN is_read INTEGER NOT NULL DEFAULT 0;
        ALTER TABLE messages ADD COLUMN is_archived INTEGER NOT NULL DEFAULT 0;

        INSERT OR REPLACE INTO schema_version (version) VALUES (3);
    ",
    )?;
    Ok(())
}

fn migrate_v4(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v4");
    conn.execute_batch(
        "
        ALTER TABLE conversations ADD COLUMN connector TEXT NOT NULL DEFAULT '';
        ALTER TABLE messages ADD COLUMN connector TEXT NOT NULL DEFAULT '';
        ALTER TABLE events ADD COLUMN connector TEXT NOT NULL DEFAULT '';

        INSERT OR REPLACE INTO schema_version (version) VALUES (4);
    ",
    )?;
    Ok(())
}

fn migrate_v5(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v5");
    conn.execute_batch(
        "
        ALTER TABLE conversations ADD COLUMN is_muted INTEGER NOT NULL DEFAULT 0;

        INSERT OR REPLACE INTO schema_version (version) VALUES (5);
    ",
    )?;
    Ok(())
}

fn migrate_v6(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v6");
    conn.execute_batch(
        "
        ALTER TABLE messages ADD COLUMN context_id TEXT;
        CREATE INDEX IF NOT EXISTS idx_messages_context_id ON messages(context_id);

        INSERT OR REPLACE INTO schema_version (version) VALUES (6);
    ",
    )?;
    Ok(())
}

fn migrate_v7(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v7: drop is_read and is_from_me");
    conn.execute_batch(
        "
        ALTER TABLE messages DROP COLUMN is_read;
        ALTER TABLE messages DROP COLUMN is_from_me;

        INSERT OR REPLACE INTO schema_version (version) VALUES (7);
    ",
    )?;
    Ok(())
}

fn migrate_v8(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v8: create hook_logs table");
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS hook_logs (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            hook_name   TEXT NOT NULL,
            trigger_type TEXT NOT NULL,
            started_at  INTEGER NOT NULL,
            duration_ms INTEGER NOT NULL,
            success     INTEGER NOT NULL DEFAULT 1,
            result      TEXT,
            error       TEXT,
            message_id  TEXT
        );

        CREATE INDEX IF NOT EXISTS idx_hook_logs_started ON hook_logs(started_at DESC);

        INSERT OR REPLACE INTO schema_version (version) VALUES (8);
    ",
    )?;
    Ok(())
}

fn migrate_v9(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v9: add input_prompt and raw_output to hook_logs");
    conn.execute_batch(
        "
        ALTER TABLE hook_logs ADD COLUMN input_prompt TEXT;
        ALTER TABLE hook_logs ADD COLUMN raw_output TEXT;

        INSERT OR REPLACE INTO schema_version (version) VALUES (9);
    ",
    )?;
    Ok(())
}

fn migrate_v10(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v10: rename account_id to connection_id");
    conn.execute_batch(
        "
        ALTER TABLE conversations RENAME COLUMN account_id TO connection_id;
        ALTER TABLE messages RENAME COLUMN account_id TO connection_id;
        ALTER TABLE events RENAME COLUMN account_id TO connection_id;
        ALTER TABLE sync_state RENAME COLUMN account_id TO connection_id;

        INSERT OR REPLACE INTO schema_version (version) VALUES (10);
    ",
    )?;
    Ok(())
}

fn migrate_v11(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v11: add sender_avatar_url to messages");
    conn.execute_batch(
        "
        ALTER TABLE messages ADD COLUMN sender_avatar_url TEXT;

        INSERT OR REPLACE INTO schema_version (version) VALUES (11);
    ",
    )?;
    Ok(())
}

fn migrate_v12(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v12: normalize WhatsApp JID connection ids");
    super::mute_sync::migrate_whatsapp_jid_connections(conn)?;
    conn.execute(
        "INSERT OR REPLACE INTO schema_version (version) VALUES (12)",
        [],
    )?;
    Ok(())
}

fn migrate_v13(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v13: add is_saved to messages");
    conn.execute_batch(
        "
        ALTER TABLE messages ADD COLUMN is_saved INTEGER NOT NULL DEFAULT 0;
        CREATE INDEX IF NOT EXISTS idx_messages_is_saved ON messages(is_saved, timestamp DESC);

        INSERT OR REPLACE INTO schema_version (version) VALUES (13);
    ",
    )?;
    Ok(())
}

fn migrate_v14(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v14: add indexes on (connector, external_id)");
    conn.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_conversations_connector_ext
            ON conversations(connector, external_id);
        CREATE INDEX IF NOT EXISTS idx_messages_connector_ext
            ON messages(connector, external_id);

        INSERT OR REPLACE INTO schema_version (version) VALUES (14);
    ",
    )?;
    Ok(())
}

fn migrate_v15(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v15: create snoozes table");
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS snoozes (
            group_key       TEXT PRIMARY KEY,
            message_id      TEXT NOT NULL,
            conversation_id TEXT NOT NULL,
            connection_id   TEXT NOT NULL,
            connector       TEXT NOT NULL,
            context_id      TEXT,
            snoozed_at      INTEGER NOT NULL,
            snoozed_until   INTEGER NOT NULL,
            resurfaced_at   INTEGER
        );

        CREATE INDEX IF NOT EXISTS idx_snoozes_due
            ON snoozes(resurfaced_at, snoozed_until);

        INSERT OR REPLACE INTO schema_version (version) VALUES (15);
    ",
    )?;
    Ok(())
}

fn migrate_v16(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v16: index messages by conversation, inbox, connection and context");
    conn.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_messages_conv_ts
            ON messages(conversation_id, timestamp);
        CREATE INDEX IF NOT EXISTS idx_messages_archived_ts
            ON messages(is_archived, timestamp DESC);
        CREATE INDEX IF NOT EXISTS idx_messages_connection_ts
            ON messages(connection_id, connector, timestamp);
        DROP INDEX IF EXISTS idx_messages_context_id;
        CREATE INDEX IF NOT EXISTS idx_messages_context_ts
            ON messages(context_id, timestamp);

        -- Re-index FTS only when indexed columns change, not on every archive,
        -- save or metadata flip.
        DROP TRIGGER IF EXISTS messages_au;
        CREATE TRIGGER messages_au AFTER UPDATE OF body, sender_name ON messages BEGIN
            INSERT INTO messages_fts(messages_fts, rowid, body, sender_name)
            VALUES ('delete', old.rowid, old.body, old.sender_name);
            INSERT INTO messages_fts(rowid, body, sender_name)
            VALUES (new.rowid, new.body, new.sender_name);
        END;

        INSERT INTO schema_version (version) VALUES (16);
    ",
    )?;
    Ok(())
}

fn migrate_v17(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v17: create avatars table");
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS avatars (
            hash TEXT PRIMARY KEY,
            data BLOB NOT NULL
        );

        INSERT INTO schema_version (version) VALUES (17);
    ",
    )?;
    Ok(())
}

fn migrate_v18(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v18: record which messages were archived together");
    conn.execute_batch(
        "
        ALTER TABLE messages ADD COLUMN archive_batch TEXT;

        INSERT INTO schema_version (version) VALUES (18);
    ",
    )?;
    Ok(())
}

fn migrate_v19(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v19: hook run status and journal of hook actions");
    conn.execute_batch(
        "
        ALTER TABLE hook_logs ADD COLUMN run_id TEXT;
        ALTER TABLE hook_logs ADD COLUMN status TEXT NOT NULL DEFAULT 'failed';
        ALTER TABLE hook_logs ADD COLUMN pid INTEGER;
        UPDATE hook_logs SET status = CASE
            WHEN success != 0 THEN 'success'
            WHEN error LIKE '% timed out after %' THEN 'timeout'
            ELSE 'failed'
        END;
        CREATE UNIQUE INDEX idx_hook_logs_run ON hook_logs(run_id);

        CREATE TABLE hook_actions (
            id              INTEGER PRIMARY KEY AUTOINCREMENT,
            run_id          TEXT NOT NULL,
            parent_id       INTEGER,
            created_at      INTEGER NOT NULL,
            action          TEXT NOT NULL,
            outcome         TEXT NOT NULL,
            connection_id   TEXT,
            conversation_id TEXT,
            message_id      TEXT,
            recipient       TEXT,
            subject         TEXT,
            object_id       TEXT,
            detail          TEXT,
            error           TEXT
        );
        CREATE INDEX idx_hook_actions_run ON hook_actions(run_id);

        INSERT INTO schema_version (version) VALUES (19);
    ",
    )?;
    Ok(())
}

fn migrate_v20(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v20: changes waiting for their service");
    conn.execute_batch(
        "
        CREATE TABLE remote_changes (
            conversation_id TEXT PRIMARY KEY,
            connection_id   TEXT NOT NULL,
            external_id     TEXT NOT NULL,
            kind            TEXT NOT NULL,
            data            TEXT,
            queued_at       INTEGER NOT NULL,
            retry_at        INTEGER,
            attempts        INTEGER NOT NULL DEFAULT 0,
            error           TEXT,
            given_up_at     INTEGER,
            rev             TEXT NOT NULL,
            undoable        INTEGER NOT NULL DEFAULT 0,
            claim           TEXT,
            claimed_until   INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX idx_remote_changes_connection
            ON remote_changes(connection_id, queued_at);

        INSERT INTO schema_version (version) VALUES (20);
    ",
    )?;
    Ok(())
}

/// `is_from_me` of every message. What a row says itself is copied here; the
/// rest stays NULL until its connector knows the user's own ids and calls
/// `Database::fill_is_from_me`, which the partial index makes cheap.
fn migrate_v21(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v21: who sent each message");
    conn.execute_batch(
        "
        ALTER TABLE messages ADD COLUMN is_from_me INTEGER;

        UPDATE messages SET is_from_me = CASE
                WHEN json_valid(metadata) AND json_type(metadata, '$.is_from_me') = 'true' THEN 1
                WHEN json_valid(metadata) AND json_type(metadata, '$.is_from_me') = 'false' THEN 0
                WHEN connector = 'imessage' THEN sender = 'me'
                ELSE 0
            END
         WHERE connector IN ('imessage', 'circleback', 'github', 'googlenews', 'hackernews',
                             'reddit', 'withings')
            OR (json_valid(metadata)
                AND (json_type(metadata, '$.is_from_me') IN ('true', 'false')
                     -- Invitations received: the user wrote none of them.
                     OR json_extract(metadata, '$.source') = 'linkedin_invitation'));

        CREATE INDEX idx_messages_from_me_unknown
            ON messages(connection_id) WHERE is_from_me IS NULL;

        INSERT INTO schema_version (version) VALUES (21);
    ",
    )?;
    Ok(())
}

/// One waiting change per reaction besides the one of its conversation: the
/// primary key grows, so the table, which holds a few rows, is written again.
fn migrate_v22(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v22: reactions waiting for their service");
    conn.execute_batch(
        "
        ALTER TABLE remote_changes RENAME TO remote_changes_old;
        DROP INDEX idx_remote_changes_connection;
        CREATE TABLE remote_changes (
            conversation_id TEXT NOT NULL,
            message_id      TEXT NOT NULL DEFAULT '',
            emoji           TEXT NOT NULL DEFAULT '',
            connection_id   TEXT NOT NULL,
            external_id     TEXT NOT NULL,
            kind            TEXT NOT NULL,
            data            TEXT,
            queued_at       INTEGER NOT NULL,
            retry_at        INTEGER,
            attempts        INTEGER NOT NULL DEFAULT 0,
            error           TEXT,
            given_up_at     INTEGER,
            rev             TEXT NOT NULL,
            undoable        INTEGER NOT NULL DEFAULT 0,
            claim           TEXT,
            claimed_until   INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (conversation_id, message_id, emoji)
        );
        INSERT INTO remote_changes (conversation_id, connection_id, external_id, kind, data,
                queued_at, retry_at, attempts, error, given_up_at, rev, undoable, claim,
                claimed_until)
            SELECT conversation_id, connection_id, external_id, kind, data, queued_at, retry_at,
                attempts, error, given_up_at, rev, undoable, claim, claimed_until
            FROM remote_changes_old ORDER BY rowid;
        DROP TABLE remote_changes_old;
        CREATE INDEX idx_remote_changes_connection
            ON remote_changes(connection_id, queued_at);

        INSERT INTO schema_version (version) VALUES (22);
    ",
    )?;
    Ok(())
}

/// The log read by `void watch`. It starts empty, so this is immediate however
/// large the store is.
fn migrate_v23(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v23: log of changes");
    super::changes::create(conn)?;
    conn.execute_batch("INSERT INTO schema_version (version) VALUES (23);")?;
    Ok(())
}

/// What is read. `NULL` where void does not know, in `messages.is_read` and
/// now in `conversations.unread_count`: only Gmail and LinkedIn kept a true
/// count. For the others it was a constant 0, or a number that no reading
/// elsewhere ever lowered; the next sync fills it.
fn migrate_v24(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v24: read state");
    super::changes::with_read_state(conn, || {
        conn.execute_batch(
            "
        ALTER TABLE messages ADD COLUMN is_read INTEGER;

        UPDATE messages SET is_read =
                json_type(metadata, '$.unread') = 'false'
         WHERE connector = 'gmail' AND json_valid(metadata)
           AND json_type(metadata, '$.unread') IN ('true', 'false');

        CREATE INDEX idx_messages_unread ON messages(conversation_id) WHERE is_read = 0;

        ALTER TABLE conversations ADD COLUMN known_unread INTEGER;
        UPDATE conversations SET known_unread = unread_count
         WHERE connector IN ('gmail', 'linkedin');
        ALTER TABLE conversations DROP COLUMN unread_count;
        ALTER TABLE conversations RENAME COLUMN known_unread TO unread_count;
        ALTER TABLE conversations ADD COLUMN read_up_to TEXT;
        ",
        )?;
        Ok(())
    })?;
    conn.execute_batch("INSERT INTO schema_version (version) VALUES (24);")?;
    Ok(())
}

/// Messages to send later. The table starts empty.
fn migrate_v25(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v25: scheduled messages");
    conn.execute_batch(
        "
        CREATE TABLE scheduled_messages (
            id              TEXT PRIMARY KEY,
            connection_id   TEXT NOT NULL,
            connector       TEXT NOT NULL,
            conversation_id TEXT,
            target          TEXT NOT NULL,
            reply_to        TEXT,
            in_thread       INTEGER NOT NULL DEFAULT 0,
            reply_address   TEXT,
            names           TEXT NOT NULL,
            content         TEXT NOT NULL,
            held_by         TEXT NOT NULL,
            service_id      TEXT,
            unless_reply    INTEGER NOT NULL DEFAULT 0,
            created_at      INTEGER NOT NULL,
            send_at         INTEGER NOT NULL,
            status          TEXT NOT NULL,
            retry_at        INTEGER,
            attempts        INTEGER NOT NULL DEFAULT 0,
            error           TEXT,
            sent_ids        TEXT NOT NULL DEFAULT '[]',
            claim           TEXT,
            claimed_until   INTEGER NOT NULL DEFAULT 0,
            finished_at     INTEGER
        );
        CREATE INDEX idx_scheduled_messages_status
            ON scheduled_messages(status, send_at);

        INSERT INTO schema_version (version) VALUES (25);
    ",
    )?;
    Ok(())
}

/// One index over all that a query searches, in place of the one over the text
/// and the name of the sender.
fn migrate_v26(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v26: search index");
    conn.execute_batch(
        "
        DROP TRIGGER IF EXISTS messages_ai;
        DROP TRIGGER IF EXISTS messages_ad;
        DROP TRIGGER IF EXISTS messages_au;
        DROP TABLE IF EXISTS messages_fts;
        ",
    )?;
    super::search_index::create(conn)?;
    conn.execute_batch("INSERT INTO schema_version (version) VALUES (26);")?;
    Ok(())
}

fn migrate_v27(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v27: search index of the calendar events");
    super::search_events::create(conn)?;
    conn.execute_batch("INSERT INTO schema_version (version) VALUES (27);")?;
    Ok(())
}

fn migrate_v28(conn: &Connection) -> Result<(), DbError> {
    debug!("running migration v28: recipients and other spellings in the search index");
    super::search_index::create_again(conn)?;
    conn.execute_batch("INSERT INTO schema_version (version) VALUES (28);")?;
    Ok(())
}
