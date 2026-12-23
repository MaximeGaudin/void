use super::super::row::MESSAGE_COLUMNS;
use rusqlite::{params, Connection};
use tracing::debug;

use super::super::filter::Filter;
use super::super::row;
use crate::db::Database;
use crate::error::DbError;
use crate::models::Message;

fn bulk_archive_before_in_tx(
    conn: &Connection,
    before_ts: i64,
    connector_filter: Option<&str>,
) -> Result<Vec<Message>, DbError> {
    let mut f = Filter::new();
    f.bind(
        " AND is_archived = 0 AND timestamp < ? AND synced_at < ?",
        before_ts,
    )
    .bind_opt(" AND connector = ?", connector_filter.map(str::to_owned));
    let params = f.params();

    let messages: Vec<Message> = conn
        .prepare(&format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages WHERE 1=1{}",
            f.sql()
        ))?
        .query_map(params.as_slice(), row::row_to_message)?
        .collect::<Result<_, _>>()?;
    conn.execute(
        &format!("UPDATE messages SET is_archived = 1 WHERE 1=1{}", f.sql()),
        params.as_slice(),
    )?;

    debug!(
        count = messages.len(),
        "bulk archived messages before cutoff"
    );
    Ok(messages)
}

fn archive_with_context_in_tx(conn: &Connection, id: &str) -> Result<Vec<Message>, DbError> {
    let Some(msg) = super::read::get_exact(conn, id)? else {
        return Ok(Vec::new());
    };

    // Static clauses; the value always travels as a bound parameter.
    let (where_clause, param): (&str, &str) = match msg.context_id.as_deref() {
        Some(ctx) => ("context_id = ?1", ctx),
        None if msg.is_archived => return Ok(Vec::new()),
        None => ("id = ?1", msg.id.as_str()),
    };

    let mut stmt = conn.prepare(&format!(
        "SELECT {MESSAGE_COLUMNS}
         FROM messages WHERE {where_clause} AND is_archived = 0"
    ))?;
    let to_archive: Vec<Message> = stmt
        .query_map(params![param], row::row_to_message)?
        .collect::<Result<_, _>>()?;
    drop(stmt);

    if to_archive.is_empty() {
        return Ok(Vec::new());
    }

    conn.execute(
        &format!("UPDATE messages SET is_archived = 1 WHERE {where_clause} AND is_archived = 0"),
        params![param],
    )?;

    match msg.context_id.as_deref() {
        Some(ctx) => debug!(
            message_id = %id,
            context_id = %ctx,
            count = to_archive.len(),
            "archived message context group"
        ),
        None => debug!(message_id = %id, "archived single message (no context)"),
    }

    Ok(to_archive)
}

impl Database {
    /// Archive all unarchived messages with `timestamp < before_ts`, optionally
    /// filtered by connector type. Returns the affected messages (pre-update) so
    /// callers can clean up cached files.
    pub fn bulk_archive_before(
        &self,
        before_ts: i64,
        connector_filter: Option<&str>,
    ) -> Result<Vec<Message>, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        // One IMMEDIATE transaction: rows inserted by another process between the
        // SELECT and the UPDATE would be archived without being returned.
        super::super::in_immediate_tx(conn, |conn| {
            bulk_archive_before_in_tx(conn, before_ts, connector_filter)
        })
    }

    /// Archive a message and every sibling sharing its `context_id` (Slack thread /
    /// time-window group, Gmail thread, …). Inbox dedup shows one row per context, so
    /// archiving only the visible id leaves older siblings to reappear as the next
    /// representative (GitHub issue #67).
    ///
    /// Messages with no `context_id` are archived alone. Returns the rows that were
    /// newly marked archived (for cache cleanup); an already-archived message yields
    /// an empty vector. Select and update run in one transaction so a concurrent
    /// insert into the same context cannot be archived without being reported.
    pub fn mark_message_archived_with_context(&self, id: &str) -> Result<Vec<Message>, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        super::super::in_immediate_tx(conn, |conn| archive_with_context_in_tx(conn, id))
    }

    pub fn update_message_metadata(
        &self,
        id: &str,
        metadata: &serde_json::Value,
    ) -> Result<bool, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        debug!(message_id = %id, "updating message metadata");
        let json = serde_json::to_string(metadata).map_err(|e| DbError::Other(e.to_string()))?;
        let updated = conn.execute(
            "UPDATE messages SET metadata = ?2 WHERE id = ?1",
            params![id, json],
        )?;
        Ok(updated > 0)
    }
}
