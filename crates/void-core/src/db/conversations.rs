//! Conversation row operations.

use super::row::CONVERSATION_COLUMNS;
use rusqlite::{params, Connection, OptionalExtension};
use tracing::debug;

use super::filter::Filter;
use super::row;
use crate::error::DbError;
use crate::models::Conversation;

/// Insert or update a conversation.
///
/// `pattern_mute` is whether the conversation matches its connection's
/// `ignore_conversations` patterns, when the caller knows them (the sync
/// daemon does). A new conversation that matches is stored muted at once, and
/// a rename re-evaluates the flag; otherwise an existing row keeps its flag.
pub(super) fn upsert(
    conn: &Connection,
    conv: &Conversation,
    pattern_mute: Option<bool>,
) -> Result<(), DbError> {
    debug!(conversation_id = %conv.id, "upserting conversation");
    conn.execute(
        "INSERT INTO conversations (id, connection_id, connector, external_id, name, kind, last_message_at, unread_count, is_muted, metadata)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(connection_id, external_id) DO UPDATE SET
            is_muted = CASE
                WHEN ?11 IS NOT NULL AND excluded.name IS NOT conversations.name THEN ?11
                ELSE conversations.is_muted
            END,
            name = excluded.name,
            connector = excluded.connector,
            kind = excluded.kind,
            last_message_at = COALESCE(excluded.last_message_at, last_message_at),
            unread_count = excluded.unread_count,
            metadata = excluded.metadata",
        params![
            conv.id,
            conv.connection_id,
            conv.connector,
            conv.external_id,
            conv.name,
            conv.kind.to_string(),
            conv.last_message_at,
            conv.unread_count,
            (conv.is_muted || pattern_mute == Some(true)) as i32,
            conv.metadata.as_ref().map(|v| v.to_string()),
            pattern_mute.map(i32::from),
        ],
    )?;
    Ok(())
}

fn list_filter(
    conn: &Connection,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
    include_muted: bool,
) -> Result<Filter, DbError> {
    let mut f = Filter::new();
    if !include_muted {
        f.raw(" AND is_muted = 0");
    }
    f.connection(conn, "connection_id", connection_filter)?
        .bind_opt(" AND connector = ?", connector_filter.map(str::to_owned));
    Ok(f)
}

pub(super) fn list(
    conn: &Connection,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
    limit: i64,
    offset: i64,
    include_muted: bool,
) -> Result<Vec<Conversation>, DbError> {
    let f = list_filter(conn, connection_filter, connector_filter, include_muted)?;
    let (tail, params) = f.page("last_message_at DESC NULLS LAST", &limit, &offset);
    let sql = format!(
        "SELECT {CONVERSATION_COLUMNS} FROM conversations WHERE 1=1{}{tail}",
        f.sql()
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params.as_slice(), row::row_to_conversation)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

pub(super) fn count(
    conn: &Connection,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
    include_muted: bool,
) -> Result<i64, DbError> {
    let f = list_filter(conn, connection_filter, connector_filter, include_muted)?;
    let sql = format!("SELECT COUNT(*) FROM conversations WHERE 1=1{}", f.sql());
    Ok(conn.query_row(&sql, f.params().as_slice(), |row| row.get(0))?)
}

pub(super) fn find_by_name(
    conn: &Connection,
    name: &str,
    connector: &str,
) -> Result<Option<Conversation>, DbError> {
    conn.query_row(
        &format!(
            "SELECT {CONVERSATION_COLUMNS}
         FROM conversations WHERE name = ?1 AND connector = ?2 LIMIT 1"
        ),
        params![name, connector],
        row::row_to_conversation,
    )
    .optional()
    .map_err(Into::into)
}

pub(super) fn find_by_name_contains(
    conn: &Connection,
    name_substring: &str,
    connector_filter: Option<&str>,
) -> Result<Vec<Conversation>, DbError> {
    let mut f = Filter::new();
    f.contains(&["name"], Some(name_substring))
        .bind_opt(" AND connector = ?", connector_filter.map(str::to_owned));
    let sql = format!(
        "SELECT {CONVERSATION_COLUMNS} FROM conversations WHERE 1=1{}
         ORDER BY last_message_at DESC LIMIT 10",
        f.sql()
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(f.params().as_slice(), row::row_to_conversation)?;
    rows.collect::<Result<_, _>>().map_err(Into::into)
}

pub(super) fn find_by_connector_external_id(
    conn: &Connection,
    connector: &str,
    external_id: &str,
) -> Result<Option<Conversation>, DbError> {
    conn.query_row(
        &format!(
            "SELECT {CONVERSATION_COLUMNS}
         FROM conversations WHERE connector = ?1 AND external_id = ?2 LIMIT 1"
        ),
        params![connector, external_id],
        row::row_to_conversation,
    )
    .optional()
    .map_err(Into::into)
}

pub(super) fn get(conn: &Connection, id: &str) -> Result<Option<Conversation>, DbError> {
    conn.query_row(
        &format!(
            "SELECT {CONVERSATION_COLUMNS}
         FROM conversations WHERE id = ?1"
        ),
        params![id],
        row::row_to_conversation,
    )
    .optional()
    .map_err(Into::into)
}

pub(super) fn list_muted(conn: &Connection) -> Result<Vec<Conversation>, DbError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {CONVERSATION_COLUMNS}
         FROM conversations WHERE is_muted = 1"
    ))?;
    let rows = stmt.query_map([], row::row_to_conversation)?;
    rows.collect::<Result<_, _>>().map_err(Into::into)
}

/// Move every message (and snooze) of conversation `from` into `into`, fold
/// its unread count and last activity into `into`, then delete `from`. One
/// transaction. A no-op when `from` does not exist.
pub(super) fn merge_into(conn: &Connection, from: &str, into: &str) -> Result<bool, DbError> {
    if from == into || get(conn, from)?.is_none() || get(conn, into)?.is_none() {
        return Ok(false);
    }
    super::in_immediate_tx(conn, |conn| {
        conn.execute(
            "UPDATE messages SET conversation_id = ?2 WHERE conversation_id = ?1",
            params![from, into],
        )?;
        conn.execute(
            "UPDATE snoozes SET conversation_id = ?2 WHERE conversation_id = ?1",
            params![from, into],
        )?;
        conn.execute(
            "UPDATE conversations SET
                unread_count = unread_count + (SELECT unread_count FROM conversations WHERE id = ?1),
                last_message_at = MAX(COALESCE(last_message_at, 0),
                    COALESCE((SELECT last_message_at FROM conversations WHERE id = ?1), 0))
             WHERE id = ?2",
            params![from, into],
        )?;
        conn.execute("DELETE FROM conversations WHERE id = ?1", params![from])?;
        Ok(true)
    })
}
