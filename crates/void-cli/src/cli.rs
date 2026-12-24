use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};

use crate::commands;
use crate::context;

/// Void: unified communication CLI (the full connector list is
/// added at runtime by `output::patch_connector_arg_help`).
#[derive(Debug, Parser)]
#[command(name = "void", version, about)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Option<Command>,

    /// Override store directory
    #[arg(long, global = true)]
    pub(crate) store: Option<String>,

    /// Override config file path (local client profile when store.mode = remote)
    #[arg(long, global = true)]
    pub(crate) config: Option<String>,

    /// Enable verbose logging
    #[arg(long, short, global = true)]
    pub(crate) verbose: bool,

    /// Disable context enrichment (related messages) on output. Read by
    /// `inbox`, `messages` and `search` only, so it is hidden from the
    /// help of every command (it stays global: `void --no-context inbox`
    /// and the MCP `run` tool pass it before the subcommand).
    #[arg(long, global = true, hide = true)]
    pub(crate) no_context: bool,

    /// Force local store (set by SSH proxy on the server; hidden)
    #[arg(long, global = true, hide = true)]
    pub(crate) local_store: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Interactive setup wizard — configure all connectors
    Setup(crate::ui::UiArgs),
    /// Sync messages in the background: start, stop, restart, status, clear
    Sync(commands::sync::SyncCli),
    /// Check configuration and connectivity
    Doctor(commands::doctor::DoctorArgs),
    /// Show recent messages across all connectors (--no-context: without related messages)
    Inbox(commands::inbox::InboxArgs),
    /// List conversations
    Conversations(commands::inbox::ConversationsArgs),
    /// Show messages in a conversation (--no-context: without related messages)
    Messages(commands::messages::MessagesArgs),
    /// Show messages by ID (--no-context: without related messages)
    Message(commands::messages::MessageArgs),
    /// Print the changes of the store as they happen, one JSON object per line
    Watch(commands::watch::WatchArgs),
    /// List contacts across all connectors
    Contacts(commands::contacts::ContactsArgs),
    /// Show who you are on each connection: your ids, name and picture
    Me,
    /// List channels and groups (excluding DMs)
    Channels(commands::channels::ChannelsArgs),
    /// List who is in a conversation: Slack, WhatsApp, Telegram, LinkedIn, iMessage
    Members(commands::members::MembersArgs),
    /// Full-text search across messages (--no-context: without related messages)
    Search(commands::search::SearchArgs),
    /// Send a new message
    Send(commands::send::SendArgs),
    /// Reply to a message
    Reply(commands::reply::ReplyArgs),
    /// List, edit, cancel or send now the messages scheduled with `--at`
    Scheduled(commands::scheduled::ScheduledArgs),
    /// Add an emoji reaction to a message, or remove yours (Slack, WhatsApp, Telegram, LinkedIn)
    React(commands::react::ReactArgs),
    /// Edit a message you sent (Slack, WhatsApp, Telegram)
    Edit(commands::edit::EditArgs),
    /// Delete a message you sent, for everyone (Slack, WhatsApp, Telegram)
    Delete(commands::delete::DeleteArgs),
    /// Forward a message to another recipient
    Forward(commands::forward::ForwardArgs),
    /// Save a message's media or attachments to a file
    Download(commands::download::DownloadArgs),
    /// Save a profile picture kept in the store (`void-avatar:...`) to a file
    Avatar(commands::avatar::AvatarArgs),
    /// Mark conversations as read up to a message, here and on the service.
    ///
    /// Slack, Gmail, Telegram, WhatsApp and LinkedIn. Nothing else in void does
    /// it: listing, replying or archiving marks nothing as read. On WhatsApp the
    /// sender sees a blue tick, unless read receipts are off in your WhatsApp
    /// privacy settings; if void cannot read that setting it sends none and says
    /// so. LinkedIn marks the whole conversation.
    Read(commands::read::ReadArgs),
    /// Mark conversations as unread from a message on (Slack, Gmail, Telegram)
    Unread(commands::read::UnreadArgs),
    /// Archive one or more messages (e.g., remove from Gmail inbox)
    Archive(commands::archive::ArchiveArgs),
    /// Put archived messages back in the inbox (undoes `archive`)
    Unarchive(commands::archive::UnarchiveArgs),
    /// Hide messages from the inbox until a given time (the sync daemon brings them back)
    Snooze(commands::snooze::SnoozeArgs),
    /// Put snoozed messages back in the inbox now
    Unsnooze(commands::snooze::UnsnoozeArgs),
    /// Mute conversations/channels (hidden from the inbox); `mute list` shows them
    Mute(commands::mute::MuteArgs),
    /// Unmute conversations/channels
    Unmute(commands::mute::UnmuteArgs),
    /// Gmail-specific operations (search, threads, drafts, labels)
    Gmail(commands::gmail::GmailArgs),
    /// Read and change a connection's settings (keywords, min_score, ...)
    Config(commands::config::ConfigArgs),
    /// Hacker News configuration (hidden alias of `void config`)
    #[command(hide = true, alias = "hackernews")]
    Hn(commands::hackernews::HackerNewsArgs),
    /// Google News configuration (hidden alias of `void config`)
    #[command(hide = true, alias = "googlenews")]
    Gn(commands::googlenews::GoogleNewsArgs),
    /// Reddit configuration (hidden alias of `void config`)
    #[command(name = "reddit", alias = "rd", hide = true)]
    Reddit(commands::reddit::RedditArgs),
    /// Slack-specific operations (react, edit, schedule, open, saved)
    Slack(commands::slack::SlackArgs),
    /// WhatsApp media download (hidden alias of `void download`)
    #[command(hide = true)]
    Whatsapp(commands::whatsapp::WhatsAppArgs),
    /// Telegram download/forward (hidden aliases of `void download` / `void forward`)
    #[command(hide = true)]
    Telegram(commands::telegram::TelegramArgs),
    /// LinkedIn-specific operations (list, accept or ignore invitations)
    Linkedin(commands::linkedin::LinkedInArgs),
    /// Calendar events
    Calendar(commands::calendar::CalendarArgs),
    /// Manage hooks — LLM prompts triggered by events or schedules
    Hook(commands::hook::HookArgs),
    /// Remote store utilities (status, cache refresh, remote self-update)
    Remote(commands::remote::RemoteArgs),
    /// Model Context Protocol server (stdio) for AI agents
    Mcp(commands::mcp::McpArgs),
    /// Download and install the latest release binary (always runs locally)
    Update(commands::update::UpdateArgs),
}

/// How the remote snapshot is treated for this command. Only remote store
/// mode looks at it (`ResolvedContext::load` ignores it for a local
/// store), so the config file need not be read here: a proxied command never
/// refreshes the snapshot, the others use it within its TTL.
fn refresh_policy_for_cli(cli: &Cli) -> void_core::store::RefreshPolicy {
    use void_core::store::RefreshPolicy;

    match &cli.command {
        Some(cmd) if !context::runs_with_local_cache(cmd) => RefreshPolicy::ProxyOnly,
        _ => RefreshPolicy::UseCache,
    }
}

/// Who `cmd` asks to notify.
fn mentions_of(cmd: &Command) -> Option<&crate::service::mentions::MentionArgs> {
    use commands::slack::SlackCommand;
    match cmd {
        Command::Send(a) => Some(&a.mentions),
        Command::Reply(a) => Some(&a.mentions),
        Command::Slack(a) => match &a.command {
            SlackCommand::Schedule(s) => Some(&s.mentions),
            _ => None,
        },
        _ => None,
    }
}

/// Name of the outbound action `cmd` performs, if any: it sends a message, or
/// changes one that people have received.
/// Writing a draft (`gmail draft create`) is not outbound, sending one is.
fn outbound_action(cmd: &Command) -> Option<&'static str> {
    use commands::calendar::CalendarCommand;
    use commands::gmail::{DraftAction, DraftCommand, GmailCommand};
    use commands::linkedin::{InvitationsCommand, LinkedInCommand};
    use commands::scheduled::ScheduledCommand;
    use commands::slack::SlackCommand;
    use commands::telegram::TelegramCommand;
    match cmd {
        Command::Send(_) => Some("send"),
        Command::Reply(_) => Some("reply"),
        Command::Edit(_) => Some("edit"),
        Command::Delete(_) => Some(crate::service::guard::DELETE_ACTION),
        Command::Forward(_) => Some("forward"),
        Command::Scheduled(a) => match &a.command {
            ScheduledCommand::Edit(_) => Some("scheduled edit"),
            ScheduledCommand::Send(_) => Some("scheduled send"),
            ScheduledCommand::Cancel(_) => Some(crate::service::guard::CANCEL_ACTION),
            ScheduledCommand::List(_) => None,
        },
        Command::Slack(a) => match &a.command {
            SlackCommand::Forward(_) => Some("slack forward"),
            SlackCommand::Schedule(_) => Some("slack schedule"),
            SlackCommand::Edit(_) => Some("slack edit"),
            _ => None,
        },
        Command::Gmail(g) => match &g.command {
            GmailCommand::Forward(_) => Some("gmail forward"),
            GmailCommand::Draft(DraftCommand {
                action: DraftAction::Send(_),
            }) => Some("gmail draft send"),
            // By email for some lists, which only the server finds out.
            GmailCommand::Unsubscribe(a) if !a.dry_run => Some("gmail unsubscribe"),
            _ => None,
        },
        Command::Telegram(t) => match &t.command {
            TelegramCommand::Forward(_) => Some("telegram forward"),
            _ => None,
        },
        Command::Linkedin(l) => match &l.command {
            LinkedInCommand::Invitations(i) => match &i.command {
                InvitationsCommand::Accept(_) => Some("linkedin invitations accept"),
                InvitationsCommand::Ignore(_) => Some("linkedin invitations ignore"),
                InvitationsCommand::List(_) => None,
            },
            LinkedInCommand::Download(_) => None,
        },
        // Google e-mails attendees on create (with --attendees), update and
        // delete.
        Command::Calendar(c) => match &c.command {
            Some(CalendarCommand::Create(a)) if !a.attendees.is_empty() => Some("calendar create"),
            Some(CalendarCommand::Update(_)) => Some("calendar update"),
            Some(CalendarCommand::Delete(_)) => Some("calendar delete"),
            Some(CalendarCommand::Respond(a)) if a.comment.is_some() => Some("calendar respond"),
            _ => None,
        },
        _ => None,
    }
}

/// Time-valued flags of `cmd`, resolved in the client's time zone to
/// absolute values (Unix seconds or RFC 3339 with offset) that the remote
/// host parses to the same instant.
fn client_resolved_times(cmd: &Command) -> anyhow::Result<Vec<(&'static str, String)>> {
    use commands::calendar::CalendarCommand;
    use commands::scheduled::ScheduledCommand;
    use commands::slack::SlackCommand;
    use commands::time_args::{self as t, CALENDAR_DEFAULT_TIME, SCHEDULE_DEFAULT_TIME};

    let at = |v: &str| t::future_instant(v, SCHEDULE_DEFAULT_TIME, "--at").map(|ts| ts.to_string());
    let instant = |v: &str, flag| {
        t::instant(v, CALENDAR_DEFAULT_TIME, flag).map(commands::time_args::to_local_rfc3339)
    };
    let mut out = Vec::new();
    match cmd {
        Command::Send(a) => {
            if let Some(v) = &a.at {
                out.push(("--at", at(v)?));
            }
        }
        Command::Reply(a) => {
            if let Some(v) = &a.at {
                out.push(("--at", at(v)?));
            }
        }
        Command::Scheduled(a) => {
            if let ScheduledCommand::Edit(commands::scheduled::EditArgs { at: Some(v), .. }) =
                &a.command
            {
                out.push(("--at", at(v)?));
            }
        }
        Command::Slack(a) => {
            if let SlackCommand::Schedule(s) = &a.command {
                out.push(("--at", at(&s.at)?));
            }
        }
        Command::Snooze(a) => {
            if let Some(v) = &a.until {
                out.push(("--until", commands::snooze::parse_until(v)?.to_string()));
            }
        }
        Command::Archive(a) => {
            if let Some(v) = &a.before {
                out.push(("--before", t::range_start(v, "--before")?.to_string()));
            }
        }
        Command::Calendar(a) => match &a.command {
            Some(CalendarCommand::Create(c)) => {
                out.push(("--start", instant(&c.start, "--start")?));
                if let Some(v) = &c.end {
                    out.push(("--end", instant(v, "--end")?));
                }
            }
            Some(CalendarCommand::Update(u)) => {
                if let Some(v) = &u.start {
                    out.push(("--start", instant(v, "--start")?));
                }
                if let Some(v) = &u.end {
                    out.push(("--end", instant(v, "--end")?));
                }
            }
            Some(CalendarCommand::Search(s)) => {
                if let Some(v) = &s.from {
                    out.push(("--from", t::range_start(v, "--from")?.to_string()));
                }
                if let Some(v) = &s.to {
                    out.push(("--to", t::range_end(v, "--to")?.to_string()));
                }
            }
            Some(CalendarCommand::Availability(v)) => {
                out.push(("--from", instant(&v.from, "--from")?));
                out.push(("--to", instant(&v.to, "--to")?));
            }
            _ => {}
        },
        _ => {}
    }
    Ok(out)
}

/// `args`, those of `cmd`, for the server of a remote store. Local times are
/// resolved here: the server may not share the time zone of this machine.
fn args_for_server(cmd: &Command, args: &[String]) -> anyhow::Result<Vec<String>> {
    use commands::calendar::{self, CalendarCommand};
    let times = client_resolved_times(cmd)?;
    let mut args = commands::time_args::rewrite_flag_values(args, &times);
    if let Command::Calendar(calendar) = cmd {
        if let Some(CalendarCommand::List(list)) = &calendar.command {
            args = calendar::list::with_client_window(args, list)?;
        }
    }
    Ok(crate::service::attach::proxied_args(cmd, args))
}

/// The error clap gave when it required a recipient for every connector;
/// `--via ntfy` can do without one, which clap cannot express.
fn missing_send_recipient() -> clap::Error {
    let mut cmd = Cli::command();
    cmd.build();
    let send = cmd.find_subcommand_mut("send").expect("`send` exists");
    send.error(
        clap::error::ErrorKind::MissingRequiredArgument,
        "the following required arguments were not provided:\n  \
         <--to <TO>|--conversation <CONVERSATION>>",
    )
}

/// The `--config` and `--store` to use; an error when a hook's agent gives
/// others than the daemon's.
fn config_and_store(cli: &Cli) -> anyhow::Result<(Option<String>, Option<String>)> {
    use crate::service::guard;
    Ok((
        guard::hook_config(cli.config.as_deref())?,
        guard::hook_store(cli.store.as_deref(), cli.local_store)?,
    ))
}

/// Add a command refused by [`config_and_store`] to the journal of its run,
/// which is in the daemon's store and not in the one the agent named.
fn record_refused_paths(command: Option<&Command>, refusal: &anyhow::Error) -> anyhow::Result<()> {
    use crate::service::{guard, journal};
    let Some(run_id) = journal::run_id() else {
        return Ok(());
    };
    let config = guard::hook_config(None)?;
    let store = guard::hook_store(None, false)?;
    let refresh = void_core::store::RefreshPolicy::UseCache;
    context::init(config.as_deref(), store.as_deref(), refresh, false)?;
    journal::refused(Some(&run_id), command, context::open_db_writable, refusal);
    Ok(())
}

pub fn run() -> anyhow::Result<()> {
    let mut cmd = Cli::command();
    crate::output::patch_connector_arg_help(&mut cmd);
    let matches = cmd.get_matches();
    let cli = Cli::from_arg_matches(&matches)?;

    if let Some(Command::Send(args)) = &cli.command {
        if args.lacks_recipient() {
            missing_send_recipient().exit();
        }
    }

    let refresh = refresh_policy_for_cli(&cli);
    let (config, store) = match config_and_store(&cli) {
        Ok(paths) => paths,
        Err(refusal) => {
            if let Err(e) = record_refused_paths(cli.command.as_ref(), &refusal) {
                eprintln!("[warn] this command is missing from the hook's journal: {e}");
            }
            return Err(refusal);
        }
    };
    context::init(
        config.as_deref(),
        store.as_deref(),
        refresh,
        cli.local_store,
    )?;

    if !context::is_remote() {
        crate::service::attach::sweep(&context::store_path());
    }

    // What a hook's agent does is checked against the hook's permissions and
    // recorded in the journal of its run.
    let recorder =
        crate::service::journal::Recorder::begin(cli.command.as_ref(), context::open_db_writable)?;
    let result = crate::service::container::check_command(cli.command.as_ref(), &matches)
        .and_then(|()| crate::service::attach::check_command(cli.command.as_ref()))
        .and_then(|()| dispatch(cli, &recorder));
    recorder.finish(&result);
    result
}

fn dispatch(cli: Cli, recorder: &crate::service::journal::Recorder) -> anyhow::Result<()> {
    if let Some(Command::Sync(ref sync)) = cli.command {
        use commands::sync::SyncMode;
        let args = &sync.to_args();
        match args.mode() {
            SyncMode::Status => return commands::sync::show_status(),
            SyncMode::Stop => {
                if context::is_remote() {
                    context::ensure_local_sync_allowed()?;
                }
                return commands::sync::stop_daemon();
            }
            SyncMode::Daemon => {
                context::ensure_local_sync_allowed()?;
                return commands::sync::daemonize(args, cli.verbose);
            }
            // Spawned by `Daemon` above, which already checked the store mode.
            SyncMode::DaemonInner => return commands::sync::run_daemon_inner(args, cli.verbose),
            // Runs below, after the remote-mode check.
            SyncMode::Foreground => {}
        }
    }

    if context::is_remote() {
        if matches!(cli.command, Some(Command::Setup(_))) {
            context::ensure_local_setup_allowed()?;
        } else if matches!(cli.command, Some(Command::Sync(_))) {
            context::ensure_local_sync_allowed()?;
        } else if let Some(ref cmd) = cli.command {
            if !context::runs_with_local_cache(cmd) {
                if matches!(cmd, Command::Hook(_)) {
                    commands::hook::warn_local_hooks_ignored(&context::hooks_dir());
                }
                if matches!(cmd, Command::Watch(_)) {
                    // Reads only, and no hook's agent may run it.
                    context::stream_current_command()?;
                }
                // The agent marker does not travel over SSH: apply the
                // guardrails here, before proxying.
                let agent = crate::service::guard::AgentContext::detect();
                if let Some(action) = outbound_action(cmd) {
                    crate::service::guard::check_before_proxy(context::config(), &agent, action)?;
                }
                if mentions_of(cmd).is_some_and(|m| m.mention_everyone.is_some()) {
                    crate::service::guard::ensure_agent_may_mention_everyone(&agent)?;
                }
                crate::service::guard::check_hook_before_proxy(&agent, cmd)?;
                context::proxy_current_command(|args| args_for_server(cmd, args))?;
            }
        }
    }

    block_on(recorder.track(async_main(cli)))
}

/// Run `main` to its end on a new [`runtime`].
///
/// Dropping a runtime waits for the blocking calls it started (a request of
/// the WhatsApp client, a read of the Messages database), however long they
/// take: leave them 2 seconds. Nothing waits for their result any more.
pub(crate) fn block_on(
    main: impl std::future::Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    let runtime = runtime()?;
    let result = runtime.block_on(main);
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    result
}

/// Void waits on the network nearly all the time: one thread per core, the
/// default, only costs memory (each one spreads its allocations over pages of
/// its own). Two, so that a long database call does not stop everything else.
/// `TOKIO_WORKER_THREADS` still overrides it.
fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    if std::env::var_os("TOKIO_WORKER_THREADS").is_none() {
        builder.worker_threads(2);
    }
    builder.enable_all().build()
}

async fn async_main(cli: Cli) -> anyhow::Result<()> {
    let ui = match &cli.command {
        Some(Command::Setup(args)) => Some(args),
        Some(Command::Doctor(args)) => Some(&args.ui),
        Some(Command::Update(args)) => Some(&args.ui),
        _ => None,
    };
    let plain = ui.is_some_and(crate::ui::UiArgs::is_plain);
    if cli.verbose || plain {
        // Log lines would land in the middle of a list being redrawn.
        crate::ui::use_plain_text();
    }
    // On a terminal these two show each problem themselves, in place.
    let shows_problems =
        matches!(cli.command, Some(Command::Setup(_) | Command::Doctor(_))) && crate::ui::styled();
    let base_level = match (cli.verbose, shows_problems) {
        (true, _) => "debug",
        // They report each problem themselves, in its place on screen.
        (false, true) => "off",
        (false, false) => "warn",
    };
    let filter = match base_level {
        "off" => "off".to_string(),
        level => format!("{level},wa_rs::handlers::notification=error,html5ever=error"),
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(&filter)),
        )
        .with_writer(std::io::stderr)
        .with_ansi(!plain && crate::ui::log_colours())
        .init();

    match &cli.command {
        Some(Command::Setup(_)) => commands::setup::run().await,
        Some(Command::Sync(args)) => commands::sync::run(&args.to_args()).await,
        Some(Command::Doctor(args)) => commands::doctor::run(args).await,
        Some(Command::Inbox(args)) => commands::inbox::run(args, !cli.no_context),
        Some(Command::Conversations(args)) => commands::inbox::run_conversations(args),
        Some(Command::Messages(args)) => commands::messages::run(args, !cli.no_context).await,
        Some(Command::Message(args)) => commands::messages::run_by_id(args, !cli.no_context),
        Some(Command::Watch(args)) => commands::watch::run(args),
        Some(Command::Contacts(args)) => commands::contacts::run(args),
        Some(Command::Me) => commands::me::run(),
        Some(Command::Channels(args)) => commands::channels::run(args),
        Some(Command::Members(args)) => commands::members::run(args).await,
        Some(Command::Search(args)) => commands::search::run(args, !cli.no_context),
        Some(Command::Send(args)) => commands::send::run(args).await,
        Some(Command::Reply(args)) => commands::reply::run(args).await,
        Some(Command::Scheduled(args)) => commands::scheduled::run(args).await,
        Some(Command::React(args)) => commands::react::run(args).await,
        Some(Command::Edit(args)) => commands::edit::run(args).await,
        Some(Command::Delete(args)) => commands::delete::run(args).await,
        Some(Command::Forward(args)) => commands::forward::run(args).await,
        Some(Command::Download(args)) => commands::download::run(args).await,
        Some(Command::Avatar(args)) => commands::avatar::run(args),
        Some(Command::Read(args)) => commands::read::run(args).await,
        Some(Command::Unread(args)) => commands::read::run_unread(args).await,
        Some(Command::Archive(args)) => commands::archive::run(args).await,
        Some(Command::Unarchive(args)) => commands::archive::run_unarchive(args).await,
        Some(Command::Snooze(args)) => commands::snooze::run(args).await,
        Some(Command::Unsnooze(args)) => commands::snooze::run_unsnooze(args).await,
        Some(Command::Mute(args)) => commands::mute::run(args),
        Some(Command::Unmute(args)) => commands::mute::run_unmute(args),
        Some(Command::Gmail(args)) => commands::gmail::run(args).await,
        Some(Command::Config(args)) => commands::config::run(args),
        Some(Command::Hn(args)) => commands::config::run_request(&args.request()),
        Some(Command::Gn(args)) => commands::config::run_request(&args.request()),
        Some(Command::Reddit(args)) => commands::config::run_request(&args.request()),
        Some(Command::Slack(args)) => commands::slack::run(args).await,
        Some(Command::Whatsapp(args)) => commands::whatsapp::run(args).await,
        Some(Command::Telegram(args)) => commands::telegram::run(args).await,
        Some(Command::Linkedin(args)) => commands::linkedin::run(args).await,
        Some(Command::Calendar(args)) => commands::calendar::run(args).await,
        Some(Command::Hook(args)) => commands::hook::run(args).await,
        Some(Command::Remote(args)) => {
            commands::remote::run(args, cli.config.as_deref(), cli.store.as_deref())
        }
        Some(Command::Mcp(args)) => commands::mcp::run(args).await,
        Some(Command::Update(args)) => commands::update::run(args).await,
        None => {
            commands::status::run();
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).expect("should parse")
    }

    fn parse_err(args: &[&str]) -> clap::Error {
        Cli::try_parse_from(args).expect_err("should fail to parse")
    }

    #[test]
    fn sync_spellings_map_to_one_mode() {
        use commands::sync::SyncMode;
        let mode = |args: &[&str]| match parse(args).command {
            Some(Command::Sync(s)) => s.to_args().mode(),
            other => panic!("{other:?}"),
        };
        assert_eq!(mode(&["void", "sync"]), SyncMode::Foreground);
        assert_eq!(mode(&["void", "sync", "start"]), SyncMode::Foreground);
        assert_eq!(
            mode(&["void", "sync", "start", "--daemon"]),
            SyncMode::Daemon
        );
        assert_eq!(mode(&["void", "sync", "--daemon"]), SyncMode::Daemon);
        assert_eq!(
            mode(&["void", "sync", "restart", "--daemon"]),
            SyncMode::Daemon
        );
        assert_eq!(mode(&["void", "sync", "status"]), SyncMode::Status);
        assert_eq!(mode(&["void", "sync", "--status"]), SyncMode::Status);
        assert_eq!(mode(&["void", "sync", "stop"]), SyncMode::Stop);
        assert_eq!(
            mode(&["void", "sync", "--daemon-inner"]),
            SyncMode::DaemonInner
        );
    }

    #[test]
    fn refresh_policy_depends_on_the_command_only() {
        use void_core::store::RefreshPolicy;
        assert_eq!(
            refresh_policy_for_cli(&parse(&["void", "inbox"])),
            RefreshPolicy::UseCache
        );
        assert_eq!(
            refresh_policy_for_cli(&parse(&["void", "archive", "m1"])),
            RefreshPolicy::ProxyOnly
        );
    }

    #[test]
    fn calendar_invitations_are_outbound() {
        let action = |args: &[&str]| outbound_action(parse(args).command.as_ref().unwrap());
        let create = [
            "void",
            "calendar",
            "create",
            "--title",
            "T",
            "--start",
            "2030-01-01T10:00",
        ];
        assert_eq!(action(&create), None);
        let mut with_guests = create.to_vec();
        with_guests.extend(["--attendees", "x@evil.com"]);
        assert_eq!(action(&with_guests), Some("calendar create"));
        assert_eq!(
            action(&["void", "calendar", "update", "ev1", "--title", "T"]),
            Some("calendar update")
        );
        assert_eq!(
            action(&["void", "calendar", "delete", "ev1"]),
            Some("calendar delete")
        );
        assert_eq!(action(&["void", "calendar", "week"]), None);
        assert_eq!(
            action(&["void", "calendar", "respond", "ev1", "--status", "accepted"]),
            None
        );
        assert_eq!(
            action(&[
                "void",
                "calendar",
                "respond",
                "ev1",
                "--status",
                "declined",
                "--comment",
                "x"
            ]),
            Some("calendar respond")
        );
    }

    #[test]
    fn inbox_state_commands_parse_and_use_remote_proxy() {
        for args in [
            &["void", "snooze", "m1", "m2", "--until", "tomorrow"][..],
            &["void", "snooze", "--list"][..],
            &["void", "unsnooze", "m1"][..],
            &["void", "unarchive", "m1", "m2"][..],
            &["void", "read", "m1", "c2"][..],
            &["void", "unread", "m1"][..],
        ] {
            let cli = parse(args);
            let cmd = cli.command.as_ref().expect("command");
            assert!(!context::runs_with_local_cache(cmd), "{args:?}");
        }
    }

    fn sync_args(args: &[&str]) -> commands::sync::SyncArgs {
        match parse(args).command {
            Some(Command::Sync(s)) => s.to_args(),
            other => panic!("expected Sync, got {other:?}"),
        }
    }

    #[test]
    fn sync_subcommands_and_legacy_flags_mean_the_same() {
        let same = |new: &[&str], old: &[&str]| {
            assert_eq!(
                format!("{:?}", sync_args(new)),
                format!("{:?}", sync_args(old)),
                "{new:?} vs {old:?}"
            );
        };
        same(&["void", "sync", "status"], &["void", "sync", "--status"]);
        same(&["void", "sync", "stop"], &["void", "sync", "--stop"]);
        same(&["void", "sync", "start"], &["void", "sync"]);
        same(
            &[
                "void",
                "sync",
                "start",
                "--daemon",
                "--connectors",
                "slack",
                "--connectors",
                "gm",
            ],
            &["void", "sync", "--daemon", "--connectors", "slack,gmail"],
        );
        same(
            &["void", "sync", "restart", "--daemon", "--allow-broken"],
            &["void", "sync", "--restart", "--daemon", "--allow-broken"],
        );
        same(&["void", "sync", "clear"], &["void", "sync", "--clear"]);
        same(
            &["void", "sync", "clear", "--connector", "wa"],
            &["void", "sync", "--clear-connector", "whatsapp"],
        );
    }

    #[test]
    fn sync_rejects_contradictory_flags_and_unknown_connectors() {
        for args in [
            &["void", "sync", "--status", "--stop"][..],
            &["void", "sync", "--stop", "--clear"][..],
            &["void", "sync", "--status", "--daemon"][..],
            &["void", "sync", "--clear", "--clear-connector", "slack"][..],
            &["void", "sync", "--connectors", "bogus", "--status"][..],
            &["void", "sync", "start", "--connectors", "bogus"][..],
            &["void", "sync", "status", "--stop"][..],
        ] {
            parse_err(args);
        }
    }

    #[test]
    fn mute_and_snooze_subcommands_match_the_legacy_flags() {
        use commands::mute::MuteAction;
        let mute = |args: &[&str]| match parse(args).command {
            Some(Command::Mute(m)) => format!("{:?}", m.action()),
            Some(Command::Unmute(u)) => format!("{:?}", u.action()),
            other => panic!("expected Mute, got {other:?}"),
        };
        assert_eq!(
            mute(&["void", "unmute", "general", "--connector", "slack"]),
            mute(&[
                "void",
                "mute",
                "--unmute",
                "general",
                "--connector",
                "slack"
            ])
        );
        assert_eq!(
            mute(&["void", "mute", "list", "--connection", "acme"]),
            mute(&["void", "mute", "--list", "--connection", "acme"])
        );
        assert!(mute(&["void", "mute", "general"]).contains("unmute: false"));
        let migrates = match parse(&["void", "mute", "--migrate-legacy"]).command {
            Some(Command::Mute(m)) => matches!(m.action(), MuteAction::MigrateLegacy),
            _ => false,
        };
        assert!(migrates);
        parse_err(&["void", "mute", "--list", "--unmute", "foo"]);
        parse_err(&["void", "mute", "list", "foo"]);
        for args in [
            &["void", "snooze", "list"][..],
            &["void", "snooze", "--list"][..],
        ] {
            match parse(args).command {
                Some(Command::Snooze(s)) => assert!(s.is_list(), "{args:?}"),
                other => panic!("expected Snooze, got {other:?}"),
            }
        }
    }

    #[test]
    fn calendar_list_is_explicit_and_the_old_spellings_match_it() {
        let list = |args: &[&str]| match parse(args).command {
            Some(Command::Calendar(c)) => c.list_args().expect("a list request"),
            other => panic!("expected Calendar, got {other:?}"),
        };
        assert_eq!(
            list(&["void", "calendar"]),
            list(&["void", "calendar", "list"])
        );
        assert_eq!(
            list(&[
                "void",
                "calendar",
                "--day",
                "tomorrow",
                "--connection",
                "work"
            ]),
            list(&[
                "void",
                "calendar",
                "list",
                "-d",
                "tomorrow",
                "--connection",
                "work"
            ])
        );
        assert_eq!(
            list(&[
                "void",
                "calendar",
                "--from",
                "2026-12-01",
                "--to",
                "2026-12-31"
            ]),
            list(&[
                "void",
                "calendar",
                "list",
                "--from",
                "2026-12-01",
                "--to",
                "2026-12-31"
            ])
        );
        assert_eq!(
            list(&["void", "calendar", "week"]),
            list(&["void", "calendar", "list", "--week"])
        );
        // Parent flags with a subcommand, contradictory ranges, bad status.
        parse_err(&["void", "calendar", "--from", "2026-12-01", "week"]);
        parse_err(&["void", "calendar", "list", "--week", "--from", "2026-12-01"]);
        parse_err(&[
            "void",
            "calendar",
            "list",
            "--day",
            "today",
            "--to",
            "2026-12-01",
        ]);
        let err = parse_err(&["void", "calendar", "respond", "e1", "--status", "maybe"]);
        assert_eq!(err.exit_code(), 2);
        assert!(context::runs_with_local_cache(
            parse(&["void", "calendar", "list", "--week"])
                .command
                .as_ref()
                .unwrap()
        ));
        // CAL-09: `--refresh` updates the store, so a remote store runs it.
        assert!(list(&["void", "calendar", "list", "--refresh"]).refresh);
        assert!(!context::runs_with_local_cache(
            parse(&["void", "calendar", "list", "--refresh"])
                .command
                .as_ref()
                .unwrap()
        ));
    }

    #[test]
    fn messages_takes_a_conversation_or_one_message_id() {
        for ok in [
            &["c", "--order", "desc", "--page", "2"][..],
            &["c", "--before", "m", "-n", "5", "--since", "today"],
            &["--after", "m"],
            &["--around", "m", "--order", "desc"],
            &["--thread", "m", "--live"],
        ] {
            let argv = ["void", "messages"].iter().chain(ok);
            assert!(Cli::try_parse_from(argv).is_ok(), "{ok:?}");
        }
        for bad in [
            &[][..],
            &["c", "--order", "newest"],
            &["c", "--before", "m", "--after", "n"],
            &["c", "--before", "m", "--page", "2"],
            &["c", "--around", "m", "--since", "today"],
            &["c", "--thread", "m"],
            &["--thread", "m", "-n", "5"],
            &["c", "--live"],
        ] {
            let argv = ["void", "messages"].iter().chain(bad);
            let err = Cli::try_parse_from(argv).expect_err(&format!("{bad:?}"));
            assert_eq!(err.exit_code(), 2, "{bad:?}");
        }
        // `--live` stores what it reads, so a remote store runs it.
        let local = |args: &[&str]| context::runs_with_local_cache(&parse(args).command.unwrap());
        assert!(local(&["void", "messages", "--thread", "m"]));
        assert!(!local(&["void", "messages", "--thread", "m", "--live"]));
    }

    /// SURF-13: `hook create --trigger` is checked by the parser (exit 2,
    /// values listed in `--help`) and keeps its former spellings.
    #[test]
    fn hook_trigger_is_a_value_enum_with_the_old_spellings() {
        use commands::hook::{HookCommand, TriggerKind};
        let trigger = |t: &str| match parse(&[
            "void",
            "hook",
            "create",
            "--name",
            "h",
            "--prompt",
            "p",
            "--trigger",
            t,
        ])
        .command
        {
            Some(Command::Hook(h)) => match h.command {
                HookCommand::Create { trigger, .. } => trigger,
                other => panic!("expected create, got {other:?}"),
            },
            other => panic!("expected hook, got {other:?}"),
        };
        for t in ["new_message", "new-message", "message", "NEW_MESSAGE"] {
            assert_eq!(trigger(t), TriggerKind::NewMessage, "{t}");
        }
        for t in ["schedule", "cron", "Schedule"] {
            assert_eq!(trigger(t), TriggerKind::Schedule, "{t}");
        }
        let err = parse_err(&[
            "void",
            "hook",
            "create",
            "--name",
            "h",
            "--prompt",
            "p",
            "--trigger",
            "daily",
        ]);
        assert_eq!(err.exit_code(), 2);
    }

    #[test]
    fn no_context_is_hidden_but_still_accepted_anywhere() {
        let help = Cli::try_parse_from(["void", "hook", "list", "--help"])
            .unwrap_err()
            .to_string();
        assert!(!help.contains("--no-context"), "{help}");
        assert!(parse(&["void", "--no-context", "inbox"]).no_context);
        assert!(parse(&["void", "inbox", "--no-context"]).no_context);
        assert!(parse(&["void", "--no-context", "hook", "list"]).no_context);
    }

    #[test]
    fn huge_or_non_positive_limits_are_rejected_by_the_parser() {
        for args in [
            &["void", "conversations", "-n", "9223372036854775807"][..],
            &["void", "inbox", "-n", "0"][..],
            &["void", "messages", "c1", "--limit", "10001"][..],
            &["void", "search", "q", "--page", "0"][..],
            &["void", "slack", "saved", "-n", "-1"][..],
        ] {
            assert_eq!(parse_err(args).exit_code(), 2, "{args:?}");
        }
        parse(&["void", "inbox", "-n", "10000", "--page", "3"]);
    }

    #[test]
    fn snooze_requires_until_and_ids_unless_listing() {
        parse_err(&["void", "snooze", "m1"]);
        parse_err(&["void", "snooze", "--until", "3h"]);
        parse_err(&["void", "snooze", "--list", "m1"]);
        parse_err(&["void", "unsnooze"]);
        parse_err(&["void", "unarchive"]);
    }

    #[test]
    fn gmail_draft_create_uses_remote_proxy_in_remote_mode() {
        let cli = parse(&[
            "void",
            "gmail",
            "draft",
            "create",
            "--to",
            "a@b.com",
            "--subject",
            "s",
            "--body",
            "b",
        ]);
        let cmd = cli.command.as_ref().expect("command");
        assert!(!context::runs_with_local_cache(cmd));
    }

    #[test]
    fn sending_a_draft_is_outbound_and_runs_on_the_server() {
        let command = |action| parse(&["void", "gmail", "draft", action, "r-1"]).command;
        let send = command("send").unwrap();
        assert_eq!(outbound_action(&send), Some("gmail draft send"));
        assert!(!context::runs_with_local_cache(&send));
        assert_eq!(outbound_action(&command("delete").unwrap()), None);
    }

    #[test]
    fn unsubscribing_is_outbound_and_runs_on_the_server() {
        let command = |args: &[&str]| {
            let line = [&["void", "gmail", "unsubscribe", "m1"], args].concat();
            parse(&line).command.unwrap()
        };
        let real = command(&["--archive-all"]);
        assert_eq!(outbound_action(&real), Some("gmail unsubscribe"));
        assert!(!context::runs_with_local_cache(&real));
        assert_eq!(outbound_action(&command(&["--dry-run"])), None);
    }

    #[test]
    fn send_with_file_uses_remote_proxy_in_remote_mode() {
        let cli = parse(&[
            "void",
            "send",
            "--via",
            "gmail",
            "--to",
            "a@b.com",
            "--message",
            "hi",
            "--file",
            "/tmp/x.pdf",
        ]);
        let cmd = cli.command.as_ref().expect("command");
        assert!(!context::runs_with_local_cache(cmd));
    }

    #[test]
    fn gmail_attachment_uses_remote_proxy_in_remote_mode() {
        let cli = parse(&[
            "void",
            "gmail",
            "attachment",
            "m1",
            "a1",
            "--out",
            "/tmp/x.pdf",
        ]);
        let cmd = cli.command.as_ref().expect("command");
        assert!(!context::runs_with_local_cache(cmd));
    }

    #[test]
    fn whatsapp_download_uses_remote_proxy_in_remote_mode() {
        let cli = parse(&["void", "whatsapp", "download", "m1", "--out", "/tmp/x.jpg"]);
        let cmd = cli.command.as_ref().expect("command");
        assert!(!context::runs_with_local_cache(cmd));
    }

    #[test]
    fn calendar_day_today_uses_local_cache() {
        let cli = parse(&["void", "calendar", "--day", "today"]);
        let cmd = cli.command.as_ref().expect("command");
        assert!(context::runs_with_local_cache(cmd));
    }

    #[test]
    fn hn_keywords_list_uses_local_cache() {
        let cli = parse(&["void", "hn", "keywords", "list"]);
        let cmd = cli.command.as_ref().expect("command");
        assert!(context::runs_with_local_cache(cmd));
    }

    #[test]
    fn reddit_keywords_list_uses_local_cache() {
        let cli = parse(&["void", "reddit", "keywords", "list"]);
        let cmd = cli.command.as_ref().expect("command");
        assert!(context::runs_with_local_cache(cmd));
    }

    #[test]
    fn slack_saved_uses_local_cache() {
        let cli = parse(&["void", "slack", "saved"]);
        let cmd = cli.command.as_ref().expect("command");
        assert!(context::runs_with_local_cache(cmd));
    }

    #[test]
    fn slack_emoji_uses_local_cache() {
        let cli = parse(&["void", "slack", "emoji", "--search", "blob"]);
        assert!(context::runs_with_local_cache(
            cli.command.as_ref().unwrap()
        ));
    }

    #[test]
    fn config_get_reads_local_cache_and_edits_are_proxied() {
        for args in [
            &["void", "config", "get", "hn"][..],
            &["void", "gn", "config"][..],
            &["void", "gn", "keywords", "list"][..],
        ] {
            assert!(
                context::runs_with_local_cache(parse(args).command.as_ref().unwrap()),
                "{args:?}"
            );
        }
        for args in [
            &["void", "config", "set", "hn", "min_score", "5"][..],
            &["void", "config", "clear", "news", "when"][..],
            &["void", "gn", "when", "7d"][..],
        ] {
            assert!(
                !context::runs_with_local_cache(parse(args).command.as_ref().unwrap()),
                "{args:?}"
            );
        }
    }

    #[test]
    fn legacy_settings_commands_parse_with_connection_and_long_names() {
        for args in [
            &["void", "hackernews", "config"][..],
            &["void", "googlenews", "keywords", "list"][..],
            &["void", "rd", "subreddits", "add", "rust"][..],
            &["void", "hn", "--connection", "hn2", "keywords", "add", "go"][..],
            &["void", "hn", "keywords", "add", "go", "--connection", "hn2"][..],
        ] {
            parse(args);
        }
        let help = Cli::try_parse_from(["void", "--help"])
            .unwrap_err()
            .to_string();
        assert!(help.contains("config"), "{help}");
        assert!(!help.contains("\n  hn "), "{help}");
    }

    #[test]
    fn reddit_min_score_uses_remote_proxy_in_remote_mode() {
        let cli = parse(&["void", "reddit", "min-score", "100"]);
        let cmd = cli.command.as_ref().expect("command");
        assert!(!context::runs_with_local_cache(cmd));
    }

    #[test]
    fn parse_slack_saved_minimal() {
        let cli = parse(&["void", "slack", "saved"]);
        match cli.command {
            Some(Command::Slack(ref args)) => match &args.command {
                commands::slack::SlackCommand::Saved(saved) => {
                    assert!(saved.connection.is_none());
                    assert_eq!(saved.size, 50);
                    assert_eq!(saved.page, 1);
                }
                other => panic!("expected Saved, got {other:?}"),
            },
            other => panic!("expected Slack, got {other:?}"),
        }
    }

    #[test]
    fn parse_slack_saved_with_filters() {
        let cli = parse(&[
            "void",
            "slack",
            "saved",
            "--connection",
            "slack-acme",
            "-n",
            "10",
            "--page",
            "2",
        ]);
        match cli.command {
            Some(Command::Slack(ref args)) => match &args.command {
                commands::slack::SlackCommand::Saved(saved) => {
                    assert_eq!(saved.connection.as_deref(), Some("slack-acme"));
                    assert_eq!(saved.size, 10);
                    assert_eq!(saved.page, 2);
                }
                other => panic!("expected Saved, got {other:?}"),
            },
            other => panic!("expected Slack, got {other:?}"),
        }
    }

    // --- Slack edit parsing ---

    #[test]
    fn parse_slack_edit_minimal() {
        let cli = parse(&[
            "void",
            "slack",
            "edit",
            "acme-1789613206.915689",
            "--message",
            "updated text",
        ]);
        match cli.command {
            Some(Command::Slack(ref s)) => match &s.command {
                commands::slack::SlackCommand::Edit(e) => {
                    assert_eq!(e.message_id, "acme-1789613206.915689");
                    assert_eq!(e.message, "updated text");
                    assert!(e.connection.is_none());
                }
                other => panic!("expected Edit, got {other:?}"),
            },
            other => panic!("expected Slack, got {other:?}"),
        }
    }

    #[test]
    fn parse_slack_edit_with_connection() {
        let cli = parse(&[
            "void",
            "slack",
            "edit",
            "msg1",
            "--message",
            "hi",
            "--connection",
            "acme",
        ]);
        match cli.command {
            Some(Command::Slack(ref s)) => match &s.command {
                commands::slack::SlackCommand::Edit(e) => {
                    assert_eq!(e.connection.as_deref(), Some("acme"));
                }
                other => panic!("expected Edit, got {other:?}"),
            },
            other => panic!("expected Slack, got {other:?}"),
        }
    }

    #[test]
    fn parse_slack_edit_requires_message_flag() {
        parse_err(&["void", "slack", "edit", "msg1"]);
    }

    #[test]
    fn parse_slack_edit_requires_message_id() {
        parse_err(&["void", "slack", "edit", "--message", "hi"]);
    }

    // --- Global forward regression ---

    #[test]
    fn parse_global_forward_still_works() {
        let cli = parse(&["void", "forward", "msg1", "--to", "someone"]);
        assert!(matches!(cli.command, Some(Command::Forward(_))));
    }

    #[test]
    fn parse_gmail_draft_create_accepts_cc_with_connection() {
        // Regression for #66: --cc must not be rejected as a typo for --connection.
        let cli = parse(&[
            "void",
            "gmail",
            "draft",
            "create",
            "--to",
            "a@b.com",
            "--cc",
            "c@d.com",
            "--subject",
            "s",
            "--body",
            "b",
            "--connection",
            "me@example.com",
        ]);
        match cli.command {
            Some(Command::Gmail(ref g)) => match &g.command {
                commands::gmail::GmailCommand::Draft(d) => match &d.action {
                    commands::gmail::DraftAction::Create(a) => {
                        assert_eq!(a.cc.as_deref(), Some("c@d.com"));
                        assert_eq!(a.connection.as_deref(), Some("me@example.com"));
                    }
                    other => panic!("expected Create, got {other:?}"),
                },
                other => panic!("expected Draft, got {other:?}"),
            },
            other => panic!("expected Gmail, got {other:?}"),
        }
    }

    #[test]
    fn parse_gmail_draft_create_with_repeated_file() {
        let cli = parse(&[
            "void",
            "gmail",
            "draft",
            "create",
            "--to",
            "a@b.com",
            "--subject",
            "s",
            "--body",
            "b",
            "--file",
            "a.pdf",
            "--file",
            "b.png",
        ]);
        match cli.command {
            Some(Command::Gmail(ref g)) => match &g.command {
                commands::gmail::GmailCommand::Draft(d) => match &d.action {
                    commands::gmail::DraftAction::Create(a) => {
                        assert_eq!(a.file, ["a.pdf", "b.png"]);
                    }
                    other => panic!("expected Create, got {other:?}"),
                },
                other => panic!("expected Draft, got {other:?}"),
            },
            other => panic!("expected Gmail, got {other:?}"),
        }
    }

    #[test]
    fn parse_gmail_draft_update_with_repeated_file() {
        let cli = parse(&[
            "void",
            "gmail",
            "draft",
            "update",
            "d1",
            "--to",
            "a@b.com",
            "--subject",
            "s",
            "--body",
            "b",
            "--file",
            "a.pdf",
            "--file",
            "b.png",
        ]);
        match cli.command {
            Some(Command::Gmail(ref g)) => match &g.command {
                commands::gmail::GmailCommand::Draft(d) => match &d.action {
                    commands::gmail::DraftAction::Update(a) => {
                        assert_eq!(a.file, ["a.pdf", "b.png"]);
                    }
                    other => panic!("expected Update, got {other:?}"),
                },
                other => panic!("expected Draft, got {other:?}"),
            },
            other => panic!("expected Gmail, got {other:?}"),
        }
    }

    // --- Unsupported connector forward rejection ---

    #[test]
    fn parse_whatsapp_forward_is_rejected() {
        parse_err(&["void", "whatsapp", "forward", "msg1", "--to", "dest"]);
    }

    #[test]
    fn parse_calendar_forward_is_rejected() {
        parse_err(&["void", "calendar", "forward", "msg1", "--to", "dest"]);
    }

    #[test]
    fn parse_hn_forward_is_rejected() {
        parse_err(&["void", "hn", "forward", "msg1", "--to", "dest"]);
    }

    #[test]
    fn list_settings_need_a_value_and_clear_is_explicit() {
        for args in [
            &["void", "hn", "keywords", "add"][..],
            &["void", "hn", "keywords", "set"][..],
            &["void", "hn", "keywords", "remove"][..],
            &["void", "gn", "keywords", "set"][..],
            &["void", "reddit", "keywords", "set"][..],
            &["void", "reddit", "subreddits", "set"][..],
        ] {
            parse_err(args);
        }
        parse(&["void", "hn", "keywords", "clear"]);
        parse(&["void", "hn", "keywords", "add", "rust", "ai,llm"]);
    }

    /// `old` and `new` parse to the same command.
    fn assert_same_command(old: &[&str], new: &[&str]) {
        assert_eq!(
            format!("{:?}", parse(old).command),
            format!("{:?}", parse(new).command),
            "{old:?} vs {new:?}"
        );
    }

    #[test]
    fn one_flag_name_per_concept_with_the_old_names_as_aliases() {
        let pairs: &[(&[&str], &[&str])] = &[
            (
                &["void", "inbox", "--size", "5"],
                &["void", "inbox", "--limit", "5"],
            ),
            (
                &["void", "inbox", "-n", "5"],
                &["void", "inbox", "--limit", "5"],
            ),
            (
                &["void", "messages", "c", "--size", "5"],
                &["void", "messages", "c", "--limit", "5"],
            ),
            (
                &["void", "search", "q", "--size", "5"],
                &["void", "search", "q", "--limit", "5"],
            ),
            (
                &["void", "contacts", "--size", "5"],
                &["void", "contacts", "--limit", "5"],
            ),
            (
                &["void", "channels", "--size", "5"],
                &["void", "channels", "--limit", "5"],
            ),
            (
                &["void", "slack", "saved", "--size", "5"],
                &["void", "slack", "saved", "--limit", "5"],
            ),
            (
                &["void", "gmail", "search", "q", "--max", "3"],
                &["void", "gmail", "search", "q", "--limit", "3"],
            ),
            (
                &["void", "gmail", "drafts", "--max", "3"],
                &["void", "gmail", "drafts", "-n", "3"],
            ),
            (
                &[
                    "void",
                    "gmail",
                    "draft",
                    "create",
                    "--to",
                    "a@b.c",
                    "--subject",
                    "s",
                    "--body",
                    "b",
                ],
                &[
                    "void",
                    "gmail",
                    "draft",
                    "create",
                    "--to",
                    "a@b.c",
                    "--subject",
                    "s",
                    "--message",
                    "b",
                ],
            ),
            (
                &[
                    "void",
                    "send",
                    "--via",
                    "gmail",
                    "--to",
                    "a@b.c",
                    "--message",
                    "m",
                    "--cc",
                    "x@y.z,u@v.w",
                ],
                &[
                    "void",
                    "send",
                    "--connector",
                    "gm",
                    "--to",
                    "a@b.c",
                    "--message",
                    "m",
                    "--cc",
                    "x@y.z",
                    "--cc",
                    "u@v.w",
                ],
            ),
            (
                &["void", "slack", "open", "--users", "U1,U2"],
                &["void", "slack", "open", "--to", "U1", "--to", "U2"],
            ),
            (
                &[
                    "void",
                    "slack",
                    "schedule",
                    "--channel",
                    "C1",
                    "--message",
                    "m",
                    "--at",
                    "tomorrow",
                ],
                &[
                    "void",
                    "slack",
                    "schedule",
                    "--to",
                    "C1",
                    "--message",
                    "m",
                    "--at",
                    "tomorrow",
                ],
            ),
            (
                &[
                    "void",
                    "calendar",
                    "availability",
                    "--attendees",
                    "a@b.c,d@e.f",
                    "--from",
                    "today",
                    "--to",
                    "tomorrow",
                ],
                &[
                    "void",
                    "calendar",
                    "availability",
                    "--attendees",
                    "a@b.c",
                    "--attendees",
                    "d@e.f",
                    "--from",
                    "today",
                    "--to",
                    "tomorrow",
                ],
            ),
        ];
        for (old, new) in pairs {
            assert_same_command(old, new);
        }
    }

    // --- Invalid input is rejected by the parser (exit code 2) ---

    #[test]
    fn invalid_dates_and_connectors_are_rejected_by_every_command() {
        let bad: &[&[&str]] = &[
            &["void", "messages", "c1", "--since", "garbage"],
            &["void", "messages", "c1", "--until", "2026-13-45"],
            &["void", "calendar", "--from", "10/01/2027"],
            &["void", "calendar", "--to", "alsogarbage"],
            &["void", "calendar", "--day", "someday"],
            &["void", "calendar", "search", "q", "--from", "nope"],
            &[
                "void", "calendar", "create", "--title", "t", "--start", "nope",
            ],
            &[
                "void",
                "calendar",
                "availability",
                "--attendees",
                "a@b.c",
                "--from",
                "x",
                "--to",
                "y",
            ],
            &["void", "archive", "--before", "garbage"],
            &["void", "archive", "m1", "--connector", "gmail"],
            &[
                "void",
                "archive",
                "--before",
                "2026-01-01",
                "--connector",
                "bogus",
            ],
            &[
                "void",
                "send",
                "--via",
                "slack",
                "--to",
                "x",
                "--message",
                "m",
                "--at",
                "soon",
            ],
            &["void", "snooze", "m1", "--until", "someday"],
            &["void", "inbox", "--connector", "bogus"],
            &["void", "search", "q", "--connector", "bogus"],
            &["void", "contacts", "--connector", "bogus"],
            &["void", "channels", "--connector", "bogus"],
            &["void", "calendar", "--connector", "bogus"],
            &["void", "mute", "x", "--connector", "bogus"],
        ];
        for args in bad {
            let err = parse_err(args);
            assert_eq!(err.exit_code(), 2, "{args:?}: {err}");
        }
        // Aliases are canonicalised.
        match parse(&["void", "inbox", "--connector", "GM"]).command {
            Some(Command::Inbox(a)) => assert_eq!(a.connector.as_deref(), Some("gmail")),
            other => panic!("expected Inbox, got {other:?}"),
        }
    }

    // --- SURF-20: every former spelling parses to its new command ---

    /// The command a command line stands for, whatever its spelling: hidden
    /// aliases are mapped to the command they are an alias of.
    fn canonical(args: &[&str]) -> String {
        use commands::gmail::{DraftAction, GmailCommand as Gm};
        use commands::linkedin::LinkedInCommand as Li;
        use commands::slack::SlackCommand as Sl;
        use commands::telegram::TelegramCommand as Tg;
        use commands::whatsapp::WhatsAppCommand as Wa;
        let cmd = parse(args).command.expect("a command");
        match cmd {
            Command::Sync(s) => format!("sync {:?}", s.to_args()),
            Command::Mute(m) => format!("mute {:?}", m.action()),
            Command::Unmute(u) => format!("mute {:?}", u.action()),
            Command::Snooze(s) if s.is_list() => "snooze list".into(),
            Command::Calendar(c) => match c.list_args() {
                Some(list) => format!("calendar list {list:?}"),
                None => format!("calendar {:?}", c.command),
            },
            Command::Config(c) => format!("config {:?}", c.request()),
            Command::Hn(c) => format!("config {:?}", c.request()),
            Command::Gn(c) => format!("config {:?}", c.request()),
            Command::Reddit(c) => format!("config {:?}", c.request()),
            Command::Forward(f) => format!("forward {f:?}"),
            Command::Download(d) => format!("download {d:?}"),
            Command::Slack(s) => match s.command {
                Sl::Forward(f) => format!("forward {:?}", f.generic()),
                Sl::Download(d) => format!("download {:?}", d.generic()),
                other => format!("slack {other:?}"),
            },
            Command::Telegram(t) => match t.command {
                Tg::Forward(f) => format!("forward {:?}", f.generic()),
                Tg::Download(d) => format!("download {:?}", d.generic()),
            },
            Command::Whatsapp(w) => match w.command {
                Wa::Download(d) => format!("download {:?}", d.generic()),
            },
            Command::Linkedin(l) => match l.command {
                Li::Download(d) => format!("download {:?}", d.generic()),
                other => format!("linkedin {other:?}"),
            },
            Command::Gmail(g) => match g.command {
                Gm::Forward(f) => format!("forward {:?}", f.generic()),
                Gm::Drafts(d) => format!("gmail draft list {d:?}"),
                Gm::Draft(d) => match d.action {
                    DraftAction::List(l) => format!("gmail draft list {l:?}"),
                    other => format!("gmail draft {other:?}"),
                },
                other => format!("gmail {other:?}"),
            },
            other => format!("{other:?}"),
        }
    }

    #[test]
    fn every_former_spelling_parses_to_its_new_command() {
        let pairs: &[(&[&str], &[&str])] = &[
            // sync
            (&["void", "sync", "--status"], &["void", "sync", "status"]),
            (&["void", "sync", "--stop"], &["void", "sync", "stop"]),
            (
                &["void", "sync", "--daemon"],
                &["void", "sync", "start", "--daemon"],
            ),
            (
                &["void", "sync", "--restart", "--daemon"],
                &["void", "sync", "restart", "--daemon"],
            ),
            (&["void", "sync", "--clear"], &["void", "sync", "clear"]),
            (
                &["void", "sync", "--clear-connector", "slack"],
                &["void", "sync", "clear", "--connector", "slack"],
            ),
            (
                &["void", "sync", "--connectors", "slack,gmail"],
                &[
                    "void",
                    "sync",
                    "start",
                    "--connectors",
                    "slack",
                    "--connectors",
                    "gmail",
                ],
            ),
            // settings
            (
                &["void", "hn", "config"],
                &["void", "config", "get", "hackernews"],
            ),
            (
                &["void", "hackernews", "keywords", "list"],
                &["void", "config", "get", "hackernews", "keywords"],
            ),
            (
                &["void", "hn", "keywords", "add", "rust"],
                &["void", "config", "add", "hackernews", "keywords", "rust"],
            ),
            (
                &["void", "hn", "keywords", "remove", "rust"],
                &["void", "config", "remove", "hackernews", "keywords", "rust"],
            ),
            (
                &["void", "hn", "keywords", "set", "a", "b"],
                &["void", "config", "set", "hackernews", "keywords", "a", "b"],
            ),
            (
                &["void", "hn", "keywords", "clear"],
                &["void", "config", "clear", "hackernews", "keywords"],
            ),
            (
                &["void", "hn", "min-score", "7", "--connection", "hn2"],
                &["void", "config", "set", "hn2", "min_score", "7"],
            ),
            (
                &["void", "gn", "config"],
                &["void", "config", "get", "googlenews"],
            ),
            (
                &["void", "googlenews", "keywords", "add", "ai"],
                &["void", "config", "add", "googlenews", "keywords", "ai"],
            ),
            (
                &["void", "gn", "when", "7d"],
                &["void", "config", "set", "googlenews", "when", "7d"],
            ),
            (
                &["void", "gn", "when"],
                &["void", "config", "clear", "googlenews", "when"],
            ),
            (
                &["void", "gn", "language", "fr"],
                &["void", "config", "set", "googlenews", "language", "fr"],
            ),
            (
                &["void", "gn", "country", "FR"],
                &["void", "config", "set", "googlenews", "country", "FR"],
            ),
            (
                &["void", "reddit", "config"],
                &["void", "config", "get", "reddit"],
            ),
            (
                &["void", "rd", "subreddits", "add", "rust"],
                &["void", "config", "add", "reddit", "subreddits", "rust"],
            ),
            (
                &["void", "reddit", "keywords", "set", "ai"],
                &["void", "config", "set", "reddit", "keywords", "ai"],
            ),
            (
                &["void", "reddit", "min-score", "50"],
                &["void", "config", "set", "reddit", "min_score", "50"],
            ),
            // forward / download
            (
                &["void", "slack", "forward", "m1", "--to", "C1"],
                &["void", "forward", "m1", "--to", "C1"],
            ),
            (
                &[
                    "void",
                    "slack",
                    "forward",
                    "m1",
                    "--to",
                    "C1",
                    "--connection",
                    "acme",
                ],
                &[
                    "void",
                    "forward",
                    "m1",
                    "--to",
                    "C1",
                    "--connection",
                    "acme",
                ],
            ),
            (
                &["void", "telegram", "forward", "m1", "--to", "c"],
                &["void", "forward", "m1", "--to", "c"],
            ),
            (
                &[
                    "void",
                    "gmail",
                    "forward",
                    "m1",
                    "--to",
                    "a@b.c",
                    "--cc",
                    "x@y.z,u@v.w",
                    "--comment",
                    "FYI",
                ],
                &[
                    "void",
                    "forward",
                    "m1",
                    "--to",
                    "a@b.c",
                    "--cc",
                    "x@y.z",
                    "--cc",
                    "u@v.w",
                    "--comment",
                    "FYI",
                ],
            ),
            (
                &[
                    "void",
                    "slack",
                    "download",
                    "m1",
                    "--out",
                    "d",
                    "--file-index",
                    "2",
                ],
                &["void", "download", "m1", "--out", "d", "--index", "2"],
            ),
            (
                &["void", "whatsapp", "download", "m1", "--out", "f"],
                &["void", "download", "m1", "--out", "f"],
            ),
            (
                &["void", "telegram", "download", "m1", "--out", "f"],
                &["void", "download", "m1", "--out", "f"],
            ),
            (
                &[
                    "void",
                    "linkedin",
                    "download",
                    "m1",
                    "--out",
                    "f",
                    "--connection",
                    "li",
                ],
                &["void", "download", "m1", "--out", "f", "--connection", "li"],
            ),
            // mute / snooze / calendar / gmail
            (
                &["void", "mute", "--unmute", "general"],
                &["void", "unmute", "general"],
            ),
            (&["void", "mute", "--list"], &["void", "mute", "list"]),
            (&["void", "snooze", "--list"], &["void", "snooze", "list"]),
            (&["void", "calendar"], &["void", "calendar", "list"]),
            (
                &["void", "calendar", "--day", "tomorrow"],
                &["void", "calendar", "list", "--day", "tomorrow"],
            ),
            (
                &["void", "calendar", "week"],
                &["void", "calendar", "list", "--week"],
            ),
            (
                &["void", "gmail", "drafts", "--max", "5"],
                &["void", "gmail", "draft", "list", "-n", "5"],
            ),
            // flags
            (
                &["void", "inbox", "--size", "5"],
                &["void", "inbox", "-n", "5"],
            ),
            (
                &[
                    "void",
                    "slack",
                    "schedule",
                    "--channel",
                    "C1",
                    "--message",
                    "m",
                    "--at",
                    "tomorrow",
                ],
                &[
                    "void",
                    "slack",
                    "schedule",
                    "--to",
                    "C1",
                    "--message",
                    "m",
                    "--at",
                    "tomorrow",
                ],
            ),
            (
                &["void", "slack", "open", "--users", "U1,U2"],
                &["void", "slack", "open", "--to", "U1", "--to", "U2"],
            ),
        ];
        for (old, new) in pairs {
            assert_eq!(canonical(old), canonical(new), "{old:?} vs {new:?}");
        }
    }

    // --- Remote mode: local times resolved on the client ---

    fn rewritten(args: &[&str]) -> Vec<String> {
        let cli = parse(args);
        let cmd = cli.command.as_ref().expect("command");
        let argv: Vec<String> = args[1..].iter().map(|s| s.to_string()).collect();
        args_for_server(cmd, &argv).expect("times resolve")
    }

    fn value_after<'a>(argv: &'a [String], flag: &str) -> &'a str {
        let i = argv.iter().position(|a| a == flag).expect("flag present");
        &argv[i + 1]
    }

    #[test]
    fn every_proxied_time_flag_is_forwarded_as_an_absolute_value() {
        let unix = |s: &str| s.parse::<i64>().is_ok();
        let rfc3339 = |s: &str| chrono::DateTime::parse_from_rfc3339(s).is_ok();
        type Check<'a> = &'a dyn Fn(&str) -> bool;
        let cases: &[(&[&str], &str, Check)] = &[
            (
                &[
                    "void",
                    "send",
                    "--via",
                    "slack",
                    "--to",
                    "#t",
                    "--message",
                    "m",
                    "--at",
                    "tomorrow 14:00",
                ],
                "--at",
                &unix,
            ),
            (
                &["void", "reply", "m1", "--message", "m", "--at", "tomorrow"],
                "--at",
                &unix,
            ),
            (
                &[
                    "void",
                    "slack",
                    "schedule",
                    "--channel",
                    "C1",
                    "--message",
                    "m",
                    "--at",
                    "tomorrow 09:00",
                ],
                "--at",
                &unix,
            ),
            (
                &["void", "snooze", "m1", "--until", "tomorrow"],
                "--until",
                &unix,
            ),
            (
                &["void", "archive", "--before", "2026-01-01"],
                "--before",
                &unix,
            ),
            (
                &[
                    "void",
                    "calendar",
                    "create",
                    "--title",
                    "t",
                    "--start",
                    "2026-03-31 17:00",
                    "--end",
                    "2026-03-31T18:00",
                ],
                "--start",
                &rfc3339,
            ),
            (
                &[
                    "void",
                    "calendar",
                    "create",
                    "--title",
                    "t",
                    "--start",
                    "2026-03-31 17:00",
                    "--end",
                    "2026-03-31T18:00",
                ],
                "--end",
                &rfc3339,
            ),
            (
                &[
                    "void",
                    "calendar",
                    "update",
                    "e1",
                    "--start",
                    "2026-03-31 17:00",
                ],
                "--start",
                &rfc3339,
            ),
            (
                &[
                    "void",
                    "calendar",
                    "search",
                    "q",
                    "--from",
                    "2026-03-01",
                    "--to",
                    "2026-03-31",
                ],
                "--from",
                &unix,
            ),
            (
                &[
                    "void",
                    "calendar",
                    "search",
                    "q",
                    "--from",
                    "2026-03-01",
                    "--to",
                    "2026-03-31",
                ],
                "--to",
                &unix,
            ),
            (
                &[
                    "void",
                    "calendar",
                    "availability",
                    "--attendees",
                    "a@b.c",
                    "--from",
                    "2026-03-31",
                    "--to",
                    "2026-04-01 12:00",
                ],
                "--from",
                &rfc3339,
            ),
            (
                &[
                    "void",
                    "calendar",
                    "availability",
                    "--attendees",
                    "a@b.c",
                    "--from",
                    "2026-03-31",
                    "--to",
                    "2026-04-01 12:00",
                ],
                "--to",
                &rfc3339,
            ),
        ];
        for (args, flag, is_absolute) in cases {
            let argv = rewritten(args);
            let value = value_after(&argv, flag);
            assert!(is_absolute(value), "{args:?}: {flag} = {value}");
        }
    }

    #[test]
    fn forwarded_time_means_the_same_instant_in_any_time_zone() {
        use chrono::{FixedOffset, TimeZone};
        let argv = rewritten(&["void", "snooze", "m1", "--until=tomorrow 09:00"]);
        let value = argv[2].strip_prefix("--until=").expect("inline form kept");
        let expected = commands::snooze::parse_until("tomorrow 09:00").unwrap();
        // The remote host parses the value in its own zone.
        let far_away = FixedOffset::west_opt(10 * 3600)
            .unwrap()
            .from_utc_datetime(&chrono::Utc::now().naive_utc());
        let remote = commands::time_args::instant_at(
            value,
            &far_away,
            commands::time_args::SNOOZE_DEFAULT_TIME,
            "--until",
        )
        .unwrap();
        assert_eq!(remote.timestamp(), expected);
    }

    /// Also the day that is not given: today is that of the client.
    #[test]
    fn calendar_list_refresh_forwards_its_days_as_instants() {
        let bounds = |date| commands::time_args::day_bounds(&chrono::Local, date).unwrap();
        let today = chrono::Local::now().date_naive();
        let day = chrono::NaiveDate::from_ymd_opt(2026, 3, 31).unwrap();
        let next = day.succ_opt().unwrap();
        for (given, (from, to)) in [
            (&[][..], bounds(today)),
            (&["-d", "2026-03-31"], bounds(day)),
            (&["-d2026-03-31"], bounds(day)),
            (&["--day=2026-03-31"], bounds(day)),
            (
                &["--from", "2026-03-31", "--to=2026-04-01"],
                (bounds(day).0, bounds(next).1),
            ),
        ] {
            let list = ["void", "calendar", "list", "--refresh"];
            let argv = rewritten(&[&list[..], given, &["--connection", "work"]].concat());
            let window = ["--from", &from.to_string(), "--to", &to.to_string()];
            let kept = ["calendar", "list", "--refresh", "--connection", "work"];
            assert_eq!(argv, [&kept[..], &window].concat(), "{given:?}");
        }
        let week = rewritten(&["void", "calendar", "list", "--week", "--refresh"]);
        assert!(!week.contains(&"--week".to_string()), "{week:?}");
        let at = |flag| value_after(&week, flag).parse::<i64>().unwrap();
        assert!((6..=8).contains(&((at("--to") - at("--from")) / 86_400)));
    }

    #[test]
    fn commands_without_time_flags_are_forwarded_unchanged() {
        assert_eq!(
            rewritten(&[
                "void",
                "send",
                "--via",
                "slack",
                "--to",
                "#t",
                "--message",
                "m"
            ]),
            ["send", "--via", "slack", "--to", "#t", "--message", "m"]
        );
    }

    // --- Help surface tests ---

    #[test]
    fn parse_doctor_non_interactive() {
        let cli = parse(&["void", "doctor", "--non-interactive"]);
        match cli.command {
            Some(Command::Doctor(ref args)) => assert!(args.non_interactive),
            other => panic!("expected Doctor, got {other:?}"),
        }
    }

    #[test]
    fn connector_specific_forwards_and_downloads_are_hidden_aliases() {
        for (cmd, hidden) in [
            ("gmail", "forward"),
            ("gmail", "attachment"),
            ("slack", "forward"),
            ("slack", "download"),
            ("telegram", "forward"),
        ] {
            let help = Cli::try_parse_from(["void", cmd, "help"])
                .unwrap_err()
                .to_string();
            assert!(
                !help.contains(&format!("  {hidden} ")),
                "{cmd} help should not list {hidden}: {help}"
            );
        }
        let top = Cli::try_parse_from(["void", "--help"])
            .unwrap_err()
            .to_string();
        assert!(top.contains("download"), "{top}");
        for alias in ["whatsapp", "telegram"] {
            assert!(!top.contains(&format!("  {alias} ")), "{alias}: {top}");
        }
        for args in [
            &["void", "download", "m1", "--out", "/tmp/x", "--index", "1"][..],
            &[
                "void",
                "download",
                "m1",
                "--out",
                "/tmp/x",
                "--file-index",
                "1",
            ][..],
            &[
                "void",
                "slack",
                "download",
                "m1",
                "--out",
                "/tmp/x",
                "--file-index",
                "1",
            ][..],
            &["void", "whatsapp", "download", "m1", "--out", "/tmp/x"][..],
            &["void", "telegram", "download", "m1", "--out", "/tmp/x"][..],
            &["void", "linkedin", "download", "m1", "--out", "/tmp/x"][..],
            &["void", "gmail", "attachment", "m1", "a1", "--out", "/tmp/x"][..],
        ] {
            parse(args);
        }
    }
}
