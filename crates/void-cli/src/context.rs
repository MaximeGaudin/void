use std::path::{Path, PathBuf};
use std::sync::OnceLock;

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
    let ctx = ResolvedContext::load(config_path.as_deref(), store, refresh, force_local_store)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    CONTEXT
        .set(ctx)
        .map_err(|_| anyhow::anyhow!("application context already initialized"))?;
    Ok(())
}

pub fn get() -> &'static ResolvedContext {
    CONTEXT
        .get()
        .expect("void context not initialized — this is an internal error")
}

/// Effective config: remote connections and store paths when `store.mode = remote`.
pub fn void_config() -> &'static VoidConfig {
    config()
}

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

pub fn refresh_cache() -> anyhow::Result<()> {
    // OnceLock doesn't allow mutation; reload by replacing via new init isn't possible.
    // Force refresh by loading fresh context into a temp and copying...
    // For remote refresh command, we'll call ResolvedContext::load directly.
    Ok(())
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

pub fn proxy_current_command() -> anyhow::Result<()> {
    proxy_current_command_with(|args| args.to_vec())
}

/// Like [`proxy_current_command`], rewriting the forwarded args first.
pub fn proxy_current_command_with(
    rewrite: impl FnOnce(&[String]) -> Vec<String>,
) -> anyhow::Result<()> {
    let raw_args = rewrite(&collect_proxy_args());
    let code = get()
        .proxy_command(&raw_args)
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
        | Command::Messages(_)
        | Command::Contacts(_)
        | Command::Channels(_)
        | Command::Search(_)
        | Command::Doctor(_)
        | Command::Remote(_)
        | Command::Mcp(_)
        | Command::Update(_) => true,
        Command::Calendar(args) => calendar_reads_local_cache(args),
        Command::Hn(args) => hackernews_reads_local_cache(args),
        Command::Reddit(args) => reddit_reads_local_cache(args),
        Command::Slack(args) => slack_reads_local_cache(args),
        Command::Hook(args) => hook_runs_locally(args),
        Command::Sync(args) => args.status,
        Command::Setup => false,
        _ => false,
    }
}

/// List/week calendar commands only read the synced DB snapshot.
fn calendar_reads_local_cache(args: &crate::commands::calendar::CalendarArgs) -> bool {
    use crate::commands::calendar::CalendarCommand;

    matches!(args.command, None | Some(CalendarCommand::Week))
}

/// `hook push` copies client files to the remote host itself; every other
/// hook subcommand is proxied so it sees the hooks the remote daemon runs.
fn hook_runs_locally(args: &crate::commands::hook::HookArgs) -> bool {
    use crate::commands::hook::HookCommand;

    matches!(args.command, HookCommand::Push { .. })
}

fn slack_reads_local_cache(args: &crate::commands::slack::SlackArgs) -> bool {
    use crate::commands::slack::SlackCommand;

    matches!(args.command, SlackCommand::Saved(_))
}

fn hackernews_reads_local_cache(args: &crate::commands::hackernews::HackerNewsArgs) -> bool {
    use crate::commands::hackernews::{HnCommand, KeywordsAction};

    match &args.command {
        HnCommand::Config => true,
        HnCommand::Keywords(kw) => matches!(kw.action, KeywordsAction::List),
        HnCommand::MinScore(_) => false,
    }
}

fn reddit_reads_local_cache(args: &crate::commands::reddit::RedditArgs) -> bool {
    use crate::commands::reddit::{KeywordsAction, RedditCommand, SubredditsAction};

    match &args.command {
        RedditCommand::Config => true,
        RedditCommand::Keywords(kw) => matches!(kw.action, KeywordsAction::List),
        RedditCommand::Subreddits(sr) => matches!(sr.action, SubredditsAction::List),
        RedditCommand::MinScore(_) => false,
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
