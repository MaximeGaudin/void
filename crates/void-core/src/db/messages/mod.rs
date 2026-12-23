//! Message row operations.

mod archive;
mod inbox;
mod lookup;
mod page;
mod prune;
mod read;
mod saved;
mod upsert;

/// SQL clause that keeps only the most recent message per `context_id`,
/// letting NULL-context messages pass through unchanged.
///
/// `table` is how the outer query names `messages` (`"messages"`, or an alias
/// such as `"m"` in JOINed queries like FTS search). With `unarchived_only`
/// the latest *unarchived* message of the thread wins: otherwise a thread
/// whose newest message is archived disappears from a listing that also
/// filters `is_archived = 0`, although older unarchived messages exist.
pub(super) fn dedup_context_clause(table: &str, unarchived_only: bool) -> String {
    let unarchived = if unarchived_only {
        " AND m2.is_archived = 0"
    } else {
        ""
    };
    format!(
        " AND ({table}.context_id IS NULL OR {table}.id = (SELECT m2.id FROM messages m2 \
         WHERE m2.context_id = {table}.context_id{unarchived} \
         ORDER BY m2.timestamp DESC, m2.id DESC LIMIT 1))"
    )
}

/// A boolean message column kept in step with a set of keys reported by the
/// server (Gmail inbox threads, Slack saved items).
#[derive(Clone, Copy)]
pub(super) enum ReconcileFlag {
    /// `is_archived = 0` for messages of the listed conversations, 1 otherwise.
    Archived,
    /// `is_saved = 1` for the listed external ids, 0 otherwise.
    Saved,
}

impl ReconcileFlag {
    /// (flag column, key column, value for keys in the set, value otherwise)
    fn spec(self) -> (&'static str, &'static str, i32, i32) {
        match self {
            Self::Archived => ("is_archived", "conversation_id", 0, 1),
            Self::Saved => ("is_saved", "external_id", 1, 0),
        }
    }
}

/// Set `flag` on every message of `connection_id`/`connector` from membership
/// of its key in `keys`, with two set-based `UPDATE`s instead of loading every
/// row. Returns `(rows set to the in-set value, rows set to the other value)`.
/// Callers run it inside a transaction.
pub(super) fn reconcile_flag(
    conn: &rusqlite::Connection,
    connection_id: &str,
    connector: &str,
    flag: ReconcileFlag,
    keys: &std::collections::HashSet<String>,
) -> Result<(usize, usize), crate::error::DbError> {
    use rusqlite::params;
    let (column, key_column, in_value, out_value) = flag.spec();
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS reconcile_keys (k TEXT PRIMARY KEY);
         DELETE FROM temp.reconcile_keys;",
    )?;
    {
        let mut insert =
            conn.prepare("INSERT OR IGNORE INTO temp.reconcile_keys (k) VALUES (?1)")?;
        for key in keys {
            insert.execute(params![key])?;
        }
    }
    let scope = "connection_id = ?1 AND connector = ?2";
    let set_in = conn.execute(
        &format!(
            "UPDATE messages SET {column} = ?3 WHERE {scope} AND {column} != ?3
               AND {key_column} IN (SELECT k FROM temp.reconcile_keys)"
        ),
        params![connection_id, connector, in_value],
    )?;
    let set_out = conn.execute(
        &format!(
            "UPDATE messages SET {column} = ?3 WHERE {scope} AND {column} != ?3
               AND {key_column} NOT IN (SELECT k FROM temp.reconcile_keys)"
        ),
        params![connection_id, connector, out_value],
    )?;
    conn.execute_batch("DROP TABLE temp.reconcile_keys")?;
    Ok((set_in, set_out))
}

pub use page::{MessagePage, PageAt, StoredReplies};
pub use prune::PruneResult;
#[cfg(test)]
pub(crate) use prune::CONVERSATION_DELETE_SQL;

/// One page of the messages matching `f`, ordered by `order_by`.
fn select_page(
    conn: &rusqlite::Connection,
    f: &super::filter::Filter,
    order_by: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<crate::models::Message>, crate::error::DbError> {
    let (tail, params) = f.page(order_by, &limit, &offset);
    let sql = format!(
        "SELECT {} FROM messages WHERE 1=1{}{tail}",
        super::row::MESSAGE_COLUMNS,
        f.sql()
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params.as_slice(), super::row::row_to_message)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

/// Number of messages matching `f`.
fn count(
    conn: &rusqlite::Connection,
    f: &super::filter::Filter,
) -> Result<i64, crate::error::DbError> {
    let sql = format!("SELECT COUNT(*) FROM messages WHERE 1=1{}", f.sql());
    Ok(conn.query_row(&sql, f.params().as_slice(), |row| row.get(0))?)
}

#[cfg(test)]
mod dedup_clause_tests {
    use super::dedup_context_clause;

    #[test]
    fn one_builder_yields_the_three_former_clauses() {
        assert_eq!(
            dedup_context_clause("messages", false),
            " AND (messages.context_id IS NULL OR messages.id = (SELECT m2.id FROM messages m2 WHERE m2.context_id = messages.context_id ORDER BY m2.timestamp DESC, m2.id DESC LIMIT 1))"
        );
        assert_eq!(
            dedup_context_clause("messages", true),
            " AND (messages.context_id IS NULL OR messages.id = (SELECT m2.id FROM messages m2 WHERE m2.context_id = messages.context_id AND m2.is_archived = 0 ORDER BY m2.timestamp DESC, m2.id DESC LIMIT 1))"
        );
        assert_eq!(
            dedup_context_clause("m", false),
            " AND (m.context_id IS NULL OR m.id = (SELECT m2.id FROM messages m2 WHERE m2.context_id = m.context_id ORDER BY m2.timestamp DESC, m2.id DESC LIMIT 1))"
        );
    }
}
