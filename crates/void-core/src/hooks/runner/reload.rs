//! Pick up hook changes (create, enable, disable, delete, hand edits) while
//! the daemon runs.
//!
//! The runner remembers a fingerprint of the hooks directory (file names,
//! sizes, modification times) and reloads when it changes. It checks before
//! dispatching every new message, so `void hook disable` stops a
//! `new_message` hook for the very next message, and every
//! [`RELOAD_INTERVAL`] for schedules. A file watcher would save those few
//! `stat` calls but adds a platform-specific dependency and misses nothing
//! here: the directory holds a handful of small files and is also changed by
//! `scp` (`void hook push`) and by hand.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tracing::info;

use super::super::hook_fs::{hook_files, load_hooks};
use super::HookRunner;

/// How often the daemon looks for hook changes when no message arrives.
pub(crate) const RELOAD_INTERVAL: Duration = Duration::from_secs(10);

/// Name, size and modification time of every hook file, plus the
/// directory's own modification time.
#[derive(Debug, Default, PartialEq, Eq, Clone)]
pub(super) struct Fingerprint(Vec<(PathBuf, u64, Option<SystemTime>)>);

impl Fingerprint {
    pub(super) fn of(dir: &Path) -> Self {
        let dir_entry = std::fs::metadata(dir)
            .map(|m| (dir.to_path_buf(), 0, m.modified().ok()))
            .ok();
        let files = hook_files(dir).into_iter().map(|path| {
            let meta = std::fs::metadata(&path).ok();
            let len = meta.as_ref().map_or(0, |m| m.len());
            let modified = meta.and_then(|m| m.modified().ok());
            (path, len, modified)
        });
        Self(dir_entry.into_iter().chain(files).collect())
    }
}

impl HookRunner {
    /// Reload the hooks when the directory changed since the last look.
    /// Returns `true` when a reload happened.
    pub fn refresh(self: &Arc<Self>) -> bool {
        let Some(dir) = self.dir.as_deref() else {
            return false;
        };
        // Held until the new hooks are in place: another caller must not go on
        // with the former ones, nor put an older reading back.
        let mut seen = self.fingerprint.lock().expect("hook fingerprint lock");
        let current = Fingerprint::of(dir);
        if *seen == current {
            return false;
        }
        *seen = current;
        let hooks = load_hooks(dir);
        let enabled = hooks.iter().filter(|h| h.enabled).count();
        info!(
            dir = %dir.display(),
            hooks = hooks.len(),
            enabled,
            "hook files changed, reloaded"
        );
        crate::status!(
            "[hook] reloaded {} hook(s) ({enabled} enabled) from {}",
            hooks.len(),
            dir.display()
        );
        *self.hooks.write().expect("hooks lock") = Arc::new(hooks);
        self.update_schedules();
        true
    }

    /// Re-read the hooks directory every [`RELOAD_INTERVAL`] until stopped.
    pub(super) fn spawn_reload_loop(self: &Arc<Self>, cancel: tokio_util::sync::CancellationToken) {
        if self.dir.is_none() {
            return;
        }
        let runner = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = runner.cancel.cancelled() => break,
                    _ = tokio::time::sleep(RELOAD_INTERVAL) => { runner.refresh(); }
                }
            }
        });
    }
}
