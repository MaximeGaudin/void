//! Aggregated contact and channel listings.

use rusqlite::Connection;

use super::filter::Filter;
use super::row::{self, CONVERSATION_COLUMNS};
use super::Database;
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

impl Database {
    /// Test shorthand; production code uses the paginated variant.
    #[cfg(test)]
    pub fn list_contacts(
        &self,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        search: Option<&str>,
        limit: i64,
    ) -> Result<Vec<Contact>, DbError> {
        Ok(self
            .list_contacts_paginated(connection_filter, connector_filter, search, limit, 0)?
            .0)
    }

    pub fn list_contacts_paginated(
        &self,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        search: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<Contact>, i64), DbError> {
        let conn = self.conn()?;
        let f = contacts_filter(&conn, connection_filter, connector_filter, search)?;
        let (tail, params) = f.page("last_ts DESC", &limit, &offset);
        // The newest known name and picture: a fixed-width timestamp in front
        // makes MAX pick them. A bare column would come from any row, since
        // there is more than one MAX.
        let sql = format!(
            "SELECT sender, substr(MAX(printf('%020d', timestamp) || sender_name), 21),
                    connection_id, connector, COUNT(*) as msg_count, MAX(timestamp) as last_ts,
                    substr(MAX(printf('%020d', timestamp) || sender_avatar_url), 21)
             FROM messages WHERE 1=1{} GROUP BY sender, connection_id{tail}",
            f.sql()
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params.as_slice(), |row| {
                Ok(Contact {
                    sender: row.get(0)?,
                    sender_name: row.get(1)?,
                    avatar_url: row.get(6)?,
                    connection_id: row.get(2)?,
                    connector: row.get(3)?,
                    message_count: row.get(4)?,
                    last_message_at: row.get(5)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let count_sql = format!(
            "SELECT COUNT(*) FROM (SELECT 1 FROM messages WHERE 1=1{} GROUP BY sender, connection_id)",
            f.sql()
        );
        let total = conn.query_row(&count_sql, f.params().as_slice(), |row| row.get(0))?;
        Ok((rows, total))
    }

    /// Test shorthand; production code uses the paginated variant.
    #[cfg(test)]
    pub fn list_channels(
        &self,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        search: Option<&str>,
        limit: i64,
        include_muted: bool,
    ) -> Result<Vec<Conversation>, DbError> {
        Ok(self
            .list_channels_paginated(
                connection_filter,
                connector_filter,
                search,
                limit,
                0,
                include_muted,
            )?
            .0)
    }

    pub fn list_channels_paginated(
        &self,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        search: Option<&str>,
        limit: i64,
        offset: i64,
        include_muted: bool,
    ) -> Result<(Vec<Conversation>, i64), DbError> {
        let conn = self.conn()?;
        let f = channels_filter(
            &conn,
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
        let rows = stmt
            .query_map(params.as_slice(), row::row_to_conversation)?
            .collect::<Result<Vec<_>, _>>()?;
        let count_sql = format!("SELECT COUNT(*) FROM conversations WHERE 1=1{}", f.sql());
        let total = conn.query_row(&count_sql, f.params().as_slice(), |row| row.get(0))?;
        Ok((rows, total))
    }
}
