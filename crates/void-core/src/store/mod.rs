mod proxy_files;
mod remote;
mod remote_hooks;
mod stdin_frames;

use std::path::{Path, PathBuf};

use tracing::{debug, info, warn};

use crate::config::{default_config, expand_tilde, resolve_config_path, StoreMode, VoidConfig};
use crate::db::Database;
use crate::error::ConfigError;

pub use proxy_files::{is_staged_download, is_stdout_path, plan_proxy_file_transfer};
pub use remote::{
    cache_is_fresh, default_cache_dir, expand_remote_home, failed_recently,
    invalidate_cached_copies, now_secs, refresh_database_snapshot, CacheMeta, CachedTargets,
    RemoteProxyTargets, SshTarget, COMMAND_NOT_FOUND, FAILED_REFRESH_RETRY_SECS,
    REMOTE_PATH_PREFIX, SSH_CONNECT_TIMEOUT_SECS, TARGETS_TTL_SECS,
};

pub use stdin_frames::{FrameReader, STDIN_FRAMED_FLAG};

use remote::{shell_quote, void_not_found};

#[derive(Debug, Clone)]
pub struct ResolvedContext {
    mode: StoreMode,
    config: VoidConfig,
    client_config_path: PathBuf,
    store_override: Option<PathBuf>,
    remote: Option<RemoteHandle>,
    /// Connections every database opened here is restricted to.
    scope: Option<Vec<String>>,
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
                "{}",
                created_config_notice(&client_config_path, config_path.is_some())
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
                scope: None,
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
                    scope: None,
                })
            }
            StoreMode::Remote => {
                let remote_settings = client_profile.remote()?;
                let cache_dir = remote_settings
                    .cache
                    .path
                    .as_ref()
                    .map(|p| expand_tilde(p))
                    .unwrap_or_else(|| default_cache_dir(&remote_settings.host));
                let ssh = build_ssh_target(remote_settings, &cache_dir);

                let proxy_only = refresh == RefreshPolicy::ProxyOnly;
                let force = refresh == RefreshPolicy::Force;
                let mut meta = CacheMeta::load(&cache_dir).unwrap_or_default();

                let cached_config_path = cache_dir.join("config.toml");
                let config_source = remote_settings.remote_config_path.as_str();
                // A copy of another file is of no use, even offline.
                let mut config_cached = cached_config_path.exists()
                    && remote::is_copy_of(&meta.config_source, config_source);
                let config_due = force
                    || !config_cached
                    || !cache_is_fresh(
                        meta.config_fetched_at,
                        remote_settings.cache.config_ttl_secs,
                    );
                // After a failed attempt, use the stale copy for a while
                // instead of paying the connect timeout on every command.
                let config_backoff =
                    !force && config_cached && failed_recently(meta.config_failed_at);
                if !proxy_only && config_due && !config_backoff {
                    let started = now_secs();
                    match refresh_remote_config(&ssh, config_source, &cache_dir) {
                        Ok(()) => {
                            config_cached = true;
                            meta = CacheMeta::update(&cache_dir, |m| {
                                m.config_fetched(config_source, started);
                            })?;
                            info!(cache = %cache_dir.display(), "refreshed remote config cache");
                        }
                        Err(e) if config_cached => {
                            let _ =
                                CacheMeta::update(&cache_dir, |m| m.config_failed_at = now_secs());
                            warn!(
                                cache = %cache_dir.display(),
                                error = %e,
                                "remote config refresh failed; using stale cache"
                            );
                        }
                        Err(e) => return Err(e),
                    }
                }

                let mut config = if config_cached {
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

                let snapshot_exists = cache_dir.join("void.db").exists()
                    && remote::is_copy_of(&meta.database_source, &remote_store_path);
                let database_due = force
                    || !snapshot_exists
                    || !cache_is_fresh(
                        meta.database_fetched_at,
                        remote_settings.cache.database_ttl_secs,
                    );
                let database_backoff =
                    !force && snapshot_exists && failed_recently(meta.database_failed_at);
                if !proxy_only && database_due && !database_backoff {
                    let started = now_secs();
                    match refresh_remote_database(&ssh, &remote_store_path, &cache_dir) {
                        Ok(()) => {
                            meta = CacheMeta::update(&cache_dir, |m| {
                                m.database_fetched(&remote_store_path, started);
                            })?;
                            debug!(
                                cache = %cache_dir.display(),
                                "refreshed remote database snapshot"
                            );
                        }
                        Err(e) if snapshot_exists => {
                            let _ = CacheMeta::update(&cache_dir, |m| {
                                m.database_failed_at = now_secs();
                            });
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
                };

                Ok(Self {
                    mode: StoreMode::Remote,
                    config,
                    client_config_path,
                    store_override,
                    remote: Some(remote),
                    scope: None,
                })
            }
        }
    }

    /// Keep only the connections `allowed` (ids, ignoring case): the others
    /// disappear from [`Self::config`] and from the databases opened here.
    pub fn restrict_connections(&mut self, allowed: &[String]) {
        let listed = |id: &str| allowed.iter().any(|a| a.trim().eq_ignore_ascii_case(id));
        self.config.connections.retain(|c| listed(&c.id));
        // Also as written: the store may hold rows of a removed connection.
        let ids = self.config.connections.iter().map(|c| c.id.clone());
        self.scope = Some(ids.chain(allowed.iter().cloned()).collect());
    }

    fn scoped(&self, db: Database) -> Result<Database, crate::error::DbError> {
        if let Some(ids) = &self.scope {
            db.restrict_to_connections(ids)?;
        }
        Ok(db)
    }

    pub fn mode(&self) -> StoreMode {
        self.mode
    }

    pub fn is_remote(&self) -> bool {
        self.mode == StoreMode::Remote
    }

    /// Whether a proxied command made the cached copies stale since this
    /// context was loaded: it may have written to the store or the config.
    pub fn copies_invalidated(&self) -> bool {
        let Some(remote) = &self.remote else {
            return false;
        };
        CacheMeta::load(&remote.cache_dir).is_some_and(|now| {
            now.invalidated_at != remote.meta.invalidated_at
                || now.config_fetched_at == 0
                || now.database_fetched_at == 0
        })
    }

    pub fn config(&self) -> &VoidConfig {
        &self.config
    }

    /// The `--store` override this context was loaded with (in remote mode,
    /// the store path on the remote host).
    pub fn store_override(&self) -> Option<&Path> {
        self.store_override.as_deref()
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
            self.scoped(Database::open_readonly(&self.db_path())?)
        } else {
            self.scoped(Database::open(&self.db_path())?)
        }
    }

    pub fn open_database_writable(&self) -> Result<Database, crate::error::DbError> {
        if self.is_remote() {
            Err(crate::error::DbError::Other(
                "cannot open remote database for writing locally; writes are proxied to the remote host"
                    .into(),
            ))
        } else {
            self.scoped(Database::open(&self.db_path())?)
        }
    }

    /// The local database, for a process that only reads and lasts. It must
    /// exist with the current schema, and is never created nor migrated.
    pub fn open_database_readonly(&self) -> Result<Database, crate::error::DbError> {
        self.scoped(Database::open_readonly(&self.db_path())?)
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

        let daemon_running = ssh_check.then(|| remote.daemon_running()).flatten();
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
        let io = ProxyStdio::inherit();
        let status = remote.ssh.run_remote_with_stdio(
            &format!("{REMOTE_PATH_PREFIX}; void update --yes"),
            io.stdin,
            io.stdout,
            io.stderr,
        )?;
        // The binary may have moved or changed version.
        remote.forget_targets();
        match status.code() {
            Some(COMMAND_NOT_FOUND) => Err(void_not_found()),
            code => Ok(code.unwrap_or(1)),
        }
    }

    /// Run `void <args>` on the remote host and return its exit code.
    ///
    /// Local `--file`/`--prompt-file` paths are uploaded first and download
    /// `--out` paths are staged and pulled back (see
    /// [`plan_proxy_file_transfer`]). The command's stdin, stdout and stderr
    /// are the caller's own, streamed live and binary-safe, so `--out -`
    /// downloads and `--prompt-file -` work and long commands show progress.
    /// With [`STDIN_FRAMED_FLAG`] among `args`, stdin is sent in frames.
    ///
    /// SSH sessions: one for the command (staging setup and cleanup run in
    /// the same shell line), plus one per uploaded file and one to pull a
    /// download back. The remote `$HOME` and `void` version are resolved once
    /// and cached in the cache directory.
    pub fn proxy_command(&self, args: &[String]) -> Result<i32, ConfigError> {
        let mut io = ProxyStdio::inherit();
        if args.iter().any(|a| a == STDIN_FRAMED_FLAG) {
            io.framed_stdin = Some(Box::new(std::io::stdin()));
        }
        self.proxy_command_with(args, io)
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

        let targets = remote.cached_proxy_targets()?;
        if let Some(warning) =
            version_skew_message(targets.void_version.as_deref(), env!("CARGO_PKG_VERSION"))
        {
            eprintln!("{warning}");
        }
        let store_path = expand_remote_home(&remote.remote_store_path, &targets.home);

        let transfer = proxy_files::plan_proxy_file_transfer(&store_path, args)?;
        proxy_files::upload_all(&remote.ssh, &transfer.uploads)?;

        let script =
            proxy_files::proxied_command_script(&targets.config_path, &store_path, &transfer);
        let status = match io.framed_stdin {
            Some(input) => remote
                .ssh
                .run_remote_with_frames(&script, input, io.stdout, io.stderr)?,
            None => remote
                .ssh
                .run_remote_with_stdio(&script, io.stdin, io.stdout, io.stderr)?,
        };
        // The remote run may have written to the store, even on a non-zero
        // exit (partial batch), or to the config. Drop the freshness of both
        // copies so the next local read (`inbox`, `config get`…) sees it.
        if let Err(e) = invalidate_cached_copies(&remote.cache_dir) {
            warn!(
                cache = %remote.cache_dir.display(),
                error = %e,
                "failed to invalidate the cached remote copies after a proxied command"
            );
        }
        let exit_code = status.code().unwrap_or(1);
        if exit_code == COMMAND_NOT_FOUND {
            remote.forget_targets();
            return Err(void_not_found());
        }

        match &transfer.download {
            Some(download) if exit_code == 0 => {
                proxy_files::execute_proxy_download(&remote.ssh, download)
                    .map(|()| exit_code)
                    .map_err(|e| {
                        proxy_files::cleanup_remote_staging(
                            &remote.ssh,
                            std::slice::from_ref(&download.remote_path),
                        );
                        match proxy_files::download_failure_hint(args) {
                            Some(hint) => ConfigError::Remote(format!("{e} ({hint})")),
                            None => e,
                        }
                    })
            }
            _ => Ok(exit_code),
        }
    }

    /// Run `void <args>`, a command that only reads and lasts (`void watch`),
    /// on the remote host, with its output on the caller's own stdout.
    ///
    /// On Unix `ssh` takes the place of this process, so that whatever stops
    /// it, a signal included, closes the connection. Returns the exit code
    /// elsewhere. `proxy_writes` does not matter: nothing is written.
    pub fn stream_command(&self, args: &[String]) -> Result<i32, ConfigError> {
        let remote = self.remote.as_ref().ok_or_else(|| {
            ConfigError::Remote("cannot proxy commands in local store mode".into())
        })?;
        let targets = remote.cached_proxy_targets()?;
        if let Some(warning) =
            version_skew_message(targets.void_version.as_deref(), env!("CARGO_PKG_VERSION"))
        {
            eprintln!("{warning}");
        }
        let store_path = expand_remote_home(&remote.remote_store_path, &targets.home);
        remote.ssh.stream(&proxy_files::streamed_command_script(
            &targets.config_path,
            &store_path,
            args,
        ))
    }

    pub fn ensure_local_sync_allowed(&self) -> Result<(), ConfigError> {
        if self.is_remote() {
            Err(ConfigError::Remote(
                "sync runs on the remote host when store.mode = \"remote\". \
                 Use `ssh <host> void sync start --daemon` on the server, or `void remote status`."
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
    /// Remote `$HOME`, config path and `void` version: from the cache
    /// directory when resolved recently, else one SSH round trip (saved).
    fn cached_proxy_targets(&self) -> Result<RemoteProxyTargets, ConfigError> {
        let cached = CacheMeta::load(&self.cache_dir)
            .and_then(|m| m.targets)
            .and_then(|t| t.fresh_for(&self.remote_config_path));
        if let Some(targets) = cached {
            return Ok(targets);
        }
        let targets = self.ssh.resolve_proxy_targets(&self.remote_config_path)?;
        let entry = CachedTargets::new(&self.remote_config_path, &targets);
        if let Err(e) = CacheMeta::update(&self.cache_dir, |m| m.targets = Some(entry)) {
            warn!(error = %e, "could not cache remote proxy targets");
        }
        Ok(targets)
    }

    /// Ask the server's own `void sync --status` whether its daemon runs.
    ///
    /// A leftover `LOCK` file from a crashed daemon is not "running": the
    /// server checks that the PID in it is a live void process. `None` when
    /// the answer cannot be obtained.
    fn daemon_running(&self) -> Option<bool> {
        let targets = self.cached_proxy_targets().ok()?;
        let store = expand_remote_home(&self.remote_store_path, &targets.home);
        let output = self
            .ssh
            .run_remote(&format!(
                "{REMOTE_PATH_PREFIX}; void --config {} --local-store --store {} sync --status",
                shell_quote(&targets.config_path),
                shell_quote(&store)
            ))
            .ok()?;
        if !output.status.success() {
            return None;
        }
        parse_daemon_running(&output.stdout)
    }

    /// Drop the cached targets (the remote binary moved or was updated).
    fn forget_targets(&self) {
        let _ = CacheMeta::update(&self.cache_dir, |m| m.targets = None);
    }
}

fn build_ssh_target(remote: &crate::config::RemoteStoreConfig, cache_dir: &Path) -> SshTarget {
    SshTarget {
        host: remote.host.clone(),
        user: remote.user.clone(),
        port: remote.ssh.port,
        identity_file: remote.ssh.identity_file.as_ref().map(|p| expand_tilde(p)),
        control_dir: Some(remote::control_dir_for(cache_dir)),
    }
}

fn refresh_remote_config(
    ssh: &SshTarget,
    remote_config_path: &str,
    cache_dir: &Path,
) -> Result<(), ConfigError> {
    std::fs::create_dir_all(cache_dir)?;
    ssh.download(remote_config_path, &cache_dir.join("config.toml"), false)
}

fn refresh_remote_database(
    ssh: &SshTarget,
    remote_store_path: &str,
    cache_dir: &Path,
) -> Result<(), ConfigError> {
    refresh_database_snapshot(ssh, remote_store_path, cache_dir)
}

/// What to tell the user after creating a default config at `path`.
///
/// An explicit `--config` path that did not exist is most likely a typo, so
/// say so instead of letting the next command report "no connections".
fn created_config_notice(path: &Path, explicit: bool) -> String {
    let created = format!(
        "Created default config at {}\nEdit it to add your connections, then run `void sync start --daemon`.",
        path.display()
    );
    if explicit {
        format!(
            "warning: --config {} did not exist, so a new config with no connections was \
             created there. If you meant an existing file, check the path.\n{created}",
            path.display()
        )
    } else {
        created
    }
}

/// `daemon.running` from `void sync --status` JSON output.
fn parse_daemon_running(stdout: &[u8]) -> Option<bool> {
    let status = serde_json::from_slice::<serde_json::Value>(stdout).ok()?;
    // Servers before 1.0 print the status without the `data` envelope.
    status
        .get("data")
        .unwrap_or(&status)
        .get("daemon")?
        .get("running")?
        .as_bool()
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

/// Standard streams of a proxied command (the caller's own, or files in tests).
struct ProxyStdio {
    stdin: std::process::Stdio,
    stdout: std::process::Stdio,
    stderr: std::process::Stdio,
    /// Sent in frames instead of `stdin` (see [`stdin_frames`]).
    framed_stdin: Option<Box<dyn std::io::Read + Send>>,
}

impl ProxyStdio {
    fn inherit() -> Self {
        Self {
            stdin: std::process::Stdio::inherit(),
            stdout: std::process::Stdio::inherit(),
            stderr: std::process::Stdio::inherit(),
            framed_stdin: None,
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
    fn shell_quote_safe_strings() {
        assert_eq!(shell_quote("hello"), "hello");
        assert_eq!(shell_quote("hello world"), "'hello world'");
    }

    #[test]
    fn shell_quote_absolute_paths() {
        let path = "/Users/me/.config/void/config.toml";
        assert_eq!(shell_quote(path), path);
        let bin = "/Users/me/bin/void";
        assert_eq!(shell_quote(bin), bin);
    }

    #[test]
    fn creating_a_config_at_an_explicit_path_warns_about_a_typo() {
        let path = Path::new("/tmp/cofnig.toml");
        assert!(created_config_notice(path, true).starts_with("warning: --config /tmp/cofnig.toml"));
        assert!(created_config_notice(path, false).starts_with("Created default config"));
    }

    #[test]
    fn daemon_state_comes_from_the_status_json() {
        assert_eq!(
            parse_daemon_running(br#"{"daemon":{"running":true,"pid":4}}"#),
            Some(true)
        );
        assert_eq!(
            parse_daemon_running(br#"{"daemon":{"running":false}}"#),
            Some(false)
        );
        assert_eq!(
            parse_daemon_running(br#"{"data":{"daemon":{"running":true,"pid":4}}}"#),
            Some(true)
        );
        assert_eq!(parse_daemon_running(b"error: unknown flag"), None);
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
