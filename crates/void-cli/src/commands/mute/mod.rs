use clap::Args;
use schemars::JsonSchema;
use serde::Deserialize;
use void_core::config::VoidConfig;

use crate::output::{resolve_connector_filter, CONNECTOR_FILTER_HELP};
use crate::service::writes::{self, MuteParams};

mod list;
mod migrate;
pub(crate) mod resolve;

#[cfg(test)]
mod tests;

#[allow(unused_imports)]
pub use migrate::MigratedMute;

pub(crate) use migrate::run_one_time_legacy_mute_migration;

/// `void mute <targets...>` / `void mute list`.
///
/// `--unmute`, `--list` and `--migrate-legacy` are the former spellings of
/// `void unmute`, `void mute list` and the automatic one-time import; they
/// stay as hidden flags.
///
/// Also the MCP `mute` tool's parameters: `targets`, `unmute`, `connection`
/// and `connector` (the subcommand, `--list`, `--migrate-legacy` and
/// `--all-matches` are CLI-only).
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub struct MuteArgs {
    #[command(subcommand)]
    #[serde(skip)]
    pub command: Option<MuteCommand>,
    #[command(flatten)]
    #[serde(flatten)]
    pub targets: TargetArgs,
    /// Unmute instead of mute (former spelling of `void unmute`)
    #[arg(long, hide = true)]
    #[serde(default)]
    pub unmute: bool,
    /// List muted conversations (former spelling of `void mute list`)
    #[arg(long, hide = true, conflicts_with_all = ["unmute", "migrate_legacy", "all_matches"])]
    #[serde(skip)]
    pub list: bool,
    /// One-time import of database mutes into config.toml (also run
    /// automatically)
    #[arg(long, hide = true, conflicts_with_all = ["unmute", "all_matches"])]
    #[serde(skip)]
    pub migrate_legacy: bool,
}

#[derive(Debug, Clone, clap::Subcommand)]
pub enum MuteCommand {
    /// List muted conversations
    List(FilterArgs),
}

/// `void unmute <targets...>`.
#[derive(Debug, Args)]
pub struct UnmuteArgs {
    #[command(flatten)]
    pub targets: TargetArgs,
}

#[derive(Debug, Clone, PartialEq, Eq, Args, Deserialize, JsonSchema)]
pub struct TargetArgs {
    /// Conversation IDs or names: an exact name (case-insensitive) wins,
    /// otherwise a part of the name that matches one conversation only
    pub targets: Vec<String>,
    /// Act on every conversation a name matches instead of refusing an
    /// ambiguous name
    #[arg(long)]
    #[serde(skip)]
    pub all_matches: bool,
    #[command(flatten)]
    #[serde(flatten)]
    pub filter: FilterArgs,
}

#[derive(Debug, Clone, PartialEq, Eq, Args, Deserialize, JsonSchema)]
pub struct FilterArgs {
    /// Filter by connection (partial match on connection_id)
    #[arg(long)]
    pub connection: Option<String>,
    #[arg(long, help = CONNECTOR_FILTER_HELP, value_parser = crate::output::connector_arg)]
    pub connector: Option<String>,
}

/// What a `mute` / `unmute` command line asks for, whatever its spelling.
#[derive(Debug, PartialEq, Eq)]
pub enum MuteAction<'a> {
    List(&'a FilterArgs),
    MigrateLegacy,
    Change {
        targets: &'a TargetArgs,
        unmute: bool,
    },
}

impl MuteArgs {
    pub fn action(&self) -> MuteAction<'_> {
        match &self.command {
            Some(MuteCommand::List(filter)) => MuteAction::List(filter),
            None if self.list => MuteAction::List(&self.targets.filter),
            None if self.migrate_legacy => MuteAction::MigrateLegacy,
            None => MuteAction::Change {
                targets: &self.targets,
                unmute: self.unmute,
            },
        }
    }
}

impl UnmuteArgs {
    pub fn action(&self) -> MuteAction<'_> {
        MuteAction::Change {
            targets: &self.targets,
            unmute: true,
        }
    }
}

pub fn run(args: &MuteArgs) -> anyhow::Result<()> {
    run_action(args.action())
}

pub fn run_unmute(args: &UnmuteArgs) -> anyhow::Result<()> {
    run_action(args.action())
}

fn run_action(action: MuteAction<'_>) -> anyhow::Result<()> {
    let config_path = crate::context::client_config_path();
    let mut cfg = VoidConfig::load(&config_path)
        .map_err(|e| anyhow::anyhow!("Cannot load config from {}: {e}", config_path.display()))?;
    let db = crate::context::open_db()?;

    let (targets, unmute) = match action {
        MuteAction::List(filter) => {
            let connector = resolve_connector_filter(filter.connector.as_deref())?;
            // Not `cfg`, read from disk: the config in use leaves out the
            // connections a hook may not see.
            return list::list_muted(
                crate::context::config(),
                &db,
                filter.connection.as_deref(),
                connector.as_deref(),
            );
        }
        MuteAction::MigrateLegacy => {
            return migrate::migrate_legacy_mutes(&mut cfg, &db, &config_path);
        }
        MuteAction::Change { targets, unmute } => (targets, unmute),
    };
    let connector = resolve_connector_filter(targets.filter.connector.as_deref())?;
    let connection = targets.filter.connection.as_deref();
    let all_matches = targets.all_matches;
    let args_targets = &targets.targets;

    if args_targets.is_empty() {
        anyhow::bail!(
            "provide at least one conversation name or ID (`void mute list` shows the muted ones)"
        );
    }

    // Resolve every target before changing anything: an unknown or
    // ambiguous name fails the whole command.
    let mut ids = Vec::new();
    let mut missing = Vec::new();
    for target in args_targets {
        let matches = resolve::resolve_targets_with(
            &db,
            target,
            connection,
            connector.as_deref(),
            all_matches,
        )?;
        if matches.is_empty() {
            missing.push(target.as_str());
        }
        ids.extend(matches.into_iter().map(|c| c.id));
    }
    if !missing.is_empty() {
        anyhow::bail!(
            "no conversation matching {}: nothing was changed",
            missing
                .iter()
                .map(|t| format!("\"{t}\""))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    let params = MuteParams {
        targets: &ids,
        unmute,
        connection,
        connector: connector.as_deref(),
    };

    let value = writes::mute(&db, &mut cfg, &config_path, params)?;
    crate::output::emit_envelope(&value)
}
