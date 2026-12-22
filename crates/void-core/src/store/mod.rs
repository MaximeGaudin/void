mod proxy_files;
mod remote;
mod remote_hooks;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tracing::{debug, info, warn};

use crate::config::{default_config, expand_tilde, resolve_config_path, StoreMode, VoidConfig};
use crate::db::Database;
use crate::error::ConfigError;

pub use proxy_files::{is_stdout_path, plan_proxy_file_transfer};
pub use remote::{
    cache_is_fresh, default_cache_dir, fetch_remote_file, fetch_remote_files_if_present,
    invalidate_database_snapshot, now_secs, refresh_database_snapshot, CacheMeta,
    RemoteProxyTargets, SshTarget, REMOTE_PATH_PREFIX,
};

#[derive(Debug, Clone)]
pub struct ResolvedContext {
    mode: StoreMode,
    config: VoidConfig,
    client_config_path: PathBuf,
    store_override: Option<PathBuf>,
    remote: Option<RemoteHandle>,
}

#[derive(Debug, Clone)]
struct RemoteHandle {
    ssh: SshTarget,
    remote_config_path: String,
    cache_dir: PathBuf,
    meta: CacheMeta,
    proxy_writes: bool,
    /// Effective remote store directory (from remote config or override).
    remote_store_path: String,
    proxy_targets: Arc<Mutex<Option<RemoteProxyTargets>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshPolicy {
    UseCache,
    Force,
    /// Remote proxy commands: do not SCP/refresh cache (SSH proxy only).
    ProxyOnly,
}

impl ResolvedContext {
    pub fn load(
        config_path: Option<&Path>,
        store_override: Option<&str>,
        refresh: RefreshPolicy,
        force_local_store: bool,
    ) -> Result<Self, ConfigError> {
        let client_config_path = resolve_config_path(config_path);
        let store_override = store_override.map(expand_tilde);

        if !client_config_path.exists() {
            // Owner-only from the start: users paste tokens into this file.
            crate::config::write_secure(&client_config_path, default_config())?;
            info!(
                path = %client_config_path.display(),
                "created default config file"
            );
            eprintln!(
                "Created default config at {}\nEdit it to add your connections, then run `void sync --daemon`.",
                client_config_path.display()
            );
        }

        if force_local_store {
            let mut config = VoidConfig::load(&client_config_path)?;
            if let Some(path) = &store_override {
                config.store.path = path.to_string_lossy().into_owned();
            }
            config.store.mode = StoreMode::Local;
            config.store.remote = None;
            return Ok(Self {
                mode: StoreMode::Local,
                config,
                client_config_path,
                store_override,
                remote: None,
            });
        }

        let client_content = std::fs::read_to_string(&client_config_path)?;
        let client_profile = VoidConfig::parse(&client_content)?;

        match client_profile.store.mode {
            StoreMode::Local => {
                let mut config = VoidConfig::load(&client_config_path)?;
                if let Some(path) = &store_override {
                    config.store.path = path.to_string_lossy().into_owned();
                }
                Ok(Self {
                    mode: StoreMode::Local,
                    config,
                    client_config_path,
                    store_override,
                    remote: None,
                })
            }
            StoreMode::Remote => {
                let remote_settings = client_profile.remote()?;
                let ssh = build_ssh_target(remote_settings);
                let cache_dir = remote_settings
                    .cache
                    .path
                    .as_ref()
                    .map(|p| expand_tilde(p))
                    .unwrap_or_else(|| default_cache_dir(&remote_settings.host));

                let proxy_only = refresh == RefreshPolicy::ProxyOnly;
                let force = refresh == RefreshPolicy::Force;
                let meta = CacheMeta::load(&cache_dir).unwrap_or(CacheMeta {
                    config_fetched_at: 0,
                    database_fetched_at: 0,
                });

                let cached_config_path = cache_dir.join("config.toml");
                let mut meta = meta;
                if !proxy_only
                    && (force
                        || !cache_is_fresh(
                            meta.config_fetched_at,
                            remote_settings.cache.config_ttl_secs,
                        ))
                {
                    match refresh_remote_config(
                        &ssh,
                        &remote_settings.remote_config_path,
                        &cache_dir,
                    ) {
                        Ok(()) => {
                            meta.config_fetched_at = now_secs();
                            meta.save(&cache_dir)?;
                            info!(cache = %cache_dir.display(), "refreshed remote config cache");
                        }
                        Err(e) if cached_config_path.exists() => {
                            warn!(
                                cache = %cache_dir.display(),
                                error = %e,
                                "remote config refresh failed; using stale cache"
                            );
                        }
                        Err(e) => return Err(e),
                    }
                }

                let mut config = if cached_config_path.exists() {
                    let remote_content = std::fs::read_to_string(&cached_config_path)?;
                    VoidConfig::parse(&remote_content)?
                } else if proxy_only {
                    VoidConfig::default()
                } else {
                    return Err(ConfigError::Other(format!(
                        "remote config cache missing at {} — run `void remote refresh` or check SSH",
                        cached_config_path.display()
                    )));
                };

                let remote_store_path = store_override
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .or_else(|| remote_settings.remote_store_path.clone())
                    .or_else(|| {
                        if config.store.path.is_empty() {
                            None
                        } else {
                            Some(config.store.path.clone())
                        }
                    })
                    .unwrap_or_else(|| "~/.local/share/void".to_string());
                config.store.path = remote_store_path.clone();
                config.store.mode = StoreMode::Local;
                config.store.remote = None;

                if !proxy_only
                    && (force
                        || !cache_is_fresh(
                            meta.database_fetched_at,
                            remote_settings.cache.database_ttl_secs,
                        ))
                {
                    match refresh_remote_database(&ssh, &remote_store_path, &cache_dir) {
                        Ok(()) => {
                            meta.database_fetched_at = now_secs();
                            meta.save(&cache_dir)?;
                            debug!(
                                cache = %cache_dir.display(),
                                "refreshed remote database snapshot"
                            );
                        }
                        Err(e) if cache_dir.join("void.db").exists() => {
                            warn!(
                                cache = %cache_dir.display(),
                                error = %e,
                                "remote database refresh failed; using stale snapshot"
                            );
                        }
                        Err(e) => return Err(e),
                    }
                }

                let remote = RemoteHandle {
                    ssh,
                    remote_config_path: remote_settings.remote_config_path.clone(),
                    cache_dir,
                    meta,
                    proxy_writes: remote_settings.proxy_writes,
                    remote_store_path,
                    proxy_targets: Arc::new(Mutex::new(None)),
                };

                Ok(Self {
                    mode: StoreMode::Remote,
                    config,
                    client_config_path,
                    store_override,
                    remote: Some(remote),
                })
            }
        }
    }

    pub fn mode(&self) -> StoreMode {
        self.mode
    }

    pub fn is_remote(&self) -> bool {
        self.mode == StoreMode::Remote
    }

    pub fn config(&self) -> &VoidConfig {
        &self.config
    }

    pub fn client_config_path(&self) -> &Path {
        &self.client_config_path
    }

    pub fn store_path(&self) -> PathBuf {
        if self.is_remote() {
            self.remote
                .as_ref()
                .map(|r| r.cache_dir.clone())
                .unwrap_or_else(|| self.config.store_path())
        } else {
            self.config.store_path()
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.store_path().join("void.db")
    }

    pub fn open_database(&self) -> Result<Database, crate::error::DbError> {
        if self.is_remote() {
            Database::open_readonly(&self.db_path())
        } else {
            Database::open(&self.db_path())
        }
    }

    pub fn open_database_writable(&self) -> Result<Database, crate::error::DbError> {
        if self.is_remote() {
            Err(crate::error::DbError::Other(
                "cannot open remote database for writing locally; writes are proxied to the remote host"
                    .into(),
            ))
        } else {
            Database::open(&self.db_path())
        }
    }

    pub fn refresh_cache(&mut self) -> Result<(), ConfigError> {
        let store_override = self
            .store_override
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned());
        *self = Self::load(
            Some(&self.client_config_path),
            store_override.as_deref(),
            RefreshPolicy::Force,
            false,
        )?;
        Ok(())
    }

    pub fn remote_status(&self) -> Result<serde_json::Value, ConfigError> {
        let remote = self.remote.as_ref().ok_or_else(|| {
            ConfigError::Remote("remote status requires store.mode = \"remote\"".into())
        })?;

        let ssh_check = remote
            .ssh
            .run_remote("echo void-remote-ok")
            .map(|output| output.status.success())
            .unwrap_or(false);

        let daemon_running = remote_daemon_running(&remote.ssh, &remote.remote_store_path);
        let remote_version = ssh_check
            .then(|| remote_void_version(&remote.ssh))
            .flatten();

        Ok(serde_json::json!({
            "mode": "remote",
            "host": remote.ssh.host,
            "user": remote.ssh.user,
            "remote_config_path": remote.remote_config_path,
            "remote_store_path": remote.remote_store_path,
            "cache_dir": remote.cache_dir,
            "config_age_secs": now_secs().saturating_sub(remote.meta.config_fetched_at),
            "database_age_secs": now_secs().saturating_sub(remote.meta.database_fetched_at),
            "ssh_reachable": ssh_check,
            "remote_daemon_running": daemon_running,
            "proxy_writes": remote.proxy_writes,
            "local_version": normalize_void_version(env!("CARGO_PKG_VERSION")),
            "remote_version": remote_version,
        }))
    }

    /// Run `void update --yes` on the remote host over SSH, streaming its
    /// output back. Unlike `proxy_command`, this never stages/uploads files:
    /// an update replaces the binary itself, not the store. Always passes
    /// `--yes`: the SSH exec has no attached TTY, so an interactive
    /// confirmation prompt on the remote side can't be answered.
    pub fn run_remote_update(&self) -> Result<i32, ConfigError> {
        let remote = self.remote.as_ref().ok_or_else(|| {
            ConfigError::Remote("remote update requires store.mode = \"remote\"".into())
        })?;
        if !remote.proxy_writes {
            return Err(ConfigError::Remote(
                "remote write proxy is disabled (store.remote.proxy_writes = false)".into(),
            ));
        }

        let targets = remote
            .ssh
            .resolve_proxy_targets(&remote.remote_config_path)?;
        let parts = [
            targets.void_bin.clone(),
            "update".to_string(),
            "--yes".to_string(),
        ];
        let escaped = parts
            .iter()
            .map(|part| shell_escape(part))
            .collect::<Vec<_>>()
            .join(" ");
        let remote_command = format!("{REMOTE_PATH_PREFIX} {escaped}");
        let io = ProxyStdio::inherit();
        let status =
            remote
                .ssh
                .run_remote_with_stdio(&remote_command, io.stdin, io.stdout, io.stderr)?;
        Ok(status.code().unwrap_or(1))
    }

    /// Run `void <args>` on the remote host and return its exit code.
    ///
    /// Local `--file`/`--prompt-file` paths are uploaded first and download
    /// `--out` paths are staged and pulled back (see
    /// [`plan_proxy_file_transfer`]). The command's stdin, stdout and stderr
    /// are the caller's own, streamed live and binary-safe, so `--out -`
    /// downloads and `--prompt-file -` work and long commands show progress.
    pub fn proxy_command(&self, args: &[String]) -> Result<i32, ConfigError> {
        self.proxy_command_with(args, ProxyStdio::inherit())
    }

    fn proxy_command_with(&self, args: &[String], io: ProxyStdio) -> Result<i32, ConfigError> {
        let remote = self.remote.as_ref().ok_or_else(|| {
            ConfigError::Remote("cannot proxy commands in local store mode".into())
        })?;
        if !remote.proxy_writes {
            return Err(ConfigError::Remote(
                "remote write proxy is disabled (store.remote.proxy_writes = false)".into(),
            ));
        }

        let mut transfer = proxy_files::plan_proxy_file_transfer(&remote.remote_store_path, args)?;
        proxy_files::resolve_staged_paths_for_remote(&remote.ssh, &mut transfer)?;
        proxy_files::execute_proxy_uploads(&remote.ssh, &transfer.uploads)?;
        if transfer.uploads.is_empty() && transfer.download.is_some() {
            proxy_files::ensure_remote_staging(&remote.ssh, &remote.remote_store_path)?;
        }

        let targets = remote.cached_proxy_targets()?;

        if let Some(warning) =
            version_skew_message(targets.void_version.as_deref(), env!("CARGO_PKG_VERSION"))
        {
            eprintln!("{warning}");
        }

        let store_path = remote.ssh.resolve_path_on_host(&remote.remote_store_path)?;

        let mut parts = vec![targets.void_bin.clone(), "--config".to_string()];
        parts.push(targets.config_path.clone());
        parts.push("--local-store".to_string());
        parts.push("--store".to_string());
        parts.push(store_path);
        parts.extend(transfer.args.iter().cloned());

        let escaped = parts
            .iter()
            .map(|part| shell_escape(part))
            .collect::<Vec<_>>()
            .join(" ");
        let remote_command = format!("{REMOTE_PATH_PREFIX} {escaped}");
        let status =
            remote
                .ssh
                .run_remote_with_stdio(&remote_command, io.stdin, io.stdout, io.stderr)?;
        // The remote run may have written to the store, even on a non-zero
        // exit (partial batch). Drop the snapshot's freshness so the next
        // local read (`inbox`, `messages`…) sees the write.
        if let Err(e) = invalidate_database_snapshot(&remote.cache_dir) {
            warn!(
                cache = %remote.cache_dir.display(),
                error = %e,
                "failed to invalidate remote database snapshot after proxied command"
            );
        }
        let exit_code = status.code().unwrap_or(1);

        let mut cleanup_paths: Vec<String> = transfer
            .uploads
            .iter()
            .map(|upload| upload.remote_path.clone())
            .collect();
        if let Some(download) = &transfer.download {
            cleanup_paths.push(download.remote_path.clone());
        }

        let result = if exit_code == 0 {
            if let Some(download) = &transfer.download {
                proxy_files::execute_proxy_download(&remote.ssh, download)
                    .map(|()| exit_code)
                    .map_err(|e| match proxy_files::download_failure_hint(args) {
                        Some(hint) => ConfigError::Remote(format!("{e} ({hint})")),
                        None => e,
                    })
            } else {
                Ok(exit_code)
            }
        } else {
            Ok(exit_code)
        };

        let cleanup_dirs: Vec<String> = transfer
            .uploads
            .iter()
            .map(|upload| upload.remote_dir().to_string())
            .collect();
        proxy_files::cleanup_remote_staging(&remote.ssh, &cleanup_paths, &cleanup_dirs);
        result
    }

    pub fn ensure_local_sync_allowed(&self) -> Result<(), ConfigError> {
        if self.is_remote() {
            Err(ConfigError::Remote(
                "sync runs on the remote host when store.mode = \"remote\". \
                 Use `ssh <host> void sync --daemon` on the server, or `void remote status`."
                    .into(),
            ))
        } else {
            Ok(())
        }
    }

    pub fn ensure_local_setup_allowed(&self) -> Result<(), ConfigError> {
        if self.is_remote() {
            Err(ConfigError::Remote(
                "setup must run on the remote host when store.mode = \"remote\" \
                 (connections and credentials live in the remote config)."
                    .into(),
            ))
        } else {
            Ok(())
        }
    }
}

impl RemoteHandle {
    /// Resolve (once per process) the remote config path and `void` binary.
    fn cached_proxy_targets(&self) -> Result<RemoteProxyTargets, ConfigError> {
        let mut cache = self
            .proxy_targets
            .lock()
            .map_err(|e| ConfigError::Remote(format!("proxy cache lock poisoned: {e}")))?;
        if let Some(targets) = cache.as_ref() {
            return Ok(targets.clone());
        }
        let targets = self.ssh.resolve_proxy_targets(&self.remote_config_path)?;
        *cache = Some(targets.clone());
        Ok(targets)
    }
}

fn build_ssh_target(remote: &crate::config::RemoteStoreConfig) -> SshTarget {
    SshTarget {
        host: remote.host.clone(),
        user: remote.user.clone(),
        port: remote.ssh.port,
        identity_file: remote.ssh.identity_file.as_ref().map(|p| expand_tilde(p)),
    }
}

fn refresh_remote_config(
    ssh: &SshTarget,
    remote_config_path: &str,
    cache_dir: &Path,
) -> Result<(), ConfigError> {
    std::fs::create_dir_all(cache_dir)?;
    let local_path = cache_dir.join("config.toml");
    fetch_remote_file(ssh, remote_config_path, &local_path)?;
    Ok(())
}

fn refresh_remote_database(
    ssh: &SshTarget,
    remote_store_path: &str,
    cache_dir: &Path,
) -> Result<(), ConfigError> {
    refresh_database_snapshot(ssh, remote_store_path, cache_dir)
}

fn remote_daemon_running(ssh: &SshTarget, remote_store_path: &str) -> bool {
    let lock_path = format!("{remote_store_path}/LOCK");
    let quoted = shell_escape_remote_path(&lock_path);
    let cmd = format!("test -f {quoted} && echo running || echo stopped");
    ssh.run_remote(&cmd)
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|s| s.trim() == "running")
        .unwrap_or(false)
}

fn remote_void_version(ssh: &SshTarget) -> Option<String> {
    let output = ssh
        .run_remote(&format!(
            "{REMOTE_PATH_PREFIX}; void --version 2>/dev/null | head -n1"
        ))
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8(output.stdout).ok()?;
    let version = normalize_void_version(&raw);
    (!version.is_empty()).then(|| version.to_string())
}

/// Reduce `void --version` output to a bare version string.
///
/// Accepts `void 0.11.1`, `0.11.1`, and trailing build metadata
/// (`void 0.11.1 (abc1234)`), so comparisons never trip on formatting.
fn normalize_void_version(raw: &str) -> &str {
    let raw = raw.trim();
    let rest = raw.strip_prefix("void ").unwrap_or(raw);
    rest.split_whitespace().next().unwrap_or("")
}

/// Warning to emit when the remote `void` differs from the local one, if any.
fn version_skew_message(remote_version: Option<&str>, local_version: &str) -> Option<String> {
    let remote = normalize_void_version(remote_version?);
    let local = normalize_void_version(local_version);
    if remote.is_empty() || remote == local {
        return None;
    }
    Some(format!(
        "warning: remote void is {remote}, local is {local}. \
         Update the server binary or proxied flags may fail with confusing clap errors."
    ))
}

fn shell_escape(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_string();
    }
    if arg
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '@'))
    {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

/// Quote a remote path for the login shell while preserving a leading `~/` so
/// the remote `$HOME` still expands. The remainder is escaped, closing the
/// injection gap where a config-sourced tilde path was passed unquoted.
fn shell_escape_remote_path(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        format!("~/{}", shell_escape(rest))
    } else if path == "~" {
        "~".to_string()
    } else {
        shell_escape(path)
    }
}

/// Standard streams of a proxied command (the caller's own, or files in tests).
struct ProxyStdio {
    stdin: std::process::Stdio,
    stdout: std::process::Stdio,
    stderr: std::process::Stdio,
}

impl ProxyStdio {
    fn inherit() -> Self {
        Self {
            stdin: std::process::Stdio::inherit(),
            stdout: std::process::Stdio::inherit(),
            stderr: std::process::Stdio::inherit(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn default_config_is_created_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cfg").join("config.toml");
        let store = dir.path().join("store");
        ResolvedContext::load(
            Some(&path),
            Some(store.to_str().unwrap()),
            RefreshPolicy::UseCache,
            false,
        )
        .unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700);
    }

    #[test]
    fn shell_escape_safe_strings() {
        assert_eq!(shell_escape("hello"), "hello");
        assert_eq!(shell_escape("hello world"), "'hello world'");
    }

    #[test]
    fn shell_escape_absolute_paths() {
        let path = "/Users/me/.config/void/config.toml";
        assert_eq!(shell_escape(path), path);
        let bin = "/Users/me/bin/void";
        assert_eq!(shell_escape(bin), bin);
    }

    #[test]
    fn normalize_void_version_strips_prefix() {
        assert_eq!(normalize_void_version("void 0.11.1"), "0.11.1");
        assert_eq!(normalize_void_version("0.11.1"), "0.11.1");
        assert_eq!(normalize_void_version("  void 0.10.3  "), "0.10.3");
        assert_eq!(normalize_void_version("void 0.11.1 (abc1234)"), "0.11.1");
        assert_eq!(normalize_void_version("   "), "");
    }

    #[test]
    fn version_skew_message_only_on_mismatch() {
        assert_eq!(version_skew_message(None, "0.11.1"), None);
        assert_eq!(version_skew_message(Some("void 0.11.1"), "0.11.1"), None);
        assert_eq!(version_skew_message(Some(""), "0.11.1"), None);
        let warning = version_skew_message(Some("void 0.10.3"), "0.11.1").expect("skew warning");
        assert!(warning.contains("remote void is 0.10.3"));
        assert!(warning.contains("local is 0.11.1"));
    }
}
