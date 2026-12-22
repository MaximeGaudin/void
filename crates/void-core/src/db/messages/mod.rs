//! Message row operations.

mod archive;
mod inbox;
mod lookup;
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

pub use archive::{bulk_archive_before, mark_archived_with_context, update_metadata};
pub use inbox::{
    backfill_avatar_urls, enrich_with_context, messages_pending_file_download,
    reconcile_inbox_conversations, senders_missing_avatar, set_conversation_archived,
};
pub use lookup::{
    find_by_connector_external_id, find_by_external_id, find_by_slack_link, last_in_conversation,
};
#[cfg(test)]
pub(crate) use prune::CONVERSATION_DELETE_SQL;
pub use prune::{prune_before, PruneResult};
pub use read::{
    count_for_conversation, count_recent, get, get_exact, latest_timestamp, list_for_conversation,
    list_recent,
};
pub use saved::{count_saved, list_saved, reconcile_saved};
pub use upsert::{message_exists, upsert_row};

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
