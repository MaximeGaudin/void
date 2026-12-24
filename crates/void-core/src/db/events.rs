//! Calendar event rows and connector-wide deletes.

use rusqlite::{params, Connection};
use tracing::debug;

use super::row;
use super::Database;
use crate::error::DbError;
use crate::models::CalendarEvent;

impl Database {
    pub fn upsert_event(&self, event: &CalendarEvent) -> Result<(), DbError> {
        debug!(event_id = %event.id, "upserting event");
        self.conn()?.execute(
        "INSERT INTO main.events (id, connection_id, connector, external_id, title, description, location, start_at, end_at, all_day, attendees, status, calendar_name, meet_link, metadata)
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

    /// Delete an event of one calendar. Google gives the same id to the copies
    /// of a meeting in several calendars, and they share one row: it stays
    /// when it was last stored for another calendar.
    pub fn delete_event(
        &self,
        connection_id: &str,
        calendar_name: &str,
        external_id: &str,
    ) -> Result<bool, DbError> {
        debug!(connection_id, calendar_name, external_id, "deleting event");
        let deleted = self.conn()?.execute(
            "DELETE FROM main.events WHERE connection_id = ?1 AND external_id = ?3
             AND (calendar_name = ?2 OR calendar_name IS NULL)",
            params![connection_id, calendar_name, external_id],
        )?;
        Ok(deleted > 0)
    }

    /// Delete the events of one calendar, or only those whose external id
    /// starts with `prefix` (the occurrences of a recurring event). Returns the
    /// number deleted.
    pub fn delete_calendar_events(
        &self,
        connection_id: &str,
        calendar_name: &str,
        prefix: &str,
    ) -> Result<usize, DbError> {
        Ok(self.conn()?.execute(
            "DELETE FROM main.events WHERE connection_id = ?1 AND calendar_name = ?2
             AND substr(external_id, 1, length(?3)) = ?3",
            params![connection_id, calendar_name, prefix],
        )?)
    }

    /// Delete all data (messages, conversations, events, snoozes, sync_state)
    /// for a connector type, in one transaction. `configured` are the ids of
    /// its connections in the config: one may have cursors and nothing else.
    /// Returns how many rows were deleted from (messages, conversations,
    /// events, sync_states).
    pub fn clear_connector_data(
        &self,
        connector_type: &str,
        configured: &[&str],
    ) -> Result<(usize, usize, usize, usize), DbError> {
        super::in_immediate_tx(&*self.conn()?, |conn| {
            let mut connection_ids: std::collections::BTreeSet<String> = {
                let mut stmt = conn.prepare(
                    "SELECT DISTINCT connection_id FROM conversations WHERE connector = ?1
             UNION SELECT DISTINCT connection_id FROM messages WHERE connector = ?1
             UNION SELECT DISTINCT connection_id FROM events WHERE connector = ?1",
                )?;
                let rows = stmt.query_map(params![connector_type], |row| row.get(0))?;
                rows.collect::<Result<_, _>>()?
            };

            connection_ids.extend(configured.iter().map(|id| id.to_string()));

            conn.execute(
                "DELETE FROM snoozes WHERE connector = ?1",
                params![connector_type],
            )?;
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
                conn.execute(
                    "DELETE FROM remote_changes WHERE connection_id = ?1",
                    params![aid],
                )?;
                sync_deleted += delete_sync_state(conn, aid)?;
                super::changes::log_reset(conn, Some(aid))?;
            }

            Ok((msgs, convs, evts, sync_deleted))
        })
    }

    pub fn list_events(
        &self,
        from: Option<i64>,
        to: Option<i64>,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        limit: i64,
    ) -> Result<Vec<CalendarEvent>, DbError> {
        Ok(self
            .list_events_paginated(from, to, connection_filter, connector_filter, limit, 0)?
            .0)
    }

    /// One page of the events overlapping `[from, to)`, and the total number of
    /// matching events, so a caller can tell the list was cut.
    pub fn list_events_paginated(
        &self,
        from: Option<i64>,
        to: Option<i64>,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<CalendarEvent>, i64), DbError> {
        let conn = self.conn()?;
        let mut f = super::filter::Filter::new(); // Half-open overlap with [from, to): an event ending exactly at `from`
                                                  // (a 23:00-00:00 meeting seen from the next day) or starting exactly at
                                                  // `to` belongs to the neighbouring range, not this one. A zero-length
                                                  // event (end <= start) counts as one second where it starts.
        f.bind_opt(" AND MAX(end_at, start_at + 1) > ?", from)
            .bind_opt(" AND start_at < ?", to)
            .connection(&conn, "connection_id", connection_filter)?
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

    /// Number of calendar events, without loading them.
    pub fn count_events(&self) -> Result<i64, DbError> {
        Ok(self
            .conn()?
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))?)
    }

    /// Delete all data of one connection (messages, conversations, events,
    /// snoozes, remote_changes, scheduled_messages, sync_state), in one transaction. Used when a connection is
    /// removed from the config. Returns the number of deleted rows.
    pub fn clear_connection_data(&self, connection_id: &str) -> Result<usize, DbError> {
        super::in_immediate_tx(&*self.conn()?, |conn| {
            let mut deleted = 0;
            for table in [
                "messages",
                "snoozes",
                "remote_changes",
                "scheduled_messages",
                "conversations",
                "events",
            ] {
                deleted += conn.execute(
                    &format!("DELETE FROM {table} WHERE connection_id = ?1"),
                    params![connection_id],
                )?;
            }
            deleted += delete_sync_state(conn, connection_id)?;
            super::changes::log_reset(conn, Some(connection_id))?;
            Ok(deleted)
        })
    }
}

/// Forget what a connection remembers, `<connection>/avatar`,
/// `<connection>/jid-alias`... included.
fn delete_sync_state(conn: &Connection, connection_id: &str) -> Result<usize, DbError> {
    Ok(conn.execute(
        "DELETE FROM sync_state WHERE connection_id = ?1
            OR substr(connection_id, 1, length(?1) + 1) = ?1 || '/'",
        params![connection_id],
    )?)
}
