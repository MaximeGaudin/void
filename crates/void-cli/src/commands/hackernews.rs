//! `void hn …`: hidden alias of `void config … <hackernews connection>`.

use clap::{Args, Subcommand};

use super::config::{Edit, Request};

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

/// The `void config` request of a list action on `key` of `spec`.
pub(crate) fn list_request(spec: &str, key: &str, action: &KeywordsAction) -> Request {
    match action.edit() {
        None => Request::get(spec, Some(key)),
        Some(edit) => Request::edit(spec, key, edit),
    }
}

impl HackerNewsArgs {
    pub fn request(&self) -> Request {
        let spec = self
            .connection
            .as_deref()
            .unwrap_or(void_hackernews::CONNECTOR_ID);
        match &self.command {
            HnCommand::Config => Request::get(spec, None),
            HnCommand::Keywords(kw) => list_request(spec, "keywords", &kw.action),
            HnCommand::MinScore(s) => {
                Request::edit(spec, "min_score", Edit::Set(vec![s.score.to_string()]))
            }
        }
    }
}
