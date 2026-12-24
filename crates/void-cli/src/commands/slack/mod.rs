//! Slack CLI helpers (react, edit, schedule, open DM/group).

mod args;
mod emoji;
mod saved;

pub use args::*;

use chrono::Local;
use void_core::config::VoidConfig;

use crate::commands::connector_factory::{build_slack_connector, no_connection_named};

pub async fn run(args: &SlackArgs) -> anyhow::Result<()> {
    match &args.command {
        SlackCommand::React(a) => run_react(a).await,
        SlackCommand::Edit(a) => run_edit(a).await,
        SlackCommand::Schedule(a) => run_schedule(a).await,
        SlackCommand::Open(a) => run_open(a).await,
        SlackCommand::Forward(a) => run_forward(a).await,
        SlackCommand::Saved(a) => saved::run(a),
        SlackCommand::Emoji(a) => emoji::run(a),
        SlackCommand::Download(a) => run_download(a).await,
    }
}

/// `void slack download`: hidden alias of `void download`.
async fn run_download(args: &DownloadArgs) -> anyhow::Result<()> {
    crate::commands::download::run_for("slack", &args.generic()).await
}

impl DownloadArgs {
    /// The `void download` command this hidden alias stands for.
    pub fn generic(&self) -> crate::commands::download::DownloadArgs {
        crate::commands::download::DownloadArgs {
            message_id: self.message_id.clone(),
            out: self.out.clone(),
            index: self.file_index,
            connection: self.connection.clone(),
            convert: None,
        }
    }
}

/// Download the file(s) of a Slack message: the one at `index`, the only
/// one, or all of them into the directory `out`.
pub(crate) async fn download(
    msg: &void_core::models::Message,
    out: &str,
    index: Option<usize>,
    connection: Option<&str>,
) -> anyhow::Result<()> {
    let files: Vec<serde_json::Value> = msg
        .metadata
        .as_ref()
        .and_then(|m| m.get("files"))
        .and_then(|f| f.as_array())
        .cloned()
        .unwrap_or_default();

    if files.is_empty() {
        anyhow::bail!("Message has no file attachments.");
    }

    let connection = connection.unwrap_or(&msg.connection_id);
    let connector = build_slack_connector(Some(connection), load_config())?;

    let chosen = match index {
        Some(index) => Some(files.get(index).ok_or_else(|| {
            anyhow::anyhow!(
                "No file at index {index} (message has {} file(s)).",
                files.len()
            )
        })?),
        None if files.len() == 1 => files.first(),
        None => None,
    };
    if let Some(file) = chosen {
        let data = connector.download_file(file).await?;
        crate::commands::write_download(out, &data)?;
        return crate::output::emit_download(out, data.len());
    }

    let mut downloaded = Vec::new();
    for file in &files {
        let name = file.get("name").and_then(|v| v.as_str()).unwrap_or("file");
        downloaded.push((name.to_string(), connector.download_file(file).await));
    }
    super::download::save_numbered(out, downloaded)
}

/// The former spellings only take Slack messages.
fn ensure_slack_message(db: &void_core::db::Database, message_id: &str) -> anyhow::Result<()> {
    let msg = super::resolve::resolve_message(db, message_id)?;
    if msg.connector != "slack" {
        crate::service::journal::message(0, &msg);
        anyhow::bail!(
            "Message {message_id} is from connector '{}', not slack.",
            msg.connector
        );
    }
    Ok(())
}

/// `void slack react`: `void react` with an explicit workspace.
async fn run_react(args: &ReactArgs) -> anyhow::Result<()> {
    let db = crate::context::open_db()?;
    ensure_slack_message(&db, &args.message_id)?;
    let params = crate::service::writes::ReactParams {
        message_id: &args.message_id,
        emoji: Some(&args.emoji),
        remove: false,
        connection: args.connection.as_deref(),
    };
    let reacted =
        crate::service::writes::react(&db, load_config(), &crate::context::store_path(), params)
            .await?;

    eprintln!("Reacted with :{}: to message.", args.emoji);
    crate::output::emit(
        serde_json::json!({ "message_id": reacted.message_id, "emoji": args.emoji }),
    )
}

/// `void slack edit`: `void edit` with an explicit workspace.
async fn run_edit(args: &EditArgs) -> anyhow::Result<()> {
    use crate::service::{guard, writes};

    let cfg = load_config();
    guard::ensure_agent_may_send(cfg, &guard::AgentContext::detect(), "slack edit")?;
    let db = crate::context::open_db()?;
    ensure_slack_message(&db, &args.message_id)?;
    let params = writes::EditParams {
        message_id: &args.message_id,
        message: &args.message,
        connection: args.connection.as_deref(),
        action: "slack edit",
    };
    let msg = writes::edit(&db, cfg, &crate::context::store_path(), params).await?;
    let ts = void_slack::connector::ids::message_ts(&msg.external_id);

    eprintln!("Message updated (ts: {ts}).");
    crate::output::emit(serde_json::json!({ "message_id": args.message_id, "ts": ts }))
}

async fn run_schedule(args: &ScheduleArgs) -> anyhow::Result<()> {
    use crate::service::guard::{self, AgentContext, Recipient};

    let cfg = load_config();
    let agent = AgentContext::detect();
    let mut recipients = vec![Recipient::new([&args.channel])];
    args.mentions.check(&agent, void_slack::CONNECTOR_ID)?;
    recipients.extend(args.mentions.mention.iter().map(|id| Recipient::new([id])));
    guard::check_recipients(cfg, &agent, "slack schedule", &recipients)?;
    let outgoing = args
        .mentions
        .render(void_slack::CONNECTOR_ID, &args.message)?;
    crate::service::mentions::warn(&outgoing.warnings);
    let connection = cfg
        .connections
        .iter()
        .find(|c| {
            c.connector_type.as_str() == void_slack::CONNECTOR_ID
                && args.connection.as_deref().is_none_or(|n| c.id == n)
        })
        .ok_or_else(|| match args.connection.as_deref() {
            Some(id) => anyhow::anyhow!(no_connection_named(void_slack::CONNECTOR_ID, id)),
            None => {
                anyhow::anyhow!("No Slack connection found in config. Run `void setup` to add one.")
            }
        })?;
    crate::service::journal::connection(&connection.id);
    let db = crate::context::open_db_writable()?;
    let scheduled = crate::service::writes::schedule_slack(
        &db,
        cfg,
        connection,
        &crate::context::store_path(),
        &args.channel,
        args.thread.as_deref(),
        &outgoing.text,
        &args.mentions,
        &args.at,
    )
    .await?;
    let (scheduled_id, post_at) = (scheduled.id, scheduled.scheduled_at.unwrap_or_default());

    crate::service::journal::object(&scheduled_id);

    let dt = chrono::DateTime::from_timestamp(post_at, 0)
        .map(|utc| utc.with_timezone(&Local))
        .map(|local| local.format("%Y-%m-%d %H:%M %Z").to_string())
        .unwrap_or_else(|| post_at.to_string());

    eprintln!("Message scheduled for {dt} (id: {scheduled_id})");
    crate::output::emit(crate::output::outbound_data(&scheduled_id, Some(post_at)))
}

async fn run_open(args: &OpenArgs) -> anyhow::Result<()> {
    let cfg = load_config();
    let connector = build_slack_connector(args.connection.as_deref(), cfg)?;

    let user_ids: Vec<&str> = args
        .users
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if user_ids.is_empty() {
        anyhow::bail!("Provide at least one user ID with --to");
    }

    let channel_id = connector.open_conversation(&user_ids).await?;
    crate::service::journal::object(&channel_id);

    if user_ids.len() == 1 {
        eprintln!("DM opened: {channel_id}");
    } else {
        eprintln!("Group conversation opened: {channel_id}");
    }
    crate::output::emit(serde_json::json!({ "channel_id": channel_id }))
}

/// Parse `--at` (scheduled send) in local time into a Unix timestamp in the
/// future. Formats: see [`void_core::time::parse_instant`]; a day without a
/// time means 09:00.
pub fn parse_schedule_time(input: &str) -> anyhow::Result<i64> {
    crate::commands::time_args::future_instant(
        input,
        crate::commands::time_args::SCHEDULE_DEFAULT_TIME,
        "--at",
    )
}

/// `void slack forward`: hidden alias of `void forward`.
async fn run_forward(args: &ForwardArgs) -> anyhow::Result<()> {
    crate::commands::forward::run_for("slack", &args.generic()).await
}

impl ForwardArgs {
    /// The `void forward` command this hidden alias stands for.
    pub fn generic(&self) -> crate::commands::forward::ForwardArgs {
        crate::commands::forward::ForwardArgs {
            message_id: self.message_id.clone(),
            to: self.to.clone(),
            comment: self.comment.clone(),
            connection: self.connection.clone(),
            ..Default::default()
        }
    }
}

fn load_config() -> &'static VoidConfig {
    crate::context::config()
}

#[cfg(test)]
mod tests {
    use crate::commands::time_args::{future_instant_at, SCHEDULE_DEFAULT_TIME};
    use chrono::{FixedOffset, TimeZone};

    #[test]
    fn schedule_time_date_only_defaults_to_9am_and_rejects_the_past() {
        let now = FixedOffset::east_opt(3600)
            .unwrap()
            .with_ymd_and_hms(2026, 12, 23, 10, 30, 0)
            .unwrap();
        let nine = FixedOffset::east_opt(3600)
            .unwrap()
            .with_ymd_and_hms(2026, 12, 28, 9, 0, 0)
            .unwrap()
            .timestamp();
        assert_eq!(
            future_instant_at("2026-12-28", &now, SCHEDULE_DEFAULT_TIME, "--at").unwrap(),
            nine
        );
        assert!(future_instant_at("09:00", &now, SCHEDULE_DEFAULT_TIME, "--at").is_err());
        assert!(future_instant_at("1234567890", &now, SCHEDULE_DEFAULT_TIME, "--at").is_err());
        assert!(future_instant_at("not-a-time", &now, SCHEDULE_DEFAULT_TIME, "--at").is_err());
    }
}
