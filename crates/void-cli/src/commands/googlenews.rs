//! `void gn …`: hidden alias of `void config … <googlenews connection>`.

use clap::{Args, Subcommand};

use super::config::{run_edit, run_get, Edit};
use super::hackernews::{run_list_action, KeywordsAction};

#[derive(Debug, Args)]
pub struct GoogleNewsArgs {
    #[command(subcommand)]
    pub command: GnCommand,
    /// Google News connection to change (default: the only one)
    #[arg(long, global = true)]
    pub connection: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum GnCommand {
    /// Show current Google News configuration
    Config,
    /// Manage watched keywords
    Keywords(KeywordsArgs),
    /// Set the recency window (e.g. 24h, 7d; empty to clear)
    When(WhenArgs),
    /// Set the UI language (hl parameter, e.g. fr, en)
    Language(ValueArgs),
    /// Set the country edition (gl parameter, e.g. FR, US)
    Country(ValueArgs),
}

#[derive(Debug, Args)]
pub struct KeywordsArgs {
    #[command(subcommand)]
    pub action: KeywordsAction,
}

#[derive(Debug, Args)]
pub struct WhenArgs {
    /// Recency window, e.g. 24h, 7d (empty to clear)
    #[arg(default_value = "")]
    pub value: String,
}

#[derive(Debug, Args)]
pub struct ValueArgs {
    /// New value
    pub value: String,
}

pub fn run(args: &GoogleNewsArgs) -> anyhow::Result<()> {
    let spec = args
        .connection
        .as_deref()
        .unwrap_or(void_googlenews::CONNECTOR_ID);
    let set = |key: &str, value: &str| {
        if value.trim().is_empty() {
            run_edit(spec, key, Edit::Clear)
        } else {
            run_edit(spec, key, Edit::Set(vec![value.to_string()]))
        }
    };
    match &args.command {
        GnCommand::Config => run_get(spec, None),
        GnCommand::Keywords(kw) => run_list_action(spec, "keywords", &kw.action),
        GnCommand::When(w) => set("when", &w.value),
        GnCommand::Language(v) => set("language", &v.value),
        GnCommand::Country(v) => set("country", &v.value),
    }
}

/// Whether the command only reads (runs on the local snapshot in remote mode).
pub fn is_read_only(args: &GoogleNewsArgs) -> bool {
    match &args.command {
        GnCommand::Config => true,
        GnCommand::Keywords(kw) => matches!(kw.action, KeywordsAction::List),
        _ => false,
    }
}
