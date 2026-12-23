use clap::Args;

use crate::service::reads::{self, SlackEmojiQuery};

#[derive(Debug, Args)]
pub struct EmojiArgs {
    /// Filter by connection (partial match on connection_id)
    #[arg(long)]
    pub connection: Option<String>,
    /// Only the emoji with this text in their name, or in the name they are an alias of
    #[arg(long)]
    pub search: Option<String>,
    /// List the standard emoji instead, under every name Slack gives them
    #[arg(long, conflicts_with = "connection")]
    pub standard: bool,
}

pub fn run(args: &EmojiArgs) -> anyhow::Result<()> {
    let search = args.search.as_deref();
    if args.standard {
        return crate::output::emit_envelope(&reads::standard_emoji(search));
    }
    let db = crate::context::open_db()?;
    let query = SlackEmojiQuery {
        connection: args.connection.as_deref(),
        search,
    };
    let (value, notes) = reads::slack_emoji(&db, &query)?;
    for note in notes {
        eprintln!("{note}");
    }
    crate::output::emit_envelope(&value)
}
