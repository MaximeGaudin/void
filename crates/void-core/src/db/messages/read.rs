use rusqlite::{params, Connection, OptionalExtension};

use super::super::row;
use super::{DEDUP_CONTEXT_CLAUSE, DEDUP_CONTEXT_CLAUSE_UNARCHIVED};
use crate::db::search::like_escape;
use crate::error::DbError;
use crate::models::Message;

pub fn list_for_conversation(
    conn: &Connection,
    conversation_id: &str,
    limit: i64,
    offset: i64,
    since: Option<i64>,
    until: Option<i64>,
    dedup_context: bool,
) -> Result<Vec<Message>, DbError> {
    let conversation_id = resolve_conversation_id(conn, conversation_id)?;
    let mut sql = String::from(
        "SELECT id, conversation_id, connection_id, connector, external_id, sender, sender_name, sender_avatar_url, body, timestamp, synced_at, is_archived, reply_to_id, media_type, metadata, context_id, is_saved
         FROM messages WHERE conversation_id = ?1",
    );
    let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(conversation_id)];

    if dedup_context {
        sql.push_str(DEDUP_CONTEXT_CLAUSE);
    }
    if let Some(s) = since {
        sql.push_str(&format!(" AND timestamp >= ?{}", param_values.len() + 1));
        param_values.push(Box::new(s));
    }
    if let Some(u) = until {
        sql.push_str(&format!(" AND timestamp <= ?{}", param_values.len() + 1));
        param_values.push(Box::new(u));
    }

    sql.push_str(&format!(
        " ORDER BY timestamp ASC LIMIT ?{} OFFSET ?{}",
        param_values.len() + 1,
        param_values.len() + 2
    ));
    param_values.push(Box::new(limit));
    param_values.push(Box::new(offset));

    let mut stmt = conn.prepare(&sql)?;
    let params_ref: Vec<&dyn rusqlite::types::ToSql> =
        param_values.iter().map(|p| p.as_ref()).collect();
    let rows = stmt.query_map(params_ref.as_slice(), row::row_to_message)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

pub fn count_for_conversation(
    conn: &Connection,
    conversation_id: &str,
    since: Option<i64>,
    until: Option<i64>,
    dedup_context: bool,
) -> Result<i64, DbError> {
    let conversation_id = resolve_conversation_id(conn, conversation_id)?;
    let mut sql = String::from("SELECT COUNT(*) FROM messages WHERE conversation_id = ?1");
    let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(conversation_id)];

    if dedup_context {
        sql.push_str(DEDUP_CONTEXT_CLAUSE);
    }
    if let Some(s) = since {
        sql.push_str(&format!(" AND timestamp >= ?{}", param_values.len() + 1));
        param_values.push(Box::new(s));
    }
    if let Some(u) = until {
        sql.push_str(&format!(" AND timestamp <= ?{}", param_values.len() + 1));
        param_values.push(Box::new(u));
    }

    let mut stmt = conn.prepare(&sql)?;
    let params_ref: Vec<&dyn rusqlite::types::ToSql> =
        param_values.iter().map(|p| p.as_ref()).collect();
    let count = stmt.query_row(params_ref.as_slice(), |row| row.get(0))?;
    Ok(count)
}

const MESSAGE_SELECT: &str = "SELECT id, conversation_id, connection_id, connector, external_id, sender, sender_name, sender_avatar_url, body, timestamp, synced_at, is_archived, reply_to_id, media_type, metadata, context_id, is_saved
         FROM messages";

/// Look a message up by its exact id (primary-key lookup).
pub fn get_exact(conn: &Connection, id: &str) -> Result<Option<Message>, DbError> {
    conn.query_row(
        &format!("{MESSAGE_SELECT} WHERE id = ?1"),
        params![id],
        row::row_to_message,
    )
    .optional()
    .map_err(Into::into)
}

/// Look a message up by the id a user typed.
///
/// The exact id wins. Otherwise the input is matched as a `-`-separated suffix
/// of a stored id (`100` finds `tg-100`), with `%`/`_` taken literally. A suffix
/// that matches more than one message is an error rather than an arbitrary pick.
pub fn get(conn: &Connection, id: &str) -> Result<Option<Message>, DbError> {
    if let Some(msg) = get_exact(conn, id)? {
        return Ok(Some(msg));
    }
    let pattern = format!("%-{}", like_escape(id));
    let mut stmt = conn.prepare(&format!(
        "{MESSAGE_SELECT} WHERE id LIKE ?1 ESCAPE '\\' ORDER BY id LIMIT 2"
    ))?;
    let mut found: Vec<Message> = stmt
        .query_map(params![pattern], row::row_to_message)?
        .collect::<Result<_, _>>()?;
    match found.len() {
        0 => Ok(None),
        1 => Ok(found.pop()),
        _ => Err(DbError::Other(format!(
            "message id '{id}' is ambiguous: it matches '{}' and '{}'; use the full id",
            found[0].id, found[1].id
        ))),
    }
}

/// Resolve the conversation id a user typed, with the same rules as [`get`]:
/// exact id first, then a unique `-`-separated suffix. An unknown id is returned
/// unchanged (the caller's query then matches nothing).
fn resolve_conversation_id(conn: &Connection, input: &str) -> Result<String, DbError> {
    let exact: Option<String> = conn
        .query_row(
            "SELECT id FROM conversations WHERE id = ?1",
            params![input],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(id) = exact {
        return Ok(id);
    }
    let pattern = format!("%-{}", like_escape(input));
    let mut stmt = conn
        .prepare("SELECT id FROM conversations WHERE id LIKE ?1 ESCAPE '\\' ORDER BY id LIMIT 2")?;
    let found: Vec<String> = stmt
        .query_map(params![pattern], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    match found.as_slice() {
        [] => Ok(input.to_string()),
        [one] => Ok(one.clone()),
        [a, b, ..] => Err(DbError::Other(format!(
            "conversation id '{input}' is ambiguous: it matches '{a}' and '{b}'; use the full id"
        ))),
    }
}

pub fn latest_timestamp(
    conn: &Connection,
    connection_id: &str,
    connector: &str,
) -> Result<Option<i64>, DbError> {
    conn.query_row(
        "SELECT MAX(timestamp) FROM messages WHERE connection_id = ?1 AND connector = ?2",
        params![connection_id, connector],
        |row| row.get::<_, Option<i64>>(0),
    )
    .map_err(Into::into)
}

#[allow(clippy::too_many_arguments)]
pub fn list_recent(
    conn: &Connection,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
    limit: i64,
    offset: i64,
    include_archived: bool,
    include_muted: bool,
    dedup_context: bool,
) -> Result<Vec<Message>, DbError> {
    let mut sql = String::from(
        "SELECT id, conversation_id, connection_id, connector, external_id, sender, sender_name, sender_avatar_url, body, timestamp, synced_at, is_archived, reply_to_id, media_type, metadata, context_id, is_saved
         FROM messages WHERE 1=1",
    );
    let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

    if !include_archived {
        sql.push_str(" AND is_archived = 0");
    }
    if !include_muted {
        sql.push_str(
            " AND NOT EXISTS (SELECT 1 FROM conversations c WHERE c.id = messages.conversation_id AND c.is_muted = 1)",
        );
    }
    if dedup_context {
        if include_archived {
            sql.push_str(DEDUP_CONTEXT_CLAUSE);
        } else {
            sql.push_str(DEDUP_CONTEXT_CLAUSE_UNARCHIVED);
        }
    }
    if let Some(acct) = connection_filter {
        let (clause, value) = super::super::filter::connection_clause(
            conn,
            "connection_id",
            acct,
            param_values.len() + 1,
        )?;
        sql.push_str(&clause);
        param_values.push(Box::new(value));
    }
    if let Some(conn_type) = connector_filter {
        sql.push_str(&format!(" AND connector = ?{}", param_values.len() + 1));
        param_values.push(Box::new(conn_type.to_string()));
    }

    sql.push_str(&format!(
        " ORDER BY timestamp DESC LIMIT ?{} OFFSET ?{}",
        param_values.len() + 1,
        param_values.len() + 2
    ));
    param_values.push(Box::new(limit));
    param_values.push(Box::new(offset));

    let mut stmt = conn.prepare(&sql)?;
    let params_ref: Vec<&dyn rusqlite::types::ToSql> =
        param_values.iter().map(|p| p.as_ref()).collect();
    let rows = stmt.query_map(params_ref.as_slice(), row::row_to_message)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

pub fn count_recent(
    conn: &Connection,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
    include_archived: bool,
    include_muted: bool,
    dedup_context: bool,
) -> Result<i64, DbError> {
    let mut sql = String::from("SELECT COUNT(*) FROM messages WHERE 1=1");
    let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

    if !include_archived {
        sql.push_str(" AND is_archived = 0");
    }
    if !include_muted {
        sql.push_str(
            " AND NOT EXISTS (SELECT 1 FROM conversations c WHERE c.id = messages.conversation_id AND c.is_muted = 1)",
        );
    }
    if dedup_context {
        if include_archived {
            sql.push_str(DEDUP_CONTEXT_CLAUSE);
        } else {
            sql.push_str(DEDUP_CONTEXT_CLAUSE_UNARCHIVED);
        }
    }
    if let Some(acct) = connection_filter {
        let (clause, value) = super::super::filter::connection_clause(
            conn,
            "connection_id",
            acct,
            param_values.len() + 1,
        )?;
        sql.push_str(&clause);
        param_values.push(Box::new(value));
    }
    if let Some(conn_type) = connector_filter {
        sql.push_str(&format!(" AND connector = ?{}", param_values.len() + 1));
        param_values.push(Box::new(conn_type.to_string()));
    }

    let mut stmt = conn.prepare(&sql)?;
    let params_ref: Vec<&dyn rusqlite::types::ToSql> =
        param_values.iter().map(|p| p.as_ref()).collect();
    let count = stmt.query_row(params_ref.as_slice(), |row| row.get(0))?;
    Ok(count)
}
