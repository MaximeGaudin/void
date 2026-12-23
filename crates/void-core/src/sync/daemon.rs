use std::path::Path;

/// Returns true when a sync daemon holds the store's lock.
///
/// Same as [`daemon_running`](super::daemon_running); kept for existing
/// callers.
pub fn is_daemon_running(store_path: &Path) -> bool {
    super::lock::daemon_running(store_path)
}
