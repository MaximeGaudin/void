//! `void reddit …`: hidden alias of `void config … <reddit connection>`.

use clap::{Args, Subcommand};

use super::config::{Edit, Request};
use super::hackernews::{list_request, KeywordsAction, MinScoreArgs};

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

impl RedditArgs {
    pub fn request(&self) -> Request {
        let spec = self
            .connection
            .as_deref()
            .unwrap_or(void_reddit::CONNECTOR_ID);
        match &self.command {
            RedditCommand::Config => Request::get(spec, None),
            RedditCommand::Subreddits(a) => list_request(spec, "subreddits", &a.action),
            RedditCommand::Keywords(a) => list_request(spec, "keywords", &a.action),
            RedditCommand::MinScore(s) => {
                Request::edit(spec, "min_score", Edit::Set(vec![s.score.to_string()]))
            }
        }
    }
}
