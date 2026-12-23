use crate::output::resolve_connector_filter;
use crate::service::{describe, guard};
use void_core::hooks::{
    self, ActiveWindow, Hook, HookPermissions, MessageFilter, PromptConfig, Trigger, Weekday,
};

/// Remote mode: the daemon on the remote host never reads this machine's
/// hooks. Say so on stderr, since `hook list` shows the remote set.
pub(crate) fn warn_local_hooks_ignored(local_dir: &std::path::Path) {
    let files = hooks::hook_files(local_dir);
    if let Some(message) = local_hooks_ignored_message(local_dir, &files) {
        for l in message.lines() {
            match l.strip_prefix("       ") {
                Some(more) => crate::ui::detail(7, more),
                None => crate::ui::line(l),
            }
        }
    }
}

fn local_hooks_ignored_message(
    local_dir: &std::path::Path,
    files: &[std::path::PathBuf],
) -> Option<String> {
    if files.is_empty() {
        return None;
    }
    let names = files
        .iter()
        .filter_map(|f| f.file_stem().and_then(|s| s.to_str()))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "[warn] store.mode = \"remote\": {} local hook(s) in {} are ignored ({names}).\n       \
         The remote sync daemon only loads hooks from the remote host. \
         Copy them with `void hook push`.",
        files.len(),
        local_dir.display()
    ))
}

pub(crate) fn cmd_push(dir: &std::path::Path, names: &[String]) -> anyhow::Result<()> {
    if !crate::context::is_remote() {
        anyhow::bail!(
            "`void hook push` only applies to store.mode = \"remote\"; hooks in {} are already used by the local daemon",
            dir.display()
        );
    }
    let files = select_hook_files(dir, names)?;
    if files.is_empty() {
        anyhow::bail!("No hook files (*.toml) in {}", dir.display());
    }
    let remote_dir = crate::context::get()
        .push_hooks(&files)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    for file in &files {
        eprintln!("Pushed {} -> {remote_dir}/", file.display());
    }
    eprintln!(
        "The remote daemon picks up hook changes within seconds (a daemon running an \
         older void release must be restarted). Check with `void hook list`."
    );
    Ok(())
}

/// Hook files to push: every `*.toml` in `dir`, or the files defining the
/// hooks named in `names`.
fn select_hook_files(
    dir: &std::path::Path,
    names: &[String],
) -> anyhow::Result<Vec<std::path::PathBuf>> {
    if names.is_empty() {
        return Ok(hooks::hook_files(dir));
    }
    names
        .iter()
        .map(|name| {
            hooks::find_hook_file(dir, name)
                .map(|(path, _)| path)
                .map_err(|_| anyhow::anyhow!("Hook '{name}' not found in {}", dir.display()))
        })
        .collect()
}

pub(crate) fn cmd_list(dir: &std::path::Path) -> anyhow::Result<()> {
    let hooks = hooks::load_hooks(dir).into_iter().map(shown);
    crate::output::emit(hooks.collect::<Vec<_>>())
}

/// `hook` as it may be printed: ntfy topics are secrets.
fn shown(mut hook: Hook) -> Hook {
    let recipients = hook.permissions.allowed_recipients.take();
    hook.permissions.allowed_recipients =
        recipients.map(|r| guard::redact_topics(crate::context::config(), r));
    hook
}

/// Print `hook`, with what its agent may do all settings combined.
pub(super) fn emit_hook(hook: Hook) -> anyhow::Result<()> {
    let effective = guard::effective_permissions(crate::context::config(), &hook);
    let mut value = serde_json::to_value(shown(hook))?;
    value["effective_permissions"] = effective;
    crate::output::emit(value)
}

/// `current` changed by the permission options given, checked.
pub(super) fn permissions(
    current: &HookPermissions,
    args: &super::PermissionArgs,
) -> anyhow::Result<HookPermissions> {
    let mut p = current.clone();
    if !args.allow_command.is_empty() {
        let known = args.allow_command.iter().map(|name| {
            let path = describe::known_command(name).ok_or_else(|| {
                anyhow::anyhow!(
                    "unknown command '{name}': give a command of `void --help`, such as \
                     \"gmail draft create\", or a group, such as \"gmail draft\""
                )
            })?;
            if guard::never_for_hooks(&path) && path.contains(' ')
                || matches!(path.as_str(), "setup" | "update" | "watch")
            {
                anyhow::bail!("`void {path}` is never allowed to a hook's agent");
            }
            Ok(path)
        });
        p.commands = Some(known.collect::<anyhow::Result<_>>()?);
    }
    if !args.allow_connection.is_empty() {
        let connections = &crate::context::config().connections;
        for id in &args.allow_connection {
            if !connections.iter().any(|c| c.id.eq_ignore_ascii_case(id)) {
                eprintln!("[warn] no connection '{id}' in config.toml");
            }
        }
        p.connections = Some(args.allow_connection.clone());
    }
    if !args.allow_recipient.is_empty() {
        p.allowed_recipients = Some(args.allow_recipient.clone());
    }
    if !args.allow_invitation_answer.is_empty() {
        p.answer_invitations = Some(args.allow_invitation_answer.clone());
    }
    p.allow_send = args.allow_send.or(p.allow_send);
    p.allow_mention_everyone = args.allow_mention_everyone.or(p.allow_mention_everyone);
    p.allow_delete = args.allow_delete.or(p.allow_delete);
    p.max_actions = args.max_actions.or(p.max_actions);
    if p.allow_send == Some(true) && p.allowed_recipients.is_none() {
        anyhow::bail!("--allow-send needs --allow-recipient: name who the agent may write to");
    }
    Ok(p)
}

/// The filters given on the command line, checked.
pub(super) fn message_filter(args: &super::FilterArgs) -> anyhow::Result<MessageFilter> {
    fn list<T: Clone>(values: &[T]) -> Option<Vec<T>> {
        (!values.is_empty()).then(|| values.to_vec())
    }
    let filter = MessageFilter {
        connection: args.connection.clone(),
        from: list(&args.from),
        conversation: list(&args.conversation),
        kind: list(&args.kind),
        pattern: args.pattern.clone(),
        mentions_me: args.mentions_me.then_some(true),
    };
    filter.validate().map_err(|e| anyhow::anyhow!(e))?;
    Ok(filter)
}

/// The prompt given inline or in a file, if any.
pub(super) fn read_prompt(
    prompt: Option<&str>,
    prompt_file: Option<&str>,
) -> anyhow::Result<Option<String>> {
    match (prompt, prompt_file) {
        (Some(text), _) => Ok(Some(text.to_string())),
        (_, Some(path)) => std::fs::read_to_string(path)
            .map(Some)
            .map_err(|e| anyhow::anyhow!("Cannot read prompt file '{path}': {e}")),
        _ => Ok(None),
    }
}

/// `--active-days` as weekdays.
pub(super) fn parse_days(days: &str) -> anyhow::Result<Vec<Weekday>> {
    days.split(',')
        .map(|s| {
            Weekday::parse(s.trim()).ok_or_else(|| {
                anyhow::anyhow!(
                    "Invalid day '{}'. Use: mon,tue,wed,thu,fri,sat,sun",
                    s.trim()
                )
            })
        })
        .collect()
}

/// Options that say nothing about a schedule.
pub(super) const NEW_MESSAGE_ONLY: &str =
    "--connector, --max-message-age-secs and the message filters (--connection, --from, \
     --conversation, --kind, --match, --mentions-me) only apply to new_message triggers";

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_create(
    dir: &std::path::Path,
    name: &str,
    trigger: super::TriggerKind,
    connector: Option<&str>,
    filter: &super::FilterArgs,
    cron: Option<&str>,
    prompt: Option<&str>,
    prompt_file: Option<&str>,
    max_turns: usize,
    timeout_secs: u64,
    max_message_age_secs: Option<u64>,
    agent: &str,
    extra_args: &[String],
    runner: &super::RunnerArgs,
    active_days: Option<&str>,
    active_start: Option<&str>,
    active_end: Option<&str>,
    active_utc_offset: Option<i32>,
    permission_args: &super::PermissionArgs,
    force: bool,
) -> anyhow::Result<()> {
    let prompt_text = read_prompt(prompt, prompt_file)?
        .ok_or_else(|| anyhow::anyhow!("Provide --prompt or --prompt-file"))?;

    let resolved_connector = resolve_connector_filter(connector)?;

    let filter = message_filter(filter)?;

    let trigger = match trigger {
        super::TriggerKind::NewMessage if cron.is_some() => {
            anyhow::bail!("--cron only applies to schedule triggers")
        }
        super::TriggerKind::NewMessage => Trigger::NewMessage {
            connector: resolved_connector,
            filter,
        },
        super::TriggerKind::Schedule
            if !filter.is_empty()
                || resolved_connector.is_some()
                || max_message_age_secs.is_some() =>
        {
            anyhow::bail!(NEW_MESSAGE_ONLY)
        }
        super::TriggerKind::Schedule => {
            let cron_expr =
                cron.ok_or_else(|| anyhow::anyhow!("--cron is required for schedule triggers"))?;
            Trigger::Schedule {
                cron: cron_expr.to_string(),
            }
        }
    };

    let active_window = if let Some(days_str) = active_days {
        Some(ActiveWindow {
            days: parse_days(days_str)?,
            start: active_start.unwrap_or("00:00").to_string(),
            end: active_end.unwrap_or("24:00").to_string(),
            utc_offset_hours: active_utc_offset,
        })
    } else {
        None
    };

    let hook = Hook {
        name: name.trim().to_string(),
        enabled: true,
        max_turns,
        timeout_secs,
        max_message_age_secs: max_message_age_secs.unwrap_or(hooks::DEFAULT_MAX_MESSAGE_AGE_SECS),
        agent: agent.to_string(),
        extra_args: extra_args.to_vec(),
        runner: runner.apply(hooks::Runner::Host)?,
        active_window,
        permissions: permissions(&HookPermissions::default(), permission_args)?,
        trigger,
        prompt: PromptConfig { text: prompt_text },
    };

    hook.validate().map_err(|e| anyhow::anyhow!(e))?;

    let path = hooks::create_hook(dir, &hook, force)?;
    eprintln!("Hook '{}' created: {}", hook.name, path.display());
    print_next_run(&hook);
    Ok(())
}

/// Tell when a schedule hook runs next.
pub(super) fn print_next_run(hook: &Hook) {
    if let Trigger::Schedule { cron } = &hook.trigger {
        if let Some(next) = std::str::FromStr::from_str(cron)
            .ok()
            .and_then(|c: croner::Cron| hooks::next_cron_fire(&c, chrono::Utc::now()))
        {
            eprintln!(
                "Next run: {} (cron is evaluated in this machine's local time)",
                next.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M %:z")
            );
        }
    }
}

pub(crate) fn cmd_show(dir: &std::path::Path, name: &str) -> anyhow::Result<()> {
    emit_hook(hooks::find_hook(dir, name)?)
}

pub(crate) fn cmd_delete(dir: &std::path::Path, name: &str) -> anyhow::Result<()> {
    if hooks::delete_hook(dir, name)? {
        eprintln!("Hook '{}' deleted.", name);
    } else {
        anyhow::bail!("Hook '{}' not found", name);
    }
    Ok(())
}

pub(crate) fn cmd_toggle(dir: &std::path::Path, name: &str, enabled: bool) -> anyhow::Result<()> {
    if hooks::update_hook_enabled(dir, name, enabled)? {
        let state = if enabled { "enabled" } else { "disabled" };
        eprintln!("Hook '{}' {}.", name, state);
    } else {
        anyhow::bail!("Hook '{}' not found", name);
    }
    Ok(())
}

pub(crate) async fn cmd_test(
    dir: &std::path::Path,
    name: &str,
    message_id: Option<&str>,
) -> anyhow::Result<()> {
    let hook = hooks::find_hook(dir, name)?;

    let msg = match (&hook.trigger, message_id) {
        (Trigger::NewMessage { .. }, Some(mid)) => {
            let db = crate::context::open_db()?;
            let msg = super::super::resolve::resolve_message(&db, mid)?;
            let with_mentions = |resolve| -> anyhow::Result<_> {
                let mut msg = [msg.clone()];
                db.fill_mentions(&mut msg, resolve)?;
                let [msg] = msg;
                Ok(msg)
            };
            let conversation = db.get_conversation(&msg.conversation_id)?;
            match hook
                .trigger
                .message_rejection(&with_mentions(false)?, conversation.as_ref())
                .map_err(|e| anyhow::anyhow!("Hook '{}' never runs: {e}", hook.name))?
            {
                Some(rejection) => {
                    eprintln!(
                        "Message {} does not match hook '{}': rejected by {rejection}.\n\
                         The agent was not started.",
                        msg.id, hook.name
                    );
                    return Ok(());
                }
                None => eprintln!("Message {} matches hook '{}'.", msg.id, hook.name),
            }
            Some(with_mentions(true)?)
        }
        (Trigger::NewMessage { .. }, None) => {
            anyhow::bail!(
                "new_message hooks require --message-id for testing.\n\
                 Example: void hook test {} --message-id <id>",
                name
            );
        }
        (Trigger::Schedule { .. }, _) => None,
    };

    let prompt = hooks::expand_placeholders(&hook.prompt.text, msg.as_ref());
    eprintln!(
        "Executing hook '{}' (agent: {}, max_turns: {})...\n",
        hook.name, hook.agent, hook.max_turns
    );

    let db = crate::context::open_db_writable()
        .map_err(|e| eprintln!("[warn] this run will not be in `void hook log`: {e}"))
        .ok();
    // The agent runs in its own process group: Ctrl+C has to be passed on.
    let cancel = tokio_util::sync::CancellationToken::new();
    let on_ctrl_c = cancel.clone();
    let ctrl_c = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_ctrl_c.cancel();
        }
    });
    let result = hooks::run_recorded(
        &hook,
        &prompt,
        hooks::TriggerKind::Test,
        msg.as_ref().map(|m| m.id.as_str()),
        db.as_ref(),
        &crate::service::container::agent_executor(),
        &cancel,
    )
    .await;
    ctrl_c.abort();
    let exec = result?;
    if !exec.success() {
        println!("{}", exec.raw_output);
        anyhow::bail!(
            "hook failed: {}",
            exec.error.as_deref().unwrap_or("unknown error")
        );
    }
    println!("{}", exec.result_summary);
    Ok(())
}

/// `void hook log`: each execution with the count of its actions.
pub(crate) fn cmd_log(query: &hooks::HookLogQuery<'_>) -> anyhow::Result<()> {
    let db = crate::context::open_db()?;
    let logs = db.list_hook_logs(query)?;
    let run_ids: Vec<&str> = logs.iter().filter_map(|l| l.run_id.as_deref()).collect();
    let counts = db.hook_action_counts(&run_ids)?;
    let mut rows = Vec::new();
    for log in &logs {
        let of_run = log.run_id.as_ref().and_then(|id| counts.get(id));
        let mut row = with_fields(log, &of_run.cloned().unwrap_or_default())?;
        if !query.full {
            row.remove("input_prompt");
            row.remove("raw_output");
        }
        rows.push(row);
    }
    crate::output::emit(rows)
}

/// `void hook log --id`: one execution in full, with its actions.
pub(crate) fn cmd_log_detail(id: i64) -> anyhow::Result<()> {
    let db = crate::context::open_db()?;
    let Some(log) = db.get_hook_log(id)? else {
        anyhow::bail!("Log entry #{id} not found. Run `void hook log` to list available entries.");
    };
    let actions = match &log.run_id {
        Some(run_id) => db.hook_actions(run_id)?,
        None => Vec::new(),
    };
    crate::output::emit(with_fields(
        &log,
        &serde_json::json!({ "actions": actions }),
    )?)
}

/// `log` as a JSON object, with the fields of `more`.
fn with_fields(
    log: &hooks::HookLog,
    more: &impl serde::Serialize,
) -> anyhow::Result<serde_json::Map<String, serde_json::Value>> {
    let mut row: serde_json::Map<_, _> = serde_json::from_value(serde_json::to_value(log)?)?;
    let more: serde_json::Map<_, _> = serde_json::from_value(serde_json::to_value(more)?)?;
    row.extend(more);
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_hooks_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("void-hooks-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn select_hook_files_all_or_by_name() {
        let dir = temp_hooks_dir();
        let write = |file: &str, name: &str| {
            let hook = Hook::new(name, Trigger::new_message(None), "p");
            std::fs::write(dir.join(file), toml::to_string(&hook).unwrap()).unwrap();
        };
        write("slack-triage.toml", "slack-triage");
        // Hand-named file: found by the name inside it.
        write("my-digest.toml", "Morning digest");
        std::fs::write(dir.join("slack-triage.md"), "").unwrap();

        let all = select_hook_files(&dir, &[]).unwrap();
        assert_eq!(all.len(), 2);

        let one = select_hook_files(&dir, &["Slack Triage".into()]).unwrap();
        assert_eq!(one, vec![dir.join("slack-triage.toml")]);
        let digest = select_hook_files(&dir, &["morning digest".into()]).unwrap();
        assert_eq!(digest, vec![dir.join("my-digest.toml")]);

        assert!(select_hook_files(&dir, &["missing".into()]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignored_message_lists_local_hooks() {
        let dir = std::path::Path::new("/tmp/hooks");
        assert!(local_hooks_ignored_message(dir, &[]).is_none());
        let msg =
            local_hooks_ignored_message(dir, &[dir.join("slack-triage.toml")]).expect("message");
        assert!(msg.contains("1 local hook(s)"));
        assert!(msg.contains("slack-triage"));
        assert!(msg.contains("void hook push"));
    }
}
