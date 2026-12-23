use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::config::expand_tilde;
use crate::error::ConfigError;

use super::ssh::RemoteProxyTargets;

/// After a failed refresh, how long the stale copy is used without trying
/// again, so an unreachable server costs one connect timeout, not one per
/// command.
pub const FAILED_REFRESH_RETRY_SECS: u64 = 60;

/// How long resolved [`RemoteProxyTargets`] are trusted before re-checking.
pub const TARGETS_TTL_SECS: u64 = 24 * 3600;

/// State of the local cache of a remote store (`<cache>/.meta.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CacheMeta {
    pub config_fetched_at: u64,
    pub database_fetched_at: u64,
    /// Last failed config refresh (Unix seconds, `0` = none).
    #[serde(default)]
    pub config_failed_at: u64,
    /// Last failed database refresh (Unix seconds, `0` = none).
    #[serde(default)]
    pub database_failed_at: u64,
    /// Path on the server of the cached config; empty when not recorded.
    #[serde(default)]
    pub config_source: String,
    /// Store on the server the snapshot was taken from (`--store` can name
    /// another one); empty when not recorded.
    #[serde(default)]
    pub database_source: String,
    /// Last [`invalidate_cached_copies`] (Unix seconds, `0` = none).
    #[serde(default)]
    pub invalidated_at: u64,
    /// Remote `$HOME`, `void` and config path, resolved once.
    #[serde(default)]
    pub targets: Option<CachedTargets>,
}

/// [`RemoteProxyTargets`] with the time and input they were resolved for.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CachedTargets {
    /// `remote_config_path` as configured (before `~` expansion).
    pub for_config_path: String,
    pub fetched_at: u64,
    pub home: String,
    pub config_path: String,
    pub void_bin: String,
    pub void_version: Option<String>,
}

impl CachedTargets {
    pub fn new(for_config_path: &str, targets: &RemoteProxyTargets) -> Self {
        Self {
            for_config_path: for_config_path.to_string(),
            fetched_at: now_secs(),
            home: targets.home.clone(),
            config_path: targets.config_path.clone(),
            void_bin: targets.void_bin.clone(),
            void_version: targets.void_version.clone(),
        }
    }

    /// The targets, if resolved for `config_path` within [`TARGETS_TTL_SECS`].
    pub fn fresh_for(&self, config_path: &str) -> Option<RemoteProxyTargets> {
        (self.for_config_path == config_path && cache_is_fresh(self.fetched_at, TARGETS_TTL_SECS))
            .then(|| RemoteProxyTargets {
                home: self.home.clone(),
                config_path: self.config_path.clone(),
                void_bin: self.void_bin.clone(),
                void_version: self.void_version.clone(),
            })
    }
}

impl CacheMeta {
    pub fn load(cache_dir: &Path) -> Option<Self> {
        let path = cache_dir.join(".meta.json");
        let content = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&content).ok()
    }

    /// Write atomically (several `void` processes may update it).
    pub fn save(&self, cache_dir: &Path) -> Result<(), ConfigError> {
        let content = serde_json::to_string_pretty(self)?;
        crate::config::write_secure(&cache_dir.join(".meta.json"), content)?;
        Ok(())
    }

    /// Load, apply `change`, save.
    pub fn update(cache_dir: &Path, change: impl FnOnce(&mut Self)) -> Result<Self, ConfigError> {
        let mut meta = Self::load(cache_dir).unwrap_or_default();
        change(&mut meta);
        meta.save(cache_dir)?;
        Ok(meta)
    }

    /// The time to record for a copy whose download began at `started`: `0`,
    /// not fresh, when a proxied command ran since. It may miss its writes.
    fn fetched_since(&self, started: u64) -> u64 {
        if self.invalidated_at >= started {
            0
        } else {
            now_secs()
        }
    }

    /// The config at `source` was downloaded, from `started`.
    pub fn config_fetched(&mut self, source: &str, started: u64) {
        self.config_fetched_at = self.fetched_since(started);
        self.config_failed_at = 0;
        self.config_source = source.to_string();
    }

    /// A snapshot of the store `source` was downloaded, from `started`.
    pub fn database_fetched(&mut self, source: &str, started: u64) {
        self.database_fetched_at = self.fetched_since(started);
        self.database_failed_at = 0;
        self.database_source = source.to_string();
    }
}

/// Whether a copy recorded as coming from `recorded` is one of `source`.
pub fn is_copy_of(recorded: &str, source: &str) -> bool {
    recorded.is_empty() || recorded == source
}

/// Mark the cached config and database snapshot stale so the next local-cache
/// read re-fetches them from the remote host instead of waiting out the TTL.
///
/// Called after every proxied command: the remote run may have written to
/// the store (archive, mute, send…) or to the config (`config add`), and
/// serving the former copies would break read-after-write (`archive` then
/// `inbox` still listing the items). The files are kept so a failed refresh
/// can still fall back to them.
pub fn invalidate_cached_copies(cache_dir: &Path) -> Result<(), ConfigError> {
    let Some(mut meta) = CacheMeta::load(cache_dir) else {
        // No metadata yet: the next read already treats both as stale.
        return Ok(());
    };
    meta.invalidated_at = now_secs();
    meta.config_fetched_at = 0;
    meta.database_fetched_at = 0;
    // A write just went through, so the server is reachable: retry now.
    meta.config_failed_at = 0;
    meta.database_failed_at = 0;
    meta.save(cache_dir)
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

/// Whether something fetched at `fetched_at` is younger than `ttl_secs`.
///
/// A timestamp in the future (the clock was ahead when it was written and
/// has been corrected since) is never fresh: otherwise the copy would count
/// as fresh until the clock caught up.
pub fn cache_is_fresh(fetched_at: u64, ttl_secs: u64) -> bool {
    if ttl_secs == 0 {
        return false;
    }
    let now = now_secs();
    fetched_at <= now && now - fetched_at < ttl_secs
}

/// Whether a refresh failed less than [`FAILED_REFRESH_RETRY_SECS`] ago.
pub fn failed_recently(failed_at: u64) -> bool {
    failed_at != 0 && cache_is_fresh(failed_at, FAILED_REFRESH_RETRY_SECS)
}

pub fn default_cache_dir(host: &str) -> PathBuf {
    expand_tilde(&format!("~/.cache/void/remote/{host}"))
}
