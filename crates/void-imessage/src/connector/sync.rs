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
    if !cancel.is_cancelled() {
        let (db, id, path) = (
            Arc::clone(db),
            connection_id.to_string(),
            db_path.to_path_buf(),
        );
        let now = chrono::Utc::now().timestamp();
        tokio::task::spawn_blocking(move || refresh_changed(&db, &id, &path, now)).await??;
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
/// A tapback is folded into the message it reacts to instead.
fn ingest_row(db: &Database, connection_id: &str, row: &ImessageRow) -> anyhow::Result<()> {
    if row.is_tapback() {
        return apply_tapback(db, connection_id, row);
    }

    // A message with neither a chat nor a handle cannot be addressed or
    // displayed; Messages keeps such rows for internal bookkeeping.
    let Some(conv_external) = conversation_key(row) else {
        return Ok(());
    };

    let external_id = external_id(connection_id, &row.guid);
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

    db.upsert_message(&build_message(connection_id, &conv_id, &conv_external, row, None))?;
    Ok(())
}

fn conversation_key(row: &ImessageRow) -> Option<String> {
    row.chat_guid
        .clone()
        .or_else(|| row.handle.clone())
        .filter(|s| !s.is_empty())
}

fn external_id(connection_id: &str, guid: &str) -> String {
    format!("imessage_{connection_id}_{guid}")
}

/// The Void message for `row`. `previous` is the metadata already stored for
/// it, whose folded-in reactions are kept when the row is refreshed.
fn build_message(
    connection_id: &str,
    conv_id: &str,
    conv_external: &str,
    row: &ImessageRow,
    previous: Option<&serde_json::Value>,
) -> Message {
    let sender = if row.is_from_me {
        "me".to_string()
    } else {
        row.handle.clone().unwrap_or_else(|| conv_external.to_string())
    };

    let mut metadata = serde_json::json!({
        "service": row.service,
        "is_from_me": row.is_from_me,
    });
    if !row.attachments.is_empty() {
        metadata["attachments"] = row
            .attachments
            .iter()
            .map(|a| {
                serde_json::json!({
                    "filename": a.filename,
                    "transfer_name": a.transfer_name,
                    "mime_type": a.mime_type,
                    "total_bytes": a.total_bytes,
                })
            })
            .collect();
    }
    if row.date_edited_unix > 0 {
        metadata["edited_at"] = row.date_edited_unix.into();
    }
    if row.date_retracted_unix > 0 {
        metadata["retracted"] = true.into();
    }
    if let Some(reactions) = previous.and_then(|m| m.get("reactions")) {
        metadata["reactions"] = reactions.clone();
    }

    Message {
        id: format!("{conv_id}_{}", row.guid),
        conversation_id: conv_id.to_string(),
        connection_id: connection_id.to_string(),
        connector: CONNECTOR_ID.to_string(),
        external_id: external_id(connection_id, &row.guid),
        sender,
        sender_name: row.handle.clone(),
        sender_avatar_url: None,
        body: message_body(row),
        timestamp: row.date_unix,
        synced_at: None,
        is_archived: false,
        is_saved: false,
        reply_to_id: row
            .thread_originator_guid
            .as_deref()
            .filter(|g| !g.is_empty())
            .map(|g| external_id(connection_id, g)),
        media_type: row
            .attachments
            .first()
            .map(|a| media_kind(a.mime_type.as_deref()).to_string()),
        metadata: Some(metadata),
        context_id: None,
        context: None,
    }
}

/// Text of a message. Messages puts U+FFFC (object replacement) where an
/// attachment sits; a photo-only message is nothing but that character.
fn message_body(row: &ImessageRow) -> Option<String> {
    if row.date_retracted_unix > 0 {
        return None;
    }
    let text = row
        .body
        .as_deref()
        .map(|b| b.replace('\u{FFFC}', "").trim().to_string())
        .filter(|b| !b.is_empty());
    text.or_else(|| {
        row.attachments.first().map(|a| {
            let name = a
                .transfer_name
                .as_deref()
                .or(a.filename.as_deref())
                .unwrap_or("attachment");
            format!("📎 {name}")
        })
    })
}

fn media_kind(mime: Option<&str>) -> &'static str {
    match mime.and_then(|m| m.split('/').next()) {
        Some("image") => "image",
        Some("video") => "video",
        Some("audio") => "audio",
        _ => "document",
    }
}

/// Emoji for a tapback type (2000-2007 add, 3000-3007 remove the same kind).
fn tapback_emoji(kind: i64) -> &'static str {
    match kind % 1000 {
        0 => "❤️",
        1 => "👍",
        2 => "👎",
        3 => "😂",
        4 => "‼️",
        5 => "❓",
        7 => "sticker",
        _ => "emoji",
    }
}

/// Fold a tapback into the reactions of the message it targets, as the
/// WhatsApp connector does, instead of storing it as a message.
fn apply_tapback(db: &Database, connection_id: &str, row: &ImessageRow) -> anyhow::Result<()> {
    let Some(target) = row.associated_guid.as_deref().map(|g| {
        // Stored as "p:<part>/<guid>" or "bp:<guid>".
        g.rsplit_once('/')
            .map(|(_, guid)| guid)
            .or_else(|| g.strip_prefix("bp:"))
            .unwrap_or(g)
    }) else {
        return Ok(());
    };
    let Some(original) =
        db.find_message_by_external_id(connection_id, &external_id(connection_id, target))?
    else {
        tracing::debug!(target, "tapback target not stored, skipping");
        return Ok(());
    };

    let sender = if row.is_from_me {
        "me".to_string()
    } else {
        row.handle.clone().unwrap_or_default()
    };
    let mut meta = original
        .metadata
        .clone()
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    let reactions = meta
        .as_object_mut()
        .expect("object checked above")
        .entry("reactions")
        .or_insert_with(|| serde_json::json!([]));
    if !reactions.is_array() {
        *reactions = serde_json::json!([]);
    }
    let list = reactions.as_array_mut().expect("array checked above");
    list.retain(|r| r.get("sender").and_then(|s| s.as_str()) != Some(sender.as_str()));
    if (2000..=2007).contains(&row.associated_type) {
        list.push(serde_json::json!({
            "emoji": tapback_emoji(row.associated_type),
            "sender": sender,
        }));
    }
    db.update_message_metadata(&original.id, &meta)?;
    Ok(())
}

fn edit_watermark_key() -> &'static str {
    "imessage_edit_watermark"
}

/// Re-read rows already synced that were edited or unsent since the last
/// pass, so Void shows the current text. The cursor alone reads a row once,
/// seconds after it is written. Returns the rows refreshed.
fn refresh_changed(
    db: &Database,
    connection_id: &str,
    db_path: &std::path::Path,
    now_unix: i64,
) -> anyhow::Result<usize> {
    let Some(cursor) = load_cursor(db, connection_id)? else {
        return Ok(0);
    };
    let watermark = db
        .get_sync_state(connection_id, edit_watermark_key())?
        .and_then(|v| v.parse::<i64>().ok());
    let Some(watermark) = watermark else {
        // First run: only changes from now on matter.
        db.set_sync_state(connection_id, edit_watermark_key(), &now_unix.to_string())?;
        return Ok(0);
    };

    let conn = store::open_read_only(db_path)?;
    let rows = store::fetch_changed_since(&conn, watermark, cursor, BATCH_SIZE)?;
    let mut refreshed = 0;
    let mut newest = watermark;
    for row in &rows {
        newest = newest.max(row.date_edited_unix).max(row.date_retracted_unix);
        if row.is_tapback() {
            continue;
        }
        let Some(existing) =
            db.find_message_by_external_id(connection_id, &external_id(connection_id, &row.guid))?
        else {
            continue;
        };
        let conv_external = conversation_key(row).unwrap_or_default();
        let message = build_message(
            connection_id,
            &existing.conversation_id,
            &conv_external,
            row,
            existing.metadata.as_ref(),
        );
        db.upsert_message(&Message {
            id: existing.id,
            ..message
        })?;
        refreshed += 1;
    }
    if newest > watermark {
        db.set_sync_state(connection_id, edit_watermark_key(), &newest.to_string())?;
    }
    Ok(refreshed)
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
