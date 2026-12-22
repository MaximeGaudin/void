//! `void hn …`: hidden alias of `void config … <hackernews connection>`.

use clap::{Args, Subcommand};

use super::config::{run_edit, run_get, Edit};

#[derive(Debug, Args)]
pub struct HackerNewsArgs {
    #[command(subcommand)]
    pub command: HnCommand,
    /// Hacker News connection to change (default: the only one)
    #[arg(long, global = true)]
    pub connection: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum HnCommand {
    /// Show current Hacker News configuration
    Config,
    /// Manage watched keywords
    Keywords(KeywordsArgs),
    /// Set the minimum score threshold for stories
    MinScore(MinScoreArgs),
}

#[derive(Debug, Args)]
pub struct KeywordsArgs {
    #[command(subcommand)]
    pub action: KeywordsAction,
}

/// List actions shared by the `hn`, `gn` and `reddit` aliases.
#[derive(Debug, Subcommand)]
pub enum KeywordsAction {
    /// List current values
    List,
    /// Add one or more values (several arguments and/or comma-separated)
    Add(KeywordValue),
    /// Remove one or more values
    Remove(KeywordValue),
    /// Replace all values
    Set(KeywordValue),
    /// Remove every value
    Clear,
}

#[derive(Debug, Args)]
pub struct KeywordValue {
    /// Values (several arguments and/or comma-separated)
    #[arg(required = true, num_args = 1..)]
    pub value: Vec<String>,
}

#[derive(Debug, Args)]
pub struct MinScoreArgs {
    /// New minimum score
    pub score: u32,
}

impl KeywordsAction {
    /// The `void config` operation, `None` for `list`.
    pub(crate) fn edit(&self) -> Option<Edit> {
        match self {
            Self::List => None,
            Self::Add(v) => Some(Edit::Add(v.value.clone())),
            Self::Remove(v) => Some(Edit::Remove(v.value.clone())),
            Self::Set(v) => Some(Edit::Set(v.value.clone())),
            Self::Clear => Some(Edit::Clear),
        }
    }
}

/// Run a list action on `key` of `spec`.
pub(crate) fn run_list_action(
    spec: &str,
    key: &str,
    action: &KeywordsAction,
) -> anyhow::Result<()> {
    match action.edit() {
        None => run_get(spec, Some(key)),
        Some(edit) => run_edit(spec, key, edit),
    }
}

pub fn run(args: &HackerNewsArgs) -> anyhow::Result<()> {
    let spec = args
        .connection
        .as_deref()
        .unwrap_or(void_hackernews::CONNECTOR_ID);
    match &args.command {
        HnCommand::Config => run_get(spec, None),
        HnCommand::Keywords(kw) => run_list_action(spec, "keywords", &kw.action),
        HnCommand::MinScore(s) => run_edit(spec, "min_score", Edit::Set(vec![s.score.to_string()])),
    }
}

/// Whether the command only reads (runs on the local snapshot in remote mode).
pub fn is_read_only(args: &HackerNewsArgs) -> bool {
    match &args.command {
        HnCommand::Config => true,
        HnCommand::Keywords(kw) => matches!(kw.action, KeywordsAction::List),
        HnCommand::MinScore(_) => false,
    }
}
