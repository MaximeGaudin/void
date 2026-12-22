use super::super::row::MESSAGE_COLUMNS;
use std::collections::HashSet;

use rusqlite::{params, Connection};

use super::super::filter::Filter;
use super::super::row;
use crate::error::DbError;
use crate::models::Message;

/// Reconcile `is_saved` for a connection: messages whose external_id is in
/// `saved_external_ids` get `is_saved = 1`, all others get `is_saved = 0`.
pub fn reconcile_saved(
    conn: &Connection,
    connection_id: &str,
    connector: &str,
    saved_external_ids: &HashSet<String>,
) -> Result<(usize, usize), DbError> {
    let mut stmt = conn.prepare(
        "SELECT external_id, is_saved FROM messages WHERE connection_id = ?1 AND connector = ?2",
    )?;
    let rows: Vec<(String, bool)> = stmt
        .query_map(params![connection_id, connector], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i32>(1)? != 0))
        })?
        .collect::<Result<_, _>>()?;

    let mut newly_saved = 0usize;
    let mut newly_unsaved = 0usize;

    let mut mark_stmt = conn.prepare(
        "UPDATE messages SET is_saved = ?3 WHERE connection_id = ?1 AND external_id = ?2",
    )?;

    for (ext_id, was_saved) in &rows {
        let should_save = saved_external_ids.contains(ext_id);
        if should_save != *was_saved {
            mark_stmt.execute(params![connection_id, ext_id, should_save as i32])?;
            if should_save {
                newly_saved += 1;
            } else {
                newly_unsaved += 1;
            }
        }
    }

    Ok((newly_saved, newly_unsaved))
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
