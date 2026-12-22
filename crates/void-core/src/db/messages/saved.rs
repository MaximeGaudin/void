use super::super::row::MESSAGE_COLUMNS;
use std::collections::HashSet;

use rusqlite::Connection;

use super::super::filter::Filter;
use super::super::row;
use crate::error::DbError;
use crate::models::Message;

/// Reconcile `is_saved` for a connection: messages whose external_id is in
/// `saved_external_ids` get `is_saved = 1`, all others get `is_saved = 0`.
/// Returns `(newly_saved, newly_unsaved)`.
pub fn reconcile_saved(
    conn: &Connection,
    connection_id: &str,
    connector: &str,
    saved_external_ids: &HashSet<String>,
) -> Result<(usize, usize), DbError> {
    super::reconcile_flag(
        conn,
        connection_id,
        connector,
        super::ReconcileFlag::Saved,
        saved_external_ids,
    )
}

fn saved_filter(
    conn: &Connection,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
) -> Result<Filter, DbError> {
    let mut f = Filter::new();
    f.raw(" AND is_saved = 1")
        .connection(conn, "connection_id", connection_filter)?
        .bind_opt(" AND connector = ?", connector_filter.map(str::to_owned));
    Ok(f)
}

pub fn list_saved(
    conn: &Connection,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<Vec<Message>, DbError> {
    let f = saved_filter(conn, connection_filter, connector_filter)?;
    let (tail, params) = f.page("timestamp DESC", &limit, &offset);
    let sql = format!(
        "SELECT {MESSAGE_COLUMNS} FROM messages WHERE 1=1{}{tail}",
        f.sql()
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params.as_slice(), row::row_to_message)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

pub fn count_saved(
    conn: &Connection,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
) -> Result<i64, DbError> {
    let f = saved_filter(conn, connection_filter, connector_filter)?;
    let sql = format!("SELECT COUNT(*) FROM messages WHERE 1=1{}", f.sql());
    Ok(conn.query_row(&sql, f.params().as_slice(), |row| row.get(0))?)
}
