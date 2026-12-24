use std::path::Path;
use std::time::Duration;

use tokio::process::Command;

use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub struct ExecParams<'a> {
    pub args: &'a [String],
    pub store: Option<&'a Path>,
    pub config: Option<&'a Path>,
    pub no_context: bool,
    /// Wall-clock limit; the child is killed when it is reached.
    pub timeout: Duration,
}

/// Default and maximum wall-clock limit of a `run` child.
pub const DEFAULT_RUN_TIMEOUT: Duration = Duration::from_secs(120);
pub const MAX_RUN_TIMEOUT: Duration = Duration::from_secs(600);

/// Run a void CLI subcommand in a child process (same binary) and capture output.
///
/// This keeps MCP in full parity with the CLI without duplicating every subcommand as a tool.
pub async fn run_subcommand(params: &ExecParams<'_>) -> anyhow::Result<ExecResult> {
    // The child records what it does in the hook journal; a command refused
    // here never reaches it.
    if let Some(command) = parse_run_args(params.args)? {
        if let Err(refusal) = check_run(&command, params.args) {
            let open = || Ok(crate::context::current()?.open_database_writable()?);
            let run_id = crate::service::journal::run_id();
            crate::service::journal::refused(run_id.as_deref(), Some(&command), open, &refusal);
            return Err(refusal);
        }
    }

    let exe = std::env::current_exe()
        .map_err(|e| anyhow::anyhow!("cannot resolve void executable path: {e}"))?;

    let mut cmd = Command::new(exe);
    if let Some(store) = params.store {
        cmd.arg("--store").arg(store);
    }
    if let Some(config) = params.config {
        cmd.arg("--config").arg(config);
    }
    if params.no_context {
        cmd.arg("--no-context");
    }
    cmd.args(params.args);
    // The child applies the same `[mcp]` send guardrails as the MCP tools.
    cmd.env(crate::service::guard::MCP_ENV_VAR, "1");
    run_with_timeout(cmd, params.timeout).await
}

/// Largest output of a `run` child, per stream: it is held in memory.
const MAX_OUTPUT: u64 = 64 * 1024 * 1024;

/// Run `cmd` without blocking a runtime thread (MCP tool calls run
/// concurrently) and kill it when `timeout` passes, the call is cancelled or
/// it prints more than [`MAX_OUTPUT`].
pub(crate) async fn output_with_timeout(
    mut cmd: Command,
    timeout: Duration,
) -> anyhow::Result<std::process::Output> {
    use std::process::Stdio;

    cmd.stdin(Stdio::null()).kill_on_drop(true);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let failed = |e| anyhow::anyhow!("failed to execute void subprocess: {e}");
    let run = async {
        let mut child = cmd.spawn().map_err(failed)?;
        let (stdout, stderr) = tokio::try_join!(
            read_output(child.stdout.take()),
            read_output(child.stderr.take())
        )?;
        anyhow::Ok(std::process::Output {
            status: child.wait().await.map_err(failed)?,
            stdout,
            stderr,
        })
    };
    match tokio::time::timeout(timeout, run).await {
        Ok(output) => output,
        Err(_) => anyhow::bail!(
            "void subprocess killed after {}s without finishing",
            timeout.as_secs()
        ),
    }
}

/// All that `pipe` gives, an error above [`MAX_OUTPUT`].
async fn read_output(pipe: Option<impl tokio::io::AsyncRead + Unpin>) -> anyhow::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;

    let mut output = Vec::new();
    if let Some(pipe) = pipe {
        pipe.take(MAX_OUTPUT + 1).read_to_end(&mut output).await?;
    }
    if output.len() as u64 > MAX_OUTPUT {
        anyhow::bail!(
            "void subprocess killed: it printed more than {} MB",
            MAX_OUTPUT / (1024 * 1024)
        );
    }
    Ok(output)
}

async fn run_with_timeout(cmd: Command, timeout: Duration) -> anyhow::Result<ExecResult> {
    let output = output_with_timeout(cmd, timeout).await?;
    Ok(ExecResult {
        exit_code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Values of every `--out` option (`--out X` and `--out=X`).
pub(crate) fn out_targets(args: &[String]) -> Vec<&str> {
    let mut out = Vec::new();
    let mut iter = args.iter().map(String::as_str);
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if arg == "--out" {
            if let Some(v) = iter.next() {
                out.push(v);
            }
        } else if let Some(v) = arg.strip_prefix("--out=") {
            out.push(v);
        }
    }
    out
}

fn check_run(command: &crate::Command, args: &[String]) -> anyhow::Result<()> {
    check_run_command(command).map_err(crate::service::guard::refusal)?;
    // The child checks again before writing; this also covers remote mode,
    // where the client copies the proxied download to `--out` itself.
    for target in out_targets(args) {
        crate::service::guard::check_download_target(target)?;
    }
    Ok(())
}

/// Check `args` before the `run` tool executes them.
#[cfg(test)]
pub fn validate_run_args(args: &[String]) -> anyhow::Result<()> {
    parse_run_args(args)?.map_or(Ok(()), |command| check_run_command(&command))
}

/// The command `args` stand for, `None` for help and version output.
///
/// The arguments are parsed with the CLI's own clap definition, so the
/// decision is made on the command the child will really run. Option values
/// and free text (`["search", "hook"]`, `--message mcp`) can no longer be
/// mistaken for a subcommand, and no flag ordering can hide one.
pub(crate) fn parse_run_args(args: &[String]) -> anyhow::Result<Option<crate::Command>> {
    use clap::error::ErrorKind;
    use clap::Parser;

    let argv = std::iter::once("void".to_string()).chain(args.iter().cloned());
    let cli = match crate::cli::Cli::try_parse_from(argv) {
        Ok(cli) => cli,
        // Help and version output run nothing.
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::DisplayHelp
                    | ErrorKind::DisplayVersion
                    | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
            ) =>
        {
            return Ok(None);
        }
        Err(e) => anyhow::bail!("invalid void arguments: {}", e.render()),
    };

    if cli.store.is_some()
        || cli.config.is_some()
        || cli.verbose
        || cli.no_context
        || cli.local_store
    {
        anyhow::bail!(
            "do not pass global flags (--store, --config, --verbose/-v, --no-context, --local-store) \
             inside run args — the MCP server already injects --store/--config (and exposes \
             no_context on the tool)"
        );
    }

    let Some(command) = cli.command else {
        anyhow::bail!("args must include a void subcommand (e.g. [\"slack\", \"saved\"])");
    };
    Ok(Some(command))
}

/// Which commands an agent may run through MCP or from a container. The match is exhaustive on
/// purpose: a new top-level command does not compile until someone decides
/// whether agents may run it.
pub(crate) fn check_run_command(command: &crate::Command) -> anyhow::Result<()> {
    use crate::commands::hook::HookCommand;
    use crate::commands::remote::RemoteCommand;
    use crate::Command;

    match command {
        Command::Mcp(_) => anyhow::bail!("cannot invoke `void mcp` via the run tool"),
        Command::Setup(_) => anyhow::bail!("`void setup` is interactive — run it in a terminal"),
        Command::Update(_) => {
            anyhow::bail!("`void update` replaces the binary — run it in a terminal")
        }
        Command::Remote(r) => match r.command {
            RemoteCommand::Status | RemoteCommand::Refresh => Ok(()),
            RemoteCommand::Update => anyhow::bail!(
                "`void remote update` replaces the remote binary — run it in a terminal"
            ),
        },
        // A foreground sync never returns, and --stop / --clear /
        // --clear-connector / --daemon act on the user's daemon and data.
        Command::Sync(a) => {
            // Both spellings: `sync status` and the legacy `--status`.
            let a = a.to_args();
            let only_status = a.status
                && !(a.daemon
                    || a.daemon_inner
                    || a.stop
                    || a.restart
                    || a.clear
                    || a.allow_broken
                    || a.clear_connector.is_some()
                    || a.connectors.is_some());
            if only_status {
                Ok(())
            } else {
                anyhow::bail!(
                    "only `void sync status` is allowed via the run tool — start, stop or clear \
                     the sync daemon from a terminal"
                )
            }
        }
        // A hook spawns an agent process on future messages: only the
        // read-only subcommands may run through MCP.
        Command::Hook(h) => match h.command {
            HookCommand::List | HookCommand::Show { .. } | HookCommand::Log { .. } => Ok(()),
            _ => anyhow::bail!(
                "only `void hook list`, `void hook show` and `void hook log` are allowed via the run \
                 tool — hooks must be created, changed, tested or pushed from a terminal"
            ),
        },
        Command::Watch(_) => anyhow::bail!(
            "`void watch` never ends — run it in a terminal, or read the inbox again instead"
        ),
        Command::Doctor(_)
        | Command::Inbox(_)
        | Command::Conversations(_)
        | Command::Messages(_)
        | Command::Message(_)
        | Command::Contacts(_)
        | Command::Me
        | Command::Channels(_)
        | Command::Members(_)
        | Command::Search(_)
        | Command::Send(_)
        | Command::Reply(_)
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
        // Downloads: `--out` is confined for agents (check_download_target).
        | Command::Download(_)
        | Command::Avatar(_)
        // Feed settings (keywords, scores): credentials cannot be set here.
        | Command::Config(_)
        | Command::Gmail(_)
        | Command::Hn(_)
        | Command::Gn(_)
        | Command::Reddit(_)
        | Command::Slack(_)
        | Command::Whatsapp(_)
        | Command::Telegram(_)
        | Command::Linkedin(_)
        | Command::Calendar(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rejects_empty_args() {
        assert!(validate_run_args(&[]).is_err());
    }

    #[test]
    fn validate_rejects_mcp_recursion() {
        assert!(validate_run_args(&["mcp".into()]).is_err());
    }

    #[test]
    fn validate_rejects_setup() {
        assert!(validate_run_args(&["setup".into()]).is_err());
    }

    #[test]
    fn validate_rejects_watch() {
        let err = validate_run_args(&["watch".into(), "--since".into(), "1".into()]).unwrap_err();
        assert!(err.to_string().contains("never ends"), "{err}");
    }

    #[test]
    fn validate_rejects_sync_daemon() {
        assert!(validate_run_args(&["sync".into(), "--daemon".into()]).is_err());
    }

    #[test]
    fn validate_allows_reading_messages_by_id() {
        assert!(validate_run_args(&["message".into(), "m1".into(), "m2".into()]).is_ok());
    }

    #[test]
    fn validate_allows_slack_saved() {
        assert!(validate_run_args(&["slack".into(), "saved".into()]).is_ok());
    }

    #[test]
    fn validate_finds_subcommand_after_non_global_flags() {
        // args[0] is a flag; the blocklist must still see `mcp`.
        assert!(validate_run_args(&["-n".into(), "10".into(), "mcp".into()]).is_err());
    }

    #[test]
    fn validate_rejects_global_flags() {
        assert!(
            validate_run_args(&["--config".into(), "/tmp/c.toml".into(), "inbox".into()]).is_err()
        );
        assert!(validate_run_args(&["inbox".into(), "--verbose".into()]).is_err());
        assert!(validate_run_args(&["-v".into(), "inbox".into()]).is_err());
        assert!(validate_run_args(&["--store=/tmp/x".into(), "inbox".into()]).is_err());
        assert!(validate_run_args(&["inbox".into(), "--no-context".into()]).is_err());
        assert!(validate_run_args(&["inbox".into(), "--local-store".into()]).is_err());
    }

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn validate_rejects_mutating_hook_subcommands() {
        for sub in [
            &["hook", "delete", "x"][..],
            &["hook", "enable", "x"][..],
            &["hook", "disable", "x"][..],
            &["hook", "test", "x"][..],
            &["hook", "push"][..],
            &["hook", "edit", "x", "--agent", "/bin/sh"][..],
            &["hook", "edit", "x", "--extra-arg", "--model"][..],
        ] {
            let err = validate_run_args(&args(sub)).unwrap_err();
            assert!(err.to_string().contains("terminal"), "{sub:?}: {err}");
        }
        assert!(validate_run_args(&args(&[
            "hook",
            "create",
            "--name",
            "x",
            "--trigger",
            "new_message",
            "--prompt",
            "p",
            "--agent",
            "/bin/sh",
        ]))
        .is_err());
    }

    #[test]
    fn validate_rejects_hook_subcommand_behind_flags() {
        assert!(validate_run_args(&args(&["-n", "10", "hook", "create"])).is_err());
        assert!(validate_run_args(&args(&["hook", "--some-flag", "create"])).is_err());
        assert!(validate_run_args(&args(&["hook", "-n", "5", "test", "x"])).is_err());
        assert!(validate_run_args(&args(&["hook", "--x=1", "push"])).is_err());
        assert!(validate_run_args(&args(&["hook", "list", "test"])).is_err());
    }

    #[test]
    fn validate_rejects_unknown_hook_subcommand() {
        assert!(validate_run_args(&args(&["hook", "run", "x"])).is_err());
    }

    #[test]
    fn validate_allows_read_only_hook_subcommands() {
        assert!(validate_run_args(&args(&["hook", "list"])).is_ok());
        assert!(validate_run_args(&args(&["hook", "show", "email-triage"])).is_ok());
        assert!(validate_run_args(&args(&["hook", "log", "-n", "5"])).is_ok());
        assert!(validate_run_args(&args(&["hook", "log", "--hook", "triage"])).is_ok());
        assert!(validate_run_args(&args(&["hook"])).is_ok());
    }

    /// Values and free text are not subcommands (CLI-11).
    #[test]
    fn validate_allows_blocked_words_as_values() {
        assert!(validate_run_args(&args(&["search", "hook"])).is_ok());
        assert!(validate_run_args(&args(&["search", "setup"])).is_ok());
        assert!(validate_run_args(&args(&[
            "send",
            "--via",
            "gmail",
            "--to",
            "a@x.com",
            "--message",
            "mcp"
        ]))
        .is_ok());
        assert!(validate_run_args(&args(&["messages", "sync"])).is_ok());
    }

    #[test]
    fn validate_allows_help() {
        assert!(validate_run_args(&args(&["hook", "create", "--help"])).is_ok());
        assert!(validate_run_args(&args(&["--version"])).is_ok());
    }

    #[test]
    fn out_targets_finds_both_forms() {
        let a = args(&["gmail", "attachment", "m", "a", "--out", "/x", "--out=/y"]);
        assert_eq!(out_targets(&a), vec!["/x", "/y"]);
        assert!(out_targets(&args(&["inbox"])).is_empty());
    }

    #[test]
    fn validate_rejects_daemon_control_and_self_update() {
        for a in [
            &["sync"][..],
            &["sync", "--clear"][..],
            &["sync", "--stop"][..],
            &["sync", "--restart"][..],
            &["sync", "--clear-connector", "gmail"][..],
            &["sync", "--status", "--stop"][..],
            &["sync", "start"][..],
            &["sync", "start", "--daemon"][..],
            &["sync", "stop"][..],
            &["sync", "restart", "--daemon"][..],
            &["sync", "clear"][..],
            &["sync", "clear", "--connector", "gmail"][..],
            &["update"][..],
            &["update", "-y"][..],
            &["remote", "update"][..],
        ] {
            assert!(validate_run_args(&args(a)).is_err(), "{a:?}");
        }
        assert!(validate_run_args(&args(&["remote", "status"])).is_ok());
        assert!(validate_run_args(&args(&["sync", "status"])).is_ok());
        assert!(validate_run_args(&args(&["sync", "--status"])).is_ok());
    }

    /// The generic `void download` (and its old per-connector spellings)
    /// expose their `--out` to the agent download guard.
    #[test]
    fn out_targets_cover_the_generic_download() {
        let a = args(&["download", "m1", "--out", "/x", "--index", "2"]);
        assert!(validate_run_args(&a).is_ok());
        assert_eq!(out_targets(&a), vec!["/x"]);
        assert_eq!(
            out_targets(&args(&["slack", "download", "m1", "--out=/y"])),
            vec!["/y"]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn slow_child_is_killed_at_the_timeout() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let started = std::time::Instant::now();
        let err = run_with_timeout(cmd, Duration::from_millis(200))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("killed after"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_child_that_prints_without_end_is_killed() {
        let mut cmd = Command::new("cat");
        cmd.arg("/dev/zero");
        let err = run_with_timeout(cmd, Duration::from_secs(60))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("more than 64 MB"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn child_output_is_captured() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo out; echo err >&2; exit 3"]);
        let r = run_with_timeout(cmd, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(r.exit_code, 3);
        assert_eq!(r.stdout.trim(), "out");
        assert_eq!(r.stderr.trim(), "err");
    }

    #[test]
    fn validate_allows_sync_status() {
        assert!(validate_run_args(&["sync".into(), "--status".into()]).is_ok());
    }
}
