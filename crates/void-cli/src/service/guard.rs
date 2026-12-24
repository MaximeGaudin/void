//! Outbound guardrails for agents.
//!
//! An agent spawned by a hook reads untrusted inbound messages; one reached
//! through MCP may too. A prompt injection in those messages could make the
//! agent send the user's data to an attacker, so every outbound path (send,
//! reply, forward, edit, Gmail draft send and unsubscribe, Slack schedule, an answer to a LinkedIn invitation) calls into this module first:
//!
//! - **Hook agents** (`VOID_HOOK` set by the hook executor) are refused unless
//!   `[hooks] allow_send = true`, or their own hook allows it for the
//!   recipients it lists. A non-empty `[hooks] allowed_recipients` then
//!   restricts who they may write to. An answer to a LinkedIn invitation has a
//!   permission of its own, `answer_invitations` ([`check_answer`]).
//!   So does the deletion of a sent message, `allow_delete` ([`check_delete`]).
//! - **MCP** (`void mcp`, and subprocesses of its `run` tool via `VOID_MCP`)
//!   keeps its current behavior unless `[mcp] allowed_recipients` is set.
//!
//! The `[permissions]` of a hook are enforced here too: [`check_command`] runs
//! before every command and MCP tool (`journal::Recorder::begin`), and the
//! connections apply to the configuration and the databases themselves
//! (`context`), so what is outside them does not exist for the agent.
//!
//! Every check takes an [`AgentContext`]: the daemon can build one from a
//! [`Hook`] it knows instead of reading the environment.
//!
//! Writing a Gmail draft is deliberately not guarded: a human sends it. An agent
//! that sends one is guarded, on the recipients the draft has in Gmail.
//!
//! `read` and `unread` are off for a hook that does not list them.
//!
//! `gmail unsubscribe` is off for a hook that does not list it. The email it
//! may send is guarded like any other; its web request holds nothing of the
//! user's, and [`check_unsubscribe_request`] covers it.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use void_core::config::VoidConfig;
use void_core::db::Database;
use void_core::hooks::{
    self, Hook, HookPermissions, InvitationAnswer, RunTrigger, TriggerKind, HOOK_CONFIG_ENV_VAR,
    HOOK_ENV_VAR, HOOK_RUN_ENV_VAR, HOOK_STORE_ENV_VAR,
};

use crate::service::describe;
use crate::Command;

/// Set on subprocesses of the MCP `run` tool so they apply `[mcp]` rules.
pub const MCP_ENV_VAR: &str = "VOID_MCP";

static MCP_SERVER: AtomicBool = AtomicBool::new(false);

/// Mark this process as the MCP server (called once by `void mcp`).
pub fn mark_mcp_server() {
    MCP_SERVER.store(true, Ordering::Relaxed);
}

/// The hook an agent works for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookAgent {
    pub name: String,
    /// `Err` says why the hook could not be read: everything is then refused.
    pub permissions: Result<HookPermissions, String>,
}

impl From<&Hook> for HookAgent {
    fn from(hook: &Hook) -> Self {
        Self {
            name: hook.name.clone(),
            permissions: Ok(hook.permissions.clone()),
        }
    }
}

impl HookAgent {
    /// The hook `name` of the directory `dir`, as it is now.
    fn load(name: &str, dir: &Path) -> Self {
        let slug = hooks::slugify(name);
        let mut found = hooks::load_hooks(dir)
            .into_iter()
            .filter(|h| hooks::slugify(&h.name) == slug)
            .map(|h| h.permissions);
        let permissions = match found.next() {
            None => Err(format!("no such hook in {}", dir.display())),
            Some(first) if found.all(|other| other == first) => Ok(first),
            Some(_) => Err(format!(
                "several files define it with different permissions in {}",
                dir.display()
            )),
        };
        Self {
            name: name.to_string(),
            permissions,
        }
    }

    /// Connections the agent is limited to, `None` for all of them.
    pub fn connections(&self) -> Option<&[String]> {
        match &self.permissions {
            Ok(p) => p.connections.as_deref(),
            Err(_) => Some(&[]),
        }
    }
}

/// Who is driving this process, as far as the guardrails are concerned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentContext {
    /// The hook, when spawned (directly or transitively) by its agent.
    pub hook: Option<HookAgent>,
    /// True for the MCP server and its `run` subprocesses.
    pub mcp: bool,
}

impl AgentContext {
    /// Read the context from the environment and the MCP server flag; the
    /// hook's permissions come from the hooks directory of the config in use.
    pub fn detect() -> Self {
        Self::detect_with(crate::context::hooks_dir)
    }

    /// [`Self::detect`] before the application context exists.
    pub fn detect_with(hooks_dir: impl FnOnce() -> PathBuf) -> Self {
        Self {
            hook: hook_marker(std::env::var_os(HOOK_ENV_VAR))
                .map(|name| HookAgent::load(&name, &hooks_dir())),
            mcp: MCP_SERVER.load(Ordering::Relaxed)
                || std::env::var(MCP_ENV_VAR).is_ok_and(|v| !v.trim().is_empty()),
        }
    }
}

/// The hook name in `VOID_HOOK`. A *present* marker counts, even empty:
/// `VOID_HOOK=` must not turn the guard off (fail closed).
fn hook_marker(value: Option<std::ffi::OsString>) -> Option<String> {
    let name = value?.to_string_lossy().trim().to_string();
    Some(if name.is_empty() {
        "(unnamed)".to_string()
    } else {
        name
    })
}

/// The `--config` to use. For a hook's agent it is the daemon's, named in
/// `VOID_HOOK_CONFIG`: another file could hold a hook of the same name with
/// wider permissions, and an agent can write files (downloads).
pub fn hook_config(given: Option<&str>) -> anyhow::Result<Option<String>> {
    let daemon = std::env::var_os(HOOK_ENV_VAR).and(std::env::var_os(HOOK_CONFIG_ENV_VAR));
    let Some(daemon) = daemon else {
        return Ok(given.map(String::from));
    };
    if let Some(given) = given {
        let path = void_core::config::resolve_config_path(Some(Path::new(given)));
        let same = std::fs::canonicalize(&path).ok() == std::fs::canonicalize(&daemon).ok();
        if !same {
            refuse!("a hook's agent may not use another config file (`--config {given}`)");
        }
    }
    Ok(Some(daemon.to_string_lossy().into_owned()))
}

/// The `--store` to use. For a hook's agent it is the daemon's, named in
/// `VOID_HOOK_STORE`: the run and its journal are there, and another database,
/// which an agent can write (downloads), could give an allowed recipient's ID
/// to someone else. `--local-store` is only for the SSH proxy.
pub fn hook_store(given: Option<&str>, local_store: bool) -> anyhow::Result<Option<String>> {
    if std::env::var_os(HOOK_ENV_VAR).is_none() {
        return Ok(given.map(String::from));
    }
    if local_store {
        refuse!("a hook's agent may not use `--local-store`");
    }
    let Some(daemon) = std::env::var_os(HOOK_STORE_ENV_VAR) else {
        return Ok(given.map(String::from));
    };
    if let Some(given) = given {
        let path = void_core::config::expand_tilde(given);
        let same = std::fs::canonicalize(&path).ok() == std::fs::canonicalize(&daemon).ok();
        if !same {
            refuse!("a hook's agent may not use another store (`--store {given}`)");
        }
    }
    Ok(Some(daemon.to_string_lossy().into_owned()))
}

/// Commands no hook agent may run, whatever its permissions: they act on void
/// itself, or never end (`watch`: the run would last until its time limit).
/// Their read-only forms (`sync status`, `config get`, `hook list`, `hook
/// show`, `hook log`, `remote status`) are left to the permissions.
pub fn never_for_hooks(path: &str) -> bool {
    match path.split_once(' ').unwrap_or((path, "")) {
        ("setup" | "update" | "watch", _) => true,
        ("sync" | "remote", form) => form != "status",
        ("config", form) => form != "get",
        ("hook", form) => !matches!(form, "list" | "show" | "log"),
        _ => false,
    }
}

/// Whether the agent of `ctx` may run `command` (`None`: `void` alone, its
/// overview). Called before every command and MCP tool.
pub fn check_command(ctx: &AgentContext, command: Option<&Command>) -> anyhow::Result<()> {
    let Some(HookAgent { name, permissions }) = &ctx.hook else {
        return Ok(());
    };
    let path = command.map_or("", describe::path);
    let shown = format!("void {path}");
    let shown = shown.trim_end();
    let permissions = match permissions {
        Ok(p) => p,
        Err(e) => {
            refuse!("`{shown}` refused: cannot read the permissions of the hook '{name}': {e}")
        }
    };
    if never_for_hooks(path) {
        refuse!(
            "`{shown}` is never allowed to the agent of a hook (hook '{name}'): run it from a terminal"
        );
    }
    // It writes to the store without the hooks that sync runs, and only the
    // reads of the store are limited to the hook's `connections`.
    if matches!(command, Some(Command::Messages(a)) if a.live) {
        refuse!(
            "`{shown} --live` is never allowed to the agent of a hook (hook '{name}'): \
             without --live, the thread is read from the store"
        );
    }
    // Every tool of the MCP server is checked on its own.
    // `slack react` and `slack edit` are the former spellings of `react` and
    // `edit`: allowing `react` allows both, and a hook that lists `slack
    // react` still runs that spelling.
    let current = match path {
        "slack react" => "react",
        "slack edit" => "edit",
        _ => path,
    };
    let allowed = permissions.allows_command(path) || permissions.allows_command(current);
    if path != "mcp" && !allowed {
        let group = match path.rsplit_once(' ') {
            Some((group, _)) if hooks::needs_own_name(path) => {
                format!(" (\"{group}\" does not include it)")
            }
            _ => String::new(),
        };
        refuse!(
            "`{shown}` refused: the hook '{name}' lacks the permission. \
             \"{path}\" is not in `commands` of its [permissions]{group}"
        );
    }
    let Some(command) = command else {
        return Ok(());
    };
    // What the scoped configuration and databases do not cover.
    let legacy_mute = matches!(command, Command::Mute(a) if a.migrate_legacy);
    if permissions.connections.is_some() && (matches!(path, "doctor" | "hook log") || legacy_mute) {
        refuse!(
            "`{shown}` refused: it covers every connection, and the hook '{name}' is limited by \
             `connections` in its [permissions]"
        );
    }
    let archives_list = archives_list(command);
    if archives_list && !permissions.allows_command("archive") {
        refuse!(
            "`{shown} --archive-all` refused: the hook '{name}' lacks the permission. \"archive\" \
             is not in `commands` of its [permissions]"
        );
    }
    let all_matches = |a: &crate::commands::mute::TargetArgs| a.all_matches;
    let uncounted = match command {
        _ if archives_list => true,
        Command::Archive(a) => a.before.is_some(),
        Command::Mute(a) => all_matches(&a.targets) || legacy_mute,
        Command::Unmute(a) => all_matches(&a.targets),
        _ => false,
    };
    if permissions.max_actions.is_some() && uncounted {
        refuse!(
            "`{shown}` refused: this form changes an unknown number of items, and the hook \
             '{name}' is limited by `max_actions` in its [permissions]. Name each item instead"
        );
    }
    Ok(())
}

/// Whether `command` archives the messages of a mailing list.
fn archives_list(command: &Command) -> bool {
    use crate::commands::gmail::{GmailArgs, GmailCommand};

    matches!(command, Command::Gmail(GmailArgs { command: GmailCommand::Unsubscribe(a) })
        if a.archive_all && !a.dry_run)
}

/// In remote store mode a command that is not read from the local snapshot
/// runs on the server, which does not know the hook: refuse when a
/// permission would have to be checked there.
pub fn check_hook_before_proxy(ctx: &AgentContext, command: &Command) -> anyhow::Result<()> {
    let Some(HookAgent {
        name,
        permissions: Ok(p),
    }) = &ctx.hook
    else {
        return Ok(());
    };
    let changes = !describe::changes(command).is_empty();
    let key = if p.connections.is_some() {
        "connections"
    } else if p.max_actions.is_some() && changes {
        "max_actions"
    } else {
        return Ok(());
    };
    refuse!(
        "`void {}` refused: `{key}` in the [permissions] of the hook '{name}' cannot be checked in \
         remote store mode; run the agent on the host that holds the store.",
        describe::path(command)
    )
}

/// An error for a connection or a message that was not found. When the agent
/// is limited to some connections, that is a refusal, and it says so.
pub fn not_found(message: String) -> anyhow::Error {
    // Unit tests have no application context, nor a hook.
    let ctx = std::env::var_os(HOOK_ENV_VAR).map(|_| AgentContext::detect());
    let hook = ctx.and_then(|c| c.hook);
    match hook.as_ref().and_then(|h| Some((h, h.connections()?))) {
        Some((hook, ids)) => refusal(format!(
            "{message} (the hook '{}' may only use the connections: {})",
            hook.name,
            ids.join(", ")
        )),
        None => anyhow::anyhow!(message),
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

    #[cfg(test)]
    pub fn is(&self, allowed: &str) -> bool {
        self.matches(allowed)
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

/// `Alice <alice@x.com>` also matches `alice@x.com`, the address Gmail's
/// headers are then given: same parser.
fn expand_alias(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return vec![];
    }
    let mut out = vec![trimmed.to_string()];
    let address = void_gmail::connector::mailbox_address(trimmed);
    if !address.is_empty() && address != trimmed {
        out.push(address.to_string());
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

/// The addresses of an email header, where a quoted name may hold a comma.
pub fn recipients_from_header(header: &str) -> Vec<Recipient> {
    // Not a header an honest program writes: every piece has to be allowed.
    if header.matches('"').count() % 2 == 1 || header.contains('\\') {
        return recipients_from_list(Some(header));
    }
    let mut quoted = false;
    header
        .split(|c| {
            quoted ^= c == '"';
            c == ',' && !quoted
        })
        .filter(|p| !p.trim().is_empty())
        .map(|p| Recipient::new([p]))
        .collect()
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
    let Some(HookAgent { name, permissions }) = &ctx.hook else {
        return Ok(());
    };
    let own = permissions.as_ref().ok();
    let lists_recipients = own.is_some_and(|p| p.allowed_recipients.is_some());
    let why = match (cfg.hooks.allow_send, own.and_then(|p| p.allow_send)) {
        _ if own.is_none() => "its permissions cannot be read",
        (_, Some(false)) => "`allow_send = false` in its [permissions]",
        (Some(true), _) => return Ok(()),
        (None, Some(true)) if lists_recipients => return Ok(()),
        (None, Some(true)) => {
            "`allow_send = true` in its [permissions] needs `allowed_recipients` next to it"
        }
        (Some(false), Some(true)) => {
            "`[hooks] allow_send = false` in config.toml forbids it to every hook; remove that \
             line to let hooks decide for the recipients they list"
        }
        (Some(false) | None, None) => {
            "Inbound messages can carry prompt injection, so hook agents cannot send by default"
        }
    };
    let instead = instead_of(action);
    refuse!(
        "`void {action}` is disabled for agents started by a hook (hook '{name}', {HOOK_ENV_VAR} is set): {why}. \
         {instead}, or opt in: for this hook with \
         `allow_send = true` and `allowed_recipients = [...]` in its [permissions], or for all of \
         them with `[hooks] allow_send = true` (and ideally `[hooks] allowed_recipients = [...]`) in config.toml."
    )
}

/// Refuse a message that notifies everyone in a conversation, unless the hook
/// itself allows it: `[hooks] allow_send` alone does not.
pub fn ensure_agent_may_mention_everyone(ctx: &AgentContext) -> anyhow::Result<()> {
    let Some(HookAgent { name, permissions }) = &ctx.hook else {
        return Ok(());
    };
    let own = permissions.as_ref().ok();
    if own.is_some_and(|p| p.allow_mention_everyone == Some(true)) {
        return Ok(());
    }
    refuse!(
        "`--mention-everyone` is disabled for agents started by a hook (hook '{name}', \
         {HOOK_ENV_VAR} is set): it needs `allow_mention_everyone = true` in its [permissions] \
         (`void hook edit <hook> --allow-mention-everyone`), whatever it may send."
    )
}

/// What an agent that may not send can do.
fn instead_of(action: &str) -> &'static str {
    match action {
        "gmail draft send" => "Leave the draft for the user to send",
        "gmail unsubscribe" => "Leave it to the user to unsubscribe",
        _ => "Create a draft instead with `void gmail draft create`",
    }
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
    check_lists(cfg, ctx, action, recipients)
}

/// The lists of recipients that apply to `ctx`.
fn check_lists(
    cfg: &VoidConfig,
    ctx: &AgentContext,
    action: &str,
    recipients: &[Recipient],
) -> anyhow::Result<()> {
    if ctx.hook.is_some() {
        check_allow_list(
            &cfg.hooks.allowed_recipients,
            "[hooks] allowed_recipients",
            action,
            recipients,
        )?;
    }
    if let Some((name, own)) = own_recipients(ctx) {
        let key = format!("`allowed_recipients` in the [permissions] of the hook '{name}'");
        check_listed(own, &key, action, recipients)?;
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

/// The `action` of a deletion of a sent message.
pub const DELETE_ACTION: &str = "delete";

/// Refuse a deletion outright unless the hook's own `allow_delete` is `true`.
/// Called before any lookup. A hook that may send, or that lists `delete` in
/// its `commands`, may not delete for all that.
pub fn ensure_agent_may_delete(cfg: &VoidConfig, ctx: &AgentContext) -> anyhow::Result<()> {
    let Some(HookAgent { name, permissions }) = &ctx.hook else {
        return Ok(());
    };
    let why = match permissions {
        Err(_) => "its permissions cannot be read",
        Ok(_) if cfg.hooks.allow_send == Some(false) => {
            "`[hooks] allow_send = false` in config.toml forbids it to every hook"
        }
        Ok(p) if p.allow_delete == Some(true) => return Ok(()),
        Ok(_) => {
            "it needs `allow_delete = true` in its [permissions] (`void hook edit <hook> \
             --allow-delete`), whatever it may send"
        }
    };
    refuse!(
        "`void {DELETE_ACTION}` is disabled for agents started by a hook (hook '{name}', \
         {HOOK_ENV_VAR} is set): {why}."
    )
}

/// Check the deletion of a message the user sent to `recipient`, against
/// `allow_delete` and every list of recipients that applies to `ctx`.
pub fn check_delete(
    cfg: &VoidConfig,
    ctx: &AgentContext,
    recipient: Recipient,
) -> anyhow::Result<()> {
    ensure_agent_may_delete(cfg, ctx)?;
    check_lists(cfg, ctx, DELETE_ACTION, &[recipient])
}

/// The `action` that keeps a scheduled message from leaving.
pub const CANCEL_ACTION: &str = "scheduled cancel";

/// A hook got here because it lists `scheduled cancel` ([`check_command`]).
/// `[hooks] allow_send = false` still has the last word.
pub fn ensure_agent_may_cancel(cfg: &VoidConfig, ctx: &AgentContext) -> anyhow::Result<()> {
    if let (Some(hook), Some(false)) = (&ctx.hook, cfg.hooks.allow_send) {
        refuse!(
            "`void {CANCEL_ACTION}` refused: `[hooks] allow_send = false` in config.toml forbids \
             it to every hook, '{}' included",
            hook.name
        );
    }
    Ok(())
}

/// Check that `ctx` may cancel a message to `recipients`: only one to somebody
/// it may write to.
pub fn check_cancel(
    cfg: &VoidConfig,
    ctx: &AgentContext,
    recipients: &[Recipient],
) -> anyhow::Result<()> {
    ensure_agent_may_cancel(cfg, ctx)?;
    check_lists(cfg, ctx, CANCEL_ACTION, recipients)
}

/// Start of the `action` of an answer to an invitation.
const ANSWER_ACTION: &str = "linkedin invitations ";

/// The hook's name, permissions and own `answer_invitations`, when it has one.
fn own_answers(ctx: &AgentContext) -> Option<(&str, &HookPermissions, &[InvitationAnswer])> {
    let hook = ctx.hook.as_ref()?;
    let own = hook.permissions.as_ref().ok()?;
    Some((&hook.name, own, own.answer_invitations.as_deref()?))
}

/// Refuse to `answer` invitations outright when a hook agent may not. Called
/// before any lookup; [`check_answer`] then decides for one invitation.
///
/// `answer_invitations` of the hook decides alone when it is there. Without
/// it, an answer is guarded like a message to the author.
pub fn ensure_agent_may_answer(
    cfg: &VoidConfig,
    ctx: &AgentContext,
    answer: InvitationAnswer,
) -> anyhow::Result<()> {
    let answer = answer.as_str();
    let action = format!("{ANSWER_ACTION}{answer}");
    let Some((name, _, allowed)) = own_answers(ctx) else {
        return ensure_agent_may_send(cfg, ctx, &action);
    };
    if cfg.hooks.allow_send == Some(false) {
        refuse!(
            "`void {action}` refused: `[hooks] allow_send = false` in config.toml forbids it to \
             every hook, `answer_invitations` of the hook '{name}' included"
        );
    }
    if !allowed.iter().any(|a| a.as_str() == answer) {
        refuse!(
            "`void {action}` refused: \"{answer}\" is not in `answer_invitations` of the \
             [permissions] of the hook '{name}'"
        );
    }
    Ok(())
}

/// Check an `answer` to `invitation`, a conversation ID, sent by `author`.
/// Also enforces [`ensure_agent_may_answer`].
///
/// With `answer_invitations`, a run started by a message may only answer the
/// invitation this message is. Its text is written by a stranger, so what
/// started the run is never taken from the agent: it is read from the run's
/// row in the store, which only the void that runs the hook writes.
pub fn check_answer(
    cfg: &VoidConfig,
    ctx: &AgentContext,
    run_id: Option<&str>,
    db: &Database,
    answer: InvitationAnswer,
    invitation: &str,
    author: Recipient,
) -> anyhow::Result<()> {
    ensure_agent_may_answer(cfg, ctx, answer)?;
    let action = format!("{ANSWER_ACTION}{}", answer.as_str());
    let author = [author];
    let Some((name, own, _)) = own_answers(ctx) else {
        return check_recipients(cfg, ctx, &action, &author);
    };
    let run = match run_id {
        Some(id) => db.hook_run_trigger(id, name)?,
        None => None,
    };
    match run {
        None => refuse!(
            "`void {action}` refused: cannot tell what started this run of the hook '{name}' \
             ({HOOK_RUN_ENV_VAR} is not the ID of one in progress)"
        ),
        Some(RunTrigger {
            message_id: Some(id),
            ..
        }) => {
            let message = db.get_message_exact(&id)?;
            if message.is_none_or(|m| m.conversation_id != invitation) {
                refuse!(
                    "`void {action}` refused: the hook '{name}' may only answer the invitation \
                     that started its run, and this one was started by the message '{id}'"
                );
            }
        }
        Some(RunTrigger { trigger_type, .. }) => {
            // `void hook test` needs a message, except for a schedule.
            let schedule = [TriggerKind::Schedule, TriggerKind::Test]
                .iter()
                .any(|kind| kind.as_str() == trigger_type);
            // Counted before the command began (`journal::Recorder`).
            if !schedule || own.max_actions.is_none() {
                refuse!(
                    "`void {action}` refused: no invitation started this run of the hook \
                     '{name}', which then needs a schedule and `max_actions` in its [permissions]"
                );
            }
        }
    }
    if ctx.mcp {
        check_allow_list(
            &cfg.mcp.allowed_recipients,
            "[mcp] allowed_recipients",
            &action,
            &author,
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

/// Guard the web request of `gmail unsubscribe`, which goes to a server and
/// not to a recipient. A hook got here because it lists the command, but
/// `[hooks] allow_send = false` has the last word, as for LinkedIn answers. An
/// MCP client limited to some recipients may not reach a server it cannot list.
pub fn check_unsubscribe_request(cfg: &VoidConfig, ctx: &AgentContext) -> anyhow::Result<()> {
    if let (Some(hook), Some(false)) = (&ctx.hook, cfg.hooks.allow_send) {
        refuse!(
            "`void gmail unsubscribe` refused: `[hooks] allow_send = false` in config.toml \
             forbids it to every hook, '{}' included",
            hook.name
        );
    }
    if ctx.mcp && !cfg.mcp.allowed_recipients.is_empty() {
        refuse!(
            "`void gmail unsubscribe` refused: this list is left with a web request, which \
             [mcp] allowed_recipients cannot allow. {}",
            instead_of("gmail unsubscribe")
        );
    }
    Ok(())
}

/// In remote store mode the command is proxied over SSH before recipients
/// can be resolved, and the agent marker does not travel with it. Refuse
/// when a rule would need that resolution; allow otherwise.
pub fn check_before_proxy(
    cfg: &VoidConfig,
    ctx: &AgentContext,
    action: &str,
) -> anyhow::Result<()> {
    if let Some((name, ..)) = own_answers(ctx).filter(|_| action.starts_with(ANSWER_ACTION)) {
        refuse!(
            "`void {action}` refused: `answer_invitations` in the [permissions] of the hook \
             '{name}' cannot be checked in remote store mode; run the agent on the host that \
             holds the store."
        );
    }
    if action == DELETE_ACTION {
        ensure_agent_may_delete(cfg, ctx)?;
    } else if action == CANCEL_ACTION {
        ensure_agent_may_cancel(cfg, ctx)?;
    } else {
        ensure_agent_may_send(cfg, ctx, action)?;
    }
    if has_recipient_list(cfg, ctx) {
        refuse!(
            "`void {action}` with an `allowed_recipients` list cannot be checked in remote store mode; \
             run the agent on the host that holds the store."
        );
    }
    Ok(())
}

/// Whether [`check_recipients`] compares recipients with a list for `ctx`.
pub fn has_recipient_list(cfg: &VoidConfig, ctx: &AgentContext) -> bool {
    own_recipients(ctx).is_some()
        || ctx.hook.is_some() && !cfg.hooks.allowed_recipients.is_empty()
        || ctx.mcp && !cfg.mcp.allowed_recipients.is_empty()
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

/// What `hook`'s agent may do once its permissions and the `[hooks]` settings
/// are combined, for `void hook show`. `null` is "any".
pub fn effective_permissions(cfg: &VoidConfig, hook: &Hook) -> serde_json::Value {
    let ctx = AgentContext {
        hook: Some(hook.into()),
        mcp: false,
    };
    let global = &cfg.hooks.allowed_recipients;
    let recipients = match &hook.permissions.allowed_recipients {
        None if global.is_empty() => None,
        None => Some(global.clone()),
        Some(own) => {
            let listed = |r: &String| {
                let same = |g: &String| g.trim().eq_ignore_ascii_case(r.trim());
                global.is_empty() || global.iter().any(same)
            };
            Some(own.iter().filter(|r| listed(r)).cloned().collect())
        }
    };
    let may_send = ensure_agent_may_send(cfg, &ctx, "send").is_ok();
    let answers = match &hook.permissions.answer_invitations {
        Some(own) if cfg.hooks.allow_send != Some(false) => Some(own.as_slice()),
        // Guarded like sending.
        None if may_send => None,
        _ => Some(&[][..]),
    };
    serde_json::json!({
        "commands": hook.permissions.commands,
        "connections": hook.permissions.connections,
        "allow_send": may_send,
        "allowed_recipients": recipients.map(|r: Vec<String>| redact_topics(cfg, r)),
        "allow_mention_everyone":
            may_send && hook.permissions.allow_mention_everyone == Some(true),
        "allow_delete": ensure_agent_may_delete(cfg, &ctx).is_ok(),
        "answer_invitations": answers,
        "max_actions": hook.permissions.max_actions,
    })
}

/// Hide the ntfy topics of the configuration in a list of recipients: a
/// topic works like a password.
pub fn redact_topics(cfg: &VoidConfig, recipients: Vec<String>) -> Vec<String> {
    let is_topic = |r: &str| {
        cfg.connections.iter().any(|c| {
            c.connector_type.as_str() == void_ntfy::CONNECTOR_ID
                && c.settings.get("topic").and_then(|t| t.as_str()) == Some(r)
        })
    };
    let redact = |r: String| match is_topic(r.trim()) {
        true => void_core::config::redact_token(&r),
        false => r,
    };
    recipients.into_iter().map(redact).collect()
}

/// The hook's name and its own list of recipients, when it has one.
fn own_recipients(ctx: &AgentContext) -> Option<(&str, &[String])> {
    let hook = ctx.hook.as_ref()?;
    let own = hook.permissions.as_ref().ok()?;
    Some((&hook.name, own.allowed_recipients.as_deref()?))
}

/// Check a list of config.toml, where empty means anyone.
fn check_allow_list(
    allowed: &[String],
    key: &str,
    action: &str,
    recipients: &[Recipient],
) -> anyhow::Result<()> {
    if allowed.is_empty() {
        return Ok(());
    }
    check_listed(allowed, key, action, recipients)
}

fn check_listed(
    allowed: &[String],
    key: &str,
    action: &str,
    recipients: &[Recipient],
) -> anyhow::Result<()> {
    if recipients.is_empty() {
        refuse!("`void {action}` refused: no recipient to check against {key}");
    }
    for r in recipients {
        if !allowed.iter().any(|a| r.matches(a)) {
            refuse!(
                "`void {action}` refused: recipient '{}' is not in {key}. \
                 {}, or add it to {key}.",
                r.display(),
                instead_of(action)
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

    fn agent(permissions: HookPermissions) -> Option<HookAgent> {
        Some(HookAgent {
            name: "triage".into(),
            permissions: Ok(permissions),
        })
    }

    fn hook_ctx() -> AgentContext {
        AgentContext {
            hook: agent(HookPermissions::default()),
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
        cfg.hooks.allow_send = Some(allow_send);
        cfg.hooks.allowed_recipients = hook_list.iter().map(|s| s.to_string()).collect();
        cfg.mcp.allowed_recipients = mcp_list.iter().map(|s| s.to_string()).collect();
        cfg
    }

    #[test]
    fn an_empty_marker_still_marks_a_hook() {
        assert_eq!(hook_marker(None), None);
        assert_eq!(hook_marker(Some(" triage ".into())).unwrap(), "triage");
        assert_eq!(hook_marker(Some("  ".into())).unwrap(), "(unnamed)");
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
            hook: agent(HookPermissions::default()),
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
    fn a_header_cannot_hide_a_recipient() {
        let cfg = cfg_with(true, &["alice@example.com"], &[]);
        let ok = |header: &str| {
            let all = recipients_from_header(header);
            assert!(!all.is_empty());
            check_recipients(&cfg, &hook_ctx(), "reply", &all).is_ok()
        };
        assert!(ok("alice@example.com"));
        assert!(ok("\"Doe, Alice\" <alice@example.com>"));
        for header in [
            "alice@example.com, spy@evil.com",
            "\"Doe, Alice\" <alice@example.com>, spy@evil.com",
            "\"alice@example.com\" <spy@evil.com>",
            "\"a <alice@example.com>, spy@evil.com",
            "\"a\\\" <alice@example.com>, \" spy@evil.com",
        ] {
            assert!(!ok(header), "{header}");
        }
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
            ("watch", No),
            ("contacts", No),
            ("me", No),
            ("channels", No),
            ("members", No),
            ("search", No),
            ("send", Guarded),
            ("reply", Guarded),
            ("react", RemoteNoPayload),
            ("edit", Guarded),
            // Its own permission, `allow_delete`.
            ("delete", Guarded),
            ("forward", Guarded),
            ("scheduled list", No),
            ("scheduled edit", Guarded),
            // Its own permission: no text leaves, but one the user wrote does not.
            ("scheduled cancel", Guarded),
            ("scheduled send", Guarded),
            ("download", No),
            ("avatar", No),
            // Tells the sender on WhatsApp; has a permission of its own.
            ("read", RemoteNoPayload),
            ("unread", RemoteNoPayload),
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
            // By email for some lists; also has a permission of its own.
            ("gmail unsubscribe", Guarded),
            ("gmail draft list", No),
            ("gmail draft create", Draft),
            ("gmail draft update", Draft),
            ("gmail draft delete", Draft),
            ("gmail draft send", Guarded),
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
            ("slack emoji", No),
            // An answer to someone, in the user's name and for good. The note
            // of an invitation is written by who wants it accepted.
            ("linkedin invitations list", No),
            ("linkedin invitations accept", Guarded),
            ("linkedin invitations ignore", Guarded),
            ("calendar list", No),
            ("calendar create", GuardedWithOption),
            ("calendar search", No),
            ("calendar calendars", No),
            ("calendar update", Guarded),
            ("calendar respond", GuardedWithOption),
            ("calendar delete", Guarded),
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
            guarded, 18,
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

    fn permissions(toml: &str) -> HookPermissions {
        toml::from_str(toml).unwrap()
    }

    fn ctx_with(toml: &str) -> AgentContext {
        AgentContext {
            hook: agent(permissions(toml)),
            mcp: false,
        }
    }

    fn command(line: &str) -> Command {
        use clap::Parser;
        let argv = std::iter::once("void").chain(line.split(' '));
        crate::cli::Cli::try_parse_from(argv)
            .unwrap()
            .command
            .unwrap()
    }

    fn refused(ctx: &AgentContext, line: &str) -> Option<String> {
        let err = check_command(ctx, Some(&command(line))).err()?;
        assert!(is_refusal(&err));
        Some(err.to_string())
    }

    #[test]
    fn commands_are_limited_to_the_list() {
        let ctx = ctx_with("commands = [\"inbox\", \"gmail draft\"]");
        assert_eq!(refused(&ctx, "inbox"), None);
        assert_eq!(refused(&ctx, "gmail drafts"), None);
        assert_eq!(refused(&ctx, "mcp"), None);
        let err = refused(&ctx, "archive m1").unwrap();
        assert!(
            err.contains("'triage'") && err.contains("\"archive\""),
            "{err}"
        );
        assert!(check_command(&ctx, None).is_err());
        // The former spelling is the same command.
        assert!(refused(&ctx, "gmail forward m1 --to a@x.com").is_some());
        assert!(check_command(&hook_ctx(), None).is_ok());
        assert_eq!(refused(&AgentContext::default(), "setup"), None);
    }

    /// Hooks that list `gmail draft` were written when it could not send.
    #[test]
    fn a_group_of_draft_commands_does_not_send() {
        let send = "gmail draft send r-1";
        for own in [
            "",
            "\nallow_send = true\nallowed_recipients = [\"a@x.com\"]",
        ] {
            for listed in ["gmail draft", "gmail", "send", "gmail draft create"] {
                let ctx = ctx_with(&format!("commands = [\"{listed}\"]{own}"));
                let err = refused(&ctx, send).expect(listed);
                assert!(err.contains("does not include it"), "{err}");
            }
        }
        // Named, it still needs the permission to send.
        let ctx = ctx_with("commands = [\"gmail draft send\"]");
        assert_eq!(refused(&ctx, send), None);
        let err = ensure_agent_may_send(&VoidConfig::default(), &ctx, "gmail draft send");
        let err = err.unwrap_err().to_string();
        assert!(!err.contains("gmail draft create"), "{err}");
    }

    #[test]
    fn marking_as_read_is_off_unless_the_hook_lists_it() {
        for permissions in [
            "",
            "allow_send = true",
            "commands = [\"archive\", \"inbox\"]",
            "commands = [\"unread\"]",
        ] {
            let err = refused(&ctx_with(permissions), "read m1").expect(permissions);
            assert!(err.contains("\"read\" is not in"), "{err}");
        }
        assert!(refused(&ctx_with(""), "unread m1").is_some());
        let own = ctx_with("commands = [\"read\"]\nmax_actions = 2");
        assert_eq!(refused(&own, "read m1 c1"), None);
        assert!(refused(&own, "unread m1").is_some());
        assert_eq!(refused(&AgentContext::default(), "read m1"), None);
    }

    #[test]
    fn unsubscribing_is_off_unless_the_hook_lists_it() {
        let line = "gmail unsubscribe m1";
        let all = "gmail unsubscribe m1 --archive-all";
        for permissions in [
            "",
            "allow_send = true\nallowed_recipients = [\"a@x.com\"]",
            "commands = [\"gmail\"]",
            "commands = [\"archive\", \"send\"]",
        ] {
            let ctx = ctx_with(permissions);
            for line in [line, all, "gmail unsubscribe m1 --dry-run"] {
                let err = refused(&ctx, line).expect(permissions);
                assert!(err.contains("\"gmail unsubscribe\" is not in"), "{err}");
            }
        }
        let own = ctx_with("commands = [\"gmail unsubscribe\"]");
        assert_eq!(refused(&own, line), None);
        let err = refused(&own, all).unwrap();
        assert!(err.contains("\"archive\" is not in"), "{err}");
        let both = "commands = [\"gmail unsubscribe\", \"archive\"]";
        assert_eq!(refused(&ctx_with(both), all), None);
        let limited = ctx_with(&format!("{both}\nmax_actions = 5"));
        assert_eq!(refused(&limited, line), None);
        assert!(refused(&limited, all).unwrap().contains("max_actions"));
        assert_eq!(refused(&AgentContext::default(), all), None);

        // The email is a send.
        let to = [Recipient::new(["leave@list.example"])];
        let check = |ctx| check_recipients(&VoidConfig::default(), ctx, "gmail unsubscribe", &to);
        let err = check(&own).unwrap_err().to_string();
        assert!(!err.contains("gmail draft create"), "{err}");
        assert!(check(&AgentContext::default()).is_ok());
    }

    #[test]
    fn the_unsubscribe_request_is_guarded() {
        let open = cfg_with(false, &[], &[]);
        let limited = cfg_with(false, &[], &["me@example.com"]);
        assert!(check_unsubscribe_request(&open, &mcp_ctx()).is_ok());
        assert!(check_unsubscribe_request(&limited, &mcp_ctx()).is_err());
        assert!(check_unsubscribe_request(&limited, &AgentContext::default()).is_ok());
        // `[hooks] allow_send`: absent, then false.
        assert!(check_unsubscribe_request(&VoidConfig::default(), &hook_ctx()).is_ok());
        assert!(check_unsubscribe_request(&open, &hook_ctx()).is_err());
    }

    #[test]
    fn react_allows_its_slack_spelling_but_not_the_reverse() {
        let (new, old) = ("react m1 --remove", "slack react m1 --emoji eyes");
        let ctx = ctx_with("commands = [\"react\"]");
        assert_eq!(refused(&ctx, new), None);
        assert_eq!(refused(&ctx, old), None);
        assert!(refused(&ctx, "slack edit m1 --message x").is_some());
        let ctx = ctx_with("commands = [\"edit\"]");
        assert_eq!(refused(&ctx, "slack edit m1 --message x"), None);
        let ctx = ctx_with("commands = [\"slack edit\"]");
        assert!(refused(&ctx, "edit m1 --message x").is_some());
        for listed in ["slack react", "slack"] {
            let ctx = ctx_with(&format!("commands = [\"{listed}\"]"));
            assert_eq!(refused(&ctx, old), None, "{listed}");
            assert!(refused(&ctx, new).is_some(), "{listed}: Slack only");
        }
    }

    #[test]
    fn a_hook_reads_threads_from_the_store_only() {
        let parse = |args: &[&str]| {
            let argv = ["void", "messages", "--thread", "m1"].iter().chain(args);
            <crate::cli::Cli as clap::Parser>::try_parse_from(argv)
                .unwrap()
                .command
        };
        assert!(check_command(&hook_ctx(), parse(&[]).as_ref()).is_ok());
        let err = check_command(&hook_ctx(), parse(&["--live"]).as_ref()).unwrap_err();
        assert!(
            is_refusal(&err) && err.to_string().contains("--live"),
            "{err}"
        );
        assert!(check_command(&AgentContext::default(), parse(&["--live"]).as_ref()).is_ok());
    }

    #[test]
    fn administration_is_never_for_hooks() {
        let listed = ctx_with("commands = [\"hook\", \"config\", \"sync\", \"setup\"]");
        for ctx in [&hook_ctx(), &listed] {
            for line in [
                "setup",
                "sync start",
                "sync stop",
                "sync clear",
                "config set hn min_score 3",
                "hn keywords add rust",
                "hook edit h --allow-send=true",
                "hook create --name h --trigger new_message --prompt p",
                "hook test h",
            ] {
                assert!(refused(ctx, line).unwrap().contains("never"), "{line}");
            }
            for line in ["sync status", "config get hn", "hook list", "hook log"] {
                assert_eq!(refused(ctx, line), None, "{line}");
            }
        }
        // Not even when listed, whichever connections it asks for.
        for ctx in [&hook_ctx(), &ctx_with("commands = [\"watch\"]")] {
            for line in ["watch", "watch --full --connection a"] {
                assert!(refused(ctx, line).unwrap().contains("never"), "{line}");
            }
        }
        for line in ["update", "remote update", "remote refresh"] {
            assert!(refused(&hook_ctx(), line).is_some(), "{line}");
        }
    }

    #[test]
    fn an_unreadable_hook_may_do_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = |name: &str| AgentContext {
            hook: Some(HookAgent::load(name, dir.path())),
            mcp: false,
        };
        let err = refused(&ctx("triage"), "inbox").unwrap();
        assert!(err.contains("no such hook"), "{err}");
        assert_eq!(ctx("triage").hook.unwrap().connections(), Some(&[][..]));
        let mut open = VoidConfig::default();
        open.hooks.allow_send = Some(true);
        assert!(ensure_agent_may_send(&open, &ctx("triage"), "send").is_err());

        let mut hook = Hook::new("Triage", hooks::Trigger::new_message(None), "p");
        hooks::create_hook(dir.path(), &hook, false).unwrap();
        assert_eq!(refused(&ctx("Triage"), "inbox"), None);
        // A second file with the same name and other permissions.
        hook.permissions.max_actions = Some(1);
        std::fs::write(dir.path().join("b.toml"), toml::to_string(&hook).unwrap()).unwrap();
        let err = refused(&ctx("Triage"), "inbox").unwrap();
        assert!(err.contains("several files"), "{err}");
    }

    #[test]
    fn what_cannot_be_limited_is_refused() {
        let connections = ctx_with("connections = [\"me@example.com\"]");
        for line in ["doctor", "hook log", "mute --migrate-legacy"] {
            assert!(refused(&connections, line).is_some(), "{line}");
        }
        assert_eq!(refused(&connections, "archive --before 2024-01-01"), None);
        let max = ctx_with("max_actions = 5");
        for line in [
            "archive --before 2024-01-01",
            "mute a --all-matches",
            "unmute a --all-matches",
        ] {
            assert!(refused(&max, line).unwrap().contains("max_actions"));
        }
        assert_eq!(refused(&max, "archive m1"), None);
        assert_eq!(refused(&max, "doctor"), None);
    }

    /// `[hooks] allow_send` (absent, true, false) against the hook's own.
    #[test]
    fn a_hook_sends_to_its_own_recipients_unless_config_forbids_it() {
        let own = "allow_send = true\nallowed_recipients = [\"receipts@example.com\"]";
        let to = |r: &str| [Recipient::new([r])];
        let check = |global: Option<bool>, list: &[&str], own: &str, r: &str| {
            let mut cfg = VoidConfig::default();
            cfg.hooks.allow_send = global;
            cfg.hooks.allowed_recipients = list.iter().map(|s| s.to_string()).collect();
            check_recipients(&cfg, &ctx_with(own), "forward", &to(r)).is_ok()
        };
        let receipts = "receipts@example.com";
        assert!(check(None, &[], own, receipts));
        assert!(!check(None, &[], own, "spy@example.com"));
        assert!(!check(Some(false), &[], own, receipts), "an explicit no");
        assert!(!check(None, &[], "allow_send = true", receipts), "no list");
        assert!(!check(
            None,
            &[],
            "allowed_recipients = [\"receipts@example.com\"]",
            receipts
        ));
        // Narrowing what config.toml opens, and never past its list.
        assert!(check(Some(true), &[], "", "anyone@example.com"));
        assert!(!check(Some(true), &[], "allow_send = false", receipts));
        assert!(!check(Some(true), &[], own, "spy@example.com"));
        assert!(!check(Some(true), &["me@example.com"], own, receipts));
        assert!(!check(None, &["me@example.com"], own, receipts));
        assert!(!check(Some(true), &[], "allowed_recipients = []", receipts));
    }

    /// Off by default, whatever else the hook may do.
    #[test]
    fn a_deletion_needs_its_own_permission() {
        let check = |global: Option<bool>, list: &[&str], own: &str| {
            let mut cfg = VoidConfig::default();
            cfg.hooks.allow_send = global;
            cfg.hooks.allowed_recipients = list.iter().map(|s| s.to_string()).collect();
            let ctx = ctx_with(own);
            let direct = check_delete(&cfg, &ctx, Recipient::new(["C1"]));
            // Never laxer before the proxy, where the lists cannot be checked.
            let proxied = check_before_proxy(&cfg, &ctx, DELETE_ACTION);
            assert!(direct.is_ok() || proxied.is_err(), "{own}");
            direct.is_ok()
        };
        let all_else = "commands = [\"delete\"]\nallow_send = true\nallowed_recipients = [\"C1\"]";
        assert!(!check(Some(true), &[], ""));
        assert!(!check(Some(true), &[], all_else));
        assert!(!check(Some(true), &[], "allow_delete = false"));
        let own = "allow_delete = true";
        assert!(check(None, &[], own));
        assert!(!check(Some(false), &[], own), "an explicit no");
        assert!(!check(None, &["C2"], own));
        assert!(check(None, &["C1"], own));
        let listed = |r: &str| format!("{own}\nallowed_recipients = [\"{r}\"]");
        assert!(check(None, &[], &listed("C1")));
        assert!(!check(None, &[], &listed("C2")));

        // It is not a permission to send, nor to edit.
        let cfg = VoidConfig::default();
        assert!(ensure_agent_may_send(&cfg, &ctx_with(own), "edit").is_err());

        // A person deletes; an MCP client does within its list.
        let person = AgentContext::default();
        assert!(check_delete(&cfg, &person, Recipient::new(["C1"])).is_ok());
        let mcp = AgentContext {
            hook: None,
            mcp: true,
        };
        assert!(check_delete(&cfg, &mcp, Recipient::new(["C1"])).is_ok());
        let mut cfg = cfg;
        cfg.mcp.allowed_recipients = vec!["C2".into()];
        assert!(check_delete(&cfg, &mcp, Recipient::new(["C1"])).is_err());
        assert!(check_before_proxy(&cfg, &mcp, DELETE_ACTION).is_err());
    }

    /// Every way an answer is decided, for a run started by the invitation
    /// `li-invitation-1`, by another message, by a schedule or by nothing known.
    #[test]
    fn an_answer_is_limited_to_what_started_the_run() {
        use void_core::hooks::HookRunStart;
        use void_core::test_fixtures::{make_conversation, make_message};
        use InvitationAnswer::{Accept, Ignore};

        let db = Database::open_in_memory().unwrap();
        for id in ["li-invitation-1", "li-invitation-2", "chat"] {
            db.upsert_conversation(&make_conversation(id, "li", id))
                .unwrap();
            let message = make_message(&format!("{id}-message"), id, "li", "x", 1);
            db.upsert_message(&message).unwrap();
        }
        let start = |run_id, hook_name, kind: TriggerKind, message_id| {
            let run = HookRunStart {
                run_id,
                hook_name,
                trigger_type: kind.as_str(),
                started_at: 1,
                message_id,
                input_prompt: "p",
            };
            db.start_hook_run(&run).unwrap();
        };
        let invitation = Some("li-invitation-1-message");
        start("run", "triage", TriggerKind::NewMessage, invitation);
        start("tested", "triage", TriggerKind::Test, invitation);
        start("over", "triage", TriggerKind::NewMessage, invitation);
        db.finish_hook_run("over", 1, &Err(anyhow::anyhow!("x")))
            .unwrap();
        start("other-hook", "other", TriggerKind::NewMessage, invitation);
        let chat = Some("chat-message");
        start("chat", "triage", TriggerKind::NewMessage, chat);
        start("gone", "triage", TriggerKind::NewMessage, Some("deleted"));
        start("nothing", "triage", TriggerKind::NewMessage, None);
        start("schedule", "triage", TriggerKind::Schedule, None);

        let check_as = |cfg: &VoidConfig, ctx: &AgentContext, run, answer, id: &str| {
            let author = Recipient::new([id, "ACoBOB"]);
            let checked = check_answer(cfg, ctx, run, &db, answer, id, author);
            if let Err(e) = &checked {
                assert!(is_refusal(e), "{e}");
            }
            checked.is_ok()
        };
        let default = VoidConfig::default();
        let both = "answer_invitations = [\"accept\", \"ignore\"]";
        let check =
            |toml: &str, run, answer, id| check_as(&default, &ctx_with(toml), run, answer, id);
        let (one, two) = ("li-invitation-1", "li-invitation-2");

        for run in ["run", "tested"] {
            assert!(check(both, Some(run), Accept, one), "{run}");
            assert!(check(both, Some(run), Ignore, one), "{run}");
            assert!(!check(both, Some(run), Accept, two), "{run}");
            assert!(!check("", Some(run), Accept, one), "no permission");
        }
        let accept = "answer_invitations = [\"accept\"]";
        assert!(check(accept, Some("run"), Accept, one));
        assert!(!check(accept, Some("run"), Ignore, one));
        for run in ["over", "other-hook", "chat", "gone", "nothing", "forged"] {
            assert!(!check(both, Some(run), Accept, one), "{run}");
        }
        assert!(!check(both, None, Accept, one));
        // `max_actions` does not free a run that a message started.
        let limited = format!("{both}\nmax_actions = 5");
        assert!(!check(&limited, Some("run"), Accept, two));
        assert!(!check(&limited, Some("nothing"), Accept, two));
        assert!(check(&limited, Some("schedule"), Accept, two));
        assert!(!check(both, Some("schedule"), Accept, two), "no limit");

        // config.toml: its refusal wins, and what it opens stays narrowed.
        let global = |allow| cfg_with(allow, &[], &[]);
        let hook = ctx_with(accept);
        assert!(!check_as(&global(false), &hook, Some("run"), Accept, one));
        assert!(!check_as(&global(true), &hook, Some("run"), Ignore, one));
        assert!(!check_as(&global(true), &hook, Some("run"), Accept, two));
        assert!(check_as(&global(true), &hook_ctx(), None, Accept, two));

        // It is not a permission to send.
        for action in ["send", "reply", "forward"] {
            assert!(ensure_agent_may_send(&default, &hook, action).is_err());
        }

        // Through MCP, its own list applies too.
        let mcp = AgentContext { mcp: true, ..hook };
        let listed = |r| cfg_with(true, &[], &[r]);
        assert!(check_as(&listed("acobob"), &mcp, Some("run"), Accept, one));
        assert!(!check_as(&listed("x"), &mcp, Some("run"), Accept, one));
    }

    #[test]
    fn effective_answers_follow_the_config() {
        let answers = |global: Option<bool>, toml: &str| {
            let mut hook = Hook::new("h", hooks::Trigger::new_message(None), "p");
            hook.permissions = permissions(toml);
            let mut cfg = VoidConfig::default();
            cfg.hooks.allow_send = global;
            effective_permissions(&cfg, &hook)["answer_invitations"].take()
        };
        let own = "answer_invitations = [\"accept\"]";
        let (none, accept) = (serde_json::json!([]), serde_json::json!(["accept"]));
        assert_eq!(answers(None, own), accept);
        assert_eq!(answers(Some(true), own), accept);
        assert_eq!(answers(Some(false), own), none);
        assert_eq!(answers(None, ""), none);
        assert_eq!(answers(Some(true), ""), serde_json::Value::Null);
    }

    #[test]
    fn effective_permissions_combine_both_levels() {
        let mut hook = Hook::new("h", hooks::Trigger::new_message(None), "p");
        let mut cfg = VoidConfig::default();
        cfg.hooks.allowed_recipients = vec!["Me@example.com".into()];
        let shown = effective_permissions(&cfg, &hook);
        assert_eq!(shown["allow_send"], false);
        assert_eq!(shown["commands"], serde_json::Value::Null);
        assert_eq!(shown["allowed_recipients"][0], "Me@example.com");
        hook.permissions = permissions(
            "allow_send = true\nallowed_recipients = [\"me@example.com\", \"b@example.com\"]",
        );
        let shown = effective_permissions(&cfg, &hook);
        assert_eq!(shown["allow_send"], true);
        assert_eq!(
            shown["allowed_recipients"],
            serde_json::json!(["me@example.com"])
        );
    }

    #[test]
    fn a_proxied_command_is_refused_when_a_permission_needs_the_store() {
        let check = |toml: &str, line: &str| {
            check_hook_before_proxy(&ctx_with(toml), &command(line)).is_ok()
        };
        assert!(check("commands = [\"archive\"]", "archive m1"));
        assert!(!check("connections = [\"a\"]", "gmail search x"));
        assert!(!check("max_actions = 3", "archive m1"));
        assert!(check("max_actions = 3", "gmail search x"));

        // The server does not know what started the run.
        let own = ctx_with("answer_invitations = [\"accept\"]");
        for cfg in [VoidConfig::default(), cfg_with(true, &[], &[])] {
            let error = check_before_proxy(&cfg, &own, "linkedin invitations accept");
            let error = error.unwrap_err().to_string();
            assert!(error.contains("remote store mode"), "{error}");
        }
        assert!(check_before_proxy(&cfg_with(true, &[], &[]), &own, "send").is_ok());
        assert!(check_before_proxy(&VoidConfig::default(), &own, "send").is_err());
    }
}
