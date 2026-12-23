//! `void scheduled`: the messages of `send --at` and `reply --at` that have
//! not left yet.

use clap::{Args, Subcommand};

use crate::service::scheduled;

#[derive(Debug, Args)]
pub struct ScheduledArgs {
    #[command(subcommand)]
    pub command: ScheduledCommand,
}

#[derive(Debug, Subcommand)]
pub enum ScheduledCommand {
    /// List the scheduled messages, and those that did not leave
    List(ListArgs),
    /// Change the text or the time of a scheduled message
    Edit(EditArgs),
    /// Cancel a scheduled message, or take one that did not leave off the list
    Cancel(IdArgs),
    /// Send a scheduled message now
    Send(IdArgs),
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// Include the messages that were sent or cancelled in the last 30 days
    #[arg(long)]
    pub all: bool,
}

#[derive(Debug, Args)]
#[command(group(clap::ArgGroup::new("change").required(true).multiple(true).args(["message", "at"])))]
pub struct EditArgs {
    /// Scheduled message ID (from `void scheduled list`)
    pub id: String,
    /// New text
    #[arg(long)]
    pub message: Option<String>,
    /// New time, local ("14:00", "tomorrow 9:00", "2026-12-24 09:00")
    #[arg(long, value_parser = crate::commands::time_args::instant_arg)]
    pub at: Option<String>,
}

#[derive(Debug, Args)]
pub struct IdArgs {
    /// Scheduled message ID (from `void scheduled list`)
    pub id: String,
}

pub async fn run(args: &ScheduledArgs) -> anyhow::Result<()> {
    let db = crate::context::open_db_writable()?;
    let cfg = crate::context::config();
    let store = crate::context::store_path();
    let (value, done) = match &args.command {
        ScheduledCommand::List(a) => (scheduled::list(&db, cfg, &store, a.all).await?, None),
        ScheduledCommand::Edit(a) => {
            let at = a.at.as_deref();
            let at = at.map(crate::commands::slack::parse_schedule_time);
            let text = a.message.as_deref();
            let edited = scheduled::edit(&db, cfg, &store, &a.id, text, at.transpose()?).await?;
            (edited, Some("changed"))
        }
        ScheduledCommand::Cancel(a) => (
            scheduled::cancel(&db, cfg, &store, &a.id).await?,
            Some("cancelled"),
        ),
        ScheduledCommand::Send(a) => (
            scheduled::send(&db, cfg, &store, &a.id).await?,
            Some("sent"),
        ),
    };
    if let Some(done) = done.filter(|_| value["error"].is_null()) {
        let id = value["data"]["id"].as_str().unwrap_or_default();
        eprintln!("Scheduled message {done} (id: {id})");
    }
    crate::output::emit_envelope(&value)
}
