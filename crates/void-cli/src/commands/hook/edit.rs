//! `void hook edit`: change the given fields of a hook, keep the others.

use std::path::Path;

use clap::Args;
use void_core::hooks::{self, ActiveWindow, Hook, MessageFilter, Trigger};

use super::handlers::{message_filter, parse_days, permissions, read_prompt};
use super::{FilterArgs, PermissionArgs, RunnerArgs, TriggerKind};
use crate::output::resolve_connector_filter;

#[derive(Debug, Clone, Default, PartialEq, Args)]
pub struct EditArgs {
    /// Hook name (or slug)
    pub hook: String,
    /// New name
    #[arg(long)]
    pub name: Option<String>,
    /// New prompt text (inline)
    #[arg(long, conflicts_with = "prompt_file")]
    pub prompt: Option<String>,
    /// Read the new prompt from a file
    #[arg(long)]
    pub prompt_file: Option<String>,
    /// Trigger type. Changing it drops the settings of the former type
    #[arg(long, value_enum, ignore_case = true)]
    pub trigger: Option<TriggerKind>,
    /// Connector filter (only for new_message triggers)
    #[arg(long)]
    pub connector: Option<String>,
    /// Accept messages of every connector
    #[arg(long, conflicts_with = "connector")]
    pub clear_connector: bool,
    #[command(flatten)]
    pub filter: FilterArgs,
    /// Remove --connection, --from, --conversation, --kind, --match and
    /// --mentions-me; those also given are then set
    #[arg(long)]
    pub clear_filters: bool,
    /// Cron expression (only for schedule triggers)
    #[arg(long)]
    pub cron: Option<String>,
    /// Max agent turns
    #[arg(long)]
    pub max_turns: Option<usize>,
    /// Kill the agent if one run takes longer than this many seconds
    /// (0 = no limit)
    #[arg(long)]
    pub timeout_secs: Option<u64>,
    /// Ignore messages older than this many seconds (0 = any age; only for
    /// new_message triggers)
    #[arg(long)]
    pub max_message_age_secs: Option<u64>,
    /// Agent to run (see docs/hooks.md)
    #[arg(long)]
    pub agent: Option<String>,
    /// Argument passed as is to the agent. Repeatable, one per argument; the
    /// given list replaces the current one
    #[arg(long, value_name = "ARG", allow_hyphen_values = true)]
    pub extra_arg: Vec<String>,
    /// Remove all the agent's extra arguments
    #[arg(long, conflicts_with = "extra_arg")]
    pub clear_extra_args: bool,
    #[command(flatten)]
    pub runner: RunnerArgs,
    /// Active window: days of the week (comma-separated)
    #[arg(long)]
    pub active_days: Option<String>,
    /// Active window: start time in HH:MM 24h format
    #[arg(long)]
    pub active_start: Option<String>,
    /// Active window: end time in HH:MM 24h format ("24:00" = end of day)
    #[arg(long)]
    pub active_end: Option<String>,
    /// Active window: UTC offset in hours
    #[arg(long, allow_negative_numbers = true)]
    pub active_utc_offset: Option<i32>,
    /// Remove the active window: the hook may fire at any time
    #[arg(long, conflicts_with_all = ["active_days", "active_start", "active_end", "active_utc_offset"])]
    pub clear_active_window: bool,
    #[command(flatten)]
    pub permissions: PermissionArgs,
    /// Remove all permissions; those also given are then set
    #[arg(long)]
    pub clear_permissions: bool,
}

pub(super) fn cmd_edit(dir: &Path, args: &EditArgs) -> anyhow::Result<()> {
    let no_change = EditArgs {
        hook: args.hook.clone(),
        ..Default::default()
    };
    if *args == no_change {
        anyhow::bail!("nothing to change: give at least one option (see `void hook edit --help`)");
    }
    let current = hooks::find_hook(dir, &args.hook)?;
    let edited = apply(current.clone(), args)?;
    let path = hooks::replace_hook(dir, &args.hook, &edited)?;
    eprintln!("Hook '{}' updated: {}", edited.name, path.display());
    if edited.name != current.name {
        // The log is keyed by name: keep the former runs with the hook.
        let renamed = crate::context::open_db_writable()
            .and_then(|db| Ok(db.rename_hook_logs(&current.name, &edited.name)?));
        if let Err(e) = renamed {
            eprintln!(
                "[warn] past executions stay logged under '{}': {e}",
                current.name
            );
        }
    }
    super::handlers::print_next_run(&edited);
    super::handlers::emit_hook(edited)
}

/// `hook` with the changes of `args`, checked as a whole.
fn apply(mut hook: Hook, args: &EditArgs) -> anyhow::Result<Hook> {
    if let Some(name) = &args.name {
        hook.name = name.clone();
    }
    if let Some(prompt) = read_prompt(args.prompt.as_deref(), args.prompt_file.as_deref())? {
        hook.prompt.text = prompt;
    }
    apply_trigger(&mut hook, args)?;
    if let Some(turns) = args.max_turns {
        hook.max_turns = turns;
    }
    if let Some(secs) = args.timeout_secs {
        hook.timeout_secs = secs;
    }
    if let Some(agent) = &args.agent {
        hook.agent = agent.clone();
    }
    if args.clear_extra_args || !args.extra_arg.is_empty() {
        hook.extra_args = args.extra_arg.clone();
    }
    hook.runner = args.runner.apply(hook.runner)?;
    apply_window(&mut hook, args)?;
    if args.clear_permissions {
        hook.permissions = Default::default();
    }
    if args.permissions != PermissionArgs::default() {
        hook.permissions = permissions(&hook.permissions, &args.permissions)?;
    }
    hook.validate().map_err(|e| anyhow::anyhow!(e))?;
    Ok(hook)
}

fn apply_trigger(hook: &mut Hook, args: &EditArgs) -> anyhow::Result<()> {
    let kind = args.trigger.unwrap_or(match hook.trigger {
        Trigger::NewMessage { .. } => TriggerKind::NewMessage,
        Trigger::Schedule { .. } => TriggerKind::Schedule,
    });
    let given = message_filter(&args.filter)?;
    match kind {
        TriggerKind::NewMessage => {
            if args.cron.is_some() {
                anyhow::bail!("--cron only applies to schedule triggers");
            }
            let (mut connector, mut filter) = match &hook.trigger {
                Trigger::NewMessage { connector, filter } => (connector.clone(), filter.clone()),
                Trigger::Schedule { .. } => (None, MessageFilter::default()),
            };
            if args.clear_connector {
                connector = None;
            } else if args.connector.is_some() {
                connector = resolve_connector_filter(args.connector.as_deref())?;
            }
            if args.clear_filters {
                filter = MessageFilter::default();
            }
            filter = MessageFilter {
                connection: given.connection.or(filter.connection),
                from: given.from.or(filter.from),
                conversation: given.conversation.or(filter.conversation),
                kind: given.kind.or(filter.kind),
                pattern: given.pattern.or(filter.pattern),
                mentions_me: given.mentions_me.or(filter.mentions_me),
            };
            hook.trigger = Trigger::NewMessage { connector, filter };
            if let Some(secs) = args.max_message_age_secs {
                hook.max_message_age_secs = secs;
            }
        }
        TriggerKind::Schedule => {
            if args.connector.is_some()
                || args.clear_connector
                || args.clear_filters
                || args.max_message_age_secs.is_some()
                || !given.is_empty()
            {
                anyhow::bail!(
                    "--connector, the message filters and --max-message-age-secs only apply to \
                     new_message triggers"
                );
            }
            let cron = match (&args.cron, &hook.trigger) {
                (Some(cron), _) => cron.clone(),
                (None, Trigger::Schedule { cron }) => cron.clone(),
                (None, Trigger::NewMessage { .. }) => {
                    anyhow::bail!("--cron is required for schedule triggers")
                }
            };
            if matches!(hook.trigger, Trigger::NewMessage { .. }) {
                hook.max_message_age_secs = hooks::DEFAULT_MAX_MESSAGE_AGE_SECS;
            }
            hook.trigger = Trigger::Schedule { cron };
        }
    }
    Ok(())
}

fn apply_window(hook: &mut Hook, args: &EditArgs) -> anyhow::Result<()> {
    if args.clear_active_window {
        hook.active_window = None;
        return Ok(());
    }
    if args.active_days.is_none()
        && args.active_start.is_none()
        && args.active_end.is_none()
        && args.active_utc_offset.is_none()
    {
        return Ok(());
    }
    let days = args.active_days.as_deref().map(parse_days).transpose()?;
    let mut window = match (hook.active_window.take(), &days) {
        (Some(window), _) => window,
        (None, Some(_)) => ActiveWindow {
            days: Vec::new(),
            start: "00:00".into(),
            end: "24:00".into(),
            utc_offset_hours: None,
        },
        (None, None) => {
            anyhow::bail!("this hook has no active window yet: give --active-days too")
        }
    };
    if let Some(days) = days {
        window.days = days;
    }
    if let Some(start) = &args.active_start {
        window.start = start.clone();
    }
    if let Some(end) = &args.active_end {
        window.end = end.clone();
    }
    if args.active_utc_offset.is_some() {
        window.utc_offset_hours = args.active_utc_offset;
    }
    hook.active_window = Some(window);
    Ok(())
}
