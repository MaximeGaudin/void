use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use void_core::config::{resolve_config_path, StoreMode, VoidConfig};
use void_core::db::Database;
use void_core::store::{RefreshPolicy, ResolvedContext};

static CONTEXT: OnceLock<ResolvedContext> = OnceLock::new();

pub fn init(
    config: Option<&str>,
    store: Option<&str>,
    refresh: RefreshPolicy,
    force_local_store: bool,
) -> anyhow::Result<()> {
    let config_path = config.map(|s| resolve_config_path(Some(Path::new(s))));
    let mut ctx = ResolvedContext::load(config_path.as_deref(), store, refresh, force_local_store)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if let Some(ids) = hook_connections(ctx.client_config_path()) {
        ctx.restrict_connections(&ids);
    }
    CONTEXT
        .set(ctx)
        .map_err(|_| anyhow::anyhow!("application context already initialized"))?;
    let _ = LIVE.set(LiveContext::new(config_path, store, force_local_store));
    Ok(())
}

/// Connections the hook driving this process is limited to, if any.
fn hook_connections(config_path: &Path) -> Option<Vec<String>> {
    let hooks_dir = || void_core::hooks::hooks_dir_for(config_path);
    let hook = crate::service::guard::AgentContext::detect_with(hooks_dir).hook?;
    hook.connections().map(<[String]>::to_vec)
}

/// The `--store` the user passed, if any (in remote mode: the store path on
/// the remote host).
pub fn store_override() -> Option<PathBuf> {
    get().store_override().map(Path::to_path_buf)
}

pub fn get() -> &'static ResolvedContext {
    CONTEXT
        .get()
        .expect("void context not initialized — this is an internal error")
}

/// Effective config: remote connections and store paths when `store.mode = remote`.
pub fn config() -> &'static VoidConfig {
    get().config()
}

pub fn open_db() -> anyhow::Result<Database> {
    get().open_database().map_err(|e| anyhow::anyhow!("{e}"))
}

pub fn open_db_writable() -> anyhow::Result<Database> {
    get()
        .open_database_writable()
        .map_err(|e| anyhow::anyhow!("{e}"))
}

pub fn store_path() -> PathBuf {
    get().store_path()
}

pub fn is_remote() -> bool {
    get().is_remote()
}

pub fn client_config_path() -> PathBuf {
    get().client_config_path().to_path_buf()
}

/// Hooks directory for the config in use (`<config dir>/hooks`).
///
/// In remote mode this is the *client* directory: the daemon on the remote
/// host never reads it.
pub fn hooks_dir() -> PathBuf {
    void_core::hooks::hooks_dir_for(get().client_config_path())
}

/// Size and modification time of a file, to notice that it changed.
pub(crate) fn file_stamp(path: &Path) -> Option<(u64, Option<SystemTime>)> {
    std::fs::metadata(path)
        .ok()
        .map(|m| (m.len(), m.modified().ok()))
}

/// How long a long-lived process keeps a remote-mode context before loading
/// it again (which re-checks the snapshot's own TTL).
const LIVE_REMOTE_TTL: Duration = Duration::from_secs(30);

static LIVE: OnceLock<LiveContext> = OnceLock::new();

/// The context for long-lived processes (`void mcp`), which must not keep
/// the configuration and remote snapshot they had at start-up: a tightened
/// `[mcp] allowed_recipients` or a new connection applies to the next tool
/// call.
pub(crate) struct LiveContext {
    config_path: Option<PathBuf>,
    store: Option<String>,
    force_local: bool,
    state: Mutex<Option<LiveState>>,
}

struct LiveState {
    ctx: Arc<ResolvedContext>,
    stamp: Option<(u64, Option<SystemTime>)>,
    /// See [`hook_connections`]: a changed hook applies to the next call.
    connections: Option<Vec<String>>,
    loaded: Instant,
}

impl LiveContext {
    pub(crate) fn new(
        config_path: Option<PathBuf>,
        store: Option<&str>,
        force_local: bool,
    ) -> Self {
        Self {
            config_path,
            store: store.map(str::to_string),
            force_local,
            state: Mutex::new(None),
        }
    }

    /// The current context: reloaded when `config.toml` changed, and in
    /// remote mode every [`LIVE_REMOTE_TTL`] and after a proxied command,
    /// which may have written on the server. A reload that fails keeps the
    /// previous context (and logs why).
    pub(crate) fn get(&self) -> anyhow::Result<Arc<ResolvedContext>> {
        let path = resolve_config_path(self.config_path.as_deref());
        let stamp = file_stamp(&path);
        let connections = hook_connections(&path);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = state.as_ref() {
            let stale_remote = s.ctx.is_remote()
                && (s.loaded.elapsed() >= LIVE_REMOTE_TTL || s.ctx.copies_invalidated());
            if s.stamp == stamp && s.connections == connections && !stale_remote {
                return Ok(Arc::clone(&s.ctx));
            }
            if s.connections != connections {
                // The former context must not survive a failed reload.
                *state = None;
            }
        }
        match ResolvedContext::load(
            self.config_path.as_deref(),
            self.store.as_deref(),
            RefreshPolicy::UseCache,
            self.force_local,
        ) {
            Ok(mut ctx) => {
                if let Some(ids) = &connections {
                    ctx.restrict_connections(ids);
                }
                let ctx = Arc::new(ctx);
                *state = Some(LiveState {
                    ctx: Arc::clone(&ctx),
                    stamp,
                    connections,
                    loaded: Instant::now(),
                });
                Ok(ctx)
            }
            Err(e) => match state.as_ref() {
                Some(s) => {
                    tracing::warn!(error = %e, "reloading the configuration failed, keeping the previous one");
                    Ok(Arc::clone(&s.ctx))
                }
                None => Err(anyhow::anyhow!("{e}")),
            },
        }
    }
}

/// See [`LiveContext`].
pub fn current() -> anyhow::Result<Arc<ResolvedContext>> {
    LIVE.get()
        .ok_or_else(|| anyhow::anyhow!("void context not initialized — this is an internal error"))?
        .get()
}

pub fn load_fresh(config: Option<&str>, store: Option<&str>) -> anyhow::Result<ResolvedContext> {
    let config_path = config.map(|s| resolve_config_path(Some(Path::new(s))));
    ResolvedContext::load(config_path.as_deref(), store, RefreshPolicy::Force, false)
        .map_err(|e| anyhow::anyhow!("{e}"))
}

pub fn ensure_local_sync_allowed() -> anyhow::Result<()> {
    get()
        .ensure_local_sync_allowed()
        .map_err(|e| anyhow::anyhow!("{e}"))
}

pub fn ensure_local_setup_allowed() -> anyhow::Result<()> {
    get()
        .ensure_local_setup_allowed()
        .map_err(|e| anyhow::anyhow!("{e}"))
}

pub fn run_remote_update() -> anyhow::Result<i32> {
    get()
        .run_remote_update()
        .map_err(|e| anyhow::anyhow!("{e}"))
}

/// Run this command on the remote host, with its args changed by `rewrite`.
pub fn proxy_current_command(
    rewrite: impl FnOnce(&[String]) -> anyhow::Result<Vec<String>>,
) -> anyhow::Result<()> {
    let raw_args = rewrite(&collect_proxy_args())?;
    let code = get()
        .proxy_command(&raw_args)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    std::process::exit(code);
}

/// Run the current command, one that only reads and lasts, on the remote host.
pub fn stream_current_command() -> anyhow::Result<()> {
    let code = get()
        .stream_command(&collect_proxy_args())
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    std::process::exit(code);
}

/// Collect CLI args to forward to the remote host, excluding client-only globals.
fn collect_proxy_args() -> Vec<String> {
    filter_proxy_args(&std::env::args().skip(1).collect::<Vec<_>>())
}

/// Strip client-only global flags before SSH proxy (testable without env::args).
pub(crate) fn filter_proxy_args(args: &[String]) -> Vec<String> {
    let mut filtered = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--local-store" => {
                i += 1;
            }
            "--store" | "--config" => {
                i += 2;
            }
            // clap also accepts `--store=<path>` / `--config=<path>`.
            arg if arg.starts_with("--store=") || arg.starts_with("--config=") => {
                i += 1;
            }
            "-v" | "--verbose" | "--no-context" => {
                i += 1;
            }
            _ => {
                filtered.push(args[i].clone());
                i += 1;
            }
        }
    }
    filtered
}

/// Commands that only read the local snapshot of the remote store (no SSH proxy).
pub(crate) fn runs_with_local_cache(command: &crate::Command) -> bool {
    use crate::Command;

    match command {
        Command::Inbox(_)
        | Command::Conversations(_)
        | Command::Message(_)
        | Command::Contacts(_)
        | Command::Me
        | Command::Avatar(_)
        | Command::Channels(_)
        | Command::Search(_)
        | Command::Doctor(_)
        | Command::Remote(_)
        | Command::Mcp(_)
        | Command::Update(_) => true,
        // `--live` stores what it reads: in remote mode the server does it.
        Command::Messages(args) => !args.live,
        Command::Calendar(args) => calendar_reads_local_cache(args),
        Command::Config(args) => args.request().is_read_only(),
        Command::Hn(args) => args.request().is_read_only(),
        Command::Gn(args) => args.request().is_read_only(),
        Command::Reddit(args) => args.request().is_read_only(),
        Command::Slack(args) => slack_reads_local_cache(args),
        Command::Linkedin(args) => linkedin_reads_local_cache(args),
        Command::Hook(args) => hook_runs_locally(args),
        Command::Sync(args) => args.is_status(),
        // Exhaustive on purpose: a new command must be classified here, not
        // proxied by default.
        Command::Setup(_)
        | Command::Send(_)
        | Command::Reply(_)
        // Asks the services, and writes what they say.
        | Command::Scheduled(_)
        | Command::React(_)
        | Command::Edit(_)
        | Command::Delete(_)
        | Command::Forward(_)
        | Command::Read(_)
        | Command::Unread(_)
        | Command::Archive(_)
        | Command::Unarchive(_)
        | Command::Snooze(_)
        | Command::Unsnooze(_)
        | Command::Mute(_)
        | Command::Unmute(_)
        | Command::Download(_)
        // It asks the service.
        | Command::Members(_)
        // The snapshot does not move: the server's store is followed.
        | Command::Watch(_)
        | Command::Gmail(_)
        | Command::Whatsapp(_)
        | Command::Telegram(_) => false,
    }
}

/// List/week calendar commands only read the synced DB snapshot.
fn calendar_reads_local_cache(args: &crate::commands::calendar::CalendarArgs) -> bool {
    use crate::commands::calendar::CalendarCommand;

    match &args.command {
        None | Some(CalendarCommand::Week) => true,
        // `--refresh` writes what Google returns into the store: in remote
        // mode the server does it (CAL-09).
        Some(CalendarCommand::List(list)) => !list.refresh,
        Some(_) => false,
    }
}

/// `hook push` copies client files to the remote host itself; every other
/// hook subcommand is proxied so it sees the hooks the remote daemon runs.
fn hook_runs_locally(args: &crate::commands::hook::HookArgs) -> bool {
    use crate::commands::hook::HookCommand;

    matches!(args.command, HookCommand::Push { .. })
}

fn slack_reads_local_cache(args: &crate::commands::slack::SlackArgs) -> bool {
    use crate::commands::slack::SlackCommand;

    matches!(
        args.command,
        SlackCommand::Saved(_) | SlackCommand::Emoji(_)
    )
}

fn linkedin_reads_local_cache(args: &crate::commands::linkedin::LinkedInArgs) -> bool {
    use crate::commands::linkedin::{InvitationsCommand, LinkedInCommand};

    match &args.command {
        LinkedInCommand::Invitations(i) => matches!(i.command, InvitationsCommand::List(_)),
        LinkedInCommand::Download(_) => false,
    }
}

pub fn mode_label() -> &'static str {
    match get().mode() {
        StoreMode::Local => "local",
        StoreMode::Remote => "remote",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;
    use void_core::store::plan_proxy_file_transfer;

    #[test]
    fn live_context_follows_config_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let store = dir.path().join("store");
        std::fs::write(&path, "").unwrap();
        let live = LiveContext::new(Some(path.clone()), Some(store.to_str().unwrap()), false);

        let first = live.get().unwrap();
        assert!(first.config().mcp.allowed_recipients.is_empty());
        assert!(
            Arc::ptr_eq(&first, &live.get().unwrap()),
            "unchanged: cached"
        );

        std::fs::write(&path, "[mcp]\nallowed_recipients = [\"me@example.com\"]\n").unwrap();
        let f = std::fs::File::options().write(true).open(&path).unwrap();
        f.set_modified(SystemTime::now() + Duration::from_secs(5))
            .unwrap();
        let second = live.get().unwrap();
        assert_eq!(second.config().mcp.allowed_recipients, ["me@example.com"]);
        let agent = crate::service::guard::AgentContext {
            hook: None,
            mcp: true,
        };
        assert!(crate::service::guard::check_recipients(
            second.config(),
            &agent,
            "send",
            &[crate::service::guard::Recipient::new(["evil@x.com"])]
        )
        .is_err());

        // A broken edit keeps the last good configuration.
        std::fs::write(&path, "[mcp\n").unwrap();
        let f = std::fs::File::options().write(true).open(&path).unwrap();
        f.set_modified(SystemTime::now() + Duration::from_secs(10))
            .unwrap();
        assert_eq!(
            live.get().unwrap().config().mcp.allowed_recipients,
            ["me@example.com"]
        );
    }

    #[test]
    fn filter_proxy_args_strips_client_globals() {
        let filtered = filter_proxy_args(&[
            "--config".into(),
            "~/.config/void/config.toml".into(),
            "--store".into(),
            "/cache".into(),
            "-v".into(),
            "--no-context".into(),
            "--store=/other-cache".into(),
            "--config=/Users/me/alt.toml".into(),
            "gmail".into(),
            "attachment".into(),
            "m1".into(),
            "a1".into(),
            "--out".into(),
            "/tmp/x".into(),
        ]);
        assert_eq!(
            filtered,
            ["gmail", "attachment", "m1", "a1", "--out", "/tmp/x",].map(String::from)
        );
    }

    #[test]
    fn filter_proxy_args_then_plan_stages_download() {
        let filtered = filter_proxy_args(&[
            "--config".into(),
            "~/.config/void/config.toml".into(),
            "whatsapp".into(),
            "download".into(),
            "m1".into(),
            "--out".into(),
            "/tmp/media.jpg".into(),
        ]);
        let plan = plan_proxy_file_transfer("/remote/store", &filtered).unwrap();
        let download = plan.download.as_ref().unwrap();
        assert_eq!(
            download.local_out,
            std::path::PathBuf::from("/tmp/media.jpg")
        );
        assert!(download.remote_path.starts_with("/remote/store/staging/"));
    }

    #[test]
    fn filter_proxy_args_then_plan_stages_upload() {
        let tmp = std::env::temp_dir().join(format!("void-proxy-filter-{}", Uuid::new_v4()));
        std::fs::write(&tmp, b"x").unwrap();

        let filtered = filter_proxy_args(&[
            "--verbose".into(),
            "send".into(),
            "--via".into(),
            "gmail".into(),
            "--to".into(),
            "a@b.com".into(),
            "--message".into(),
            "hi".into(),
            "--file".into(),
            tmp.to_string_lossy().into_owned(),
        ]);
        let plan = plan_proxy_file_transfer("/remote/store", &filtered).unwrap();
        assert_eq!(plan.uploads.len(), 1);
        assert_eq!(plan.uploads[0].local_path, tmp);
        let _ = std::fs::remove_file(tmp);
    }
}
