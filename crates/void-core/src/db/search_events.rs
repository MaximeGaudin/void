//! Full-text search over the calendar events, with the query language of the
//! messages.

use rusqlite::Connection;
use serde_json::Value;

use super::filter::Filter;
use super::row;
use super::search::{matching, read_page, Index, SearchFilter, SearchSort};
use super::search_index;
use super::search_text::{self, Query, Scope};
use crate::error::DbError;
use crate::models::CalendarEvent;

/// The words of the people invited: their names, and the first part of their
/// addresses. With its domain, `gmail` would find most meetings.
pub(super) fn people(attendees: &Value) -> String {
    let mut said = Vec::new();
    for person in attendees.as_array().into_iter().flatten() {
        let name = ["name", "displayName", "display_name"]
            .iter()
            .find_map(|key| person.get(key)?.as_str());
        said.extend(name.map(str::to_string));
        if let Some(address) = person.as_str().or_else(|| person.get("email")?.as_str()) {
            said.push(address.split('@').next().unwrap_or_default().to_string());
        }
    }
    search_index::indexed(&said.join("\n"))
}

/// The columns of the index: the words of `e`, a row of `events`.
fn columns(e: &str) -> String {
    format!(
        "void_words({e}.title), void_words({e}.description), void_words({e}.location),
         void_people({e}.attendees), void_words({e}.attendees), void_words({e}.calendar_name)"
    )
}

const INSERT: &str = "INSERT INTO search_events_index(
    rowid, title, description, location, people, address, calendar)";

/// Weight of each column in the score.
const WEIGHTS: &str = "3.0, 1.0, 1.0, 1.5, 1.0, 0.1";

const EVENTS: Index = Index {
    table: "search_events_index",
    weights: WEIGHTS,
    rows: "events",
    alias: "e",
    date: "e.start_at",
    scored: Scope::Event,
    all: None,
};

/// Create the index, fill it, and keep it in step with the events.
pub(super) fn create(conn: &Connection) -> Result<(), DbError> {
    conn.execute_batch(&format!(
        "
        CREATE VIRTUAL TABLE search_events_index USING fts5(
            title, description, location, people, address, calendar,
            content='', contentless_delete=1, tokenize='ascii'
        );
        {INSERT} SELECT e.rowid, {all} FROM events e;

        CREATE TRIGGER search_event_insert AFTER INSERT ON events BEGIN
            {INSERT} SELECT new.rowid, {new};
        END;
        CREATE TRIGGER search_event_delete AFTER DELETE ON events BEGIN
            DELETE FROM search_events_index WHERE rowid = old.rowid;
        END;
        CREATE TRIGGER search_event_update AFTER UPDATE ON events
        WHEN new.title IS NOT old.title
            OR new.description IS NOT old.description
            OR new.location IS NOT old.location
            OR new.attendees IS NOT old.attendees
            OR new.calendar_name IS NOT old.calendar_name
        BEGIN
            DELETE FROM search_events_index WHERE rowid = old.rowid;
            {INSERT} SELECT new.rowid, {new};
        END;
        ",
        all = columns("e"),
        new = columns("new"),
    ))?;
    Ok(())
}

/// Whether a condition only means something for a message.
fn is_about_messages(filter: &SearchFilter) -> bool {
    filter.from.is_some()
        || filter.from_me
        || filter.to.is_some()
        || filter.conversation_id.is_some()
        || !filter.has.is_empty()
        || filter.file_name.is_some()
        || filter.archived.is_some()
        || filter.kind.is_some()
}

/// One page of the events that answer the query, and how many there are.
/// Without words to find there is none: `void calendar` lists them.
///
/// By relevance, the words as typed come first, then the score, doubled for an
/// event of today and less and less for one far from it, past or to come.
pub(super) fn search(
    conn: &Connection,
    query: &Query,
    filter: &SearchFilter,
    sort: SearchSort,
    limit: i64,
    offset: i64,
) -> Result<(Vec<CalendarEvent>, i64), DbError> {
    if query.terms.is_empty() || is_about_messages(filter) {
        return Ok((Vec::new(), 0));
    }
    let mut f = Filter::new();
    if !query.excluded.is_empty() {
        f.bind(
            " AND e.rowid NOT IN (SELECT rowid FROM search_events_index
                                  WHERE search_events_index MATCH ?)",
            search_text::any_of(&query.excluded, Scope::EventTyped),
        );
    }
    f.connection(conn, "e.connection_id", filter.connection)?
        .bind_opt(" AND e.connector = ?", filter.connector.map(str::to_owned))
        // Any part of the event is in the period, as in `void calendar`.
        .bind_opt(" AND MAX(e.end_at, e.start_at + 1) > ?", filter.since)
        .bind_opt(" AND e.start_at <= ?", filter.until);
    let fts = matching(&mut f, query, &EVENTS, sort == SearchSort::Relevance);
    let typed = f.param(search_text::fts5_query(&query.terms, Scope::EventTyped));
    let from = format!(
        "WITH {fts}, typed(rid) AS MATERIALIZED (
            SELECT rowid FROM search_events_index WHERE search_events_index MATCH {typed}
         ) SELECT {{}} FROM fts"
    );
    let order = match sort {
        SearchSort::Relevance => {
            "missing, rid NOT IN (SELECT rid FROM typed),
             score * (1.0 + 1.0 / (1.0 + ABS((unixepoch() - at) / 86400) / 30.0)),
             at DESC, rid DESC"
        }
        SearchSort::Date => "at DESC, rid DESC",
        SearchSort::Oldest => "at, rid",
    };
    let (page, total) = read_page(conn, &f, &from, order, limit, offset)?;

    let mut read = conn.prepare_cached(
        "SELECT id, connection_id, connector, external_id, title, description, location,
             start_at, end_at, all_day, attendees, status, calendar_name, meet_link, metadata
         FROM events WHERE rowid = ?1",
    )?;
    let events = page
        .into_iter()
        .map(|rowid| Ok(read.query_row([rowid], row::row_to_event)?))
        .collect::<Result<_, DbError>>()?;
    Ok((events, total))
}
