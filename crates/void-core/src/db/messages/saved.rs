use std::collections::HashSet;

use rusqlite::Connection;

use super::super::filter::Filter;
use crate::db::Database;
use crate::error::DbError;
use crate::models::Message;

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

impl Database {
    pub fn list_saved_messages(
        &self,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<Message>, i64), DbError> {
        let conn = self.conn()?;
        let f = saved_filter(&conn, connection_filter, connector_filter)?;
        Ok((
            super::select_page(&conn, &f, "timestamp DESC", limit, offset)?,
            super::count(&conn, &f)?,
        ))
    }

    /// Reconcile `is_saved` for a connection: messages whose external_id is in
    /// `saved_external_ids` get `is_saved = 1`, all others get `is_saved = 0`.
    /// Returns `(newly_saved, newly_unsaved)`.
    pub fn reconcile_saved(
        &self,
        connection_id: &str,
        connector: &str,
        saved_external_ids: &HashSet<String>,
    ) -> Result<(usize, usize), DbError> {
        super::super::in_immediate_tx(&*self.conn()?, |conn| {
            super::reconcile_flag(
                conn,
                connection_id,
                connector,
                super::ReconcileFlag::Saved,
                saved_external_ids,
            )
        })
    }
}
