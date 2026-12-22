//! Sync loop: poll the local Messages store and mirror new rows into Void.
//!
//! There is no push notification for `chat.db`, so this polls. The cursor is
//! `message.ROWID`, which Messages assigns monotonically, so a poll only ever
//! reads rows appended since the previous pass.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use void_core::db::Database;
use void_core::models::{Conversation, ConversationKind, Message};

use super::store::{self, ImessageRow, StoreError};
use crate::CONNECTOR_ID;

/// Same hibernation threshold the other polling connectors use.
const IDLE_THRESHOLD: Duration = Duration::from_secs(3 * 60);

/// Rows per batch. Each batch is read, stored and checkpointed on its own, so
/// a long catch-up can be cancelled between two batches.
const BATCH_SIZE: usize = 500;

pub(super) async fn run_sync(
    db: &Arc<Database>,
    connection_id: &str,
    db_path: &std::path::Path,
    poll_interval_secs: u64,
    backfill_days: u64,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    // Fail loudly and immediately on a permission problem rather than looping
    // silently forever: a connector that never ingests anything looks healthy
    // from the outside.
    if let Err(err @ StoreError::AccessDenied(_)) = store::open_read_only(db_path) {
        return Err(anyhow::anyhow!(err));
    }

    info!(connection_id, "running initial iMessage sync");
    if let Err(e) = poll_once(db, connection_id, db_path, backfill_days, &cancel).await {
        error!(connection_id, error = %e, "initial iMessage sync failed");
    }

    let mut interval = tokio::time::interval(Duration::from_secs(poll_interval_secs));
    interval.tick().await; // first tick is immediate; we just synced
    let mut last_poll = SystemTime::now();

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                info!(connection_id, "iMessage sync cancelled");
                break;
            }
            _ = interval.tick() => {
                let elapsed = last_poll.elapsed().unwrap_or_default();
                if elapsed > IDLE_THRESHOLD {
                    warn!(
                        connection_id,
                        idle_secs = elapsed.as_secs(),
                        "iMessage sync was idle, catching up"
                    );
                    void_core::status!(
                        "[imessage:{connection_id}] sync idle for {}s, catching up",
                        elapsed.as_secs(),
                    );
                }
                if let Err(e) = poll_once(db, connection_id, db_path, backfill_days, &cancel).await {
                    error!(connection_id, error = %e, "iMessage poll error");
                }
                last_poll = SystemTime::now();
            }
        }
    }
    Ok(())
}

/// One pass: read everything past the cursor and store it, one batch at a
/// time. Each batch runs on the blocking pool (SQLite calls must not hold an
/// async worker), and cancellation is checked between batches, so a first
/// sync over a large store can be interrupted. Returns the rows read.
async fn poll_once(
    db: &Arc<Database>,
    connection_id: &str,
    db_path: &std::path::Path,
    backfill_days: u64,
    cancel: &CancellationToken,
) -> anyhow::Result<usize> {
    let mut total = 0;
    while !cancel.is_cancelled() {
        let (db, id, path) = (
            Arc::clone(db),
            connection_id.to_string(),
            db_path.to_path_buf(),
        );
        let now = chrono::Utc::now().timestamp();
        let read = tokio::task::spawn_blocking(move || {
            poll_batch(&db, &id, &path, backfill_days, now)
        })
        .await??;
        if read == 0 {
            break;
        }
        total += read;
    }
    Ok(total)
}

/// A row with no chat yet is not stored while it is younger than this: the
/// `chat_message_join` row may not be written yet, and filing the message
/// under its bare handle would put it in a second conversation (or drop my
/// own message in a group, which has no handle).
const CHAT_JOIN_GRACE_SECS: i64 = 10;

/// Read and store one batch past the cursor. Returns the number of rows
/// stored (the cursor only moves past stored rows).
fn poll_batch(
    db: &Database,
    connection_id: &str,
    db_path: &std::path::Path,
    backfill_days: u64,
    now_unix: i64,
) -> anyhow::Result<usize> {
    poll_batch_with(db, connection_id, db_path, backfill_days, now_unix, ingest_row)
}

fn poll_batch_with(
    db: &Database,
    connection_id: &str,
    db_path: &std::path::Path,
    backfill_days: u64,
    now_unix: i64,
    ingest: impl Fn(&Database, &str, &ImessageRow) -> anyhow::Result<()>,
) -> anyhow::Result<usize> {
    let conn = store::open_read_only(db_path)?;
    let cursor = match load_cursor(db, connection_id)? {
        Some(cursor) => cursor,
        None => {
            // First sync: start at the backfill window instead of importing
            // the whole Messages history (years of rows, most of which the
            // retention job would delete again).
            let cursor = store::initial_cursor(&conn, now_unix, backfill_days)?;
            info!(
                connection_id,
                cursor, backfill_days, "first iMessage sync, starting at the backfill window"
            );
            save_cursor(db, connection_id, cursor)?;
            cursor
        }
    };

    let rows = store::fetch_since(&conn, cursor, BATCH_SIZE)?;
    // The cursor only moves past rows that were stored: a row that fails (a
    // locked void.db, a full disk) stops the batch and is read again on the
    // next pass instead of being skipped for good.
    let mut stored = 0;
    let mut last_done = cursor;
    let mut failure = None;
    for row in &rows {
        if row.chat_guid.is_none() && now_unix - row.date_unix < CHAT_JOIN_GRACE_SECS {
            break;
        }
        if let Err(e) = ingest(db, connection_id, row) {
            error!(rowid = row.rowid, error = %e, "could not ingest iMessage row, will retry");
            failure = Some(e);
            break;
        }
        last_done = row.rowid;
        stored += 1;
    }
    if last_done != cursor {
        save_cursor(db, connection_id, last_done)?;
        info!(
            connection_id,
            cursor = last_done,
            "ingested a batch of iMessage rows"
        );
    }
    match failure {
        Some(e) => Err(e),
        None => Ok(stored),
    }
}

/// Store one row as a Void message, creating its conversation if needed.
fn ingest_row(db: &Database, connection_id: &str, row: &ImessageRow) -> anyhow::Result<()> {
    // A message with neither a chat nor a handle cannot be addressed or
    // displayed; Messages keeps such rows for internal bookkeeping.
    let Some(conv_external) = row
        .chat_guid
        .clone()
        .or_else(|| row.handle.clone())
        .filter(|s| !s.is_empty())
    else {
        return Ok(());
    };

    let external_id = format!("imessage_{connection_id}_{}", row.guid);
    if db.message_exists(connection_id, &external_id)? {
        return Ok(());
    }

    let conv_id = format!("im_{connection_id}_{conv_external}");
    let conv = Conversation {
        id: conv_id.clone(),
        connection_id: connection_id.to_string(),
        connector: CONNECTOR_ID.to_string(),
        external_id: conv_external.clone(),
        name: row.handle.clone(),
        kind: if store::is_group_chat(row.chat_style, &conv_external) {
            ConversationKind::Group
        } else {
            ConversationKind::Dm
        },
        last_message_at: Some(row.date_unix),
        unread_count: 0,
        is_muted: false,
        metadata: None,
    };
    db.upsert_conversation(&conv)?;

    let sender = if row.is_from_me {
        "me".to_string()
    } else {
        row.handle.clone().unwrap_or_else(|| conv_external.clone())
    };

    let message = Message {
        id: format!("{conv_id}_{}", row.guid),
        conversation_id: conv_id,
        connection_id: connection_id.to_string(),
        connector: CONNECTOR_ID.to_string(),
        external_id,
        sender,
        sender_name: row.handle.clone(),
        sender_avatar_url: None,
        body: row.body.clone(),
        timestamp: row.date_unix,
        synced_at: None,
        is_archived: false,
        is_saved: false,
        reply_to_id: None,
        media_type: None,
        metadata: Some(serde_json::json!({
            "service": row.service,
            "is_from_me": row.is_from_me,
            "date_delivered": row.date_delivered_unix,
            "date_read": row.date_read_unix,
        })),
        context_id: None,
        context: None,
    };
    db.upsert_message(&message)?;
    Ok(())
}

fn cursor_key() -> &'static str {
    "imessage_cursor"
}

fn load_cursor(db: &Database, connection_id: &str) -> anyhow::Result<Option<i64>> {
    Ok(db
        .get_sync_state(connection_id, cursor_key())?
        .and_then(|v| v.parse::<i64>().ok()))
}

fn save_cursor(db: &Database, connection_id: &str, cursor: i64) -> anyhow::Result<()> {
    db.set_sync_state(connection_id, cursor_key(), &cursor.to_string())?;
    Ok(())
}

#[cfg(test)]
#[path = "sync_tests.rs"]
mod tests;
