//! Shared SQL filter fragments.

use rusqlite::{params, Connection};

use super::search::like_escape;
use crate::error::DbError;

/// `true` when some row in the database belongs to connection `id` exactly.
fn is_known_connection(conn: &Connection, id: &str) -> Result<bool, DbError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM conversations WHERE connection_id = ?1)
             OR EXISTS (SELECT 1 FROM messages WHERE connection_id = ?1)
             OR EXISTS (SELECT 1 FROM events WHERE connection_id = ?1)
             OR EXISTS (SELECT 1 FROM sync_state WHERE connection_id = ?1)",
        params![id],
        |row| row.get(0),
    )?)
}

/// SQL clause and bound value for a `--connection <value>` filter on `column`,
/// using parameter index `idx`.
///
/// A value that is a stored connection id matches that connection only
/// (`--connection work` no longer returns `homework`'s rows). Any other value
/// keeps the older convenience of a substring match, with `%`, `_` and `\`
/// taken literally.
pub(super) fn connection_clause(
    conn: &Connection,
    column: &str,
    value: &str,
    idx: usize,
) -> Result<(String, String), DbError> {
    if is_known_connection(conn, value)? {
        Ok((format!(" AND {column} = ?{idx}"), value.to_string()))
    } else {
        Ok((
            format!(" AND {column} LIKE ?{idx} ESCAPE '\\'"),
            format!("%{}%", like_escape(value)),
        ))
    }
}
