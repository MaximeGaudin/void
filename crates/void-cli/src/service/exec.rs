use std::path::Path;
use std::process::Command;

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
}

/// Run a void CLI subcommand in a child process (same binary) and capture output.
///
/// This keeps MCP in full parity with the CLI without duplicating every subcommand as a tool.
pub fn run_subcommand(params: &ExecParams<'_>) -> anyhow::Result<ExecResult> {
    validate_run_args(params.args)?;
    // The child checks again before writing; this also covers remote mode,
    // where the client copies the proxied download to `--out` itself.
    for target in out_targets(params.args) {
        crate::service::guard::check_download_target(target)?;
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

    // Stdio MCP is sequential; wrap in `spawn_blocking` only if a concurrent
    // transport (e.g. SSE) is added later.
    let output = cmd
        .output()
        .map_err(|e| anyhow::anyhow!("failed to execute void subprocess: {e}"))?;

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

/// Check `args` before the `run` tool executes them.
///
/// The arguments are parsed with the CLI's own clap definition, so the
/// decision is made on the command the child will really run. Option values
/// and free text (`["search", "hook"]`, `--message mcp`) can no longer be
/// mistaken for a subcommand, and no flag ordering can hide one.
pub fn validate_run_args(args: &[String]) -> anyhow::Result<()> {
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
            return Ok(());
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
    check_run_command(&command)
}

fn check_run_command(command: &crate::Command) -> anyhow::Result<()> {
    use crate::commands::hook::HookCommand;
    use crate::Command;

    match command {
        Command::Mcp(_) => anyhow::bail!("cannot invoke `void mcp` via the run tool"),
        Command::Setup => anyhow::bail!("`void setup` is interactive — run it in a terminal"),
        Command::Sync(a) if a.to_args().daemon || a.to_args().daemon_inner => {
            anyhow::bail!("`void sync --daemon` must be started from a terminal")
        }
        // A hook spawns an agent process on future messages: only the
        // read-only subcommands may run through MCP.
        Command::Hook(h)
            if !matches!(
                h.command,
                HookCommand::List | HookCommand::Show { .. } | HookCommand::Log { .. }
            ) =>
        {
            anyhow::bail!(
                "only `void hook list`, `void hook show` and `void hook log` are allowed via the run \
                 tool — hooks must be created, changed, tested or pushed from a terminal"
            )
        }
        _ => Ok(()),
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
    fn validate_rejects_sync_daemon() {
        assert!(validate_run_args(&["sync".into(), "--daemon".into()]).is_err());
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
    fn validate_allows_sync_status() {
        assert!(validate_run_args(&["sync".into(), "--status".into()]).is_ok());
    }
}
