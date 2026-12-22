//! Calendar event rows and connector-wide deletes.

use rusqlite::{params, Connection};
use tracing::debug;

use super::row;
use crate::error::DbError;
use crate::models::CalendarEvent;

pub(super) fn upsert(conn: &Connection, event: &CalendarEvent) -> Result<(), DbError> {
    debug!(event_id = %event.id, "upserting event");
    conn.execute(
        "INSERT INTO events (id, connection_id, connector, external_id, title, description, location, start_at, end_at, all_day, attendees, status, calendar_name, meet_link, metadata)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
         ON CONFLICT(connection_id, external_id) DO UPDATE SET
            title = excluded.title,
            connector = excluded.connector,
            description = excluded.description,
            location = excluded.location,
            start_at = excluded.start_at,
            end_at = excluded.end_at,
            all_day = excluded.all_day,
            attendees = excluded.attendees,
            status = excluded.status,
            calendar_name = excluded.calendar_name,
            meet_link = excluded.meet_link,
            metadata = excluded.metadata",
        params![
            event.id,
            event.connection_id,
            event.connector,
            event.external_id,
            event.title,
            event.description,
            event.location,
            event.start_at,
            event.end_at,
            event.all_day as i32,
            event.attendees.as_ref().map(|v| v.to_string()),
            event.status,
            event.calendar_name,
            event.meet_link,
            event.metadata.as_ref().map(|v| v.to_string()),
        ],
    )?;
    Ok(())
}

pub(super) fn delete(
    conn: &Connection,
    connection_id: &str,
    external_id: &str,
) -> Result<bool, DbError> {
    debug!(connection_id, external_id, "deleting event");
    let deleted = conn.execute(
        "DELETE FROM events WHERE connection_id = ?1 AND external_id = ?2",
        params![connection_id, external_id],
    )?;
    Ok(deleted > 0)
}

/// Delete all data for a connector type. Returns (messages, conversations, events, sync_states).
pub(super) fn clear_connector_data(
    conn: &Connection,
    connector_type: &str,
) -> Result<(usize, usize, usize, usize), DbError> {
    let connection_ids: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT connection_id FROM conversations WHERE connector = ?1
             UNION SELECT DISTINCT connection_id FROM messages WHERE connector = ?1
             UNION SELECT DISTINCT connection_id FROM events WHERE connector = ?1",
        )?;
        let rows = stmt.query_map(params![connector_type], |row| row.get(0))?;
        rows.collect::<Result<_, _>>()?
    };

    let msgs = conn.execute(
        "DELETE FROM messages WHERE connector = ?1",
        params![connector_type],
    )?;
    let convs = conn.execute(
        "DELETE FROM conversations WHERE connector = ?1",
        params![connector_type],
    )?;
    let evts = conn.execute(
        "DELETE FROM events WHERE connector = ?1",
        params![connector_type],
    )?;

    let mut sync_deleted = 0usize;
    for aid in &connection_ids {
        sync_deleted += conn.execute(
            "DELETE FROM sync_state WHERE connection_id = ?1",
            params![aid],
        )?;
    }

    Ok((msgs, convs, evts, sync_deleted))
}

pub(super) fn list(
    conn: &Connection,
    from: Option<i64>,
    to: Option<i64>,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
    limit: i64,
) -> Result<Vec<CalendarEvent>, DbError> {
    Ok(list_page(
        conn,
        from,
        to,
        connection_filter,
        connector_filter,
        limit,
        0,
    )?
    .0)
}

/// One page of the events overlapping `[from, to)`, and how many there are
/// in all.
pub(super) fn list_page(
    conn: &Connection,
    from: Option<i64>,
    to: Option<i64>,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<(Vec<CalendarEvent>, i64), DbError> {
    let mut f = super::filter::Filter::new();
    // Half-open overlap with [from, to): an event ending exactly at `from`
    // (a 23:00-00:00 meeting seen from the next day) or starting exactly at
    // `to` belongs to the neighbouring range, not this one. A zero-length
    // event (end <= start) counts as one second where it starts.
    f.bind_opt(" AND MAX(end_at, start_at + 1) > ?", from)
        .bind_opt(" AND start_at < ?", to)
        .connection(conn, "connection_id", connection_filter)?
        .bind_opt(" AND connector = ?", connector_filter.map(str::to_owned));
    let total: i64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM events WHERE 1=1{}", f.sql()),
        f.params().as_slice(),
        |row| row.get(0),
    )?;
    let (tail, params) = f.page("start_at ASC", &limit, &offset);
    let sql = format!(
        "SELECT id, connection_id, connector, external_id, title, description, location, start_at, end_at, all_day, attendees, status, calendar_name, meet_link, metadata FROM events WHERE 1=1{}{tail}",
        f.sql()
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params.as_slice(), row::row_to_event)?;
    let events = rows.collect::<Result<Vec<_>, _>>()?;
    Ok((events, total))
}
