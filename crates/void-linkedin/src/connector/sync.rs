use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use void_core::db::Database;
use void_core::models::{Conversation, ConversationKind, Message, DELIVERY};
use void_core::poll::{
    fatal, run_polling, FatalPollError, PollContext, PollHealth, PollOutcome, PollSpec,
};
use void_core::progress::BackfillProgress;
use void_core::remote_changes::{drain, unix_now};

use crate::api::{UnipileChat, UnipileClient, UnipileMessage};
use crate::error::LinkedInError;
use crate::voyager::random_up_to;

use super::changes::UnipileChanges;
use super::extract;
use super::native::API_WARNING_KEY;
use super::posts_sync;
use super::profiles::{build_message_metadata, ProfileCache};
use super::unipile_invitations;

const CHAT_PAGE_LIMIT: u32 = 100;
const MESSAGE_PAGE_LIMIT: u32 = 100;

struct SyncCtx<'a> {
    client: &'a UnipileClient,
    account_id: &'a str,
    db: &'a Arc<Database>,
    connection_id: &'a str,
    profile_cache: &'a mut ProfileCache,
}

/// ISO 8601 UTC timestamp for Unipile `after` filters (messages/chats newer than this).
pub(super) fn backfill_cutoff_iso(backfill_days: u64) -> String {
    let cutoff = chrono::Utc::now() - chrono::Duration::days(backfill_days as i64);
    cutoff.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Poll Unipile every `poll_interval_secs` on the shared loop
/// (`void_core::poll`).
///
/// Until the first backfill succeeded, every poll retries it. After that, a
/// poll after a gap (start-up, sleep, failures) is a catch-up with progress,
/// any other one an incremental sync. A rejected API key ends the loop.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_sync(
    client: &UnipileClient,
    account_id: &str,
    db: &Arc<Database>,
    connection_id: &str,
    poll_interval_secs: u64,
    backfill_days: u64,
    full_comment_walk_secs: i64,
    health: PollHealth,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    let profile_cache = tokio::sync::Mutex::new(ProfileCache::default());
    let profile_cache = &profile_cache;
    let spec = PollSpec::new(
        format!("linkedin:{connection_id}"),
        Duration::from_secs(poll_interval_secs),
    )
    .persist_in(Arc::clone(db), connection_id);
    run_polling(spec, cancel, health, |ctx: PollContext| async move {
        let mut profile_cache = profile_cache.lock().await;
        let started = chrono::Utc::now().timestamp();
        let result = poll_once(
            client,
            account_id,
            db,
            connection_id,
            PostsWindow {
                backfill_days,
                full_comment_walk_secs,
            },
            &mut profile_cache,
            &ctx,
        )
        .await
        .map_err(|e| match e.downcast_ref::<LinkedInError>() {
            Some(LinkedInError::Auth(_)) => fatal(e),
            _ => e,
        });
        if !result.as_ref().is_err_and(|e| e.is::<FatalPollError>()) {
            make_waiting_changes(client, account_id, db, connection_id).await;
        }
        match &result {
            Ok(()) if !ctx.cancel.is_cancelled() => {
                void_core::sync::caught_up(db, connection_id, started);
            }
            _ => void_core::sync::missed_something(db, connection_id),
        }
        result?;
        Ok(PollOutcome::Continue)
    })
    .await
}

/// Answers to invitations and reactions that could not be given at once.
async fn make_waiting_changes(
    client: &UnipileClient,
    account_id: &str,
    db: &Database,
    connection_id: &str,
) {
    let service = UnipileChanges {
        client: client.clone(),
        account_id: account_id.to_string(),
    };
    // As without Unipile, which has no limits of its own.
    let spacing = Duration::from_secs(5) + random_up_to(Duration::from_secs(7));
    if let Err(e) = drain(db, connection_id, &service, true, spacing, &unix_now).await {
        warn!(connection_id, error = %e, "waiting changes not made");
    }
}

/// How far back posts are read, and how often an unchanged post is walked
/// again (POLL-17).
#[derive(Clone, Copy)]
pub(super) struct PostsWindow {
    pub backfill_days: u64,
    pub full_comment_walk_secs: i64,
}

#[cfg(test)]
impl PostsWindow {
    /// `days` of posts, full walks at the default interval.
    pub(super) fn days(backfill_days: u64) -> Self {
        Self {
            backfill_days,
            full_comment_walk_secs: 6 * 3600,
        }
    }
}

async fn poll_once(
    client: &UnipileClient,
    account_id: &str,
    db: &Arc<Database>,
    connection_id: &str,
    window: PostsWindow,
    profile_cache: &mut ProfileCache,
    ctx: &PollContext,
) -> anyhow::Result<()> {
    let backfill_days = window.backfill_days;
    let cancel = &ctx.cancel;
    learn_own_id(client, account_id, db, connection_id, profile_cache).await;
    // The messages go on without the invitations.
    let invitations = unipile_invitations::sync(client, account_id, db, connection_id).await;
    report_invitations(db, connection_id, invitations)?;
    if db.get_sync_state(connection_id, "backfill_done")?.is_none() {
        info!(
            connection_id,
            backfill_days,
            after = %backfill_cutoff_iso(backfill_days),
            "starting LinkedIn backfill via Unipile"
        );
        // History, not news: no `new_message` hook fires for it (CORE-04).
        void_core::hooks::without_hooks(backfill_all(
            client,
            account_id,
            db,
            connection_id,
            backfill_days,
            profile_cache,
            cancel,
        ))
        .await?;
        if !cancel.is_cancelled() {
            let from = cutoff_secs(backfill_days).to_string();
            db.set_sync_state(connection_id, HISTORY_FROM_KEY, &from)?;
            db.set_sync_state(connection_id, "backfill_done", "1")?;
            info!(connection_id, "LinkedIn backfill complete");
            void_core::status!("[linkedin:{connection_id}] listening for new messages");
        }
        return Ok(());
    }

    let from = db
        .get_sync_state(connection_id, HISTORY_FROM_KEY)?
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| cutoff_secs(DEFAULT_BACKFILL_DAYS));
    if ctx.catching_up {
        catch_up_all(
            client,
            account_id,
            db,
            connection_id,
            window,
            profile_cache,
            cancel,
        )
        .await
    } else {
        let after = effective_after_iso(db, connection_id, backfill_days);
        sync_incremental(
            client,
            account_id,
            db,
            connection_id,
            after.as_deref(),
            window,
            profile_cache,
            cancel,
        )
        .await
    }?;

    // `linkedin_backfill_days` was raised: read the period that is missing,
    // after the new messages, so that those do fire hooks.
    let oldest = cutoff_secs(backfill_days);
    if from > oldest + 3600 && !cancel.is_cancelled() {
        void_core::status!(
            "[linkedin:{connection_id}] reading the last {backfill_days} days again: \
             linkedin_backfill_days was raised"
        );
        void_core::hooks::without_hooks(backfill_all(
            client,
            account_id,
            db,
            connection_id,
            backfill_days,
            profile_cache,
            cancel,
        ))
        .await?;
        if !cancel.is_cancelled() {
            db.set_sync_state(connection_id, HISTORY_FROM_KEY, &oldest.to_string())?;
        }
    }
    Ok(())
}

/// Remember who the member is, asked once per run: the messages go on without
/// it, and the next poll asks again.
async fn learn_own_id(
    client: &UnipileClient,
    account_id: &str,
    db: &Database,
    connection_id: &str,
    profile_cache: &mut ProfileCache,
) {
    if profile_cache.knows_owner() {
        return;
    }
    let learnt = async {
        let owner = profile_cache.owner(client, account_id).await?;
        if let Some(me) = owner.identity() {
            db.learn_identity(connection_id, crate::CONNECTOR_ID, &me)?;
        }
        anyhow::Ok(())
    };
    if let Err(e) = learnt.await {
        warn!(connection_id, error = %e, "cannot read who the LinkedIn member is");
    }
}

/// Log why the invitations could not be read. When it is because of the shape
/// of Unipile's answer, `void inbox` says so too, until they are read again.
fn report_invitations(
    db: &Database,
    connection_id: &str,
    result: anyhow::Result<bool>,
) -> anyhow::Result<()> {
    let warning = match result {
        Ok(false) => return Ok(()),
        Ok(true) => String::new(),
        Err(e) => {
            warn!(connection_id, error = %e, "LinkedIn invitations sync failed");
            match e.downcast_ref() {
                Some(LinkedInError::Decode(_)) => {
                    format!("the LinkedIn invitations cannot be read until void is updated: {e}")
                }
                _ => return Ok(()),
            }
        }
    };
    let stored = db.get_sync_state(connection_id, API_WARNING_KEY)?;
    if stored.unwrap_or_default() != warning {
        db.set_sync_state(connection_id, API_WARNING_KEY, &warning)?;
    }
    Ok(())
}

/// sync_state key: start of the period read so far, in unix seconds. Absent
/// from what was synced before void kept it: the default window is assumed.
const HISTORY_FROM_KEY: &str = "linkedin_history_from";
const DEFAULT_BACKFILL_DAYS: u64 = 15;

fn cutoff_secs(backfill_days: u64) -> i64 {
    let days = i64::try_from(backfill_days).unwrap_or(i64::MAX);
    chrono::Utc::now().timestamp() - days.saturating_mul(86_400)
}

/// sync_state key: Unipile `after` filter for the next chat walk.
///
/// Written only once a whole walk succeeded, as the walk's *start* time
/// minus [`WATERMARK_OVERLAP`]. It used to be derived from the newest stored
/// message, so a walk that failed or was cancelled after storing a newer
/// message in one chat skipped the older unread messages of the chats it had
/// not reached yet, for good.
const CHATS_WATERMARK_KEY: &str = "linkedin_chats_after";

/// Re-read this much before the previous walk's start: messages that landed
/// while it ran. Dedup by external id makes the overlap harmless.
const WATERMARK_OVERLAP_SECS: i64 = 5 * 60;

fn to_iso(t: chrono::DateTime<chrono::Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// The `after` filter of the next walk: the stored watermark, never older
/// than the configured backfill window.
fn effective_after_iso(db: &Database, connection_id: &str, backfill_days: u64) -> Option<String> {
    let cutoff = backfill_cutoff_iso(backfill_days);
    match db
        .get_sync_state(connection_id, CHATS_WATERMARK_KEY)
        .ok()
        .flatten()
    {
        Some(mark) if mark.as_str() > cutoff.as_str() => Some(mark),
        _ => Some(cutoff),
    }
}

/// Record a complete walk that started at `started`.
fn advance_watermark(
    db: &Database,
    connection_id: &str,
    started: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<()> {
    let mark = to_iso(started - chrono::Duration::seconds(WATERMARK_OVERLAP_SECS));
    db.set_sync_state(connection_id, CHATS_WATERMARK_KEY, &mark)?;
    Ok(())
}

async fn backfill_all(
    client: &UnipileClient,
    account_id: &str,
    db: &Arc<Database>,
    connection_id: &str,
    backfill_days: u64,
    profile_cache: &mut ProfileCache,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let after = backfill_cutoff_iso(backfill_days);
    sync_chats_with_progress(ChatSyncParams {
        client,
        account_id,
        db,
        connection_id,
        after: after.as_str(),
        profile_cache,
        cancel,
        show_progress: true,
    })
    .await?;

    if let Err(e) = posts_sync::sync_posts_backfill(
        client,
        account_id,
        db,
        connection_id,
        backfill_days,
        profile_cache,
        cancel,
    )
    .await
    {
        warn!(connection_id, error = %e, "LinkedIn post comments backfill failed");
    }

    Ok(())
}

async fn catch_up_all(
    client: &UnipileClient,
    account_id: &str,
    db: &Arc<Database>,
    connection_id: &str,
    window: PostsWindow,
    profile_cache: &mut ProfileCache,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let backfill_days = window.backfill_days;
    let after = effective_after_iso(db, connection_id, backfill_days)
        .unwrap_or_else(|| backfill_cutoff_iso(backfill_days));
    void_core::status!("[linkedin:{connection_id}] catch-up — syncing chats since {after}");
    sync_chats_with_progress(ChatSyncParams {
        client,
        account_id,
        db,
        connection_id,
        after: after.as_str(),
        profile_cache,
        cancel,
        show_progress: true,
    })
    .await?;

    if let Err(e) = posts_sync::sync_posts_incremental(
        client,
        account_id,
        db,
        connection_id,
        window,
        profile_cache,
        cancel,
    )
    .await
    {
        warn!(connection_id, error = %e, "LinkedIn post comments catch-up failed");
    }

    Ok(())
}

struct ChatSyncParams<'a> {
    client: &'a UnipileClient,
    account_id: &'a str,
    db: &'a Arc<Database>,
    connection_id: &'a str,
    after: &'a str,
    profile_cache: &'a mut ProfileCache,
    cancel: &'a CancellationToken,
    show_progress: bool,
}

async fn sync_chats_with_progress(params: ChatSyncParams<'_>) -> anyhow::Result<()> {
    let ChatSyncParams {
        client,
        account_id,
        db,
        connection_id,
        after,
        profile_cache,
        cancel,
        show_progress,
    } = params;

    let started = chrono::Utc::now();
    let mut progress =
        show_progress.then(|| BackfillProgress::new(&format!("linkedin:{connection_id}"), "chats"));
    let mut chat_cursor: Option<String> = None;
    let mut chat_count = 0u64;

    loop {
        if cancel.is_cancelled() {
            break;
        }

        let page = client
            .list_chats(
                account_id,
                chat_cursor.as_deref(),
                Some(after),
                CHAT_PAGE_LIMIT,
            )
            .await?;

        for chat in &page.items {
            if cancel.is_cancelled() {
                break;
            }
            sync_chat_messages(
                &mut SyncCtx {
                    client,
                    account_id,
                    db,
                    connection_id,
                    profile_cache,
                },
                chat,
                Some(after),
                cancel,
            )
            .await?;
            chat_count += 1;
            if let Some(ref mut p) = progress {
                p.inc(1);
            }
        }

        chat_cursor = page.cursor;
        if chat_cursor.is_none() {
            break;
        }
    }

    if let Some(p) = progress {
        p.finish();
    }
    if !cancel.is_cancelled() {
        advance_watermark(db, connection_id, started)?;
    }
    info!(
        connection_id,
        chats = chat_count,
        since = after,
        "LinkedIn chat sync finished"
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn sync_incremental(
    client: &UnipileClient,
    account_id: &str,
    db: &Arc<Database>,
    connection_id: &str,
    after: Option<&str>,
    window: PostsWindow,
    profile_cache: &mut ProfileCache,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let backfill_days = window.backfill_days;
    // The same chat walk as a catch-up, without the progress bar.
    let after = after
        .map(str::to_string)
        .unwrap_or_else(|| backfill_cutoff_iso(backfill_days));
    sync_chats_with_progress(ChatSyncParams {
        client,
        account_id,
        db,
        connection_id,
        after: &after,
        profile_cache,
        cancel,
        show_progress: false,
    })
    .await?;
    if let Err(e) = follow_reads(client, db, connection_id, cancel).await {
        warn!(connection_id, error = %e, "could not follow what is read on LinkedIn");
    }

    if let Err(e) = posts_sync::sync_posts_incremental(
        client,
        account_id,
        db,
        connection_id,
        window,
        profile_cache,
        cancel,
    )
    .await
    {
        warn!(connection_id, error = %e, "LinkedIn post comments incremental sync failed");
    }

    Ok(())
}

/// Chats asked about at each poll, and how long after their last message.
const FOLLOWED_CHATS: i64 = 20;
const FOLLOWED_DAYS: i64 = 7;

/// Reading a chat on LinkedIn gives it no new activity, so the walk does not
/// see it: ask about those that void has as unread.
async fn follow_reads(
    client: &UnipileClient,
    db: &Database,
    connection_id: &str,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let since = unix_now() - FOLLOWED_DAYS * 86_400;
    for conv in db.conversations_to_follow(connection_id, since, FOLLOWED_CHATS)? {
        if cancel.is_cancelled() {
            break;
        }
        if super::send::is_post_conversation(&conv.external_id)
            || super::invitations::is_invitation(connection_id, &conv.external_id)
        {
            continue;
        }
        let id = super::send::chat_id_from_conv_external(connection_id, &conv.external_id)?;
        let chat = client.get_chat(&id).await?;
        // A message may have come between the walk and this request.
        let count = chat.unread_count.map(i64::from);
        if count.is_some_and(|n| conv.unread_count.is_none_or(|stored| n < stored)) {
            db.set_unread_count(&conv.id, count.unwrap_or_default())?;
        }
    }
    Ok(())
}

async fn sync_chat_messages(
    ctx: &mut SyncCtx<'_>,
    chat: &UnipileChat,
    after: Option<&str>,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let conv_external_id = format!("linkedin_{}_{}", ctx.connection_id, chat.id);
    let conv_id = format!("{}-{}", ctx.connection_id, chat.id);

    let kind = match chat.r#type {
        Some(1) => ConversationKind::Group,
        Some(2) => ConversationKind::Channel,
        _ => ConversationKind::Dm,
    };

    let conv_name = resolve_conversation_name(ctx, chat).await;

    let conv = Conversation {
        id: conv_id.clone(),
        connection_id: ctx.connection_id.to_string(),
        connector: "linkedin".to_string(),
        external_id: conv_external_id.clone(),
        name: conv_name,
        kind,
        last_message_at: chat
            .timestamp
            .as_deref()
            .map(|ts| extract::parse_timestamp(Some(ts))),
        // Set once its messages are stored.
        unread_count: None,
        is_muted: false,
        metadata: None,
    };
    ctx.db.upsert_conversation(&conv)?;

    // As it was before this walk, which reads the most recent first.
    let last = ctx.db.last_message_in_conversation(&conv_id)?;
    let mut msg_cursor: Option<String> = None;

    loop {
        if cancel.is_cancelled() {
            break;
        }

        let read_at = unix_now();
        let page = ctx
            .client
            .list_chat_messages(&chat.id, msg_cursor.as_deref(), after, MESSAGE_PAGE_LIMIT)
            .await?;

        for msg in page.items {
            if msg.deleted.unwrap_or(false) && !msg.id.is_empty() {
                // LinkedIn does not say when.
                let external_id = format!("linkedin_{}_{}", ctx.connection_id, msg.id);
                let stored = ctx
                    .db
                    .find_message_by_external_id(ctx.connection_id, &external_id)?;
                if let Some(stored) = stored {
                    let now = chrono::Utc::now().timestamp();
                    ctx.db.mark_message_deleted(&stored.id, now)?;
                }
            }
            if !msg.is_syncable() {
                continue;
            }
            if let Some(reactions) = extract::reactions(&msg) {
                let id = format!("{}-{}", ctx.connection_id, msg.id);
                ctx.db.store_reactions(&id, &reactions, read_at)?;
            }
            ingest_message(ctx, &conv_id, &conv_external_id, chat, &msg, last.as_ref()).await?;
        }

        msg_cursor = page.cursor;
        if msg_cursor.is_none() {
            break;
        }
    }
    if let Some(unread) = chat.unread_count.filter(|_| !cancel.is_cancelled()) {
        ctx.db.set_unread_count(&conv_id, unread.into())?;
    }

    Ok(())
}

async fn resolve_conversation_name(ctx: &mut SyncCtx<'_>, chat: &UnipileChat) -> Option<String> {
    if let Some(name) = chat.name.as_ref().filter(|n| !n.is_empty()) {
        return Some(name.clone());
    }
    let provider_id = chat.attendee_provider_id.as_deref()?;
    let profile = ctx
        .profile_cache
        .resolve_provider(ctx.client, ctx.account_id, provider_id, None)
        .await;
    Some(profile.display_name)
}

async fn ingest_message(
    ctx: &mut SyncCtx<'_>,
    conv_id: &str,
    conv_external_id: &str,
    chat: &UnipileChat,
    msg: &UnipileMessage,
    last: Option<&Message>,
) -> anyhow::Result<()> {
    let msg_external_id = format!("linkedin_{}_{}", ctx.connection_id, msg.id);
    let delivery = extract::extract_delivery(msg, chat.r#type == Some(1));

    // A stored message is rewritten only when its sender is still shown as
    // the raw provider id (the profile lookup failed when it was stored).
    let repair = match ctx
        .db
        .find_message_by_external_id(ctx.connection_id, &msg_external_id)?
    {
        Some(existing) if existing.sender_name.as_deref() != Some(existing.sender.as_str()) => {
            if let Some(delivery) = delivery {
                ctx.db
                    .update_deliveries(ctx.connection_id, &[(msg_external_id, delivery)])?;
            }
            return Ok(());
        }
        Some(_) => true,
        None => false,
    };

    let profile = ctx
        .profile_cache
        .resolve(ctx.client, ctx.account_id, msg)
        .await;
    let mut void_msg = message_to_void(msg, ctx.connection_id, conv_id, conv_external_id, &profile);
    if let Some(delivery) = delivery {
        void_msg
            .metadata
            .get_or_insert_with(|| serde_json::json!({}))[DELIVERY] = serde_json::json!(delivery);
    }
    // History read once the window is larger must not bring an archived
    // conversation back, nor must a message of the user.
    let own = msg.is_sender == Some(true);
    void_msg.is_archived =
        last.is_some_and(|m| m.is_archived && (own || void_msg.timestamp < m.timestamp - 86_400));
    ctx.db.upsert_message(&void_msg)?;
    if repair {
        return Ok(());
    }

    let conv_name = chat
        .name
        .as_deref()
        .or(void_msg.sender_name.as_deref())
        .unwrap_or("LinkedIn");
    let sender = void_msg.sender_name.as_deref().unwrap_or(&void_msg.sender);
    let preview: String = void_msg
        .body
        .as_deref()
        .unwrap_or("[attachment]")
        .chars()
        .take(80)
        .collect();
    let time = chrono::DateTime::from_timestamp(void_msg.timestamp, 0)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S %Z")
                .to_string()
        })
        .unwrap_or_else(|| void_msg.timestamp.to_string());
    let direction = if msg.is_sender.unwrap_or(false) {
        "sent"
    } else {
        "new"
    };

    void_core::status!(
        "[linkedin:{}] {time} ({direction}) {conv_name} — {sender}: {preview}",
        ctx.connection_id
    );

    Ok(())
}

pub(super) fn message_to_void(
    msg: &UnipileMessage,
    connection_id: &str,
    conv_id: &str,
    conv_external_id: &str,
    profile: &super::profiles::SenderProfile,
) -> Message {
    let sender_id = msg
        .sender_id
        .clone()
        .unwrap_or_else(|| "unknown".to_string());

    Message {
        sender: sender_id,
        sender_name: Some(profile.display_name.clone()),
        sender_avatar_url: profile.avatar_url.clone(),
        body: extract::extract_text(msg),
        timestamp: extract::parse_timestamp(msg.timestamp.as_deref()),
        media_type: extract::extract_media_type(msg),
        reply_to_id: extract::quoted_id(msg).map(|id| format!("linkedin_{connection_id}_{id}")),
        metadata: build_message_metadata(msg, profile),
        context_id: Some(conv_external_id.to_string()),
        // When absent, the store compares the sender with the member's id.
        is_from_me: msg.is_sender,
        ..Message::new(
            "linkedin",
            connection_id,
            conv_id,
            format!("{connection_id}-{}", msg.id),
            format!("linkedin_{connection_id}_{}", msg.id),
        )
    }
}

#[cfg(test)]
pub(crate) mod poll_tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    pub(crate) fn iso_ago(secs: i64) -> String {
        to_iso(chrono::Utc::now() - chrono::Duration::seconds(secs))
    }

    pub(crate) fn client(server: &MockServer) -> UnipileClient {
        UnipileClient::with_api_base(&format!("{}/api/v1", server.uri()), "k").with_retry_policy(
            void_core::http::RetryPolicy {
                initial_backoff: Duration::from_millis(1),
                max_backoff: Duration::from_millis(2),
                ..Default::default()
            },
        )
    }

    pub(crate) async fn mount_chats(server: &MockServer, chats: &[&str]) {
        let items: Vec<_> = chats
            .iter()
            .map(|id| serde_json::json!({"id": id, "type": 0, "name": format!("Chat {id}")}))
            .collect();
        Mock::given(method("GET"))
            .and(path("/api/v1/chats"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"items": items})),
            )
            .mount(server)
            .await;
    }

    pub(crate) fn messages(chat: &str, msgs: &[(&str, &str)]) -> ResponseTemplate {
        let items: Vec<_> = msgs
            .iter()
            .map(|(id, ts)| {
                serde_json::json!({"id": id, "chat_id": chat, "text": "hello",
                                   "timestamp": ts, "sender_id": "ACo1", "is_sender": 0})
            })
            .collect();
        ResponseTemplate::new(200).set_body_json(serde_json::json!({"items": items}))
    }

    /// Reading a chat on LinkedIn does not move it in the list of the walk.
    #[tokio::test]
    async fn what_is_read_on_linkedin_is_followed() {
        let server = MockServer::start().await;
        let now = iso_ago(40);
        let chat = |unread| serde_json::json!({"id": "A", "type": 0, "timestamp": now, "unread_count": unread});
        Mock::given(path("/api/v1/chats"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"items": [chat(2)]})),
            )
            .mount(&server)
            .await;
        Mock::given(path("/api/v1/chats/A/messages"))
            .respond_with(messages(
                "A",
                &[
                    ("a1", &iso_ago(60)),
                    ("a2", &iso_ago(50)),
                    ("a3", &iso_ago(40)),
                ],
            ))
            .mount(&server)
            .await;
        Mock::given(path("/api/v1/chats/A"))
            .respond_with(ResponseTemplate::new(200).set_body_json(chat(0)))
            .mount(&server)
            .await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        let mut cache = ProfileCache::default();
        let cancel = CancellationToken::new();
        let c = client(&server);
        sync_chats_with_progress(ChatSyncParams {
            client: &c,
            account_id: "acc",
            db: &db,
            connection_id: "li",
            after: &iso_ago(3_600),
            profile_cache: &mut cache,
            cancel: &cancel,
            show_progress: false,
        })
        .await
        .unwrap();
        let count = || db.get_conversation("li-A").unwrap().unwrap().unread_count;
        let read = |id: &str| {
            let message = db.find_message_by_external_id("li", id).unwrap();
            message.unwrap().is_read
        };
        assert_eq!(count(), Some(2));
        assert_eq!(read("linkedin_li_a1"), Some(true));
        assert_eq!(read("linkedin_li_a3"), Some(false));
        follow_reads(&c, &db, "li", &cancel).await.unwrap();
        assert_eq!(count(), Some(0));
        assert_eq!(read("linkedin_li_a3"), Some(true));
    }

    /// POLL-29: a walk cancelled half-way does not move the watermark.
    #[tokio::test]
    async fn a_cancelled_walk_keeps_the_watermark() {
        let server = MockServer::start().await;
        mount_chats(&server, &["A"]).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/chats/A/messages"))
            .respond_with(messages("A", &[("a1", &iso_ago(60))]))
            .mount(&server)
            .await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        let cancel = CancellationToken::new();
        cancel.cancel();
        let mut cache = ProfileCache::default();
        let after = effective_after_iso(&db, "li", 15);
        sync_incremental(
            &client(&server),
            "acc",
            &db,
            "li",
            after.as_deref(),
            PostsWindow::days(15),
            &mut cache,
            &cancel,
        )
        .await
        .unwrap();
        assert!(db
            .get_sync_state("li", CHATS_WATERMARK_KEY)
            .unwrap()
            .is_none());
    }

    /// CORE-04: the first backfill is stored without firing hooks; a message
    /// seen by a later poll fires one.
    #[tokio::test]
    async fn the_backfill_is_stored_without_hooks() {
        let server = MockServer::start().await;
        mount_chats(&server, &["A"]).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/chats/A/messages"))
            .respond_with(messages("A", &[("a1", &iso_ago(3_600))]))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/chats/A/messages"))
            .respond_with(messages(
                "A",
                &[("a1", &iso_ago(3_600)), ("a2", &iso_ago(5))],
            ))
            .mount(&server)
            .await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
        db.set_hook_runner(runner);
        let mut cache = ProfileCache::default();
        let ctx = |catching_up| PollContext {
            catching_up,
            last_success: None,
            cancel: CancellationToken::new(),
        };
        let c = client(&server);

        poll_once(
            &c,
            "acc",
            &db,
            "li",
            PostsWindow::days(15),
            &mut cache,
            &ctx(true),
        )
        .await
        .unwrap();
        assert!(db.message_exists("li", "linkedin_li_a1").unwrap());
        assert!(runs.settled_runs().await.is_empty());

        poll_once(
            &c,
            "acc",
            &db,
            "li",
            PostsWindow::days(15),
            &mut cache,
            &ctx(false),
        )
        .await
        .unwrap();
        assert_eq!(runs.settled_runs().await, vec!["li-a2".to_string()]);
    }

    /// The user replies, then archives: the reply, read later, does not bring
    /// the conversation back. An answer does, even one read with a later reply.
    #[tokio::test]
    async fn a_reply_of_the_user_does_not_bring_a_chat_back() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let chat = UnipileChat {
            id: "A".into(),
            name: Some("Bob".into()),
            ..Default::default()
        };
        // Most recent first, as Unipile lists them.
        let all = [
            ("me2", 60, 1),
            ("bob2", 2 * 86_400, 0),
            ("me1", 3 * 86_400, 1),
            ("bob1", 4 * 86_400, 0),
        ];
        for known in [3, 2, 0] {
            let items: Vec<_> = all[known..]
                .iter()
                .map(|(id, ago, own)| {
                    serde_json::json!({"id": id, "chat_id": "A", "text": "hi", "sender_id": "ACo1",
                                       "timestamp": iso_ago(*ago), "is_sender": own})
                })
                .collect();
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/api/v1/chats/A/messages"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"items": items})),
                )
                .mount(&server)
                .await;
            let mut ctx = SyncCtx {
                client: &client(&server),
                account_id: "acc",
                db: &db,
                connection_id: "li",
                profile_cache: &mut ProfileCache::default(),
            };
            sync_chat_messages(&mut ctx, &chat, None, &CancellationToken::new())
                .await
                .unwrap();
            let is_archived = |id: &str| {
                let id = format!("linkedin_li_{id}");
                let message = db.find_message_by_external_id("li", &id).unwrap();
                message.unwrap().is_archived
            };
            match known {
                3 => assert!(!is_archived("bob1")),
                2 => {
                    assert!(is_archived("me1"));
                    let own = |id: &str| {
                        let id = format!("linkedin_li_{id}");
                        let message = db.find_message_by_external_id("li", &id).unwrap();
                        message.unwrap().is_from_me == Some(true)
                    };
                    assert!(own("me1") && !own("bob1"));
                }
                _ => assert!(!is_archived("bob2")),
            }
            if known == 3 {
                db.set_conversation_archived("li-A", true).unwrap();
            }
        }
    }

    /// GH-226: a message the member sent from another device is theirs, and
    /// fires no hook; those stored before void knew who the member is follow.
    #[tokio::test]
    async fn own_messages_are_told_apart() {
        let server = MockServer::start().await;
        mount_chats(&server, &["A"]).await;
        let message = |id: &str, sender: &str, is_sender: Option<i32>| {
            serde_json::json!({"id": id, "chat_id": "A", "text": "hello", "timestamp": iso_ago(5),
                               "sender_id": sender, "is_sender": is_sender})
        };
        // The first poll is a backfill, whose messages fire no hook anyway.
        Mock::given(method("GET"))
            .and(path("/api/v1/chats/A/messages"))
            .respond_with(messages("A", &[]))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/chats/A/messages"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"items": [
                    message("phone", "ME", Some(1)),
                    message("untold", "ME", None),
                    message("bob", "BOB", Some(0)),
                ]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/users/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "provider_id": "ME", "first_name": "Max", "last_name": "G"})))
            .expect(1)
            .mount(&server)
            .await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        let conv = void_core::test_fixtures::make_conversation("li-old", "li", "old");
        db.upsert_conversation(&conv).unwrap();
        for (id, sender) in [("old-mine", "ME"), ("old-bob", "BOB")] {
            let mut m = void_core::test_fixtures::make_message(id, "li-old", "li", "hi", 1);
            m.sender = sender.into();
            db.upsert_message(&m).unwrap();
        }
        let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
        db.set_hook_runner(runner);
        let mut cache = ProfileCache::default();
        let ctx = PollContext {
            catching_up: false,
            last_success: Some(chrono::Utc::now() - chrono::Duration::seconds(60)),
            cancel: CancellationToken::new(),
        };
        let c = client(&server);
        for _ in 0..2 {
            let window = PostsWindow::days(15);
            poll_once(&c, "acc", &db, "li", window, &mut cache, &ctx)
                .await
                .unwrap();
        }

        for (id, mine) in [
            ("li-phone", true),
            ("li-untold", true),
            ("li-bob", false),
            ("old-mine", true),
            ("old-bob", false),
        ] {
            let stored = db.get_message(id).unwrap().unwrap();
            assert_eq!(stored.is_from_me, Some(mine), "{id}");
        }
        assert_eq!(runs.settled_runs().await, vec!["li-bob".to_string()]);
        let me = db.identity("li").unwrap().unwrap();
        assert_eq!(me.ids, ["ME"]);
        assert_eq!(me.name.as_deref(), Some("Max G"));
    }

    /// A message deleted on LinkedIn leaves a tombstone; one never stored
    /// leaves nothing.
    #[tokio::test]
    async fn a_deleted_message_leaves_a_tombstone() {
        let server = MockServer::start().await;
        mount_chats(&server, &["A"]).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/chats/A/messages"))
            .respond_with(messages("A", &[("a1", &iso_ago(60))]))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        let deleted = |id: &str| {
            serde_json::json!({"id": id, "chat_id": "A", "text": "hello", "deleted": 1,
                               "timestamp": iso_ago(60), "sender_id": "ACo1", "is_sender": 0})
        };
        Mock::given(method("GET"))
            .and(path("/api/v1/chats/A/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"items": [deleted("a1"), deleted("a2")]})),
            )
            .mount(&server)
            .await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        let mut cache = ProfileCache::default();
        let ctx = PollContext {
            catching_up: false,
            last_success: None,
            cancel: CancellationToken::new(),
        };
        let c = client(&server);
        for _ in 0..2 {
            let window = PostsWindow::days(15);
            poll_once(&c, "acc", &db, "li", window, &mut cache, &ctx)
                .await
                .unwrap();
        }
        let stored = db
            .find_message_by_external_id("li", "linkedin_li_a1")
            .unwrap()
            .unwrap();
        assert!(stored.is_deleted());
        assert_eq!(stored.body, None);
        assert!(!db.message_exists("li", "linkedin_li_a2").unwrap());
    }

    /// #240: a chat read again brings the seen marks of a stored message.
    #[tokio::test]
    async fn the_status_of_a_stored_message_is_followed() {
        let server = MockServer::start().await;
        mount_chats(&server, &["A"]).await;
        let mine = |seen: i32| {
            let message = serde_json::json!({"id": "a1", "chat_id": "A", "text": "hello",
                "timestamp": iso_ago(60), "sender_id": "ME", "is_sender": 1,
                "delivered": 1, "seen": seen});
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"items": [message]}))
        };
        for (seen, times) in [(0, 1), (1, 1), (0, 5)] {
            Mock::given(method("GET"))
                .and(path("/api/v1/chats/A/messages"))
                .respond_with(mine(seen))
                .up_to_n_times(times)
                .mount(&server)
                .await;
        }
        let db = Arc::new(Database::open_in_memory().unwrap());
        let mut cache = ProfileCache::default();
        let ctx = PollContext {
            catching_up: false,
            last_success: None,
            cancel: CancellationToken::new(),
        };
        let c = client(&server);
        let mut statuses = Vec::new();
        for _ in 0..3 {
            let window = PostsWindow::days(15);
            poll_once(&c, "acc", &db, "li", window, &mut cache, &ctx)
                .await
                .unwrap();
            let stored = db.get_message("li-a1").unwrap().unwrap();
            statuses.push(stored.delivery().unwrap().status);
        }
        use void_core::models::DeliveryStatus::*;
        assert_eq!(statuses, [Delivered, Read, Read]);
    }

    /// A larger `linkedin_backfill_days` reads the missing period, silently.
    #[tokio::test]
    async fn a_larger_window_reads_the_missing_period() {
        let server = MockServer::start().await;
        mount_chats(&server, &["A"]).await;
        let after_is_older_than = |days: i64| {
            move |r: &wiremock::Request| {
                let query = r.url.query_pairs().find(|(k, _)| k == "after");
                query.is_some_and(|(_, after)| *after < *iso_ago(days * 86_400))
            }
        };
        Mock::given(method("GET"))
            .and(path("/api/v1/chats/A/messages"))
            .and(after_is_older_than(60))
            .respond_with(messages("A", &[("old", &iso_ago(40 * 86_400))]))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/chats/A/messages"))
            .respond_with(messages("A", &[]))
            .mount(&server)
            .await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        // Synced by a version that did not keep the window.
        db.set_sync_state("li", "backfill_done", "1").unwrap();
        let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
        db.set_hook_runner(runner);
        let mut cache = ProfileCache::default();
        let ctx = PollContext {
            catching_up: false,
            last_success: None,
            cancel: CancellationToken::new(),
        };
        let c = client(&server);
        for days in [15, 90, 90] {
            let window = PostsWindow::days(days);
            poll_once(&c, "acc", &db, "li", window, &mut cache, &ctx)
                .await
                .unwrap();
            assert_eq!(
                db.message_exists("li", "linkedin_li_old").unwrap(),
                days > 15
            );
        }
        assert!(runs.settled_runs().await.is_empty());
    }

    /// POLL-04: chat B fails after chat A stored a newer message. The next
    /// walk must still ask for B's older message (the cursor used to jump to
    /// A's message and skip it for good).
    #[tokio::test]
    async fn a_chat_that_failed_is_caught_up_by_the_next_poll() {
        let server = MockServer::start().await;
        mount_chats(&server, &["A", "B"]).await;
        let b_ts = iso_ago(600);
        Mock::given(method("GET"))
            .and(path("/api/v1/chats/A/messages"))
            .respond_with(messages("A", &[("a1", &iso_ago(60))]))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/chats/B/messages"))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(4)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/chats/B/messages"))
            .respond_with(messages("B", &[("b1", &b_ts)]))
            .mount(&server)
            .await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        let cancel = CancellationToken::new();
        let mut cache = ProfileCache::default();
        let c = client(&server);

        let after = effective_after_iso(&db, "li", 15);
        let first = sync_incremental(
            &c,
            "acc",
            &db,
            "li",
            after.as_deref(),
            PostsWindow::days(15),
            &mut cache,
            &cancel,
        )
        .await;
        assert!(first.is_err(), "chat B failed");
        assert!(db.message_exists("li", "linkedin_li_a1").unwrap());

        let after = effective_after_iso(&db, "li", 15).unwrap();
        assert!(
            after.as_str() <= b_ts.as_str(),
            "cursor {after} skips B's message {b_ts}"
        );
        sync_incremental(
            &c,
            "acc",
            &db,
            "li",
            Some(&after),
            PostsWindow::days(15),
            &mut cache,
            &cancel,
        )
        .await
        .unwrap();
        assert!(db.message_exists("li", "linkedin_li_b1").unwrap());
        assert!(
            effective_after_iso(&db, "li", 15).unwrap() > after,
            "watermark advanced"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::UnipileMessage;
    use crate::connector::profiles::{build_message_metadata, SenderProfile};

    #[test]
    fn message_to_void_maps_profile_and_body() {
        let msg = UnipileMessage {
            id: "msg-1".into(),
            sender_id: Some("ACo123".into()),
            text: Some("  Hello LinkedIn  ".into()),
            timestamp: Some("2026-05-19T11:41:45.871Z".into()),
            is_sender: Some(false),
            ..Default::default()
        };
        let profile = SenderProfile {
            display_name: "Zhirayr Gumruyan".into(),
            profile_url: Some("https://www.linkedin.com/in/gumruyan".into()),
            avatar_url: Some("https://media.licdn.com/avatar.jpg".into()),
            public_identifier: Some("gumruyan".into()),
        };
        let void_msg = message_to_void(
            &msg,
            "linkedin",
            "linkedin-conv-1",
            "linkedin_linkedin_chat-1",
            &profile,
        );
        assert_eq!(void_msg.id, "linkedin-msg-1");
        assert_eq!(void_msg.connector, "linkedin");
        assert_eq!(void_msg.sender_name.as_deref(), Some("Zhirayr Gumruyan"));
        assert_eq!(void_msg.body.as_deref(), Some("Hello LinkedIn"));
        assert_eq!(void_msg.timestamp, 1_779_190_905);
        assert_eq!(
            void_msg.context_id.as_deref(),
            Some("linkedin_linkedin_chat-1")
        );
        let meta = void_msg.metadata.expect("metadata");
        assert_eq!(meta["author_name"], "Zhirayr Gumruyan");
        assert_eq!(
            build_message_metadata(&msg, &profile).unwrap()["author_profile_url"],
            meta["author_profile_url"]
        );
    }

    #[test]
    fn backfill_cutoff_is_about_n_days_ago() {
        let cutoff = backfill_cutoff_iso(15);
        let parsed = chrono::DateTime::parse_from_rfc3339(&cutoff).unwrap();
        let age = chrono::Utc::now().signed_duration_since(parsed.with_timezone(&chrono::Utc));
        assert!((14..=16).contains(&age.num_days()));
    }

    #[test]
    fn effective_after_uses_the_watermark_but_never_the_cutoff_s_past() {
        // The cutoff moves with the clock: check it against bounds taken
        // just before and just after the call.
        let is_cutoff = |db: &Database| {
            let before = backfill_cutoff_iso(15);
            let value = effective_after_iso(db, "li", 15).unwrap();
            let after = backfill_cutoff_iso(15);
            before <= value && value <= after
        };
        let db = Database::open_in_memory().unwrap();
        assert!(is_cutoff(&db), "no watermark yet");

        let old = to_iso(chrono::Utc::now() - chrono::Duration::days(400));
        db.set_sync_state("li", CHATS_WATERMARK_KEY, &old).unwrap();
        assert!(is_cutoff(&db), "a watermark older than the cutoff");

        let started = chrono::Utc::now();
        advance_watermark(&db, "li", started).unwrap();
        let expected = to_iso(started - chrono::Duration::seconds(WATERMARK_OVERLAP_SECS));
        assert_eq!(effective_after_iso(&db, "li", 15), Some(expected));
    }
}
