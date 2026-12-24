mod edit;
mod handlers;

pub use edit::EditArgs;
pub(crate) use handlers::warn_local_hooks_ignored;

use clap::{Args, Subcommand, ValueEnum};
use void_core::hooks::{ContainerRunner, InvitationAnswer, Runner};
use void_core::models::ConversationKind;

/// `hook create --trigger` values (case-insensitive; the former spellings
/// `new-message`, `message` and `cron` are still accepted).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TriggerKind {
    /// Run for each new message (optionally of one connector)
    #[value(name = "new_message", alias = "new-message", alias = "message")]
    NewMessage,
    /// Run on a cron schedule (`--cron`)
    #[value(alias = "cron")]
    Schedule,
}

/// Filters of a `new_message` trigger, besides `--connector`.
#[derive(Debug, Clone, Default, PartialEq, Args)]
pub struct FilterArgs {
    /// Only messages received by this connection (account), by its id
    #[arg(long)]
    pub connection: Option<String>,
    /// Only messages from this sender: address or connector-side ID, `*`
    /// matches any text (e.g. "*@example.org"). Repeatable
    #[arg(long, value_name = "SENDER")]
    pub from: Vec<String>,
    /// Only messages of this conversation, by its id; `*` matches any text.
    /// Repeatable
    #[arg(long, value_name = "ID")]
    pub conversation: Vec<String>,
    /// Only this kind of conversation: dm, group, channel, thread or self.
    /// Repeatable
    #[arg(long)]
    pub kind: Vec<ConversationKind>,
    /// Only messages whose subject or body matches this regular expression
    /// (e.g. "(?i)urgent|outage")
    #[arg(long = "match", value_name = "REGEX")]
    pub pattern: Option<String>,
    /// Only messages that mention you, or a Slack user group you are in
    #[arg(long)]
    pub mentions_me: bool,
}

/// What the hook's agent may do through void (`[permissions]`). Without any,
/// it may run every command but those that administer void.
#[derive(Debug, Clone, Default, PartialEq, Args)]
pub struct PermissionArgs {
    /// Only let the agent run this command, or group of commands: "archive",
    /// "gmail draft create", "gmail draft" (without "gmail draft send", which
    /// needs its full name, as does "gmail unsubscribe"). Repeatable
    #[arg(long, value_name = "COMMAND")]
    pub allow_command: Vec<String>,
    /// Only let the agent read and change this connection (account), by its
    /// id. Repeatable
    #[arg(long, value_name = "CONNECTION")]
    pub allow_connection: Vec<String>,
    /// Let the agent send, to --allow-recipient only; `--allow-send=false`
    /// forbids it whatever config.toml says
    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true"
    )]
    pub allow_send: Option<bool>,
    /// Only let the agent send to this recipient or conversation. Repeatable
    #[arg(long, value_name = "RECIPIENT")]
    pub allow_recipient: Vec<String>,
    /// Let the messages the agent sends notify everyone of a conversation
    /// (`--mention-everyone`), which it may not by default
    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true"
    )]
    pub allow_mention_everyone: Option<bool>,
    /// Let the agent delete messages you sent (in the conversations of
    /// --allow-recipient only, when there are any)
    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true"
    )]
    pub allow_delete: Option<bool>,
    /// Let the agent give this answer to LinkedIn invitations: accept or
    /// ignore. Only to the one that started the run; a schedule hook needs
    /// --max-actions instead. Repeatable
    #[arg(long, value_name = "ANSWER")]
    pub allow_invitation_answer: Vec<InvitationAnswer>,
    /// Changes the agent may make in one run (0 = none)
    #[arg(long, value_name = "N")]
    pub max_actions: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RunnerKind {
    /// On the machine of the sync daemon, as its user
    Host,
    /// In a container that only reaches void and the listed hosts
    Container,
}

/// Where the agent runs (`[runner]` of the hook file).
#[derive(Debug, Clone, Default, PartialEq, Args)]
pub struct RunnerArgs {
    /// Where the agent runs (default: host; see docs/hooks.md)
    #[arg(long, value_enum)]
    pub runner: Option<RunnerKind>,
    /// Container: image with the agent and void-hook-client
    #[arg(long)]
    pub image: Option<String>,
    /// Container: docker or podman, by name or absolute path (default: the
    /// first one found)
    #[arg(long, value_name = "PROGRAM")]
    pub runtime: Option<String>,
    /// Container: host the agent may reach over HTTPS, e.g. openrouter.ai.
    /// Repeatable; the given list replaces the current one
    #[arg(long, value_name = "HOST[:PORT]")]
    pub allow_host: Vec<String>,
    /// Container: name of an environment variable to give to the agent, e.g.
    /// OPENROUTER_API_KEY. Repeatable; the given list replaces the current one
    #[arg(long, value_name = "NAME")]
    pub pass_env: Vec<String>,
    /// Container: memory limit, e.g. 512m (default: 1g)
    #[arg(long)]
    pub memory: Option<String>,
}

impl RunnerArgs {
    /// `current` with these changes.
    fn apply(&self, current: Runner) -> anyhow::Result<Runner> {
        let mut container = match (self.runner, current) {
            (Some(RunnerKind::Host), _) | (None, Runner::Host) => {
                let kind_only = Self {
                    runner: self.runner,
                    ..Default::default()
                };
                if *self != kind_only {
                    anyhow::bail!(
                        "--image, --runtime, --allow-host, --pass-env and --memory need \
                         `--runner container`"
                    );
                }
                return Ok(Runner::Host);
            }
            (_, Runner::Container(container)) => container,
            (Some(RunnerKind::Container), Runner::Host) => {
                let image = self.image.as_deref();
                let image =
                    image.ok_or_else(|| anyhow::anyhow!("--runner container needs --image"))?;
                ContainerRunner::new(image)
            }
        };
        if let Some(image) = &self.image {
            container.image = image.clone();
        }
        if self.runtime.is_some() {
            container.runtime = self.runtime.clone();
        }
        if !self.allow_host.is_empty() {
            container.network = self.allow_host.clone();
        }
        if !self.pass_env.is_empty() {
            container.env = self.pass_env.clone();
        }
        if let Some(memory) = &self.memory {
            container.memory = memory.clone();
        }
        Ok(Runner::Container(container))
    }
}

#[derive(Debug, Args)]
pub struct HookArgs {
    #[command(subcommand)]
    pub command: HookCommand,
}

#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)]
pub enum HookCommand {
    /// List all hooks
    List,
    /// Create a new hook
    Create {
        /// Hook name
        #[arg(long)]
        name: String,
        /// Trigger type
        #[arg(long, value_enum, ignore_case = true)]
        trigger: TriggerKind,
        /// Connector filter (only for new_message triggers)
        #[arg(long)]
        connector: Option<String>,
        #[command(flatten)]
        filter: FilterArgs,
        /// Cron expression (only for schedule triggers)
        #[arg(long)]
        cron: Option<String>,
        /// Prompt text (inline)
        #[arg(long, conflicts_with = "prompt_file")]
        prompt: Option<String>,
        /// Read prompt from a file
        #[arg(long, conflicts_with = "prompt")]
        prompt_file: Option<String>,
        /// Max agent turns
        #[arg(long, default_value = "3")]
        max_turns: usize,
        /// Kill the agent if one run takes longer than this many seconds
        /// (0 = no limit)
        #[arg(long, default_value_t = void_core::hooks::DEFAULT_TIMEOUT_SECS)]
        timeout_secs: u64,
        /// Ignore messages older than this many seconds (0 = any age; only
        /// for new_message triggers)
        /// [default: 3600]
        #[arg(long)]
        max_message_age_secs: Option<u64>,
        /// Agent to run: claude, codex, gemini, or an absolute path to an
        /// executable that accepts claude's command line (see docs/hooks.md)
        #[arg(long, default_value = "claude")]
        agent: String,
        /// Argument passed as is to the agent, e.g. --extra-arg --model
        /// --extra-arg haiku. Repeatable, one per argument
        #[arg(long, value_name = "ARG", allow_hyphen_values = true)]
        extra_arg: Vec<String>,
        #[command(flatten)]
        runner: Box<RunnerArgs>,
        /// Active window: days of the week (comma-separated, e.g. "mon,tue,wed,thu,fri")
        #[arg(long)]
        active_days: Option<String>,
        /// Active window: start time in HH:MM 24h format (e.g. "08:00")
        #[arg(long, requires = "active_days")]
        active_start: Option<String>,
        /// Active window: end time in HH:MM 24h format (e.g. "21:00"; default
        /// "24:00", end of day)
        #[arg(long, requires = "active_days")]
        active_end: Option<String>,
        /// Active window: UTC offset in hours (e.g. 2 for UTC+2, -5 for UTC-5). Defaults to local time.
        #[arg(long, allow_negative_numbers = true, requires = "active_days")]
        active_utc_offset: Option<i32>,
        #[command(flatten)]
        permissions: PermissionArgs,
        /// Replace an existing hook with the same name
        #[arg(long)]
        force: bool,
    },
    /// Change some fields of a hook; the others are kept
    Edit(Box<EditArgs>),
    /// Show a hook's full configuration, and what its agent may do
    Show {
        /// Hook name (or slug)
        name: String,
    },
    /// Delete a hook
    Delete {
        /// Hook name (or slug)
        name: String,
    },
    /// Enable a hook
    Enable {
        /// Hook name (or slug)
        name: String,
    },
    /// Disable a hook
    Disable {
        /// Hook name (or slug)
        name: String,
    },
    /// Run a hook now: against a given message, or at once for schedules
    ///
    /// The agent really runs, with real effects: whatever it archives, drafts
    /// or sends is archived, drafted or sent. The run is recorded in `void
    /// hook log` with the trigger "test".
    Test {
        /// Hook name (or slug)
        name: String,
        /// Message ID to run against (for new_message hooks)
        #[arg(long)]
        message_id: Option<String>,
    },
    /// Copy local hook files to the remote host (store.mode = "remote" only)
    ///
    /// The remote sync daemon loads hooks from its own config directory and
    /// never reads this machine's hooks. It picks them up within seconds.
    Push {
        /// Hook names (or slugs) to push; all local hooks when omitted
        names: Vec<String>,
    },
    /// Show hook executions, newest first
    ///
    /// Each one has a status (running, success, failed, timeout, interrupted)
    /// and the number of actions it took in void. --id shows one in full.
    Log {
        /// Number of log entries to show
        #[arg(long, short = 'n', default_value = "100")]
        limit: usize,
        /// Filter by hook name
        #[arg(long)]
        hook: Option<String>,
        /// Only executions older than this log ID (next page)
        #[arg(long, value_name = "ID")]
        before: Option<i64>,
        /// Include the prompt and the agent's raw output (up to several MB
        /// per execution)
        #[arg(long)]
        full: bool,
        /// Show one execution in full: prompt, raw output and every action it
        /// took in void
        #[arg(long, conflicts_with_all = ["hook", "before", "full"])]
        id: Option<i64>,
    },
}

pub async fn run(args: &HookArgs) -> anyhow::Result<()> {
    use handlers::{
        cmd_create, cmd_delete, cmd_list, cmd_log, cmd_log_detail, cmd_push, cmd_show, cmd_test,
        cmd_toggle,
    };

    let dir = crate::context::hooks_dir();

    match &args.command {
        HookCommand::List => cmd_list(&dir),
        HookCommand::Create {
            name,
            trigger,
            connector,
            filter,
            cron,
            prompt,
            prompt_file,
            max_turns,
            timeout_secs,
            max_message_age_secs,
            agent,
            extra_arg,
            runner,
            active_days,
            active_start,
            active_end,
            active_utc_offset,
            permissions,
            force,
        } => cmd_create(
            &dir,
            name,
            *trigger,
            connector.as_deref(),
            filter,
            cron.as_deref(),
            prompt.as_deref(),
            prompt_file.as_deref(),
            *max_turns,
            *timeout_secs,
            *max_message_age_secs,
            agent,
            extra_arg,
            runner,
            active_days.as_deref(),
            active_start.as_deref(),
            active_end.as_deref(),
            *active_utc_offset,
            permissions,
            *force,
        ),
        HookCommand::Edit(args) => edit::cmd_edit(&dir, args),
        HookCommand::Show { name } => cmd_show(&dir, name),
        HookCommand::Delete { name } => cmd_delete(&dir, name),
        HookCommand::Enable { name } => cmd_toggle(&dir, name, true),
        HookCommand::Disable { name } => cmd_toggle(&dir, name, false),
        HookCommand::Test { name, message_id } => cmd_test(&dir, name, message_id.as_deref()).await,
        HookCommand::Push { names } => cmd_push(&dir, names),
        HookCommand::Log { id: Some(id), .. } => cmd_log_detail(*id),
        HookCommand::Log {
            limit,
            hook,
            before,
            full,
            id: None,
        } => cmd_log(&void_core::hooks::HookLogQuery {
            limit: *limit,
            hook: hook.as_deref(),
            before: *before,
            full: *full,
        }),
    }
}
