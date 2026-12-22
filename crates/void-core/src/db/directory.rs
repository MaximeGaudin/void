//! Aggregated contact and channel listings.

use rusqlite::Connection;

use super::filter::Filter;
use super::row::{self, CONVERSATION_COLUMNS};
use crate::error::DbError;
use crate::models::{Contact, Conversation};

fn contacts_filter(
    conn: &Connection,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
    search: Option<&str>,
) -> Result<Filter, DbError> {
    let mut f = Filter::new();
    f.raw(" AND sender != connection_id")
        .connection(conn, "connection_id", connection_filter)?
        .bind_opt(" AND connector = ?", connector_filter.map(str::to_owned))
        .contains(&["sender", "sender_name"], search);
    Ok(f)
}

pub(super) fn list_contacts(
    conn: &Connection,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
    search: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<Vec<Contact>, DbError> {
    let f = contacts_filter(conn, connection_filter, connector_filter, search)?;
    let (tail, params) = f.page("last_ts DESC", &limit, &offset);
    let sql = format!(
        "SELECT sender, sender_name, connection_id, connector, COUNT(*) as msg_count, MAX(timestamp) as last_ts, MAX(sender_avatar_url) as avatar_url
         FROM messages WHERE 1=1{} GROUP BY sender, connection_id{tail}",
        f.sql()
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params.as_slice(), |row| {
        Ok(Contact {
            sender: row.get(0)?,
            sender_name: row.get(1)?,
            avatar_url: row.get(6)?,
            connection_id: row.get(2)?,
            connector: row.get(3)?,
            message_count: row.get(4)?,
            last_message_at: row.get(5)?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

pub(super) fn count_contacts(
    conn: &Connection,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
    search: Option<&str>,
) -> Result<i64, DbError> {
    let f = contacts_filter(conn, connection_filter, connector_filter, search)?;
    let sql = format!(
        "SELECT COUNT(*) FROM (SELECT 1 FROM messages WHERE 1=1{} GROUP BY sender, connection_id)",
        f.sql()
    );
    Ok(conn.query_row(&sql, f.params().as_slice(), |row| row.get(0))?)
}

fn channels_filter(
    conn: &Connection,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
    search: Option<&str>,
    include_muted: bool,
) -> Result<Filter, DbError> {
    let mut f = Filter::new();
    f.raw(" AND kind IN ('group', 'channel')");
    if !include_muted {
        f.raw(" AND is_muted = 0");
    }
    f.connection(conn, "connection_id", connection_filter)?
        .bind_opt(" AND connector = ?", connector_filter.map(str::to_owned))
        .contains(&["name"], search);
    Ok(f)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn list_channels(
    conn: &Connection,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
    search: Option<&str>,
    limit: i64,
    offset: i64,
    include_muted: bool,
) -> Result<Vec<Conversation>, DbError> {
    let f = channels_filter(
        conn,
        connection_filter,
        connector_filter,
        search,
        include_muted,
    )?;
    let (tail, params) = f.page("last_message_at DESC NULLS LAST", &limit, &offset);
    let sql = format!(
        "SELECT {CONVERSATION_COLUMNS} FROM conversations WHERE 1=1{}{tail}",
        f.sql()
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params.as_slice(), row::row_to_conversation)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

pub(super) fn count_channels(
    conn: &Connection,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
    search: Option<&str>,
    include_muted: bool,
) -> Result<i64, DbError> {
    let f = channels_filter(
        conn,
        connection_filter,
        connector_filter,
        search,
        include_muted,
    )?;
    let sql = format!("SELECT COUNT(*) FROM conversations WHERE 1=1{}", f.sql());
    Ok(conn.query_row(&sql, f.params().as_slice(), |row| row.get(0))?)
}
