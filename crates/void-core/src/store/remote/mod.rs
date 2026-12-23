mod cache;
mod snapshot;
mod ssh;

#[cfg(test)]
mod tests;

pub use cache::{
    cache_is_fresh, default_cache_dir, failed_recently, invalidate_cached_copies, is_copy_of,
    now_secs, CacheMeta, CachedTargets, FAILED_REFRESH_RETRY_SECS, TARGETS_TTL_SECS,
};
pub use snapshot::refresh_database_snapshot;
pub use ssh::{
    expand_remote_home, RemoteProxyTargets, SshTarget, COMMAND_NOT_FOUND, SSH_CONNECT_TIMEOUT_SECS,
};

#[cfg(test)]
use ssh::shell_quote_remote_path;
pub(crate) use ssh::{control_dir_for, shell_quote, void_not_found};

/// Prepended to remote SSH commands so `void` and user tools are discoverable.
pub const REMOTE_PATH_PREFIX: &str = "PATH=\"$HOME/bin:$HOME/.local/bin:$HOME/.cargo/bin:$PATH\"";
