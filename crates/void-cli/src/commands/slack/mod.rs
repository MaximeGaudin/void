//! Slack CLI helpers (react, edit, schedule, open DM/group).

mod args;
mod saved;

pub use args::*;

use chrono::Local;
use void_core::config::VoidConfig;
use void_core::connector::Connector;

use crate::commands::connector_factory::build_slack_connector;

pub async fn run(args: &SlackArgs) -> anyhow::Result<()> {
    match &args.command {
        SlackCommand::React(a) => run_react(a).await,
        SlackCommand::Edit(a) => run_edit(a).await,
        SlackCommand::Schedule(a) => run_schedule(a).await,
        SlackCommand::Open(a) => run_open(a).await,
        SlackCommand::Forward(a) => run_forward(a).await,
        SlackCommand::Saved(a) => saved::run(a),
        SlackCommand::Download(a) => run_download(a).await,
    }
}

async fn run_download(args: &DownloadArgs) -> anyhow::Result<()> {
    let cfg = load_config();
    let db = crate::context::open_db()?;

    let msg = super::resolve::resolve_message(&db, &args.message_id)?;

    if msg.connector != "slack" {
        anyhow::bail!(
            "Message {} is from connector '{}', not slack.",
            args.message_id,
            msg.connector
        );
    }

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

    let connector = build_slack_connector(args.connection.as_deref(), cfg)?;

    if let Some(index) = args.file_index {
        let file = files.get(index).ok_or_else(|| {
            anyhow::anyhow!(
                "No file at index {index} (message has {} file(s)).",
                files.len()
            )
        })?;
        let data = connector.download_file(file).await?;
        crate::commands::write_download(&args.out, &data)?;
        return crate::output::emit_download(&args.out, data.len());
    }

    if files.len() == 1 {
        let data = connector.download_file(&files[0]).await?;
        crate::commands::write_download(&args.out, &data)?;
        return crate::output::emit_download(&args.out, data.len());
    }

    std::fs::create_dir_all(&args.out)?;
    let mut saved = Vec::new();
    for (i, file) in files.iter().enumerate() {
        let name = file.get("name").and_then(|v| v.as_str()).unwrap_or("file");
        let dest = crate::commands::numbered_download_path(&args.out, i, name)?;
        match connector.download_file(file).await {
            Ok(data) => {
                crate::commands::write_download(dest.to_string_lossy().as_ref(), &data)?;
                eprintln!("Saved to {} ({} bytes).", dest.display(), data.len());
                saved.push(serde_json::json!({ "path": dest, "bytes": data.len() }));
            }
            Err(e) => {
                eprintln!("Skipping file {i} ({name}): {e}");
                saved.push(serde_json::json!({ "index": i, "name": name, "error": e.to_string() }));
            }
        }
    }
    crate::output::emit(saved)
}

async fn run_react(args: &ReactArgs) -> anyhow::Result<()> {
    let cfg = load_config();
    let db = crate::context::open_db()?;

    let msg = super::resolve::resolve_message(&db, &args.message_id)?;

    if msg.connector != "slack" {
        anyhow::bail!(
            "Message {} is from connector '{}', not slack.",
            args.message_id,
            msg.connector
        );
    }

    let conv = db
        .get_conversation(&msg.conversation_id)?
        .ok_or_else(|| anyhow::anyhow!("Conversation not found: {}", msg.conversation_id))?;

    let connector = build_slack_connector(args.connection.as_deref(), cfg)?;
    connector
        .react(&conv.external_id, &msg.external_id, &args.emoji)
        .await?;

    eprintln!("Reacted with :{}: to message.", args.emoji);
    crate::output::emit(serde_json::json!({ "message_id": msg.id, "emoji": args.emoji }))
}

async fn run_edit(args: &EditArgs) -> anyhow::Result<()> {
    let cfg = load_config();
    let db = crate::context::open_db()?;

    let ts = crate::service::writes::edit(
        &db,
        cfg,
        crate::service::writes::EditParams {
            message_id: &args.message_id,
            message: &args.message,
            connection: args.connection.as_deref(),
        },
    )
    .await?;

    eprintln!("Message updated (ts: {ts}).");
    crate::output::emit(serde_json::json!({ "message_id": args.message_id, "ts": ts }))
}

async fn run_schedule(args: &ScheduleArgs) -> anyhow::Result<()> {
    crate::service::guard::check_outbound_lists(
        load_config(),
        "slack schedule",
        &[Some(&args.channel)],
    )?;
    let post_at = parse_schedule_time(&args.at)?;

    let cfg = load_config();
    let connector = build_slack_connector(args.connection.as_deref(), cfg)?;

    let scheduled_id = connector
        .schedule_message(
            &args.channel,
            &args.message,
            post_at,
            args.thread.as_deref(),
        )
        .await?;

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

    let user_ids: Vec<&str> = args.users.split(',').map(|s| s.trim()).collect();
    if user_ids.is_empty() {
        anyhow::bail!("Provide at least one user ID with --users");
    }

    let channel_id = connector.open_conversation(&user_ids).await?;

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

async fn run_forward(args: &ForwardArgs) -> anyhow::Result<()> {
    let cfg = load_config();
    crate::service::guard::check_outbound_lists(cfg, "slack forward", &[Some(&args.to)])?;
    let db = crate::context::open_db()?;

    let msg = super::resolve::resolve_message(&db, &args.message_id)?;

    super::resolve::check_forward_connector(&args.message_id, &msg.connector, "slack")?;

    let conv = db
        .get_conversation(&msg.conversation_id)?
        .ok_or_else(|| anyhow::anyhow!("Conversation not found: {}", msg.conversation_id))?;

    let conn_id =
        super::resolve::resolve_forward_connection(args.connection.as_deref(), &msg.connection_id);
    let connector = build_slack_connector(Some(conn_id), cfg)?;

    let fwd_id = connector
        .forward(
            &msg.external_id,
            &conv.external_id,
            &args.to,
            void_core::connector::ForwardOptions::with_comment(args.comment.as_deref()),
        )
        .await?;

    eprintln!("Message forwarded (id: {fwd_id})");
    crate::output::emit(crate::output::outbound_data(&fwd_id, None))
}

fn load_config() -> &'static VoidConfig {
    crate::context::void_config()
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
