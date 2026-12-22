use clap::Args;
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

#[derive(Debug, Args)]
pub struct MuteArgs {
    /// Conversation IDs or names to mute: an exact name (case-insensitive)
    /// wins, otherwise a part of the name that matches one conversation only
    pub targets: Vec<String>,
    /// Mute every conversation a name matches instead of refusing an
    /// ambiguous name
    #[arg(long)]
    pub all_matches: bool,
    /// Unmute instead of mute
    #[arg(long)]
    pub unmute: bool,
    /// Filter by connection (partial match on connection_id)
    #[arg(long)]
    pub connection: Option<String>,
    #[arg(long, help = CONNECTOR_FILTER_HELP, value_parser = crate::output::connector_arg)]
    pub connector: Option<String>,
    /// List all currently muted conversations
    #[arg(long)]
    pub list: bool,
    /// One-time import of database mutes into config.toml ignore_conversations
    #[arg(long)]
    pub migrate_legacy: bool,
}

pub fn run(args: &MuteArgs) -> anyhow::Result<()> {
    let connector = resolve_connector_filter(args.connector.as_deref())?;
    let config_path = crate::context::client_config_path();
    let mut cfg = VoidConfig::load(&config_path)
        .map_err(|e| anyhow::anyhow!("Cannot load config from {}: {e}", config_path.display()))?;
    let db = crate::context::open_db()?;

    if args.list {
        return list::list_muted(&cfg, &db, args.connection.as_deref(), connector.as_deref());
    }

    if args.migrate_legacy {
        return migrate::migrate_legacy_mutes(&mut cfg, &db, &config_path);
    }

    if args.targets.is_empty() {
        anyhow::bail!(
            "provide at least one channel/conversation name or ID, or use --list or --migrate-legacy"
        );
    }

    // Resolve every target before changing anything: an unknown or
    // ambiguous name fails the whole command.
    let mut ids = Vec::new();
    let mut missing = Vec::new();
    for target in &args.targets {
        let matches = resolve::resolve_targets_with(
            &db,
            target,
            args.connection.as_deref(),
            connector.as_deref(),
            args.all_matches,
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
        unmute: args.unmute,
        connection: args.connection.as_deref(),
        connector: args.connector.as_deref(),
    };

    let value = writes::mute(&db, &mut cfg, &config_path, params)?;
    println!("{}", crate::service::render(&value)?);
    Ok(())
}
