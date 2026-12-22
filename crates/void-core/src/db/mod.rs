//! Database access layer for conversations, messages, events, and sync state.
//!
//! SQL and row mapping live in submodules (`conversations`, `messages`, …); this file holds
//! `Database` construction and the public type.

mod conversations;
mod database_access;
mod directory;
mod events;
mod hook_logs;
mod messages;
mod mute_sync;
mod rate_limit;
mod row;
mod schema;
mod search;
mod snooze;

use std::path::Path;
use std::sync::Mutex;

use rusqlite::Connection;
use tracing::{debug, info};

use crate::error::DbError;

pub use messages::PruneResult;
pub use schema::SCHEMA_VERSION;
pub use search::fts5_escape;
pub use snooze::WakeReason;

pub struct Database {
    // `Mutex<Connection>` is already `Send + Sync` (rusqlite's `Connection` is
    // `Send`), so `Database` derives both auto-traits safely — no `unsafe impl`
    // needed. Keeping it auto-derived means the compiler re-checks thread safety
    // if a non-`Sync` field is ever added.
    conn: Mutex<Connection>,
    hook_runner: std::sync::RwLock<Option<std::sync::Arc<crate::hooks::HookRunner>>>,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self, DbError> {
        info!(path = %path.display(), "opening database");
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::configure_connection(&conn)?;
        let db = Self {
            conn: Mutex::new(conn),
            hook_runner: std::sync::RwLock::new(None),
        };
        db.migrate()?;
        debug!("migration complete");
        Ok(db)
    }

    /// Open an existing database read-only (used for remote store snapshots).
    pub fn open_readonly(path: &Path) -> Result<Self, DbError> {
        info!(path = %path.display(), "opening database read-only");
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let db = Self {
            conn: Mutex::new(conn),
            hook_runner: std::sync::RwLock::new(None),
        };
        Ok(db)
    }

    fn configure_connection(conn: &Connection) -> Result<(), DbError> {
        conn.pragma_update(None, "busy_timeout", 5000)?;
        Self::enable_wal(conn)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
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
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let db = Self {
            conn: Mutex::new(conn),
            hook_runner: std::sync::RwLock::new(None),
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

#[cfg(test)]
mod tests;
