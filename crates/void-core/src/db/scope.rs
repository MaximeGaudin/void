//! Restrict a database handle to some connections (a hook's `[permissions]`).

use rusqlite::params_from_iter;

use super::Database;
use crate::error::DbError;

/// Tables with a `connection_id`, hidden behind a view of the same name.
const SCOPED_TABLES: &[&str] = &[
    "conversations",
    "messages",
    "events",
    "snoozes",
    "remote_changes",
    "scheduled_messages",
    "sync_state",
    "changes",
];

impl Database {
    /// Hide every row that belongs to a connection outside `ids` from this
    /// handle, for good.
    ///
    /// Each table is shadowed by a temporary view, which SQLite resolves
    /// first: every query, present or future, sees the allowed rows only. A
    /// statement that writes must name the real table (`main.messages`) and
    /// pick its rows through the view; one that forgets fails, since a view
    /// cannot be modified.
    pub fn restrict_to_connections(&self, ids: &[String]) -> Result<(), DbError> {
        let conn = self.conn()?;
        conn.execute_batch("CREATE TEMP TABLE allowed_connections (id TEXT PRIMARY KEY)")?;
        if !ids.is_empty() {
            conn.execute(
                &format!(
                    "INSERT OR IGNORE INTO temp.allowed_connections (id) VALUES {}",
                    vec!["(?)"; ids.len()].join(", ")
                ),
                params_from_iter(ids),
            )?;
        }
        for table in SCOPED_TABLES {
            conn.execute_batch(&format!(
                "CREATE TEMP VIEW {table} AS SELECT rowid AS rowid, * FROM main.{table}
                 WHERE connection_id IN (SELECT id FROM temp.allowed_connections)"
            ))?;
        }
        Ok(())
    }
}
