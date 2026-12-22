use void_core::models::CalendarEvent;

use crate::api::GoogleCalendarEvent;

/// Turn a void event id (`{connection_id}-{google_id}`, as printed by
/// `void calendar`) into the Google event id. Bare Google ids pass through.
pub(crate) fn external_event_id<'a>(connection_id: &str, event_id: &'a str) -> &'a str {
    event_id
        .strip_prefix(connection_id)
        .and_then(|rest| rest.strip_prefix('-'))
        .filter(|rest| !rest.is_empty())
        .unwrap_or(event_id)
}

pub(crate) fn map_event(
    event: &GoogleCalendarEvent,
    connection_id: &str,
    calendar_name: &str,
) -> Option<CalendarEvent> {
    map_event_in(event, connection_id, calendar_name, &chrono::Local)
}

/// [`map_event`] with all-day dates resolved in `tz` (the local zone in
/// production; fixed offsets in tests).
pub(crate) fn map_event_in<Tz: chrono::TimeZone>(
    event: &GoogleCalendarEvent,
    connection_id: &str,
    calendar_name: &str,
    tz: &Tz,
) -> Option<CalendarEvent> {
    let id = event.id.as_ref()?;

    let start = event.start.as_ref();
    let end = event.end.as_ref();
    let all_day_start = start
        .filter(|s| s.date_time.is_none())
        .and_then(|s| s.date.as_deref());
    let (start_at, end_at, all_day) = if let Some(day) = all_day_start {
        let (s, e) = all_day_bounds(day, end.and_then(|e| e.date.as_deref()), tz);
        (s, e, true)
    } else {
        let start_at = start
            .and_then(|s| s.date_time.as_deref())
            .map(parse_rfc3339)
            .unwrap_or(0);
        let end_at = end
            .and_then(|e| {
                e.date_time
                    .as_deref()
                    .map(parse_rfc3339)
                    .or_else(|| e.date.as_deref().map(parse_date))
            })
            .unwrap_or(start_at);
        (start_at, end_at, false)
    };

    let meet_link = event
        .conference_data
        .as_ref()
        .and_then(|cd| cd.entry_points.as_ref())
        .and_then(|eps| {
            eps.iter().find_map(|ep| {
                if ep.entry_point_type.as_deref() == Some("video") {
                    ep.uri.clone()
                } else {
                    None
                }
            })
        });

    let attendees = event.attendees.as_ref().map(|atts| {
        serde_json::json!(atts
            .iter()
            .filter_map(|a| a.email.clone())
            .collect::<Vec<_>>())
    });

    let mut extra = serde_json::Map::new();
    if let Some(v) = &event.visibility {
        extra.insert("visibility".into(), v.clone().into());
    }
    if let Some(t) = &event.transparency {
        extra.insert("transparency".into(), t.clone().into());
    }
    let metadata = (!extra.is_empty()).then_some(serde_json::Value::Object(extra));

    Some(CalendarEvent {
        id: format!("{connection_id}-{id}"),
        connection_id: connection_id.to_string(),
        connector: "calendar".into(),
        external_id: id.clone(),
        title: event.summary.clone().unwrap_or_else(|| "(no title)".into()),
        description: event.description.clone(),
        location: event.location.clone(),
        start_at,
        end_at,
        all_day,
        attendees,
        status: event.status.clone(),
        calendar_name: Some(calendar_name.to_string()),
        meet_link,
        metadata,
    })
}

pub(crate) fn parse_rfc3339(s: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.timestamp())
        .unwrap_or(0)
}

/// Stored bounds of an all-day event: Google's `start.date` (inclusive) and
/// `end.date` (exclusive) in the user's time zone, pulled one second inside.
///
/// Day queries (`void calendar --day`, `week`) compare inclusively against
/// local midnights: `end_at >= day_start AND start_at <= day_end`. Stored at
/// UTC midnight, a 11 June birthday showed on 12 June in Paris and on
/// 10 June in New York; stored at exact local midnights it would still touch
/// the neighbouring days through the inclusive bounds. One second inside the
/// local day matches exactly the days the event covers.
pub(crate) fn all_day_bounds<Tz: chrono::TimeZone>(
    start: &str,
    end: Option<&str>,
    tz: &Tz,
) -> (i64, i64) {
    let Some(start_date) = chrono::NaiveDate::parse_from_str(start, "%Y-%m-%d").ok() else {
        return (0, 0);
    };
    let end_date = end
        .and_then(|e| chrono::NaiveDate::parse_from_str(e, "%Y-%m-%d").ok())
        .filter(|e| *e > start_date)
        .unwrap_or(start_date + chrono::Duration::days(1));
    let midnight = |d: chrono::NaiveDate| {
        let naive = d.and_hms_opt(0, 0, 0).expect("midnight is a valid time");
        naive
            .and_local_timezone(tz.clone())
            .earliest()
            .map(|dt| dt.timestamp())
            // Midnight skipped by a DST jump: fall back to UTC midnight.
            .unwrap_or_else(|| naive.and_utc().timestamp())
    };
    (midnight(start_date) + 1, midnight(end_date) - 1)
}

pub(crate) fn parse_date(s: &str) -> i64 {
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|dt| dt.and_utc().timestamp())
        .unwrap_or(0)
}
