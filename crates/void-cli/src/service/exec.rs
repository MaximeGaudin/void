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

/// Global CLI flags the MCP `run` tool already injects (or must not override).
const REJECTED_GLOBALS: &[&str] = &[
    "--store",
    "--config",
    "--verbose",
    "-v",
    "--no-context",
    "--local-store",
];

/// `void hook` subcommands the `run` tool may invoke: read-only inspection.
const ALLOWED_HOOK_SUBCOMMANDS: &[&str] = &["list", "show", "log"];

/// `void hook` subcommands that create, change, copy or execute hooks. A hook
/// spawns a process on every matching message, so an agent driven through MCP
/// (and possibly by prompt injection) must never manage them.
const BLOCKED_HOOK_SUBCOMMANDS: &[&str] =
    &["create", "delete", "enable", "disable", "test", "push"];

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

fn flag_name(arg: &str) -> &str {
    arg.split('=').next().unwrap_or(arg)
}

fn is_flag(arg: &str) -> bool {
    arg.starts_with('-')
}

/// First non-flag token is the subcommand (skips any leading option tokens).
fn first_subcommand(args: &[String]) -> Option<&str> {
    args.iter().map(String::as_str).find(|a| !is_flag(a))
}

fn positional_args(args: &[String]) -> impl Iterator<Item = &str> {
    args.iter().map(String::as_str).filter(|a| !is_flag(a))
}

pub fn validate_run_args(args: &[String]) -> anyhow::Result<()> {
    for arg in args {
        let name = flag_name(arg);
        if REJECTED_GLOBALS.contains(&name) {
            anyhow::bail!(
                "do not pass `{name}` inside run args — the MCP server already injects \
                 --store/--config (and exposes no_context on the tool)"
            );
        }
    }

    if first_subcommand(args).is_none() {
        anyhow::bail!("args must include a void subcommand (e.g. [\"slack\", \"saved\"])");
    }

    // Scan every positional token so a leading flag+value (e.g. `-n 10 mcp`)
    // cannot hide a blocked subcommand.
    for sub in positional_args(args) {
        match sub {
            "mcp" => anyhow::bail!("cannot invoke `void mcp` via the run tool"),
            "setup" => anyhow::bail!("`void setup` is interactive — run it in a terminal"),
            "sync"
                if args
                    .iter()
                    .any(|a| a == "--daemon" || a == "--daemon-inner") =>
            {
                anyhow::bail!("`void sync --daemon` must be started from a terminal")
            }
            _ => {}
        }
    }

    validate_hook_args(args)?;

    Ok(())
}

/// Only read-only `void hook` subcommands may run through MCP.
///
/// The first positional token after `hook` must be an allowed subcommand
/// (a flag value such as `-n 5` cannot stand in for it), and no later
/// positional token may name a mutating subcommand.
fn validate_hook_args(args: &[String]) -> anyhow::Result<()> {
    let mut positionals = positional_args(args).skip_while(|a| *a != "hook");
    if positionals.next().is_none() {
        return Ok(());
    }
    let sub = positionals.next();
    let blocked = match sub {
        Some(s) if ALLOWED_HOOK_SUBCOMMANDS.contains(&s) => {
            positionals.any(|a| BLOCKED_HOOK_SUBCOMMANDS.contains(&a))
        }
        // `void hook` alone only prints help.
        None => false,
        Some(_) => true,
    };
    if blocked {
        anyhow::bail!(
            "only `void hook list`, `void hook show` and `void hook log` are allowed via the run \
             tool — hooks must be created, changed, tested or pushed from a terminal"
        );
    }
    Ok(())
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
        for sub in BLOCKED_HOOK_SUBCOMMANDS {
            let err = validate_run_args(&args(&["hook", sub, "x"])).unwrap_err();
            assert!(err.to_string().contains("terminal"), "{sub}: {err}");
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
