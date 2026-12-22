//! `void reddit …`: hidden alias of `void config … <reddit connection>`.

use clap::{Args, Subcommand};

use super::config::{run_edit, run_get, Edit};
use super::hackernews::{run_list_action, KeywordsAction, MinScoreArgs};

#[derive(Debug, Args)]
pub struct RedditArgs {
    #[command(subcommand)]
    pub command: RedditCommand,
    /// Reddit connection to change (default: the only one)
    #[arg(long, global = true)]
    pub connection: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum RedditCommand {
    /// Show current Reddit configuration
    Config,
    /// Manage watched subreddits
    Subreddits(ListArgs),
    /// Manage watched keywords
    Keywords(ListArgs),
    /// Set the minimum score threshold for posts
    MinScore(MinScoreArgs),
}

#[derive(Debug, Args)]
pub struct ListArgs {
    #[command(subcommand)]
    pub action: KeywordsAction,
}

pub fn run(args: &RedditArgs) -> anyhow::Result<()> {
    let spec = args
        .connection
        .as_deref()
        .unwrap_or(void_reddit::CONNECTOR_ID);
    match &args.command {
        RedditCommand::Config => run_get(spec, None),
        RedditCommand::Subreddits(a) => run_list_action(spec, "subreddits", &a.action),
        RedditCommand::Keywords(a) => run_list_action(spec, "keywords", &a.action),
        RedditCommand::MinScore(s) => {
            run_edit(spec, "min_score", Edit::Set(vec![s.score.to_string()]))
        }
    }
}

/// Whether the command only reads (runs on the local snapshot in remote mode).
pub fn is_read_only(args: &RedditArgs) -> bool {
    match &args.command {
        RedditCommand::Config => true,
        RedditCommand::Subreddits(a) | RedditCommand::Keywords(a) => {
            matches!(a.action, KeywordsAction::List)
        }
        RedditCommand::MinScore(_) => false,
    }
}
