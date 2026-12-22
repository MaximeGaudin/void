//! Single-instance lock of the sync daemon: an OS advisory lock on
//! `<store>/LOCK`, held for the life of the process.
//!
//! The kernel releases the lock on any exit (crash, `SIGKILL`,
//! `process::exit`), so there is no stale-lock detection, no PID-reuse
//! guessing and no process-table scan: "is a daemon running?" is "is the lock
//! held?", answered in microseconds. The file also holds `pid=<pid>` for
//! display and for `void sync --stop`.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Name of the lock file in the store directory.
pub const LOCK_FILE: &str = "LOCK";

/// A probe ([`daemon_running`]) holds a shared lock for a few microseconds;
/// retry a little before concluding that another daemon owns the store.
const ACQUIRE_ATTEMPTS: u32 = 10;
const ACQUIRE_RETRY_DELAY: Duration = Duration::from_millis(20);

/// Exclusive ownership of a store by one sync process. Dropping it releases
/// the store.
pub struct FileLock {
    path: PathBuf,
    // Field order: `Drop::drop` removes the file, then `file` is closed,
    // which releases the advisory lock.
    file: File,
}

impl FileLock {
    /// Take the lock at `path`, or fail if another process holds it.
    pub fn acquire(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut attempt = 0;
        loop {
            attempt += 1;
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)?;
            match file.try_lock() {
                Ok(()) => {
                    // The previous owner may have unlinked the file between our
                    // open and our lock: then we locked an orphan inode, and a
                    // third process could lock a new file at `path`. Retry.
                    if !is_same_file(&file, path) {
                        if attempt >= ACQUIRE_ATTEMPTS {
                            anyhow::bail!(
                                "cannot lock {}: the file keeps changing",
                                path.display()
                            );
                        }
                        continue;
                    }
                    let mut lock = Self {
                        path: path.to_path_buf(),
                        file,
                    };
                    lock.write_pid()?;
                    return Ok(lock);
                }
                Err(TryLockError::WouldBlock) if attempt < ACQUIRE_ATTEMPTS => {
                    std::thread::sleep(ACQUIRE_RETRY_DELAY);
                }
                Err(TryLockError::WouldBlock) => {
                    let holder = read_holder_pid(path)
                        .map(|pid| format!("pid {pid}"))
                        .unwrap_or_else(|| "unknown pid".into());
                    anyhow::bail!(
                        "another sync instance is running ({holder}, lock file: {}). \
                         Stop it with `void sync --stop` first.",
                        path.display()
                    );
                }
                Err(TryLockError::Error(e)) => {
                    return Err(anyhow::anyhow!("cannot lock {}: {e}", path.display()))
                }
            }
        }
    }

    fn write_pid(&mut self) -> std::io::Result<()> {
        self.file.set_len(0)?;
        write!(self.file, "pid={}", std::process::id())?;
        self.file.flush()?;
        // Windows locks are mandatory: while we hold `LOCK`, nobody else can
        // read it. Publish the PID in a sidecar too, for `daemon_pid`.
        std::fs::write(
            pid_sidecar(&self.path),
            format!("pid={}", std::process::id()),
        )
    }
}

/// `<lock>.pid`: a readable copy of the holder's PID (see `write_pid`).
fn pid_sidecar(lock_path: &Path) -> std::path::PathBuf {
    let mut name = lock_path.as_os_str().to_os_string();
    name.push(".pid");
    std::path::PathBuf::from(name)
}

impl Drop for FileLock {
    fn drop(&mut self) {
        std::fs::remove_file(pid_sidecar(&self.path)).ok();
        // Still holding the lock: no other process can own this file now, and
        // any process that opened it before the unlink re-checks the path.
        std::fs::remove_file(&self.path).ok();
    }
}

#[cfg(unix)]
fn is_same_file(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), std::fs::metadata(path)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn is_same_file(_file: &File, path: &Path) -> bool {
    // Windows cannot delete an open file, so the path cannot be swapped.
    path.exists()
}

/// Whether the lock file at `lock_path` is held by a live process.
pub fn lock_held(lock_path: &Path) -> bool {
    let Ok(file) = File::open(lock_path) else {
        return false;
    };
    match file.try_lock_shared() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(e)) => {
            tracing::warn!(lock_file = %lock_path.display(), error = %e, "cannot probe the sync lock");
            false
        }
    }
}

/// Whether a sync daemon (or a foreground `void sync`) owns `store_path`.
///
/// Cheap: one `open` and one non-blocking lock attempt, no process scan. A
/// `LOCK` file left behind by a crashed daemon is not held, so it reads as
/// "not running".
pub fn daemon_running(store_path: &Path) -> bool {
    lock_held(&store_path.join(LOCK_FILE))
}

/// PID of the process that owns `store_path`, if one is running.
pub fn daemon_pid(store_path: &Path) -> Option<u32> {
    let lock_path = store_path.join(LOCK_FILE);
    if !lock_held(&lock_path) {
        return None;
    }
    read_holder_pid(&lock_path)
}

/// PID written by the holder of `lock_path`: from the lock file itself, or
/// from its `.pid` sidecar when the lock file cannot be read (Windows locks
/// are mandatory, so a held `LOCK` is unreadable there).
fn read_holder_pid(lock_path: &Path) -> Option<u32> {
    std::fs::read_to_string(lock_path)
        .ok()
        .and_then(|c| parse_lock_pid(&c))
        .or_else(|| parse_lock_pid(&std::fs::read_to_string(pid_sidecar(lock_path)).ok()?))
}

/// Parse the PID out of a lock file: `pid=<n>`, or a bare `<n>` written by
/// older tools.
pub fn parse_lock_pid(content: &str) -> Option<u32> {
    let content = content.trim();
    content
        .strip_prefix("pid=")
        .unwrap_or(content)
        .trim()
        .parse()
        .ok()
}
