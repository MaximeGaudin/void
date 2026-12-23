//! Outbound guardrails for agents.
//!
//! An agent spawned by a hook reads untrusted inbound messages; one reached
//! through MCP may too. A prompt injection in those messages could make the
//! agent send the user's data to an attacker, so every outbound path (send,
//! reply, forward, Slack schedule / edit) calls into this module first:
//!
//! - **Hook agents** (`VOID_HOOK` set by the hook executor) are refused unless
//!   `[hooks] allow_send = true`. A non-empty `[hooks] allowed_recipients`
//!   then restricts who they may write to.
//! - **MCP** (`void mcp`, and subprocesses of its `run` tool via `VOID_MCP`)
//!   keeps its current behavior unless `[mcp] allowed_recipients` is set.
//!
//! Gmail drafts are deliberately not guarded: a draft needs a human to send it.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use void_core::config::VoidConfig;
use void_core::hooks::HOOK_ENV_VAR;

/// Set on subprocesses of the MCP `run` tool so they apply `[mcp]` rules.
pub const MCP_ENV_VAR: &str = "VOID_MCP";

static MCP_SERVER: AtomicBool = AtomicBool::new(false);

/// Mark this process as the MCP server (called once by `void mcp`).
pub fn mark_mcp_server() {
    MCP_SERVER.store(true, Ordering::Relaxed);
}

/// Who is driving this process, as far as the guardrails are concerned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentContext {
    /// Hook name when spawned (directly or transitively) by a hook agent.
    pub hook: Option<String>,
    /// True for the MCP server and its `run` subprocesses.
    pub mcp: bool,
}

impl AgentContext {
    /// Read the context from the environment and the MCP server flag.
    pub fn detect() -> Self {
        Self::from_parts(
            std::env::var(HOOK_ENV_VAR).ok(),
            std::env::var(MCP_ENV_VAR).ok(),
            MCP_SERVER.load(Ordering::Relaxed),
        )
    }

    fn from_parts(hook: Option<String>, mcp_env: Option<String>, mcp_server: bool) -> Self {
        // A *present* marker counts, even empty: `VOID_HOOK=` must not turn
        // the guard off (fail closed).
        let hook = hook.map(|h| {
            let h = h.trim();
            if h.is_empty() {
                "(unnamed)".to_string()
            } else {
                h.to_string()
            }
        });
        let mcp = mcp_server || mcp_env.is_some_and(|v| !v.trim().is_empty());
        Self { hook, mcp }
    }
}

/// One recipient, known under one or more identifiers (raw `--to`, resolved
/// id, conversation id, external id). It is allowed when any identifier is
/// on the allow-list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recipient {
    aliases: Vec<String>,
    /// An ntfy topic: compared exactly (topics are case-sensitive) and
    /// redacted in errors (it works like a password).
    topic: bool,
}

impl Recipient {
    pub fn new<I, S>(aliases: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut out: Vec<String> = Vec::new();
        for alias in aliases {
            for a in expand_alias(alias.as_ref()) {
                if !out.contains(&a) {
                    out.push(a);
                }
            }
        }
        Self {
            aliases: out,
            topic: false,
        }
    }

    /// An ntfy topic, already validated.
    pub fn topic(topic: &str) -> Self {
        Self {
            aliases: vec![topic.to_string()],
            topic: true,
        }
    }

    /// For errors and the hook journal.
    pub fn display(&self) -> String {
        let name = self.aliases.first().map(String::as_str).unwrap_or("");
        if self.topic {
            void_core::config::redact_token(name)
        } else {
            name.to_string()
        }
    }

    fn matches(&self, allowed: &str) -> bool {
        let allowed = allowed.trim();
        self.aliases.iter().any(|a| {
            if self.topic {
                a == allowed
            } else {
                a.eq_ignore_ascii_case(allowed)
            }
        })
    }
}

/// `Alice <alice@x.com>` also matches `alice@x.com`.
fn expand_alias(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return vec![];
    }
    let mut out = vec![trimmed.to_string()];
    if let (Some(start), Some(end)) = (trimmed.rfind('<'), trimmed.rfind('>')) {
        if start < end {
            let inner = trimmed[start + 1..end].trim();
            if !inner.is_empty() {
                out.push(inner.to_string());
            }
        }
    }
    out
}

/// Comma-separated recipient list (`--to`, `--cc`, `--bcc`) → one recipient each.
pub fn recipients_from_list(list: Option<&str>) -> Vec<Recipient> {
    list.map(|s| {
        s.split(',')
            .filter(|p| !p.trim().is_empty())
            .map(|p| Recipient::new([p]))
            .collect()
    })
    .unwrap_or_default()
}

/// A guardrail said no: nothing was done. Told apart from other failures in
/// the hook journal.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// An error that [`is_refusal`] recognizes.
pub fn refusal(message: impl std::fmt::Display) -> anyhow::Error {
    Refused(message.to_string()).into()
}

/// Return early with a [`refusal`].
macro_rules! refuse {
    ($($arg:tt)*) => {
        return Err($crate::service::guard::refusal(format!($($arg)*)))
    };
}
pub(crate) use refuse;

/// Whether `e` is a [`Refused`], possibly carried by an I/O error
/// (`write_download`).
pub fn is_refusal(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        let inner = cause
            .downcast_ref::<std::io::Error>()
            .and_then(|io| io.get_ref());
        cause.is::<Refused>() || inner.is_some_and(|e| e.is::<Refused>())
    })
}

/// Refuse outbound `action` outright when a hook agent has not been opted in.
///
/// Called first on every outbound path, before any lookup or network call.
pub fn ensure_agent_may_send(
    cfg: &VoidConfig,
    ctx: &AgentContext,
    action: &str,
) -> anyhow::Result<()> {
    if let Some(hook) = &ctx.hook {
        if !cfg.hooks.allow_send {
            refuse!(
                "`void {action}` is disabled for agents started by a hook (hook '{hook}', {HOOK_ENV_VAR} is set). \
                 Inbound messages can carry prompt injection, so hook agents cannot send by default. \
                 Create a draft instead with `void gmail draft create`, or opt in with `[hooks] allow_send = true` \
                 (and ideally `[hooks] allowed_recipients = [...]`) in config.toml."
            );
        }
    }
    Ok(())
}

/// Check every recipient of an outbound `action` against the allow-lists that
/// apply to `ctx`. Also enforces [`ensure_agent_may_send`].
pub fn check_recipients(
    cfg: &VoidConfig,
    ctx: &AgentContext,
    action: &str,
    recipients: &[Recipient],
) -> anyhow::Result<()> {
    ensure_agent_may_send(cfg, ctx, action)?;
    if ctx.hook.is_some() {
        check_allow_list(
            &cfg.hooks.allowed_recipients,
            "[hooks] allowed_recipients",
            action,
            recipients,
        )?;
    }
    if ctx.mcp {
        check_allow_list(
            &cfg.mcp.allowed_recipients,
            "[mcp] allowed_recipients",
            action,
            recipients,
        )?;
    }
    Ok(())
}

/// Detect the agent context and check `action` to explicit recipient lists
/// (each entry comma-separated, e.g. `--to`, `--cc`, `--bcc`).
pub fn check_outbound_lists(
    cfg: &VoidConfig,
    action: &str,
    lists: &[Option<&str>],
) -> anyhow::Result<()> {
    let recipients: Vec<Recipient> = lists
        .iter()
        .flat_map(|l| recipients_from_list(*l))
        .collect();
    check_recipients(cfg, &AgentContext::detect(), action, &recipients)
}

/// Guard an outbound `action` whose recipients cannot be listed (a calendar
/// update notifies the event's existing guests): hook agents need the opt-in,
/// and any allow-list that applies refuses it.
pub fn check_unknown_recipients(cfg: &VoidConfig, action: &str) -> anyhow::Result<()> {
    check_recipients(cfg, &AgentContext::detect(), action, &[])
}

/// In remote store mode the command is proxied over SSH before recipients
/// can be resolved, and the agent marker does not travel with it. Refuse
/// when a rule would need that resolution; allow otherwise.
pub fn check_before_proxy(
    cfg: &VoidConfig,
    ctx: &AgentContext,
    action: &str,
) -> anyhow::Result<()> {
    ensure_agent_may_send(cfg, ctx, action)?;
    let hook_list = ctx.hook.is_some() && !cfg.hooks.allowed_recipients.is_empty();
    let mcp_list = ctx.mcp && !cfg.mcp.allowed_recipients.is_empty();
    if hook_list || mcp_list {
        refuse!(
            "`void {action}` with an `allowed_recipients` list cannot be checked in remote store mode; \
             run the agent on the host that holds the store."
        );
    }
    Ok(())
}

/// Directory where agents may save downloads: `<store>/downloads`.
pub fn agent_downloads_dir(store: &Path) -> PathBuf {
    store.join("downloads")
}

/// Where an agent (hook or MCP) may write a download (`--out`).
///
/// A download writes bytes chosen by whoever sent the message. Left free, a
/// prompt-injected agent could plant a hook file (which runs any program) or
/// overwrite `config.toml`. Agents may therefore only stream to stdout or
/// create a *new* file (or use an existing directory) under
/// `<store>/downloads` or the user's temporary directory. `..` components and
/// symlinked parents are resolved before the check. Paths inside `protected`
/// (the config and hooks directories) are refused even under those roots.
pub fn check_agent_download_target(
    target: &str,
    store: &Path,
    protected: &[PathBuf],
) -> anyhow::Result<()> {
    if void_core::store::is_stdout_path(target) {
        return Ok(());
    }
    let roots = [agent_downloads_dir(store), std::env::temp_dir()];
    let refuse = |why: &str| {
        refusal(format!(
            "agents may not write `--out {target}`: {why}. Use `--out -` (stdout) or a new path \
             under {} or {}",
            roots[0].display(),
            roots[1].display()
        ))
    };

    let path = Path::new(target);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    if absolute
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(refuse("`..` is not allowed"));
    }

    let existing = std::fs::symlink_metadata(&absolute).ok();
    if let Some(meta) = &existing {
        if !meta.is_dir() {
            return Err(refuse("the file already exists"));
        }
    }

    let resolved = resolve_existing_prefix(&absolute)?;
    let under = |root: &PathBuf| {
        let real = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        resolved.starts_with(&real) || resolved.starts_with(root)
    };
    if protected.iter().any(under) {
        return Err(refuse("the path is inside void's configuration"));
    }
    if !roots.iter().any(under) {
        return Err(refuse("the path is outside the agent download directories"));
    }
    Ok(())
}

/// Canonicalize the longest existing ancestor of `path` (following
/// symlinks) and re-append the components that do not exist yet.
fn resolve_existing_prefix(path: &Path) -> anyhow::Result<PathBuf> {
    let mut missing = Vec::new();
    let mut cur = path.to_path_buf();
    loop {
        match std::fs::canonicalize(&cur) {
            Ok(real) => {
                let mut out = real;
                for part in missing.iter().rev() {
                    out.push(part);
                }
                return Ok(out);
            }
            Err(_) => {
                let Some(name) = cur.file_name().map(|n| n.to_os_string()) else {
                    return Ok(path.to_path_buf());
                };
                missing.push(name);
                if !cur.pop() {
                    return Ok(path.to_path_buf());
                }
            }
        }
    }
}

/// Apply [`check_agent_download_target`] when this process is driven by an
/// agent; a human at a terminal may write anywhere.
pub fn check_download_target(target: &str) -> anyhow::Result<()> {
    let ctx = AgentContext::detect();
    if ctx.hook.is_some() || ctx.mcp {
        check_agent_download_target(
            target,
            &crate::context::store_path(),
            &protected_dirs(&crate::context::client_config_path()),
        )?;
    }
    Ok(())
}

/// Directories an agent download must never land in: the one holding
/// `config.toml` and the hooks directory.
pub fn protected_dirs(config_path: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![void_core::hooks::hooks_dir_for(config_path)];
    if let Some(parent) = config_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        dirs.push(parent.to_path_buf());
    }
    dirs
}

fn check_allow_list(
    allowed: &[String],
    key: &str,
    action: &str,
    recipients: &[Recipient],
) -> anyhow::Result<()> {
    if allowed.is_empty() {
        return Ok(());
    }
    if recipients.is_empty() {
        refuse!("`void {action}` refused: no recipient to check against {key}");
    }
    for r in recipients {
        if !allowed.iter().any(|a| r.matches(a)) {
            refuse!(
                "`void {action}` refused: recipient '{}' is not in {key}. \
                 Create a draft instead with `void gmail draft create`, or add it to {key} in config.toml.",
                r.display()
            );
        }
    }
    Ok(())
}

/// Path of every visible command without subcommands (`gmail draft create`).
#[cfg(test)]
pub(crate) fn leaf_commands() -> Vec<String> {
    use clap::CommandFactory;

    fn collect(cmd: &clap::Command, prefix: &str, out: &mut Vec<String>) {
        let subs: Vec<_> = cmd
            .get_subcommands()
            .filter(|c| c.get_name() != "help" && !c.is_hide_set())
            .collect();
        if subs.is_empty() {
            out.push(prefix.trim().to_string());
        }
        for sub in subs {
            collect(sub, &format!("{prefix} {}", sub.get_name()), out);
        }
    }

    let mut leaves = Vec::new();
    collect(&crate::cli::Cli::command(), "", &mut leaves);
    leaves
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hook_ctx() -> AgentContext {
        AgentContext {
            hook: Some("triage".into()),
            mcp: false,
        }
    }

    fn mcp_ctx() -> AgentContext {
        AgentContext {
            hook: None,
            mcp: true,
        }
    }

    fn cfg_with(allow_send: bool, hook_list: &[&str], mcp_list: &[&str]) -> VoidConfig {
        let mut cfg = VoidConfig::default();
        cfg.hooks.allow_send = allow_send;
        cfg.hooks.allowed_recipients = hook_list.iter().map(|s| s.to_string()).collect();
        cfg.mcp.allowed_recipients = mcp_list.iter().map(|s| s.to_string()).collect();
        cfg
    }

    #[test]
    fn context_detects_hook_marker_and_mcp() {
        let ctx = AgentContext::from_parts(Some("triage".into()), None, false);
        assert_eq!(ctx.hook.as_deref(), Some("triage"));
        assert!(!ctx.mcp);

        let ctx = AgentContext::from_parts(Some("  ".into()), Some("1".into()), false);
        assert!(
            ctx.hook.is_some(),
            "a blank marker still marks a hook agent"
        );
        assert!(ctx.mcp);
        assert!(AgentContext::from_parts(Some(String::new()), None, false)
            .hook
            .is_some());

        let ctx = AgentContext::from_parts(None, None, true);
        assert!(ctx.mcp);

        assert_eq!(
            AgentContext::from_parts(None, None, false),
            AgentContext::default()
        );
    }

    #[test]
    fn hook_marker_blocks_send_reply_forward_by_default() {
        let cfg = VoidConfig::default();
        for action in ["send", "reply", "forward"] {
            let err = ensure_agent_may_send(&cfg, &hook_ctx(), action)
                .unwrap_err()
                .to_string();
            assert!(err.contains(&format!("`void {action}`")), "{err}");
            assert!(err.contains("void gmail draft create"), "{err}");
            assert!(err.contains("allow_send = true"), "{err}");
            assert!(
                check_recipients(&cfg, &hook_ctx(), action, &[Recipient::new(["a@x.com"])])
                    .is_err()
            );
        }
    }

    #[test]
    fn no_agent_context_is_unrestricted() {
        let cfg = cfg_with(false, &["boss@x.com"], &["boss@x.com"]);
        let ctx = AgentContext::default();
        assert!(ensure_agent_may_send(&cfg, &ctx, "send").is_ok());
        assert!(check_recipients(&cfg, &ctx, "send", &[Recipient::new(["evil@x.com"])]).is_ok());
    }

    #[test]
    fn hook_opt_in_allows_any_recipient_when_list_empty() {
        let cfg = cfg_with(true, &[], &[]);
        assert!(check_recipients(
            &cfg,
            &hook_ctx(),
            "send",
            &[Recipient::new(["anyone@x.com"])]
        )
        .is_ok());
    }

    #[test]
    fn hook_allow_list_rejects_unknown_recipient() {
        let cfg = cfg_with(true, &["Me@Example.com", "C0123"], &[]);
        let ok = [
            Recipient::new(["me@example.com"]),
            Recipient::new(["#general", "C0123"]),
        ];
        assert!(check_recipients(&cfg, &hook_ctx(), "send", &ok).is_ok());

        let bad = [
            Recipient::new(["me@example.com"]),
            Recipient::new(["attacker@evil.com"]),
        ];
        let err = check_recipients(&cfg, &hook_ctx(), "forward", &bad)
            .unwrap_err()
            .to_string();
        assert!(err.contains("attacker@evil.com"), "{err}");
        assert!(err.contains("[hooks] allowed_recipients"), "{err}");
    }

    #[test]
    fn ntfy_topics_match_exactly_and_are_redacted() {
        let cfg = cfg_with(true, &["alerts-0123456789abcdef"], &[]);
        let check = |t| check_recipients(&cfg, &hook_ctx(), "send", &[Recipient::topic(t)]);
        assert!(check("alerts-0123456789abcdef").is_ok());
        let err = check("ALERTS-0123456789abcdef").unwrap_err().to_string();
        assert!(!err.contains("0123456789"), "{err}");
    }

    #[test]
    fn allow_list_with_no_recipients_fails_closed() {
        let cfg = cfg_with(true, &["me@example.com"], &[]);
        assert!(check_recipients(&cfg, &hook_ctx(), "send", &[]).is_err());
    }

    #[test]
    fn mcp_default_allows_everything() {
        let cfg = VoidConfig::default();
        assert!(check_recipients(
            &cfg,
            &mcp_ctx(),
            "send",
            &[Recipient::new(["anyone@x.com"])]
        )
        .is_ok());
    }

    #[test]
    fn mcp_allow_list_rejects_unknown_recipient() {
        let cfg = cfg_with(false, &[], &["me@example.com"]);
        assert!(check_recipients(
            &cfg,
            &mcp_ctx(),
            "reply",
            &[Recipient::new(["me@example.com"])]
        )
        .is_ok());
        let err = check_recipients(&cfg, &mcp_ctx(), "reply", &[Recipient::new(["x@evil.com"])])
            .unwrap_err()
            .to_string();
        assert!(err.contains("[mcp] allowed_recipients"), "{err}");
    }

    #[test]
    fn hook_inside_mcp_applies_both_rules() {
        let ctx = AgentContext {
            hook: Some("triage".into()),
            mcp: true,
        };
        // Hook not opted in: blocked even though MCP has no list.
        assert!(check_recipients(&VoidConfig::default(), &ctx, "send", &[]).is_err());
        // Opted in, but the MCP list still applies.
        let cfg = cfg_with(true, &[], &["me@example.com"]);
        assert!(check_recipients(&cfg, &ctx, "send", &[Recipient::new(["x@evil.com"])]).is_err());
    }

    #[test]
    fn display_name_address_matches_inner_email() {
        let cfg = cfg_with(true, &["alice@example.com"], &[]);
        let r = recipients_from_list(Some("Alice <alice@example.com>, "));
        assert_eq!(r.len(), 1);
        assert!(check_recipients(&cfg, &hook_ctx(), "send", &r).is_ok());
    }

    #[test]
    fn bcc_recipients_are_checked() {
        let cfg = cfg_with(true, &["alice@example.com"], &[]);
        let mut r = vec![Recipient::new(["alice@example.com"])];
        r.extend(recipients_from_list(Some("alice@example.com,spy@evil.com")));
        assert!(check_recipients(&cfg, &hook_ctx(), "send", &r).is_err());
    }

    /// How each command relates to the send guard. Every leaf command of the
    /// CLI must be listed, so a new command cannot ship without someone
    /// deciding whether it sends on the user's behalf (CLI-22; the gap that
    /// let `calendar create --attendees` through, CLI-02).
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Outbound {
        /// Sends agent-chosen content to someone: guarded.
        Guarded,
        /// Guarded when an option carries content (`--attendees`, `--comment`).
        GuardedWithOption,
        /// A draft: a human sends it.
        Draft,
        /// A remote write without agent-chosen content for a third party
        /// (reaction, opening a DM, deleting an event, RSVP status).
        RemoteNoPayload,
        /// Local, read-only or configuration (downloads are confined
        /// separately, see `check_agent_download_target`).
        No,
    }

    const COMMANDS: &[(&str, Outbound)] = {
        use Outbound::*;
        &[
            ("setup", No),
            ("sync start", No),
            ("sync stop", No),
            ("sync restart", No),
            ("sync status", No),
            ("sync clear", No),
            ("doctor", No),
            ("inbox", No),
            ("conversations", No),
            ("messages", No),
            ("message", No),
            ("contacts", No),
            ("channels", No),
            ("search", No),
            ("send", Guarded),
            ("reply", Guarded),
            ("forward", Guarded),
            ("download", No),
            ("avatar", No),
            ("archive", RemoteNoPayload),
            ("unarchive", RemoteNoPayload),
            ("snooze list", No),
            ("unsnooze", RemoteNoPayload),
            ("mute list", No),
            ("unmute", No),
            ("gmail search", No),
            ("gmail thread", No),
            ("gmail url", No),
            ("gmail labels", No),
            ("gmail label", RemoteNoPayload),
            ("gmail batch-modify", RemoteNoPayload),
            ("gmail draft list", No),
            ("gmail draft create", Draft),
            ("gmail draft update", Draft),
            ("gmail draft delete", Draft),
            ("config get", No),
            ("config set", No),
            ("config add", No),
            ("config remove", No),
            ("config clear", No),
            ("slack react", RemoteNoPayload),
            ("slack edit", Guarded),
            ("slack schedule", Guarded),
            ("slack open", RemoteNoPayload),
            ("slack saved", No),
            ("calendar list", No),
            ("calendar create", GuardedWithOption),
            ("calendar search", No),
            ("calendar calendars", No),
            ("calendar update", Guarded),
            ("calendar respond", GuardedWithOption),
            ("calendar delete", RemoteNoPayload),
            ("calendar availability", No),
            ("hook list", No),
            ("hook create", No),
            ("hook edit", No),
            ("hook show", No),
            ("hook delete", No),
            ("hook enable", No),
            ("hook disable", No),
            ("hook test", No),
            ("hook push", No),
            ("hook log", No),
            ("remote status", No),
            ("remote refresh", No),
            ("remote update", No),
            ("mcp", No),
            ("update", No),
        ]
    };

    #[test]
    fn every_command_is_classified_for_the_send_guard() {
        let leaves = leaf_commands();
        let known: Vec<&str> = COMMANDS.iter().map(|(c, _)| *c).collect();
        let missing: Vec<&String> = leaves
            .iter()
            .filter(|l| !known.contains(&l.as_str()))
            .collect();
        assert!(
            missing.is_empty(),
            "classify these commands in COMMANDS (do they send on the user's behalf?): {missing:?}"
        );
        let stale: Vec<&&str> = known
            .iter()
            .filter(|k| !leaves.iter().any(|l| l == *k))
            .collect();
        assert!(stale.is_empty(), "commands no longer exist: {stale:?}");
        let guarded = COMMANDS
            .iter()
            .filter(|(_, o)| matches!(o, Outbound::Guarded | Outbound::GuardedWithOption))
            .count();
        assert_eq!(
            guarded, 8,
            "update tests/agent_guardrails.rs for a new guarded command"
        );
    }

    #[test]
    fn agent_downloads_are_confined() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let downloads = agent_downloads_dir(&store);
        std::fs::create_dir_all(&downloads).unwrap();
        let config_dir = dir.path().join("config");
        std::fs::create_dir_all(config_dir.join("hooks")).unwrap();
        let protected = protected_dirs(&config_dir.join("config.toml"));
        let check = |t: &str| check_agent_download_target(t, &store, &protected);
        let s = |p: &std::path::Path| p.to_string_lossy().into_owned();

        // stdout, a new file in downloads (even in a new sub-directory), an
        // existing directory and the temp dir are fine.
        assert!(check("-").is_ok());
        assert!(check(&s(&downloads.join("a.pdf"))).is_ok());
        assert!(check(&s(&downloads.join("x/y/a.pdf"))).is_ok());
        assert!(check(&s(&downloads)).is_ok());
        let tmp = std::env::temp_dir().join(format!("void-guard-{}.bin", std::process::id()));
        assert!(check(&s(&tmp)).is_ok());

        // The hooks directory, config.toml, `..` escapes and overwrites are not.
        let hook = config_dir.join("hooks").join("x.toml");
        let err = check(&s(&hook)).unwrap_err();
        assert!(err.to_string().contains("configuration"), "{err}");
        assert!(check(&s(&config_dir.join("config.toml"))).is_err());
        let escape = format!("{}/../../config/hooks/x.toml", s(&downloads));
        assert!(check(&escape).is_err());
        std::fs::write(downloads.join("old.pdf"), b"x").unwrap();
        assert!(check(&s(&downloads.join("old.pdf"))).is_err());
        let err = check("/usr/local/void-planted.toml").unwrap_err();
        assert!(err.to_string().contains("outside"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn agent_downloads_follow_symlinked_directories() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let downloads = agent_downloads_dir(&store);
        std::fs::create_dir_all(&downloads).unwrap();
        let hooks = dir.path().join("config").join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        std::os::unix::fs::symlink(&hooks, downloads.join("link")).unwrap();
        let target = downloads.join("link").join("x.toml");
        let protected = protected_dirs(&dir.path().join("config").join("config.toml"));
        assert!(
            check_agent_download_target(&target.to_string_lossy(), &store, &protected).is_err()
        );
    }

    #[test]
    fn unknown_recipients_pass_only_without_allow_list() {
        let ctx = hook_ctx();
        assert!(check_recipients(&VoidConfig::default(), &ctx, "calendar update", &[]).is_err());
        assert!(check_recipients(&cfg_with(true, &[], &[]), &ctx, "calendar update", &[]).is_ok());
        assert!(check_recipients(
            &cfg_with(true, &["a@x.com"], &[]),
            &ctx,
            "calendar update",
            &[]
        )
        .is_err());
        assert!(check_recipients(
            &cfg_with(false, &[], &["a@x.com"]),
            &mcp_ctx(),
            "calendar update",
            &[]
        )
        .is_err());
    }

    #[test]
    fn before_proxy_blocks_unverifiable_lists() {
        assert!(check_before_proxy(&VoidConfig::default(), &hook_ctx(), "send").is_err());
        assert!(check_before_proxy(&cfg_with(true, &[], &[]), &hook_ctx(), "send").is_ok());
        assert!(
            check_before_proxy(&cfg_with(true, &["a@x.com"], &[]), &hook_ctx(), "send").is_err()
        );
        assert!(check_before_proxy(&VoidConfig::default(), &mcp_ctx(), "send").is_ok());
        assert!(
            check_before_proxy(&cfg_with(false, &[], &["a@x.com"]), &mcp_ctx(), "send").is_err()
        );
        assert!(
            check_before_proxy(&VoidConfig::default(), &AgentContext::default(), "send").is_ok()
        );
    }

    #[test]
    fn refusals_are_told_apart_from_failures() {
        let refused = check_recipients(&VoidConfig::default(), &hook_ctx(), "send", &[]);
        let refused = refused.unwrap_err();
        assert!(is_refusal(&refused));
        assert!(is_refusal(&refused.context("while sending")));
        let io = std::io::Error::new(std::io::ErrorKind::PermissionDenied, Refused("no".into()));
        assert!(is_refusal(&io.into()));
        assert!(!is_refusal(&anyhow::anyhow!("no")));
        assert!(!is_refusal(
            &std::io::Error::from(std::io::ErrorKind::NotFound).into()
        ));
    }
}
