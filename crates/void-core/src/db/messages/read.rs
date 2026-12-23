use super::super::row::MESSAGE_COLUMNS;
use rusqlite::{params, Connection, OptionalExtension};

use super::super::filter::Filter;
use super::super::row;
use super::{count, dedup_context_clause, select_page};
use crate::db::search::like_escape;
use crate::db::Database;
use crate::error::DbError;
use crate::models::Message;

fn conversation_filter(
    conn: &Connection,
    conversation_id: &str,
    since: Option<i64>,
    until: Option<i64>,
    dedup_context: bool,
) -> Result<Filter, DbError> {
    let mut f = Filter::new();
    f.bind(
        " AND conversation_id = ?",
        resolve_conversation_id(conn, conversation_id)?,
    );
    if dedup_context {
        f.raw(&dedup_context_clause("messages", false));
    }
    f.bind_opt(" AND timestamp >= ?", since)
        .bind_opt(" AND timestamp <= ?", until);
    Ok(f)
}

/// Look a message up by its exact id (primary-key lookup).
pub(in crate::db) fn get_exact(conn: &Connection, id: &str) -> Result<Option<Message>, DbError> {
    conn.query_row(
        &format!("SELECT {MESSAGE_COLUMNS} FROM messages WHERE id = ?1"),
        params![id],
        row::row_to_message,
    )
    .optional()
    .map_err(Into::into)
}

/// Resolve the conversation id a user typed, with the same rules as
/// [`Database::get_message`]:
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

pub(in crate::db) fn recent_filter(
    conn: &Connection,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
    include_archived: bool,
    include_muted: bool,
    dedup_context: bool,
) -> Result<Filter, DbError> {
    let mut f = Filter::new();
    if !include_archived {
        f.raw(" AND is_archived = 0");
        // Archived when it was deleted, but a snooze or `void unarchive` can
        // bring its thread back.
        f.raw(&format!(" AND {}", row::not_deleted("messages")));
    }
    if !include_muted {
        f.raw(" AND NOT EXISTS (SELECT 1 FROM conversations c WHERE c.id = messages.conversation_id AND c.is_muted = 1)");
    }
    if dedup_context {
        f.raw(&dedup_context_clause("messages", !include_archived));
    }
    f.connection(conn, "connection_id", connection_filter)?
        .bind_opt(" AND connector = ?", connector_filter.map(str::to_owned));
    Ok(f)
}

impl Database {
    pub fn list_messages(
        &self,
        conversation_id: &str,
        limit: i64,
        since: Option<i64>,
        until: Option<i64>,
    ) -> Result<Vec<Message>, DbError> {
        let conn = self.conn()?;
        let f = conversation_filter(&conn, conversation_id, since, until, false)?;
        select_page(&conn, &f, "timestamp ASC", limit, 0)
    }

    pub fn list_messages_paginated(
        &self,
        conversation_id: &str,
        limit: i64,
        offset: i64,
        since: Option<i64>,
        until: Option<i64>,
        dedup_context: bool,
    ) -> Result<(Vec<Message>, i64), DbError> {
        let conn = self.conn()?;
        let f = conversation_filter(&conn, conversation_id, since, until, dedup_context)?;
        Ok((
            select_page(&conn, &f, "timestamp ASC", limit, offset)?,
            count(&conn, &f)?,
        ))
    }

    /// Look a message up by its exact id, with no suffix matching. Use this for
    /// ids read back from the database (snoozes, hook logs, ...).
    pub fn get_message_exact(&self, id: &str) -> Result<Option<Message>, DbError> {
        get_exact(&*self.conn()?, id)
    }

    pub fn recent_messages(
        &self,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        limit: i64,
        include_archived: bool,
        include_muted: bool,
    ) -> Result<Vec<Message>, DbError> {
        let conn = self.conn()?;
        let f = recent_filter(
            &conn,
            connection_filter,
            connector_filter,
            include_archived,
            include_muted,
            false,
        )?;
        select_page(&conn, &f, "timestamp DESC", limit, 0)
    }

    /// Paginated inbox-style listing with optional filters (shared by CLI inbox/search).
    #[allow(clippy::too_many_arguments)]
    pub fn recent_messages_paginated(
        &self,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        limit: i64,
        offset: i64,
        include_archived: bool,
        include_muted: bool,
        dedup_context: bool,
    ) -> Result<(Vec<Message>, i64), DbError> {
        self.inbox_page(
            connection_filter,
            connector_filter,
            limit,
            offset,
            include_archived,
            include_muted,
            dedup_context,
            false,
        )
    }

    /// [`Self::recent_messages_paginated`]; `unread`: only what is known to be
    /// unread, or belongs to a context with something unread.
    #[allow(clippy::too_many_arguments)]
    pub fn inbox_page(
        &self,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        limit: i64,
        offset: i64,
        include_archived: bool,
        include_muted: bool,
        dedup_context: bool,
        unread: bool,
    ) -> Result<(Vec<Message>, i64), DbError> {
        let conn = self.conn()?;
        let mut f = recent_filter(
            &conn,
            connection_filter,
            connector_filter,
            include_archived,
            include_muted,
            dedup_context,
        )?;
        if unread && dedup_context {
            f.raw(
                " AND (is_read = 0 OR (context_id IS NOT NULL AND EXISTS (
                    SELECT 1 FROM messages u
                    WHERE u.conversation_id = messages.conversation_id
                      AND u.context_id = messages.context_id AND u.is_read = 0)))",
            );
        } else if unread {
            f.raw(" AND is_read = 0");
        }
        Ok((
            select_page(&conn, &f, "timestamp DESC", limit, offset)?,
            count(&conn, &f)?,
        ))
    }
    /// Look a message up by the id a user typed.
    ///
    /// The exact id wins. Otherwise the input is matched as a `-`-separated suffix
    /// of a stored id (`100` finds `tg-100`), with `%`/`_` taken literally. A suffix
    /// that matches more than one message is an error rather than an arbitrary pick.
    pub fn get_message(&self, id: &str) -> Result<Option<Message>, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        if let Some(msg) = get_exact(conn, id)? {
            return Ok(Some(msg));
        }
        let pattern = format!("%-{}", like_escape(id));
        let mut stmt = conn.prepare(&format!(
        "SELECT {MESSAGE_COLUMNS} FROM messages WHERE id LIKE ?1 ESCAPE '\\' ORDER BY id LIMIT 2"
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

    pub fn latest_message_timestamp(
        &self,
        connection_id: &str,
        connector: &str,
    ) -> Result<Option<i64>, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        conn.query_row(
            "SELECT MAX(timestamp) FROM messages WHERE connection_id = ?1 AND connector = ?2",
            params![connection_id, connector],
            |row| row.get::<_, Option<i64>>(0),
        )
        .map_err(Into::into)
    }
}
