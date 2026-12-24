use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::ConfigError;

use std::collections::BTreeMap;

use super::connection::{settings_set_opt_string, settings_str, ConnectionConfig};
use super::edit::{apply_diff, normalize_legacy, ConfigLock};
use super::paths::expand_tilde;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VoidConfig {
    #[serde(default)]
    pub store: StoreConfig,
    #[serde(default)]
    pub sync: SyncConfig,
    /// Guardrails for agents spawned by hooks (`[hooks]`).
    #[serde(default, skip_serializing_if = "HooksConfig::is_default")]
    pub hooks: HooksConfig,
    /// Guardrails for the MCP server (`[mcp]`).
    #[serde(default, skip_serializing_if = "McpConfig::is_default")]
    pub mcp: McpConfig,
    #[serde(default)]
    pub connections: Vec<ConnectionConfig>,
    /// The configuration as last read from disk, so [`VoidConfig::save`]
    /// writes only what the caller changed. Internal: leave it at
    /// `Default::default()` when building a config by hand.
    #[serde(skip)]
    #[doc(hidden)]
    pub loaded_from: LoadedSnapshot,
}

/// Serialized form of a [`VoidConfig`] as it was read from disk (opaque).
///
/// Its `Debug` output is empty on purpose: the snapshot holds tokens.
#[derive(Clone, Default)]
pub struct LoadedSnapshot(Option<std::sync::Arc<toml::Table>>);

impl std::fmt::Debug for LoadedSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LoadedSnapshot")
    }
}

/// `[hooks]`: what an agent spawned by a hook may do.
///
/// Hook agents read untrusted inbound messages, so a prompt injection could
/// make them send data to an attacker. Sending (`void send` / `reply` /
/// `forward`, Slack schedule and edit) is refused for them unless
/// `allow_send = true`, here or in the hook.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HooksConfig {
    /// `true` lets every hook's agent send, reply and forward; `false`
    /// forbids it to all of them. Absent, only hooks whose own `[permissions]`
    /// allow it, to the recipients they list, may send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_send: Option<bool>,
    /// When `allow_send = true` and non-empty, hook agents may only send to
    /// these recipients or conversations (email, phone, channel, conversation
    /// id). Empty means any recipient.
    #[serde(default)]
    pub allowed_recipients: Vec<String>,
    /// Drop the prompt and raw output of hook runs older than this many days,
    /// and keep their summary and actions [`Self::RUN_RETENTION_FACTOR`]
    /// times longer. `0`, the default: whole runs are deleted after `[sync]
    /// retention_days`.
    #[serde(default)]
    pub log_retention_days: u64,
}

impl HooksConfig {
    const RUN_RETENTION_FACTOR: u64 = 4;

    /// Days the outputs of hook runs are kept, and days the runs are; `None`
    /// for ever. `message_days` is `[sync] retention_days`.
    pub fn log_retention(&self, message_days: u64) -> Option<(u64, u64)> {
        match (self.log_retention_days, message_days) {
            (0, 0) => None,
            (0, days) => Some((days, days)),
            (days, _) => Some((days, days.saturating_mul(Self::RUN_RETENTION_FACTOR))),
        }
    }

    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// `[mcp]`: guardrails for the MCP server's write tools.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpConfig {
    /// When non-empty, MCP `send` / `reply` / `forward` (and `run` for those
    /// subcommands) may only target these recipients or conversations. Empty
    /// (the default) allows any recipient.
    #[serde(default)]
    pub allowed_recipients: Vec<String>,
}

impl McpConfig {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum StoreMode {
    #[default]
    Local,
    Remote,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoreConfig {
    #[serde(default = "default_store_path")]
    pub path: String,
    #[serde(default)]
    pub mode: StoreMode,
    #[serde(default)]
    pub remote: Option<RemoteStoreConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteStoreConfig {
    pub host: String,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default = "default_remote_config_path")]
    pub remote_config_path: String,
    /// Override store path on the remote host. When unset, uses `[store].path` from the remote config.
    #[serde(default)]
    pub remote_store_path: Option<String>,
    #[serde(default = "default_true")]
    pub proxy_writes: bool,
    #[serde(default)]
    pub ssh: RemoteSshConfig,
    #[serde(default)]
    pub cache: RemoteCacheConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteSshConfig {
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    #[serde(default)]
    pub identity_file: Option<String>,
}

impl Default for RemoteSshConfig {
    fn default() -> Self {
        Self {
            port: default_ssh_port(),
            identity_file: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteCacheConfig {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default = "default_config_ttl")]
    pub config_ttl_secs: u64,
    #[serde(default = "default_database_ttl")]
    pub database_ttl_secs: u64,
}

impl Default for RemoteCacheConfig {
    fn default() -> Self {
        Self {
            path: None,
            config_ttl_secs: default_config_ttl(),
            database_ttl_secs: default_database_ttl(),
        }
    }
}

fn default_remote_config_path() -> String {
    "~/.config/void/config.toml".to_string()
}

fn default_ssh_port() -> u16 {
    22
}

fn default_config_ttl() -> u64 {
    300
}

fn default_database_ttl() -> u64 {
    30
}

fn default_true() -> bool {
    true
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            path: default_store_path(),
            mode: StoreMode::Local,
            remote: None,
        }
    }
}

// Remove duplicate Default impl - there was one before for StoreConfig

fn default_store_path() -> String {
    #[cfg(windows)]
    {
        super::paths::preferred_store_dir()
            .to_string_lossy()
            .to_string()
    }
    #[cfg(not(windows))]
    {
        "~/.local/share/void".to_string()
    }
}

/// `[sync]`: poll intervals, retention and backfill windows.
///
/// Read leniently through the accessors below (a bad value falls back to the
/// default); [`super::check_config`] reports every unknown key, wrong type and
/// out-of-range value. Keys are kept sorted so the table serialises the same
/// way every time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncConfig {
    #[serde(flatten)]
    values: BTreeMap<String, toml::Value>,
}

/// Default `[sync]` values, written into a new `config.toml` and used when
/// a key is absent.
pub const SYNC_DEFAULTS: &[(&str, u64)] = &[
    ("gmail_poll_interval_secs", 30),
    ("calendar_poll_interval_secs", 60),
    ("hackernews_poll_interval_secs", 3600),
    ("googlenews_poll_interval_secs", 3600),
    ("reddit_poll_interval_secs", 3600),
    ("linkedin_poll_interval_secs", 30 * 60),
    ("linkedin_backfill_days", 15),
    ("linkedin_full_comment_walk_hours", 6),
    ("github_poll_interval_secs", 120),
    ("retention_days", 15),
    ("scheduled_max_late_minutes", 60),
];

fn sync_default(key: &str) -> u64 {
    SYNC_DEFAULTS
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, v)| *v)
        .unwrap_or_default()
}

impl Default for SyncConfig {
    fn default() -> Self {
        let values = SYNC_DEFAULTS
            .iter()
            .map(|(key, value)| (key.to_string(), toml::Value::Integer(*value as i64)))
            .collect();
        Self { values }
    }
}

impl SyncConfig {
    /// `<connector_id>_poll_interval_secs`, else `default`.
    ///
    /// Never below [`crate::poll::MIN_POLL_INTERVAL`] (10 s): `0` would panic
    /// `tokio::time::interval`, and `1` would hammer the API. A value that is
    /// not a non-negative integer falls back to `default` (and is reported by
    /// [`super::check_config`]).
    pub fn poll_interval_secs(&self, connector_id: &str, default: u64) -> u64 {
        let key = format!("{connector_id}_poll_interval_secs");
        let secs = self
            .values
            .get(&key)
            .and_then(|v| v.as_integer())
            .and_then(|i| u64::try_from(i).ok())
            .unwrap_or(default);
        let min = crate::poll::MIN_POLL_INTERVAL.as_secs();
        if secs < min {
            tracing::warn!(
                key = %key,
                configured = secs,
                used = min,
                "poll interval below the minimum, using the minimum"
            );
        }
        secs.max(min)
    }

    /// Days of LinkedIn history fetched on the first sync, or once raised
    /// (default 15).
    pub fn linkedin_backfill_days(&self) -> u64 {
        self.u64_or_default("linkedin_backfill_days")
    }

    /// Hours after which every LinkedIn post's comments are walked again even
    /// when its `comment_counter` did not change (default 6). Between two full
    /// walks a post whose counter is unchanged is skipped. `0` walks every
    /// post on every poll.
    pub fn linkedin_full_comment_walk_hours(&self) -> u64 {
        self.u64_or_default("linkedin_full_comment_walk_hours")
    }

    /// Delete stored messages older than this many days. `0` keeps everything.
    ///
    /// Missing key uses the default (15). Saved messages (`is_saved`) are kept.
    pub fn retention_days(&self) -> u64 {
        self.u64_or_default("retention_days")
    }

    /// How late a scheduled message may still leave, in minutes (default 60):
    /// after that, void does not send it and says so.
    pub fn scheduled_max_late_minutes(&self) -> u64 {
        self.u64_or_default("scheduled_max_late_minutes")
    }

    fn u64_or_default(&self, key: &str) -> u64 {
        self.values
            .get(key)
            .and_then(|v| v.as_integer())
            .and_then(|i| u64::try_from(i).ok())
            .unwrap_or_else(|| sync_default(key))
    }

    pub fn iter_values(&self) -> impl Iterator<Item = (&String, &toml::Value)> {
        self.values.iter()
    }
}

impl VoidConfig {
    /// Parse config from a string without writing migrations or sidecar changes.
    pub fn parse(content: &str) -> Result<Self, ConfigError> {
        let normalized = if content.contains("[[accounts]]") {
            content.replace("[[accounts]]", "[[connections]]")
        } else {
            content.to_string()
        };
        Ok(toml::from_str(&normalized)?)
    }

    /// Read `path`. Two one-off migrations write the file back (under the
    /// config lock, preserving its formatting): the legacy `[[accounts]]`
    /// array is renamed to `[[connections]]`, and Slack refresh tokens kept in
    /// sidecar files in the store are moved into the config.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let content = std::fs::read_to_string(path)?;
        let content = if content.contains("[[accounts]]") {
            let _lock = ConfigLock::acquire(path)?;
            let fresh = std::fs::read_to_string(path)?;
            let migrated = normalize_legacy(&fresh).into_owned();
            if migrated != fresh {
                super::write_secure(path, &migrated)?;
            }
            migrated
        } else {
            content
        };
        let mut config: Self = toml::from_str(&content)?;
        config.loaded_from = config.snapshot()?;
        if config.migrate_slack_sidecar_tokens() {
            config.save(path)?;
            config.loaded_from = config.snapshot()?;
        }
        Ok(config)
    }

    pub fn load_or_default(path: &Path) -> Self {
        Self::load(path).unwrap_or_default()
    }

    /// Write this configuration to `path`, keeping the file's comments, key
    /// order and unknown sections.
    ///
    /// Only the differences between this value and the configuration it was
    /// loaded from are applied to the file as it is on disk now, under an
    /// advisory lock (`<path>.lock`), so a change another process made in
    /// the meantime is not reverted. A config that was not loaded from disk
    /// is compared with the file's current content instead. The file is
    /// written owner-only (it holds tokens).
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        let _lock = ConfigLock::acquire(path)?;
        self.write_locked(path)
    }

    /// Load `path` under the config lock, let `edit` change it, and write
    /// the change back (formatting preserved, see [`VoidConfig::save`]).
    ///
    /// This is the race-free way to change one setting: no other writer can
    /// run between the read and the write. A missing file starts from the
    /// default configuration.
    pub fn update<R>(
        path: &Path,
        edit: impl FnOnce(&mut VoidConfig) -> Result<R, ConfigError>,
    ) -> Result<R, ConfigError> {
        let _lock = ConfigLock::acquire(path)?;
        let mut config = match std::fs::read_to_string(path) {
            Ok(content) => toml::from_str(&normalize_legacy(&content))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(e.into()),
        };
        config.loaded_from = config.snapshot()?;
        let result = edit(&mut config)?;
        config.write_locked(path)?;
        Ok(result)
    }

    /// Replace the text of `path`, which was `original` when a person started
    /// to edit it, with their `edited` text. What another process changed in
    /// the file meanwhile (the daemon stores a rotated Slack token) is kept.
    pub fn replace_edited(path: &Path, original: &str, edited: &str) -> Result<Self, ConfigError> {
        let _lock = ConfigLock::acquire(path)?;
        let current = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e.into()),
        };
        let text = if current == original {
            edited.to_string()
        } else {
            let (mut before, mut now) = (Self::parse(original)?, Self::parse(&current)?);
            let kept = Self::parse(edited)?;
            // A connection the person removed does not come back.
            before.connections.retain(|c| {
                let removed = kept.find_connection(&c.id).is_none();
                if removed {
                    now.connections.retain(|n| n.id != c.id);
                }
                !removed
            });
            let (before, now) = (
                toml::Table::try_from(&before)?,
                toml::Table::try_from(&now)?,
            );
            apply_diff(&normalize_legacy(edited), &before, &now)?
        };
        let mut config = Self::parse(&text)?;
        config.loaded_from = config.snapshot()?;
        super::write_secure(path, text)?;
        Ok(config)
    }

    fn snapshot(&self) -> Result<LoadedSnapshot, ConfigError> {
        Ok(LoadedSnapshot(Some(std::sync::Arc::new(
            toml::Table::try_from(self)?,
        ))))
    }

    /// Apply `loaded_from -> self` to the file on disk. Caller holds the lock.
    fn write_locked(&self, path: &Path) -> Result<(), ConfigError> {
        let current = match std::fs::read_to_string(path) {
            Ok(content) => normalize_legacy(&content).into_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e.into()),
        };
        let base = match &self.loaded_from.0 {
            Some(base) => (**base).clone(),
            // Not loaded from disk: diff against what the file holds now. A
            // file that does not parse is an error, never overwritten.
            None if current.trim().is_empty() => toml::Table::new(),
            None => toml::Table::try_from(&toml::from_str::<VoidConfig>(&current)?)?,
        };
        let new = toml::Table::try_from(self)?;
        let text = apply_diff(&current, &base, &new)?;
        // Holds plaintext Slack/LinkedIn/Telegram secrets — keep it owner-only.
        super::write_secure(path, text)?;
        Ok(())
    }

    pub fn store_path(&self) -> PathBuf {
        expand_tilde(&self.store.path)
    }

    pub fn db_path(&self) -> PathBuf {
        self.store_path().join("void.db")
    }

    pub fn is_remote(&self) -> bool {
        self.store.mode == StoreMode::Remote
    }

    /// True when this file is a Mac-style remote client profile, not a full server config.
    pub fn is_remote_client_profile(&self) -> bool {
        self.store.mode == StoreMode::Remote
            && self.connections.is_empty()
            && self.store.remote.is_some()
    }

    pub fn remote(&self) -> Result<&RemoteStoreConfig, ConfigError> {
        match (&self.store.mode, &self.store.remote) {
            (StoreMode::Remote, Some(remote)) => Ok(remote),
            (StoreMode::Remote, None) => Err(ConfigError::Remote(
                "store.mode is \"remote\" but [store.remote] is missing".into(),
            )),
            _ => Err(ConfigError::Remote("store is not in remote mode".into())),
        }
    }

    pub fn find_connection(&self, connection_id: &str) -> Option<&ConnectionConfig> {
        self.connections.iter().find(|a| a.id == connection_id)
    }

    /// Import Slack config refresh tokens from legacy sidecar files in the store.
    /// Returns `true` if any connection was updated.
    fn migrate_slack_sidecar_tokens(&mut self) -> bool {
        let store_path = self.store_path();
        let mut migrated = false;
        for conn in &mut self.connections {
            if conn.connector_type.as_str() != "slack" {
                continue;
            }
            if settings_str(&conn.settings, "config_refresh_token").is_some() {
                continue;
            }
            let sidecar = store_path.join(format!("slack-config-token-{}.json", conn.id));
            if let Ok(content) = std::fs::read_to_string(&sidecar) {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) {
                    if let Some(token) = value.get("refresh_token").and_then(|v| v.as_str()) {
                        settings_set_opt_string(
                            &mut conn.settings,
                            "config_refresh_token",
                            Some(token.to_string()),
                        );
                        migrated = true;
                    }
                }
                let _ = std::fs::remove_file(&sidecar);
            }
        }
        migrated
    }

    pub fn set_slack_config_refresh_token(
        &mut self,
        connection_id: &str,
        token: Option<String>,
    ) -> bool {
        let Some(conn) = self.connections.iter_mut().find(|c| c.id == connection_id) else {
            return false;
        };
        if conn.connector_type.as_str() != "slack" {
            return false;
        }
        if token.is_none() {
            conn.settings.remove("config_refresh_token");
        } else {
            settings_set_opt_string(&mut conn.settings, "config_refresh_token", token);
        }
        true
    }

    pub fn add_ignore_conversation(&mut self, connection_id: &str, entry: String) -> bool {
        let Some(conn) = self.connections.iter_mut().find(|c| c.id == connection_id) else {
            return false;
        };
        if conn
            .ignore_conversations
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&entry))
        {
            return false;
        }
        conn.ignore_conversations.push(entry);
        true
    }

    pub fn remove_ignore_conversation(
        &mut self,
        connection_id: &str,
        external_id: &str,
        name: Option<&str>,
    ) -> bool {
        let Some(conn) = self.connections.iter_mut().find(|c| c.id == connection_id) else {
            return false;
        };
        let before = conn.ignore_conversations.len();
        conn.ignore_conversations.retain(|entry| {
            let entry_lower = entry.to_lowercase();
            if entry_lower == external_id.to_lowercase() {
                return false;
            }
            if let Some(name) = name {
                if entry_lower == name.to_lowercase() {
                    return false;
                }
            }
            true
        });
        conn.ignore_conversations.len() < before
    }
}
