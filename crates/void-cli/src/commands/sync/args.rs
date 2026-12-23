use clap::{Args, Subcommand};

/// `void sync [start|stop|restart|status|clear]`.
///
/// Without a subcommand, `void sync` runs in the foreground (as
/// `void sync start`). The flags of the old single-command form
/// (`--status`, `--stop`, `--daemon`, `--restart`, `--clear`, ...) still
/// work as hidden aliases; [`SyncCli::to_args`] maps both forms to the same
/// [`SyncArgs`].
#[derive(Clone, Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct SyncCli {
    #[command(subcommand)]
    pub command: Option<SyncCommand>,
    #[command(flatten)]
    pub legacy: SyncArgs,
}

#[derive(Clone, Debug, Subcommand)]
pub enum SyncCommand {
    /// Start syncing: in the foreground (Ctrl+C to stop), or detached with --daemon
    Start(StartArgs),
    /// Stop the running sync daemon
    Stop,
    /// Stop the running sync, then start again (detached with --daemon)
    Restart(StartArgs),
    /// Show sync daemon status and per-connector sync info
    Status,
    /// Delete synced data (everything, or one connector's), then start syncing
    Clear(ClearArgs),
}

#[derive(Clone, Debug, Default, Args)]
pub struct StartArgs {
    /// Sync only these connectors (repeat or comma-separate)
    #[arg(long, value_delimiter = ',', value_parser = crate::output::connector_arg)]
    pub connectors: Vec<String>,
    /// Detach and run as a background daemon
    #[arg(long)]
    pub daemon: bool,
    /// Keep syncing the other connectors when one is broken
    #[arg(long)]
    pub allow_broken: bool,
}

#[derive(Clone, Debug, Args)]
pub struct ClearArgs {
    /// Delete only this connector's data (and session files) instead of the whole database
    #[arg(long, value_parser = crate::output::connector_arg)]
    pub connector: Option<String>,
    #[command(flatten)]
    pub start: StartArgs,
}

/// The sync options as the engine and the daemon use them (also the
/// hidden flags of the old single-command form).
#[derive(Clone, Debug, Default, Args)]
pub struct SyncArgs {
    /// Sync only specific connectors (comma-separated)
    #[arg(long, hide = true, value_parser = connector_list_arg)]
    pub connectors: Option<String>,
    /// Detach and run as a background daemon
    #[arg(long, hide = true, conflicts_with_all = ["stop", "status"])]
    pub daemon: bool,
    /// Stop any existing sync before starting this one
    #[arg(long, hide = true, conflicts_with_all = ["stop", "status"])]
    pub restart: bool,
    /// Clear the database before syncing (fresh start)
    #[arg(long, hide = true, conflicts_with_all = ["stop", "status", "clear_connector"])]
    pub clear: bool,
    /// Clear data for a specific connector before syncing
    #[arg(long, hide = true, value_parser = crate::output::connector_arg, conflicts_with_all = ["stop", "status"])]
    pub clear_connector: Option<String>,
    /// Stop the running sync daemon
    #[arg(long, hide = true, conflicts_with_all = ["status", "connectors", "allow_broken"])]
    pub stop: bool,
    /// Show sync daemon status and per-connector sync info
    #[arg(long, hide = true, conflicts_with_all = ["connectors", "allow_broken"])]
    pub status: bool,
    /// Allow sync to skip broken connectors instead of failing
    #[arg(long, hide = true)]
    pub allow_broken: bool,
    /// Internal: run sync process as detached child.
    #[arg(long, hide = true)]
    pub daemon_inner: bool,
}

/// What a `void sync` invocation does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMode {
    /// Print the daemon and connector status.
    Status,
    /// Stop the running daemon.
    Stop,
    /// Start a detached daemon (`start --daemon`, `restart --daemon`, ...).
    Daemon,
    /// The detached child itself (internal).
    DaemonInner,
    /// Sync in the foreground until Ctrl+C.
    Foreground,
}

impl SyncArgs {
    /// The one thing these options ask for. clap already rejects
    /// contradictory combinations (`--status --stop`, `--daemon --stop`).
    pub fn mode(&self) -> SyncMode {
        if self.status {
            SyncMode::Status
        } else if self.stop {
            SyncMode::Stop
        } else if self.daemon {
            SyncMode::Daemon
        } else if self.daemon_inner {
            SyncMode::DaemonInner
        } else {
            SyncMode::Foreground
        }
    }
}

/// clap `value_parser` for a comma-separated connector list: canonical ids,
/// comma-joined; any unknown name is an error.
fn connector_list_arg(s: &str) -> Result<String, String> {
    let ids = s
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(crate::output::connector_arg)
        .collect::<Result<Vec<_>, _>>()?;
    if ids.is_empty() {
        return Err("expected at least one connector".into());
    }
    Ok(ids.join(","))
}

impl SyncCli {
    /// Both spellings as one set of options.
    pub fn to_args(&self) -> SyncArgs {
        let Some(command) = &self.command else {
            return self.legacy.clone();
        };
        let mut args = SyncArgs::default();
        let start = |args: &mut SyncArgs, s: &StartArgs| {
            if !s.connectors.is_empty() {
                args.connectors = Some(s.connectors.join(","));
            }
            args.daemon = s.daemon;
            args.allow_broken = s.allow_broken;
        };
        match command {
            SyncCommand::Start(s) => start(&mut args, s),
            SyncCommand::Stop => args.stop = true,
            SyncCommand::Restart(s) => {
                start(&mut args, s);
                args.restart = true;
            }
            SyncCommand::Status => args.status = true,
            SyncCommand::Clear(c) => {
                start(&mut args, &c.start);
                match &c.connector {
                    Some(connector) => args.clear_connector = Some(connector.clone()),
                    None => args.clear = true,
                }
            }
        }
        args
    }

    /// `void sync status` / `void sync --status` (reads the local snapshot
    /// in remote store mode).
    pub fn is_status(&self) -> bool {
        self.to_args().status
    }
}
