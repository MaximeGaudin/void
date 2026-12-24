use super::args::{
    AvailabilityArgs, CreateEventArgs, DeleteEventArgs, RespondEventArgs, SearchEventArgs,
    UpdateEventArgs,
};
use super::parsing::normalize_datetime;
use crate::commands::connector_factory::build_calendar_connector;
use crate::commands::time_args;
use crate::output::emit;

pub(super) async fn run_create(args: &CreateEventArgs) -> anyhow::Result<()> {
    // Google e-mails the attendees an invitation carrying the description:
    // an outbound message, guarded like `void send`.
    if !args.attendees.is_empty() {
        crate::service::guard::check_outbound_lists(
            crate::context::config(),
            "calendar create",
            &[crate::output::join_list(&args.attendees).as_deref()],
        )?;
    }
    let (connector, _cfg) = build_calendar_connector(args.connection.as_deref())?;
    let db = crate::context::open_db()?;

    let start = normalize_datetime(&args.start, "--start")?;
    let end = match &args.end {
        Some(e) => normalize_datetime(e, "--end")?,
        None => {
            let dt = chrono::DateTime::parse_from_rfc3339(&start).map_err(|e| {
                anyhow::anyhow!("internal error: normalized start time is not valid RFC 3339: {e}")
            })?;
            (dt + chrono::Duration::minutes(30)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        }
    };

    let attendees = crate::output::join_list(&args.attendees);
    let params = void_calendar::connector::CreateEventParams {
        title: &args.title,
        description: args.description.as_deref(),
        start: &start,
        end: &end,
        meet: args.meet,
        attendees: attendees.as_deref(),
        visibility: args.visibility.as_deref(),
        transparency: args.transparency.as_deref(),
    };
    let event = connector.create_event(&params, &db).await?;
    crate::service::journal::object(&event.id);

    emit([event])
}

pub(super) async fn run_search(args: &SearchEventArgs) -> anyhow::Result<()> {
    let (connector, _cfg) = build_calendar_connector(args.connection.as_deref())?;
    let db = crate::context::open_db()?;

    // Whole local days: `--to` is inclusive.
    let time_min = args
        .from
        .as_deref()
        .map(|d| time_args::range_start(d, "--from").and_then(time_args::ts_to_local_rfc3339))
        .transpose()?;
    let time_max = args
        .to
        .as_deref()
        .map(|d| time_args::range_end(d, "--to").and_then(time_args::ts_to_local_rfc3339))
        .transpose()?;

    let (events, errors) = connector
        .search_events(&args.query, time_min.as_deref(), time_max.as_deref(), &db)
        .await?;
    for error in errors {
        eprintln!("Warning: calendar not searched: {error}");
    }

    emit(events)
}

pub(super) async fn run_calendars() -> anyhow::Result<()> {
    let (connector, _cfg) = build_calendar_connector(None)?;
    let calendars = connector.list_calendars().await?;

    let items: Vec<serde_json::Value> = calendars
        .iter()
        .map(|c| {
            serde_json::json!({
                "id": c.id,
                "summary": c.summary,
                "primary": c.primary.unwrap_or(false),
            })
        })
        .collect();
    emit(items)
}

pub(super) async fn run_update(args: &UpdateEventArgs) -> anyhow::Result<()> {
    // The update notifies every existing guest (`sendUpdates=all`), whose
    // addresses are not known here: no recipient can pass an allow-list.
    crate::service::guard::check_unknown_recipients(crate::context::config(), "calendar update")?;
    let (connector, _cfg) = build_calendar_connector(args.connection.as_deref())?;
    let db = crate::context::open_db()?;

    let start = args
        .start
        .as_deref()
        .map(|s| normalize_datetime(s, "--start"))
        .transpose()?;
    let end = args
        .end
        .as_deref()
        .map(|s| normalize_datetime(s, "--end"))
        .transpose()?;

    let params = void_calendar::connector::UpdateEventParams {
        event_id: &args.event_id,
        title: args.title.as_deref(),
        description: args.description.as_deref(),
        start: start.as_deref(),
        end: end.as_deref(),
        send_updates: Some("all"),
        visibility: args.visibility.as_deref(),
        transparency: args.transparency.as_deref(),
    };
    let event = connector.update_event(&params, &db).await?;

    eprintln!("Event updated.");
    emit([event])
}

pub(super) async fn run_respond(args: &RespondEventArgs) -> anyhow::Result<()> {
    // Google mails the response, with its comment, to every guest.
    if args.comment.is_some() {
        crate::service::guard::check_unknown_recipients(
            crate::context::config(),
            "calendar respond",
        )?;
    }
    let (connector, _cfg) = build_calendar_connector(args.connection.as_deref())?;
    let db = crate::context::open_db()?;

    let event = connector
        .respond_to_event(
            &args.event_id,
            args.email.as_deref(),
            args.status.as_str(),
            args.comment.as_deref(),
            &db,
        )
        .await?;

    eprintln!(
        "Responded \"{}\" to event \"{}\".",
        args.status.as_str(),
        event.title
    );
    emit([event])
}

pub(super) async fn run_delete(args: &DeleteEventArgs) -> anyhow::Result<()> {
    // Google mails a cancellation to every guest, as for an update.
    crate::service::guard::check_unknown_recipients(crate::context::config(), "calendar delete")?;
    let (connector, _cfg) = build_calendar_connector(args.connection.as_deref())?;

    connector.delete_event(&args.event_id, Some("all")).await?;

    eprintln!("Event {} deleted.", args.event_id);
    emit(serde_json::json!({ "id": args.event_id, "deleted": true }))
}

pub(super) async fn run_availability(args: &AvailabilityArgs) -> anyhow::Result<()> {
    let (connector, _cfg) = build_calendar_connector(args.connection.as_deref())?;

    let emails: Vec<String> = args
        .attendees
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    if emails.is_empty() {
        anyhow::bail!("At least one attendee email is required.");
    }

    let time_min = normalize_datetime(&args.from, "--from")?;
    let time_max = normalize_datetime(&args.to, "--to")?;

    let resp = connector
        .check_availability(&time_min, &time_max, &emails)
        .await?;

    let mut data = serde_json::Map::new();
    for (email, cal) in &resp.calendars {
        if !cal.errors.is_empty() {
            let reasons: Vec<&str> = cal
                .errors
                .iter()
                .filter_map(|e| e.reason.as_deref())
                .collect();
            data.insert(
                email.clone(),
                serde_json::json!({ "error": reasons.join(", ") }),
            );
        } else {
            data.insert(email.clone(), serde_json::json!({ "busy": cal.busy }));
        }
    }
    emit(data)
}
