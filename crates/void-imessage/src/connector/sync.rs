//! Sync loop: mirror new rows of the local Messages store into Void.
//!
//! A file-system watcher on the store's directory triggers a pass as soon as
//! Messages writes; `void_core::poll::run_polling` runs the fallback interval
//! (first pass, error backoff, failure limit). The cursor is
//! `message.ROWID`, which Messages assigns monotonically, so a pass only ever
//! reads rows appended since the previous one (catch-up after downtime is the
//! first pass).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use void_core::db::Database;
use void_core::mentions::Member;
use void_core::models::{
    Conversation, ConversationKind, Delivery, DeliveryStatus, Message, DELETED_AT, DELIVERY,
    EDITED_AT,
};
use void_core::poll;
use void_core::reactions::ReactionChange;

use super::contacts::{ContactBook, Contacts};
use super::store::{self, AttachmentKind, ImessageRow, OutgoingState, StoreError};
use crate::CONNECTOR_ID;

/// Rows per batch. Each batch is read, stored and checkpointed on its own, so
/// a long catch-up can be cancelled between two batches.
const BATCH_SIZE: usize = 500;

/// Consecutive failed passes after which the sync gives up and returns an
/// error, so the supervisor reports it and restarts with backoff instead of
/// the connector looking alive while it ingests nothing (Full Disk Access
/// revoked, store moved, schema change after a macOS update).
const MAX_CONSECUTIVE_FAILURES: u32 = 10;

pub(super) async fn run_sync(
    db: &Arc<Database>,
    connection_id: &str,
    db_path: &std::path::Path,
    poll_interval_secs: u64,
    backfill_days: u64,
    contacts_dir: Option<PathBuf>,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    run_sync_with(
        db,
        connection_id,
        db_path,
        poll_interval_secs,
        backfill_days,
        contacts_dir,
        cancel,
        MAX_CONSECUTIVE_FAILURES,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_sync_with(
    db: &Arc<Database>,
    connection_id: &str,
    db_path: &std::path::Path,
    poll_interval_secs: u64,
    backfill_days: u64,
    contacts_dir: Option<PathBuf>,
    cancel: CancellationToken,
    max_failures: u32,
) -> anyhow::Result<()> {
    // Fail loudly and immediately on a permission problem rather than looping
    // silently forever: a connector that never ingests anything looks healthy
    // from the outside.
    if let Err(err @ StoreError::AccessDenied(_)) = store::open_read_only(db_path) {
        return Err(anyhow::anyhow!(err));
    }

    // Passes triggered by the watcher and by the fallback interval never
    // overlap; both count toward the same failure limit.
    let pass_lock = tokio::sync::Mutex::new(ContactBook::new(contacts_dir));
    let failures = std::sync::atomic::AtomicU32::new(0);
    let run_pass = || async {
        let mut book = pass_lock.lock().await;
        let started = chrono::Utc::now().timestamp();
        let result = run_pass_with_names(
            db,
            connection_id,
            db_path,
            backfill_days,
            &mut book,
            &cancel,
        )
        .await;
        match result {
            Ok(all_stored) => {
                failures.store(0, std::sync::atomic::Ordering::SeqCst);
                if all_stored {
                    void_core::sync::caught_up(db, connection_id, started);
                } else {
                    void_core::sync::missed_something(db, connection_id);
                }
                Ok(())
            }
            Err(e) => {
                void_core::sync::missed_something(db, connection_id);
                let n = failures.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                if n >= max_failures {
                    Err(poll::fatal(e.context(format!(
                        "iMessage sync failed {n} times in a row"
                    ))))
                } else {
                    Err(e)
                }
            }
        }
    };

    // Messages appends every new message to chat.db-wal: wake on that
    // instead of waiting for the next poll. The interval stays as a
    // fallback for missed events and for when no watcher can be created.
    let changed = Arc::new(tokio::sync::Notify::new());
    let watcher = match watch_store(db_path, Arc::clone(&changed)) {
        Ok(watcher) => {
            info!(connection_id, "watching the Messages store for changes");
            Some(watcher)
        }
        Err(e) => {
            warn!(connection_id, error = %e, "cannot watch the Messages store, polling only");
            None
        }
    };
    let on_change = async {
        if watcher.is_none() {
            return std::future::pending::<anyhow::Result<()>>().await;
        }
        let mut last_signature = store_signature(db_path);
        loop {
            changed.notified().await;
            // Debounce: one message touches the WAL and its index several
            // times.
            tokio::time::sleep(WATCH_DEBOUNCE).await;
            // Our own reads touch the shared-memory index too: only a change
            // of the database or its WAL is worth a pass, which also keeps
            // those reads from re-triggering us.
            let signature = store_signature(db_path);
            if signature == last_signature {
                continue;
            }
            // Taken before the pass: a write during it shows up next time.
            last_signature = signature;
            match run_pass().await {
                Err(e) if e.is::<poll::FatalPollError>() => return Err(e),
                Err(e) => error!(connection_id, error = %e, "iMessage pass failed"),
                Ok(()) => {}
            }
        }
    };

    // The fallback interval, the first pass (catch-up after downtime), error
    // backoff and the failure limit are the shared polling loop's.
    let spec = poll::PollSpec::new(
        format!("imessage:{connection_id}"),
        Duration::from_secs(poll_interval_secs),
    );
    let polling = poll::run_polling(spec, cancel.clone(), poll::PollHealth::new(), |ctx| {
        let run_pass = &run_pass;
        async move {
            if ctx.catching_up {
                if let Some(last) = ctx.last_success {
                    void_core::status!(
                        "[imessage:{connection_id}] sync idle since {last}, catching up"
                    );
                }
            }
            run_pass().await.map(|()| poll::PollOutcome::Continue)
        }
    });

    info!(connection_id, "running initial iMessage sync");
    let result = tokio::select! {
        result = polling => result,
        result = on_change => result,
        _ = cancel.cancelled() => Ok(()),
    };
    if cancel.is_cancelled() {
        info!(connection_id, "iMessage sync cancelled");
    }
    result
}

/// Delay between a store change and the pass it triggers.
const WATCH_DEBOUNCE: Duration = Duration::from_millis(300);

/// Watch the directory holding the store, non-recursively, and signal
/// `changed` when the database or its WAL changes.
///
/// The directory, not the file: the `-wal` file is deleted and recreated on
/// checkpoint, and a watch on a deleted file goes silent.
fn watch_store(
    db_path: &std::path::Path,
    changed: Arc<tokio::sync::Notify>,
) -> notify::Result<notify::RecommendedWatcher> {
    use notify::Watcher;

    let dir = db_path
        .parent()
        .ok_or_else(|| notify::Error::generic("the Messages store has no parent directory"))?
        .to_path_buf();
    let db_file = db_path.file_name().map(|n| n.to_os_string());
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let (Ok(event), Some(db_file)) = (res, db_file.as_deref()) {
            if is_store_change(&event.paths, db_file) {
                changed.notify_one();
            }
        }
    })?;
    watcher.watch(&dir, notify::RecursiveMode::NonRecursive)?;
    Ok(watcher)
}

/// Whether an event touches the store, its WAL or its shared-memory index.
/// FSEvents may report a commit only on the index (`-shm`), so all three
/// count; [`store_signature`] then tells a real write from a read.
fn is_store_change(paths: &[std::path::PathBuf], db_file: &std::ffi::OsStr) -> bool {
    let with_suffix = |suffix: &str| {
        let mut name = db_file.to_os_string();
        name.push(suffix);
        name
    };
    let (wal, shm) = (with_suffix("-wal"), with_suffix("-shm"));
    paths
        .iter()
        .filter_map(|p| p.file_name())
        .any(|name| name == db_file || name == wal.as_os_str() || name == shm.as_os_str())
}

/// Size and modification time of the store and its WAL: what a write
/// changes and a read does not.
type StoreSignature = [Option<(u64, SystemTime)>; 2];

fn store_signature(db_path: &std::path::Path) -> StoreSignature {
    let stat = |p: &std::path::Path| {
        std::fs::metadata(p)
            .ok()
            .and_then(|m| Some((m.len(), m.modified().ok()?)))
    };
    let mut wal = db_path.as_os_str().to_os_string();
    wal.push("-wal");
    [stat(db_path), stat(std::path::Path::new(&wal))]
}

/// One pass, with contact names. When Contacts changed (or was just loaded),
/// the names already stored are updated too. Returns whether no row is left
/// for the next pass: see [`CHAT_JOIN_GRACE_SECS`].
async fn run_pass_with_names(
    db: &Arc<Database>,
    connection_id: &str,
    db_path: &std::path::Path,
    backfill_days: u64,
    book: &mut ContactBook,
    cancel: &CancellationToken,
) -> anyhow::Result<bool> {
    let mut taken = std::mem::take(book);
    let (reloaded, returned) =
        tokio::task::spawn_blocking(move || (taken.refresh(), taken)).await?;
    *book = returned;
    let contacts = &book.contacts;
    poll_once(db, connection_id, db_path, backfill_days, contacts, cancel).await?;
    if reloaded {
        let (db, id, contacts) = (
            Arc::clone(db),
            connection_id.to_string(),
            Arc::clone(contacts),
        );
        let renamed =
            tokio::task::spawn_blocking(move || apply_contact_names(&db, &id, &contacts)).await?;
        // Cosmetic: must not stop messages from being synced.
        match renamed {
            Ok(n) if n > 0 => info!(connection_id, updated = n, "applied Contacts names"),
            Ok(_) => {}
            Err(e) => warn!(connection_id, error = %e, "could not apply Contacts names"),
        }
    }
    let (db, id, path) = (
        Arc::clone(db),
        connection_id.to_string(),
        db_path.to_path_buf(),
    );
    tokio::task::spawn_blocking(move || {
        let cursor = load_cursor(&db, &id)?.unwrap_or(0);
        Ok(store::fetch_since(&store::open_read_only(&path)?, cursor, 1)?.is_empty())
    })
    .await?
}

/// Give the conversations and senders already stored the name and picture of
/// their contact.
/// Returns the number of conversations and messages updated.
fn apply_contact_names(
    db: &Database,
    connection_id: &str,
    contacts: &Contacts,
) -> anyhow::Result<usize> {
    let mut updated = 0;
    for mut conv in
        db.list_conversations(Some(connection_id), Some(CONNECTOR_ID), i64::MAX, true)?
    {
        let name = match conv.kind {
            // `iMessage;-;<handle>`, or the bare handle.
            ConversationKind::Dm => contacts
                .name(chat_handle(&conv.external_id))
                .map(str::to_string),
            // An unnamed group is called after its participants' handles; a
            // display name contains no handle and is left alone.
            _ => conv.name.as_deref().map(|n| contacts.name_list(n)),
        };
        if name.is_some() && name != conv.name {
            conv.name = name;
            db.upsert_conversation(&conv)?;
            updated += 1;
        }
        if conv.kind == ConversationKind::Dm {
            let url = avatar_of(db, contacts, Some(chat_handle(&conv.external_id)))?;
            updated += usize::from(db.set_conversation_avatar(&conv.id, url.as_deref())?);
        }
    }
    updated += db.update_sender_names(connection_id, |sender| match sender {
        OWN_SENDER => Some(OWN_SENDER.to_string()),
        handle => contacts.name(handle).map(str::to_string),
    })?;
    let mut avatars = Vec::new();
    for sender in db.list_senders(connection_id)? {
        let url = avatar_of(db, contacts, Some(&sender))?;
        avatars.push((sender, url));
    }
    let avatars: Vec<_> = avatars
        .iter()
        .map(|(sender, url)| (sender.as_str(), url.as_deref()))
        .collect();
    updated += db.set_sender_avatars(connection_id, &avatars)?;
    Ok(updated)
}

/// Reference to the picture of the contact behind `handle`, stored if needed.
fn avatar_of(
    db: &Database,
    contacts: &Contacts,
    handle: Option<&str>,
) -> anyhow::Result<Option<String>> {
    match handle.and_then(|h| contacts.picture(h)) {
        Some(picture) => Ok(db.save_avatar(picture)?),
        None => Ok(None),
    }
}

/// The handle a 1:1 chat GUID ends with.
fn chat_handle(guid: &str) -> &str {
    guid.rsplit(';').next().unwrap_or(guid)
}

/// Who is in the chat `guid`, the user last.
pub(super) fn members(
    db_path: &Path,
    guid: &str,
    contacts: &Contacts,
) -> anyhow::Result<Vec<Member>> {
    let conn = store::open_read_only(db_path)?;
    let handles = store::chat_members(&conn, guid)?
        .ok_or_else(|| anyhow::anyhow!("the Messages store of this Mac has no such chat"))?;
    let others = handles.into_iter().map(|id| Member {
        name: contacts.name(&id).map(str::to_string),
        id,
        is_me: Some(false),
        ..Member::default()
    });
    let me = Member {
        id: OWN_SENDER.to_string(),
        is_me: Some(true),
        ..Member::default()
    };
    Ok(others.chain([me]).collect())
}

/// Sender of the messages sent from this account.
pub(super) const OWN_SENDER: &str = "me";

/// One pass: read everything past the cursor and store it, one batch at a
/// time. Each batch runs on the blocking pool (SQLite calls must not hold an
/// async worker), and cancellation is checked between batches, so a first
/// sync over a large store can be interrupted. Returns the rows read.
async fn poll_once(
    db: &Arc<Database>,
    connection_id: &str,
    db_path: &std::path::Path,
    backfill_days: u64,
    contacts: &Arc<Contacts>,
    cancel: &CancellationToken,
) -> anyhow::Result<usize> {
    let mut total = 0;
    while !cancel.is_cancelled() {
        let (db, id, path, contacts) = (
            Arc::clone(db),
            connection_id.to_string(),
            db_path.to_path_buf(),
            Arc::clone(contacts),
        );
        let now = chrono::Utc::now().timestamp();
        let read = tokio::task::spawn_blocking(move || {
            poll_batch(&db, &id, &path, backfill_days, &contacts, now)
        })
        .await??;
        if read == 0 {
            break;
        }
        total += read;
    }
    if !cancel.is_cancelled() {
        let (db, id, path, contacts) = (
            Arc::clone(db),
            connection_id.to_string(),
            db_path.to_path_buf(),
            Arc::clone(contacts),
        );
        let now = chrono::Utc::now().timestamp();
        let cancel = cancel.clone();
        tokio::task::spawn_blocking(move || {
            refresh_changed(&db, &id, &path, &contacts, now)?;
            follow_reads(&db, &id, &path)?;
            refresh_deliveries(&db, &id, &path)?;
            // Cosmetic: must not stop messages from being synced.
            if let Err(e) = drop_stored_decorations(&db, &id, &path, &contacts, &cancel) {
                warn!(connection_id = %id, error = %e, "could not clean the attachments of stored messages");
            }
            anyhow::Ok(())
        })
        .await??;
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
    contacts: &Contacts,
    now_unix: i64,
) -> anyhow::Result<usize> {
    poll_batch_with(
        db,
        connection_id,
        db_path,
        backfill_days,
        contacts,
        now_unix,
        |db, msgs| {
            db.upsert_messages(msgs)?;
            Ok(())
        },
    )
}

fn poll_batch_with(
    db: &Database,
    connection_id: &str,
    db_path: &std::path::Path,
    backfill_days: u64,
    contacts: &Contacts,
    now_unix: i64,
    write_messages: impl Fn(&Database, &[Message]) -> anyhow::Result<()>,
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
            // Everything already in the store when the first sync starts is
            // backfill: stored without firing hooks (CORE-04).
            let backfill_end = super::send::max_rowid(&conn)?;
            db.set_sync_state(connection_id, backfill_end_key(), &backfill_end.to_string())?;
            save_cursor(db, connection_id, cursor)?;
            cursor
        }
    };
    let backfill_end = db
        .get_sync_state(connection_id, backfill_end_key())?
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);

    let rows = store::fetch_since(&conn, cursor, BATCH_SIZE)?;
    let mut batch = Batch::new(cursor);
    // The cursor only moves past rows that were stored: a failure (a locked
    // void.db, a full disk) stops the batch at the last stored row and the
    // rest is read again on the next pass instead of being skipped for good.
    let result = (|| -> anyhow::Result<()> {
        for row in &rows {
            if row.chat_guid.is_none() && now_unix - row.date_unix < CHAT_JOIN_GRACE_SECS {
                break;
            }
            let backfill = row.rowid <= backfill_end;
            if backfill != batch.backfill {
                batch.flush(db, &write_messages)?;
                batch.backfill = backfill;
            }
            if row.is_tapback() {
                // The target may be in this batch: store it first.
                batch.flush(db, &write_messages)?;
                apply_tapback(db, connection_id, row)?;
                batch.done(row.rowid);
                continue;
            }
            match plan_row(db, connection_id, row, &batch.conversations, contacts)? {
                Some((conv, message)) => batch.add(conv, message, row.rowid),
                None => batch.skip(row.rowid),
            }
        }
        batch.flush(db, &write_messages)
    })();

    if batch.stored_up_to != cursor {
        save_cursor(db, connection_id, batch.stored_up_to)?;
        info!(
            connection_id,
            cursor = batch.stored_up_to,
            "ingested a batch of iMessage rows"
        );
    }
    if let Err(e) = result {
        error!(connection_id, error = %e, "could not store iMessage rows, will retry");
        return Err(e);
    }
    Ok(batch.rows_done)
}

/// Rows of one pass waiting to be written together: their conversations,
/// then their messages in a single transaction.
struct Batch {
    conversations: std::collections::HashMap<String, Conversation>,
    messages: Vec<Message>,
    /// Highest ROWID read since the last flush (written or skipped).
    pending_up_to: Option<i64>,
    /// Highest ROWID known to be stored: where the cursor may go.
    stored_up_to: i64,
    rows_done: usize,
    pending_rows: usize,
    /// Whether the pending rows are first-sync backfill (no hooks).
    backfill: bool,
}

impl Batch {
    fn new(cursor: i64) -> Self {
        Self {
            conversations: std::collections::HashMap::new(),
            messages: Vec::new(),
            pending_up_to: None,
            stored_up_to: cursor,
            rows_done: 0,
            pending_rows: 0,
            backfill: false,
        }
    }

    fn add(&mut self, conv: Conversation, message: Message, rowid: i64) {
        self.conversations.insert(conv.id.clone(), conv);
        self.messages.push(message);
        self.skip(rowid);
    }

    fn skip(&mut self, rowid: i64) {
        self.pending_up_to = Some(rowid);
        self.pending_rows += 1;
    }

    fn done(&mut self, rowid: i64) {
        self.stored_up_to = rowid;
        self.rows_done += 1;
    }

    fn flush(
        &mut self,
        db: &Database,
        write_messages: &impl Fn(&Database, &[Message]) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let Some(up_to) = self.pending_up_to else {
            return Ok(());
        };
        let write = || -> anyhow::Result<()> {
            for conv in self.conversations.values() {
                db.upsert_conversation(conv)?;
            }
            if !self.messages.is_empty() {
                write_messages(db, &self.messages)?;
            }
            Ok(())
        };
        if self.backfill {
            void_core::hooks::without_hooks_sync(write)?;
        } else {
            write()?;
        }
        self.conversations.clear();
        self.messages.clear();
        self.pending_up_to = None;
        self.stored_up_to = up_to;
        self.rows_done += self.pending_rows;
        self.pending_rows = 0;
        Ok(())
    }
}

/// What storing `row` takes: its conversation and message, or `None` for a
/// row that is skipped (no chat nor handle, already stored). Tapbacks are
/// handled by the caller. `pending` holds conversations of this batch not
/// written yet.
fn plan_row(
    db: &Database,
    connection_id: &str,
    row: &ImessageRow,
    pending: &std::collections::HashMap<String, Conversation>,
    contacts: &Contacts,
) -> anyhow::Result<Option<(Conversation, Message)>> {
    // A message with neither a chat nor a handle cannot be addressed or
    // displayed; Messages keeps such rows for internal bookkeeping.
    let Some(conv_external) = conversation_key(row) else {
        return Ok(None);
    };
    if db.message_exists(connection_id, &external_id(connection_id, &row.guid))? {
        return Ok(None);
    }

    let conv_id = format!("im_{connection_id}_{conv_external}");
    let existing = match pending.get(&conv_id) {
        Some(conv) => Some(conv.clone()),
        // Without its count, to keep the one stored.
        None => db.get_conversation(&conv_id)?.map(|conv| Conversation {
            unread_count: None,
            ..conv
        }),
    };
    let mut conv = conversation_for(
        existing,
        connection_id,
        &conv_id,
        &conv_external,
        row,
        contacts,
    );
    let mut message = build_message(connection_id, &conv_id, &conv_external, row, None, contacts);
    if !row.is_from_me {
        message.sender_avatar_url = avatar_of(db, contacts, row.handle.as_deref())?;
    }
    if conv.kind == ConversationKind::Dm && conv.metadata.is_none() {
        conv.metadata = avatar_of(db, contacts, Some(chat_handle(&conv_external)))?
            .map(|url| serde_json::json!({ "avatar_url": url }));
    }
    Ok(Some((conv, message)))
}

/// The conversation row to write for `row`.
///
/// The upsert replaces the name, so writing the row's handle each time made
/// a group take the name of whoever wrote last (NULL for my own messages).
/// An existing conversation keeps its name, unread count and mute state; the
/// name only follows a change of the chat's display name.
fn conversation_for(
    existing: Option<Conversation>,
    connection_id: &str,
    conv_id: &str,
    conv_external: &str,
    row: &ImessageRow,
    contacts: &Contacts,
) -> Conversation {
    let display_name = row
        .chat_display_name
        .clone()
        .filter(|n| !n.trim().is_empty());
    let is_group = store::is_group_chat(row.chat_style, conv_external);
    match existing {
        Some(mut conv) => {
            conv.last_message_at = conv.last_message_at.max(Some(row.date_unix));
            if let Some(name) = display_name {
                conv.name = Some(name);
            }
            conv
        }
        None => Conversation {
            id: conv_id.to_string(),
            connection_id: connection_id.to_string(),
            connector: CONNECTOR_ID.to_string(),
            external_id: conv_external.to_string(),
            name: display_name
                .or_else(|| {
                    if is_group {
                        row.chat_participants
                            .as_deref()
                            .filter(|p| !p.is_empty())
                            .map(|p| contacts.name_list(p))
                    } else {
                        contacts
                            .name(chat_handle(conv_external))
                            .or(row.handle.as_deref().filter(|h| !h.is_empty()))
                            .map(str::to_string)
                    }
                })
                .or_else(|| Some(conv_external.to_string())),
            kind: if is_group {
                ConversationKind::Group
            } else {
                ConversationKind::Dm
            },
            last_message_at: Some(row.date_unix),
            unread_count: row.is_read.map(|_| 0),
            is_muted: false,
            metadata: None,
        },
    }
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
    contacts: &Contacts,
) -> Message {
    let sender = if row.is_from_me {
        OWN_SENDER.to_string()
    } else {
        row.handle
            .clone()
            .unwrap_or_else(|| conv_external.to_string())
    };

    // On my own messages `handle` is the recipient, not the sender.
    let sender_name = if row.is_from_me {
        Some(OWN_SENDER.to_string())
    } else {
        row.handle
            .as_deref()
            .map(|h| contacts.name(h).unwrap_or(h).to_string())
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
                    "guid": a.guid,
                    "filename": a.filename,
                    "transfer_name": a.transfer_name,
                    "mime_type": a.mime_type,
                    "total_bytes": a.total_bytes,
                })
            })
            .collect();
    }
    if row.date_edited_unix > 0 {
        metadata[EDITED_AT] = row.date_edited_unix.into();
    }
    if row.date_retracted_unix > 0 {
        metadata["retracted"] = true.into();
        metadata[DELETED_AT] = row.date_retracted_unix.into();
    }
    if let Some(delivery) = delivery_of(&row.outgoing, row.date_unix).filter(|_| row.is_from_me) {
        metadata[DELIVERY] = serde_json::json!(delivery);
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
        sender_name,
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
        is_from_me: Some(row.is_from_me),
        is_read: row.is_read.filter(|_| !row.is_from_me),
        mentions: None,
    }
}

/// Text of a message. Messages puts U+FFFC (object replacement) where an
/// attachment sits; a photo-only message is nothing but that character. A
/// message that is only a sticker or app data has no attachment to name.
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
    .or_else(|| {
        row.decoration.map(|kind| match kind {
            AttachmentKind::Sticker => "🖼️ Sticker".to_string(),
            _ => "🧩 iMessage app".to_string(),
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

/// Emoji for a tapback (types 2000-2007 add, 3000-3007 remove the same kind).
fn tapback_emoji(row: &ImessageRow) -> &str {
    match row.associated_type % 1000 {
        0 => "❤️",
        1 => "👍",
        2 => "👎",
        3 => "😂",
        4 => "‼️",
        5 => "❓",
        7 => "sticker",
        // Any other emoji, named in its own column when macOS has one.
        _ => row
            .associated_emoji
            .as_deref()
            .filter(|emoji| !emoji.is_empty())
            .unwrap_or("emoji"),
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
        OWN_SENDER.to_string()
    } else {
        row.handle.clone().unwrap_or_default()
    };
    let adds = (2000..=2007).contains(&row.associated_type);
    if !adds && !is_stored_tapback(original.metadata.as_ref(), &sender, row) {
        tracing::debug!(target, "removed tapback is not the stored one, skipping");
        return Ok(());
    }
    let change = ReactionChange::Single {
        sender,
        aliases: Vec::new(),
        sender_name: None,
        is_from_me: row.is_from_me,
        emoji: adds.then(|| tapback_emoji(row).to_string()),
    };
    db.apply_reaction_change(&original.id, &change)?;
    Ok(())
}

/// Whether the tapback that `row` removes is the one stored for `sender`.
/// Someone who changes their tapback adds the new one and removes the old
/// one, in either order: the removal must not take the new one away.
fn is_stored_tapback(
    metadata: Option<&serde_json::Value>,
    sender: &str,
    row: &ImessageRow,
) -> bool {
    let removed = tapback_emoji(row);
    metadata
        .and_then(|m| m["reactions"].as_array())
        .into_iter()
        .flatten()
        .filter(|r| r["sender"] == sender)
        .any(|r| {
            // "emoji" stands for a custom one whose character is not known.
            r["emoji"] == removed
                || row.associated_type == 3006 && (removed == "emoji" || r["emoji"] == "emoji")
        })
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
    contacts: &Contacts,
    now_unix: i64,
) -> anyhow::Result<usize> {
    let Some(cursor) = load_cursor(db, connection_id)? else {
        return Ok(0);
    };
    let watermark = db
        .get_sync_state(connection_id, edit_watermark_key())?
        .and_then(|v| v.parse::<i64>().ok());
    let watermark = match watermark {
        // Nanoseconds, like the dates it is compared with: cut to seconds, it
        // stays below the last change, which is then read on every pass.
        Some(apple_ns) if apple_ns > store::NANOSECOND_THRESHOLD => apple_ns,
        // Unix seconds, written by void 1.6 and older.
        Some(unix) => store::unix_to_apple_ns(unix),
        None => {
            // First run: only changes from now on matter.
            let now = store::unix_to_apple_ns(now_unix);
            db.set_sync_state(connection_id, edit_watermark_key(), &now.to_string())?;
            return Ok(0);
        }
    };

    let conn = store::open_read_only(db_path)?;
    let rows = store::fetch_changed_since(&conn, watermark, cursor, BATCH_SIZE)?;
    let mut refreshed = 0;
    let mut newest = watermark;
    for row in &rows {
        newest = newest.max(row.changed_apple_ns);
        refreshed += usize::from(rewrite_stored(db, connection_id, row, contacts)?);
    }
    if newest > watermark {
        db.set_sync_state(connection_id, edit_watermark_key(), &newest.to_string())?;
    }
    Ok(refreshed)
}

/// Newest unread messages looked at in each pass.
const NEWEST_UNREAD: usize = 200;

/// Follow what the user reads in Messages, and what they mark as unread: this
/// changes `is_read` of rows the cursor is past.
fn follow_reads(
    db: &Database,
    connection_id: &str,
    db_path: &std::path::Path,
) -> anyhow::Result<()> {
    /// Messages stored by a version that did not know `is_read`.
    const LEARNT_KEY: &str = "imessage_read_state_learnt";
    let learnt = db.get_sync_state(connection_id, LEARNT_KEY)?.is_some();
    let conn = store::open_read_only(db_path)?;
    let mut ids = db.unread_message_ids(connection_id, false)?;
    if !learnt {
        ids.extend(db.unread_message_ids(connection_id, true)?);
    }
    let prefix = external_id(connection_id, "");
    let by_guid: std::collections::HashMap<&str, &str> = ids
        .iter()
        .filter_map(|(id, external)| Some((external.strip_prefix(&prefix)?, id.as_str())))
        .collect();
    let guids: Vec<&str> = by_guid.keys().copied().collect();
    for (guid, is_read) in store::read_states(&conn, &guids)? {
        db.set_message_read(by_guid[guid.as_str()], is_read)?;
    }
    for guid in store::newest_unread(&conn, NEWEST_UNREAD)? {
        if by_guid.contains_key(guid.as_str()) {
            continue;
        }
        let external = external_id(connection_id, &guid);
        if let Some(message) = db.find_message_by_external_id(connection_id, &external)? {
            if message.is_read == Some(true) {
                db.set_message_read(&message.id, false)?;
            }
        }
    }
    if !learnt {
        db.set_sync_state(connection_id, LEARNT_KEY, "1")?;
    }
    Ok(())
}

/// The status of a message the user sent at `sent_at`. `None` while Messages
/// is still sending it.
fn delivery_of(state: &OutgoingState, sent_at: i64) -> Option<Delivery> {
    let time = |at: i64| (at > 0).then_some(at);
    let (status, at) = if state.date_read_unix > 0 {
        (DeliveryStatus::Read, time(state.date_read_unix))
    } else if state.is_delivered || state.date_delivered_unix > 0 {
        (DeliveryStatus::Delivered, time(state.date_delivered_unix))
    } else if state.error != 0 {
        (DeliveryStatus::Failed, None)
    } else if state.is_sent {
        (DeliveryStatus::Sent, time(sent_at))
    } else {
        return None;
    };
    Some(Delivery::new(status, at))
}

/// Follow the status of the user's latest messages, which changes after they
/// were stored. Nothing dates every change, and a receipt can arrive late with
/// an old date: what is compared is a digest of all of them, so a pass where
/// none changed does not look at the stored messages.
fn refresh_deliveries(
    db: &Database,
    connection_id: &str,
    db_path: &std::path::Path,
) -> anyhow::Result<usize> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    const DIGEST_KEY: &str = "imessage_delivery_digest";

    let Some(cursor) = load_cursor(db, connection_id)? else {
        return Ok(0);
    };
    let outgoing = store::fetch_outgoing(&store::open_read_only(db_path)?, cursor)?;
    let mut hasher = DefaultHasher::new();
    outgoing.hash(&mut hasher);
    let digest = hasher.finish().to_string();
    if db.get_sync_state(connection_id, DIGEST_KEY)?.as_deref() == Some(digest.as_str()) {
        return Ok(0);
    }
    let current: Vec<_> = outgoing
        .iter()
        .filter_map(|(guid, sent_at, state)| {
            let delivery = delivery_of(state, *sent_at)?;
            Some((external_id(connection_id, guid), delivery))
        })
        .collect();
    let changed = db.update_deliveries(connection_id, &current)?;
    db.set_sync_state(connection_id, DIGEST_KEY, &digest)?;
    Ok(changed)
}

/// Write `row` again over the message already stored for it. Returns `false`
/// when there is none.
fn rewrite_stored(
    db: &Database,
    connection_id: &str,
    row: &ImessageRow,
    contacts: &Contacts,
) -> anyhow::Result<bool> {
    if row.is_tapback() {
        return Ok(false);
    }
    let Some(existing) =
        db.find_message_by_external_id(connection_id, &external_id(connection_id, &row.guid))?
    else {
        return Ok(false);
    };
    let conv_external = conversation_key(row).unwrap_or_default();
    let message = build_message(
        connection_id,
        &existing.conversation_id,
        &conv_external,
        row,
        existing.metadata.as_ref(),
        contacts,
    );
    db.upsert_message(&Message {
        id: existing.id,
        ..message
    })?;
    Ok(true)
}

/// Once per connection: messages stored before stickers and link previews
/// were left out of `metadata.attachments` still list them. Write them again.
fn drop_stored_decorations(
    db: &Database,
    connection_id: &str,
    db_path: &std::path::Path,
    contacts: &Contacts,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    const DONE_KEY: &str = "imessage_decorations_dropped";
    if db.get_sync_state(connection_id, DONE_KEY)?.as_deref() == Some("1") {
        return Ok(());
    }
    let Some(max_rowid) = load_cursor(db, connection_id)? else {
        return Ok(());
    };
    let conn = store::open_read_only(db_path)?;
    let mut after = 0;
    loop {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let rows = store::fetch_decorated(&conn, after, max_rowid, BATCH_SIZE)?;
        let Some(last) = rows.last() else { break };
        after = last.rowid;
        for row in &rows {
            rewrite_stored(db, connection_id, row, contacts)?;
        }
    }
    db.set_sync_state(connection_id, DONE_KEY, "1")?;
    Ok(())
}

/// Highest ROWID of the store when the first sync started: rows up to it
/// are history, not new messages.
fn backfill_end_key() -> &'static str {
    "imessage_backfill_end"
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
