//! Consistent read snapshot of the remote database.
//!
//! The server database is in WAL mode and written continuously by the sync
//! daemon. Copying `void.db`, `-wal` and `-shm` one by one gives a set of files
//! taken at different instants, which SQLite can report as malformed or read
//! as half a transaction. Instead:
//!
//! 1. One SSH session asks the server for a *consistent* copy made with the
//!    SQLite backup API (`sqlite3 .backup`, else Python's `sqlite3` module),
//!    streams it to stdout and deletes it.
//! 2. The local copy is checked (`PRAGMA quick_check`, schema version),
//!    switched to rollback-journal mode so it needs no `-wal`/`-shm`, and
//!    renamed over `cache_dir/void.db`. Readers that still have the previous
//!    file open keep reading the previous inode, never a mix of both.
//!
//! When the server has neither `sqlite3` nor `python3`, the three files are
//! copied as before, but into a scratch directory, merged and checked locally
//! before the same atomic rename; a torn copy is rejected instead of served.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use tracing::warn;
use uuid::Uuid;

use crate::error::ConfigError;

use super::ssh::{format_remote_scp_path, SshTarget};
use super::REMOTE_PATH_PREFIX;

/// Exit code of the remote script when no SQLite tool is available.
const NO_SQLITE_TOOL: i32 = 3;
/// Exit code of the remote script when `void.db` does not exist.
const NO_DATABASE: i32 = 4;

/// File name of the local snapshot inside the cache directory.
pub const SNAPSHOT_FILE: &str = "void.db";

/// Fetch a consistent snapshot of `<remote_store_path>/void.db` and install it
/// atomically as `<cache_dir>/void.db`.
pub fn refresh_database_snapshot(
    ssh: &SshTarget,
    remote_store_path: &str,
    cache_dir: &Path,
) -> Result<(), ConfigError> {
    std::fs::create_dir_all(cache_dir)?;
    let incoming = cache_dir.join(format!(".void.db.incoming-{}", Uuid::new_v4()));
    let result = fetch_into(ssh, remote_store_path, cache_dir, &incoming)
        .and_then(|()| prepare_snapshot(&incoming))
        .and_then(|()| install_snapshot(&incoming, cache_dir));
    let _ = std::fs::remove_file(&incoming);
    result
}

fn fetch_into(
    ssh: &SshTarget,
    remote_store_path: &str,
    cache_dir: &Path,
    incoming: &Path,
) -> Result<(), ConfigError> {
    let script = remote_snapshot_script(remote_store_path, &Uuid::new_v4().to_string());
    let (status, stderr) = ssh.run_remote_to_file(&script, incoming)?;
    match status.code() {
        Some(0) => Ok(()),
        Some(NO_DATABASE) => Err(ConfigError::Remote(format!(
            "no database at {remote_store_path}/void.db on the remote host (has `void sync` run there?)"
        ))),
        Some(NO_SQLITE_TOOL) => {
            warn!(
                "remote host has neither sqlite3 nor python3; copying the database files \
                 directly (install sqlite3 on the server for consistent snapshots)"
            );
            fetch_raw_files(ssh, remote_store_path, cache_dir, incoming)
        }
        _ => Err(ConfigError::Remote(format!(
            "remote database snapshot failed ({status}): {}",
            stderr.trim()
        ))),
    }
}

/// Shell script run on the server: write a consistent copy of `void.db` with
/// the SQLite backup API into the store's `staging/`, stream it to stdout,
/// delete it. Only the store path comes from configuration; it is quoted.
pub(crate) fn remote_snapshot_script(remote_store_path: &str, id: &str) -> String {
    let store = format_remote_scp_path(remote_store_path);
    // `id` is a UUID: no quoting needed inside the script.
    let snap = format!("staging/.snapshot-{id}.db");
    let python = "import sqlite3,sys;\
                  s=sqlite3.connect(\"file:void.db?mode=ro\",uri=True);\
                  d=sqlite3.connect(sys.argv[1]);s.backup(d);d.close();s.close()";
    format!(
        "{REMOTE_PATH_PREFIX}; cd {store} || exit {NO_DATABASE}; \
         [ -f void.db ] || exit {NO_DATABASE}; \
         umask 077; mkdir -p staging || exit 1; snap={snap}; \
         trap 'rm -f \"$snap\"' EXIT; \
         if command -v sqlite3 >/dev/null 2>&1; then \
         sqlite3 void.db \".backup $snap\" >&2 || exit 1; \
         elif command -v python3 >/dev/null 2>&1; then \
         python3 -c '{python}' \"$snap\" >&2 || exit 1; \
         else exit {NO_SQLITE_TOOL}; fi; \
         cat \"$snap\""
    )
}

/// Fallback when the server has no SQLite tool: copy the three files into a
/// scratch directory and merge them into `incoming` locally.
fn fetch_raw_files(
    ssh: &SshTarget,
    remote_store_path: &str,
    cache_dir: &Path,
    incoming: &Path,
) -> Result<(), ConfigError> {
    let scratch = cache_dir.join(format!(".incoming-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&scratch)?;
    let result = (|| {
        ssh.scp_from(
            &format!("{remote_store_path}/void.db"),
            &scratch.join("void.db"),
        )?;
        for sidecar in ["void.db-wal", "void.db-shm"] {
            let local = scratch.join(sidecar);
            if ssh
                .scp_from(&format!("{remote_store_path}/{sidecar}"), &local)
                .is_err()
            {
                // WAL sidecars may not exist on a quiet database.
                let _ = std::fs::remove_file(&local);
            }
        }
        // Opening read-write replays the WAL into the main file.
        let conn = Connection::open(scratch.join("void.db")).map_err(sqlite_err)?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(sqlite_err)?;
        drop(conn);
        std::fs::rename(scratch.join("void.db"), incoming)?;
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    result
}

/// Check the downloaded copy and make it self-contained (no `-wal`/`-shm`).
fn prepare_snapshot(incoming: &Path) -> Result<(), ConfigError> {
    let conn = Connection::open_with_flags(
        incoming,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(sqlite_err)?;
    let check: String = conn
        .query_row("PRAGMA quick_check", [], |r| r.get(0))
        .map_err(sqlite_err)?;
    if check != "ok" {
        return Err(ConfigError::Remote(format!(
            "remote database snapshot failed its integrity check: {check}"
        )));
    }
    check_schema_version(&conn)?;
    // Rollback-journal mode: readers need no `-wal`/`-shm` next to the file.
    let mode: String = conn
        .query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))
        .map_err(sqlite_err)?;
    if !mode.eq_ignore_ascii_case("delete") {
        return Err(ConfigError::Remote(format!(
            "could not switch the snapshot out of {mode} mode"
        )));
    }
    Ok(())
}

/// The snapshot must not be older than the schema this binary queries.
fn check_schema_version(conn: &Connection) -> Result<(), ConfigError> {
    let remote: i32 = conn
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_version",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let local = crate::db::SCHEMA_VERSION;
    if remote < local {
        return Err(ConfigError::Remote(format!(
            "the remote database uses schema v{remote}, this void expects v{local}: \
             update void on the server (`void remote update`) and restart its daemon"
        )));
    }
    if remote > local {
        warn!(
            remote,
            local, "remote database schema is newer than this void; update the local binary"
        );
    }
    Ok(())
}

/// Replace `cache_dir/void.db` by `incoming` atomically and drop stale sidecars.
fn install_snapshot(incoming: &Path, cache_dir: &Path) -> Result<(), ConfigError> {
    for sidecar in ["void.db-wal", "void.db-shm", "void.db-journal"] {
        let _ = std::fs::remove_file(cache_dir.join(sidecar));
    }
    crate::config::restrict_file(incoming)?;
    std::fs::rename(incoming, snapshot_path(cache_dir))?;
    Ok(())
}

fn snapshot_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join(SNAPSHOT_FILE)
}

fn sqlite_err(e: rusqlite::Error) -> ConfigError {
    ConfigError::Remote(format!("remote database snapshot is unreadable: {e}"))
}
