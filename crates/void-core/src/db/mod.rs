//! Database access layer for conversations, messages, events, and sync state.
//!
//! SQL and row mapping live in submodules (`conversations`, `messages`, …); this file holds
//! `Database` construction and the public type.

mod avatars;
mod changes;
mod conversations;
mod delivery;
mod directory;
mod events;
mod filter;
mod hook_logs;
mod identity;
mod mentions;
mod message_changes;
mod message_identity;
mod messages;
mod mute_sync;
mod rate_limit;
mod read_state;
mod remote_changes;
mod row;
mod scheduled;
mod schema;
mod scope;
mod search;
mod search_events;
mod search_index;
mod search_text;
mod search_words;
mod snooze;

use std::path::Path;
use std::sync::Mutex;

use rusqlite::Connection;
use tracing::{debug, info};

use crate::error::DbError;

pub use avatars::{AVATAR_SCHEME, MAX_AVATAR_BYTES};
pub use changes::{Change, Changes, CHANGE_TYPES, RESET};
pub use delivery::ReceiptTarget;
pub use identity::{ConnectionIdentity, Unattributed, IDENTITY_KEY};
pub use mentions::{is_directory_key, KnownName};
pub use message_changes::{ChangeAuthor, ChangeOutcome, ChangeTarget, MessageChange};
pub use messages::{MessagePage, PageAt, PruneResult, StoredReplies};
pub use read_state::ReadPlace;
pub use remote_changes::{ChangeKind, NewChange, OwnReaction, RemoteChange, Requested};
pub use scheduled::{
    Claim, ClaimFor, HeldBy, NewScheduled, ScheduledEnd, ScheduledMessage, ScheduledStatus,
    Transition,
};
pub use schema::SCHEMA_VERSION;
pub use search::{
    Attached, Correction, Matched, SearchFilter, SearchHit, SearchResults, SearchSort,
};
pub use search_text::{Snippet, Span};
pub use snooze::WakeReason;

pub struct Database {
    // `Mutex<Connection>` is already `Send + Sync` (rusqlite's `Connection` is
    // `Send`), so `Database` derives both auto-traits safely — no `unsafe impl`
    // needed. Keeping it auto-derived means the compiler re-checks thread safety
    // if a non-`Sync` field is ever added.
    conn: Mutex<Connection>,
    hook_runner: std::sync::RwLock<Option<std::sync::Arc<crate::hooks::HookRunner>>>,
    /// `ignore_conversations` patterns per connection id, set by the daemon.
    ignore_patterns: std::sync::RwLock<std::collections::HashMap<String, Vec<String>>>,
}

/// Size the WAL file is cut back to once its content is in the database.
const MAX_WAL_BYTES: i64 = 16 * 1024 * 1024;

impl Database {
    pub fn open(path: &Path) -> Result<Self, DbError> {
        info!(path = %path.display(), "opening database");
        prepare_private_file(path)?;
        let conn = Connection::open(path)?;
        Self::configure_connection(&conn)?;
        search_text::register_functions(&conn)?;
        restrict_database_files(path);
        let db = Self {
            conn: Mutex::new(conn),
            hook_runner: std::sync::RwLock::new(None),
            ignore_patterns: Default::default(),
        };
        db.migrate()?;
        debug!("migration complete");
        Ok(db)
    }

    /// Open an existing database read-only (used for remote store snapshots).
    /// It cannot be migrated, so one with an older schema is refused.
    pub fn open_readonly(path: &Path) -> Result<Self, DbError> {
        info!(path = %path.display(), "opening database read-only");
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        schema::check_not_older(&conn)?;
        search_text::register_functions(&conn)?;
        let db = Self {
            conn: Mutex::new(conn),
            hook_runner: std::sync::RwLock::new(None),
            ignore_patterns: Default::default(),
        };
        Ok(db)
    }

    fn configure_connection(conn: &Connection) -> Result<(), DbError> {
        conn.pragma_update(None, "busy_timeout", 5000)?;
        Self::enable_wal(conn)?;
        // Safe with WAL: a power loss can drop the last commits, never corrupt.
        // Saves one fsync per commit.
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // SQLite reuses the WAL but never shrinks it: after one large write
        // (VACUUM rewrites the whole database through it) it stayed as big as
        // the database for good.
        conn.pragma_update(None, "journal_size_limit", MAX_WAL_BYTES)?;
        Ok(())
    }

    /// Switch to WAL. SQLite does not call the busy handler for a journal-mode
    /// change, so when another process is opening the same fresh file at the
    /// same moment the pragma fails with `SQLITE_BUSY` at once: retry for up to
    /// the busy timeout.
    fn enable_wal(conn: &Connection) -> Result<(), DbError> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match conn.pragma_update(None, "journal_mode", "WAL") {
                Err(rusqlite::Error::SqliteFailure(e, _))
                    if e.code == rusqlite::ErrorCode::DatabaseBusy
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                other => return other.map_err(Into::into),
            }
        }
    }

    /// Attach a hook runner so that event hooks fire on new message inserts.
    pub fn set_hook_runner(&self, runner: std::sync::Arc<crate::hooks::HookRunner>) {
        if let Ok(mut guard) = self.hook_runner.write() {
            *guard = Some(runner);
        }
    }

    pub fn open_in_memory() -> Result<Self, DbError> {
        debug!("opening in-memory database");
        let conn = Connection::open_in_memory()?;
        search_text::register_functions(&conn)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let db = Self {
            conn: Mutex::new(conn),
            hook_runner: std::sync::RwLock::new(None),
            ignore_patterns: Default::default(),
        };
        db.migrate()?;
        Ok(db)
    }

    pub(crate) fn conn(&self) -> Result<std::sync::MutexGuard<'_, Connection>, DbError> {
        self.conn.lock().map_err(|_| DbError::LockPoisoned)
    }

    fn migrate(&self) -> Result<(), DbError> {
        let conn = self.conn()?;
        schema::run_migrations(&conn)?;
        Ok(())
    }
}

/// Run `f` inside a `BEGIN IMMEDIATE` transaction, or directly when `conn` is
/// already inside one.
///
/// IMMEDIATE takes the write lock up front (waiting up to `busy_timeout`), so
/// a read-then-write cannot fail with `SQLITE_BUSY` on lock upgrade, and no
/// other process commits between the read and the write.
pub(crate) fn in_immediate_tx<R>(
    conn: &Connection,
    f: impl FnOnce(&Connection) -> Result<R, DbError>,
) -> Result<R, DbError> {
    if !conn.is_autocommit() {
        return f(conn);
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let out = f(&tx)?;
    tx.commit()?;
    Ok(out)
}

/// The database holds every synced message: keep it owner-only, like config
/// and tokens (`SECURITY.md`). Create the store directory `0700` and the
/// database file `0600` *before* SQLite opens it, so the `-wal` and `-shm`
/// files SQLite creates next to it inherit the same mode.
fn prepare_private_file(path: &Path) -> Result<(), DbError> {
    if is_in_memory(path) {
        return Ok(());
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
        restrict_dir(parent);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if !path.exists() {
            std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .mode(0o600)
                .open(path)?;
        }
    }
    Ok(())
}

/// `:memory:` and `file:` URIs are not plain files SQLite creates at `path`.
fn is_in_memory(path: &Path) -> bool {
    let s = path.as_os_str().to_string_lossy();
    s == ":memory:" || s.starts_with("file:")
}

/// Tighten `void.db`, `void.db-wal` and `void.db-shm` to `0600` (databases
/// created by older versions are `0644`). Best effort: a failure is logged.
fn restrict_database_files(path: &Path) {
    if is_in_memory(path) {
        return;
    }
    for suffix in ["", "-wal", "-shm"] {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        let file = std::path::PathBuf::from(name);
        if file.exists() {
            if let Err(e) = crate::config::restrict_file(&file) {
                tracing::warn!(path = %file.display(), error = %e, "cannot restrict database file permissions");
            }
        }
    }
}

#[cfg(unix)]
fn restrict_dir(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Err(e) = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)) {
        tracing::warn!(path = %dir.display(), error = %e, "cannot restrict store directory permissions");
    }
}

#[cfg(not(unix))]
fn restrict_dir(_dir: &Path) {}

#[cfg(test)]
mod tests;
