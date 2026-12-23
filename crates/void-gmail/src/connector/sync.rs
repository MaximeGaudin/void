use std::collections::HashSet;
use std::time::SystemTime;

use futures_util::StreamExt;

use tracing::{debug, error, info, warn};

use void_core::connector::FetchedThread;
use void_core::db::Database;
use void_core::models::{Conversation, ConversationKind, Identity, Message};

use crate::api::{GmailApiClient, GmailMessage};
use crate::error::GmailError;

use super::compose::{html_to_markdown, looks_like_html, parse_email_address, parse_email_name};
use super::GmailConnector;

/// Page size for INBOX listings (Gmail API allows up to 500).
const INBOX_PAGE_SIZE: u32 = 500;
/// Safety cap on INBOX listing pages (20 × 500 = 10 000 messages).
const INBOX_MAX_PAGES: u32 = 20;
/// Same, for the sent mail compared once with the stored messages.
const SENT_MAX_PAGES: u32 = 100;
/// `messages.get` requests in flight while fetching unknown INBOX messages.
const FETCH_CONCURRENCY: usize = 8;

/// Ticks a due refresh waits for a history that cannot be read.
const MAX_REFRESH_DELAY: u32 = 5;

/// When the poll loop must run a full INBOX refresh.
pub(crate) struct Refresh {
    pub(crate) due: bool,
    /// Time of the last refresh (wall clock: survives a machine sleep).
    pub(crate) last: SystemTime,
    /// Failed history syncs in a row.
    pub(crate) history_failures: u32,
}

impl Refresh {
    pub(crate) fn done() -> Self {
        Self {
            due: false,
            last: SystemTime::now(),
            history_failures: 0,
        }
    }
}

impl GmailConnector {
    /// First sync of the account. With a history cursor from an earlier run,
    /// nothing is listed here and the answer is `true`: a full refresh is due,
    /// after the history (see [`Self::sync_then_refresh`]).
    pub(crate) async fn initial_sync(&self, db: &Database) -> anyhow::Result<bool> {
        let api = self.get_client().await?;

        let profile = api.get_profile().await?;
        // Every row is stored under the account address. Without it, rows
        // would land under the connection name and the next sync would
        // re-download the whole inbox under a second identity.
        let email = profile
            .email_address
            .clone()
            .filter(|e| !e.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("Gmail profile has no email address; cannot sync this account")
            })?;
        self.set_account_email(email);

        let had_history = db.get_sync_state(&self.config_id, "history_id")?.is_some();

        if had_history {
            debug!(config_id = %self.config_id, "history_id exists, resuming from it");
            self.learn_own_messages(db, &api).await;
            return Ok(true);
        }

        if let Some(history_id) = &profile.history_id {
            db.set_sync_state(&self.config_id, "history_id", history_id)?;
        }

        info!(config_id = %self.config_id, "starting Gmail initial sync");

        self.refresh_inbox(db).await?;
        self.learn_own_messages(db, &api).await;

        info!(config_id = %self.config_id, "Gmail initial sync complete");
        Ok(false)
    }

    /// One tick of the poll loop: the history, then the full refresh when
    /// `refresh` says one is due. Returns the number of messages that arrived.
    ///
    /// The order matters: the refresh stores what it finds without hooks, so
    /// mail it saw first would never fire one. For the same reason it waits
    /// while the history cannot be read, but not for ever
    /// ([`MAX_REFRESH_DELAY`] ticks in a row).
    pub(crate) async fn sync_then_refresh(&self, db: &Database, refresh: &mut Refresh) -> usize {
        let arrived = match self.incremental_sync(db).await {
            Ok(arrived) => {
                refresh.history_failures = 0;
                arrived
            }
            Err(e) => {
                self.note_refusal(&e);
                error!(connection_id = %self.config_id, "incremental sync error: {e}");
                refresh.history_failures += 1;
                0
            }
        };
        if refresh.due
            && (refresh.history_failures == 0 || refresh.history_failures >= MAX_REFRESH_DELAY)
        {
            match self.refresh_inbox(db).await {
                Ok(()) => *refresh = Refresh::done(),
                Err(e) => {
                    self.note_refusal(&e);
                    error!(connection_id = %self.config_id, "inbox refresh failed: {e}");
                }
            }
        }
        arrived
    }

    /// Remember the account's addresses, and say who sent the messages stored
    /// before `is_from_me` was. An address does not tell alone: the account
    /// may write from aliases that void has no access to. Gmail's `SENT` label
    /// does, as for new mail. Best effort: asked again at the next start.
    async fn learn_own_messages(&self, db: &Database, api: &GmailApiClient) {
        let connection_id = self.account_id();
        let learnt = async {
            if let Some(oldest) = db.oldest_unattributed(&connection_id)? {
                let (sent, all) = list_sent(api, oldest).await?;
                db.fill_is_from_me(&connection_id, |m| {
                    // The listing leaves out the trash.
                    let is_sent = sent.contains(m.external_id)
                        || m.sender.eq_ignore_ascii_case(&connection_id);
                    (is_sent || all).then_some(is_sent)
                })?;
            }
            anyhow::Ok(())
        };
        if let Err(e) = learnt.await {
            warn!(config_id = %self.config_id, "gmail: cannot tell which old messages were sent by the account: {e}");
        }
        let recorded = db.own_senders(&connection_id).and_then(|aliases| {
            let me = Identity::new(std::iter::once(connection_id.clone()).chain(aliases));
            db.record_identity(&connection_id, crate::CONNECTOR_ID, &me)
        });
        if let Err(e) = recorded {
            warn!(config_id = %self.config_id, "gmail: cannot record the account's addresses: {e}");
        }
    }

    /// Refresh inbox state: fetch the *complete* INBOX message ID list from
    /// Gmail (no date filter) and reconcile `is_archived` in the local DB so
    /// it mirrors Gmail exactly. Also fetches full bodies for any INBOX
    /// messages not yet in the local DB, so `void inbox` matches
    /// `gmail search 'in:inbox'`.
    ///
    /// Archive state is reconciled per thread, like Gmail itself: a thread is
    /// in the inbox while any of its messages carries `INBOX`, and every
    /// stored message of that thread is then unarchived.
    ///
    /// A full listing stores history (the first backfill, the hourly
    /// reconciliation, an expired cursor), so `new_message` hooks are
    /// suppressed for it: only mail delivered through the history feed is
    /// "just arrived" (CORE-04). Read the history first when there is one.
    pub(crate) async fn refresh_inbox(&self, db: &Database) -> anyhow::Result<()> {
        let api = self.get_client().await?;
        void_core::hooks::without_hooks(self.refresh_inbox_listing(db, &api)).await
    }

    async fn refresh_inbox_listing(
        &self,
        db: &Database,
        api: &GmailApiClient,
    ) -> anyhow::Result<()> {
        let connection_id = self.account_id();

        let mut inbox_ids: HashSet<String> = HashSet::new();
        let mut inbox_conversations: HashSet<String> = HashSet::new();
        let mut new_msg_ids: Vec<String> = Vec::new();
        let mut page_token: Option<String> = None;
        let mut truncated = false;
        let mut pages = 0u32;

        loop {
            let resp = api
                .list_messages(
                    INBOX_PAGE_SIZE,
                    page_token.as_deref(),
                    Some(&["INBOX"]),
                    None,
                )
                .await?;
            pages += 1;

            if let Some(msgs) = &resp.messages {
                for msg_ref in msgs {
                    inbox_ids.insert(msg_ref.id.clone());
                    inbox_conversations.insert(format!("{connection_id}-{}", msg_ref.thread_id));
                    if !db.message_exists(&connection_id, &msg_ref.id)? {
                        new_msg_ids.push(msg_ref.id.clone());
                    }
                }
            }

            page_token = resp.next_page_token;
            if page_token.is_none() {
                break;
            }
            if pages >= INBOX_MAX_PAGES {
                warn!(
                    config_id = %self.config_id,
                    listed = inbox_ids.len(),
                    "Gmail INBOX listing hit page cap; older INBOX messages may be missed"
                );
                truncated = true;
                break;
            }
        }

        // Fetch with a few requests in flight (the shared limiter still
        // bounds the rate); store in listing order, as they arrive: an inbox
        // holds up to 10,000 of them.
        let mut fetched = std::pin::pin!(futures_util::stream::iter(new_msg_ids.iter().cloned())
            .map(|id| async move {
                let result = api.get_message(&id).await;
                (id, result)
            })
            .buffered(FETCH_CONCURRENCY));

        // A large first pass can outlive the 1h access token `api` was built
        // with: on 401, renew it once and retry those messages with it.
        let mut renewed: Option<GmailApiClient> = None;
        while let Some((msg_id, mut result)) = fetched.next().await {
            if result.as_ref().is_err_and(is_unauthorized) {
                if renewed.is_none() {
                    self.token.refused();
                    match self.get_client().await {
                        Ok(fresh) => {
                            info!(config_id = %self.config_id, "access token expired mid-refresh, renewed");
                            renewed = Some(fresh);
                        }
                        Err(e) => {
                            warn!(config_id = %self.config_id, "failed to renew access token: {e}")
                        }
                    }
                }
                if let Some(fresh) = &renewed {
                    result = fresh.get_message(&msg_id).await;
                }
            }
            match result {
                Ok(msg) => {
                    // Not stored: the next refresh lists it as new again.
                    self.store_fetched(db, renewed.as_ref().unwrap_or(api), &msg)
                        .await?;
                }
                Err(e) => {
                    warn!(message_id = %msg_id, "failed to fetch new message: {e}");
                }
            }
        }

        // Reconcile only when the INBOX listing is complete: a partial listing
        // would wrongly archive messages that Gmail still keeps in INBOX.
        let (unarchived, archived) = if truncated {
            (0, 0)
        } else {
            db.reconcile_inbox_conversations(&connection_id, "gmail", &inbox_conversations)?
        };

        if unarchived > 0 || archived > 0 || !new_msg_ids.is_empty() {
            info!(
                config_id = %self.config_id,
                new = new_msg_ids.len(),
                unarchived,
                archived,
                "inbox refresh complete"
            );
        }

        Ok(())
    }

    /// Apply the history since the stored cursor. Returns how many new
    /// messages were stored (the poll loop speeds up while mail arrives).
    pub(crate) async fn incremental_sync(&self, db: &Database) -> anyhow::Result<usize> {
        let Some(history_id) = db.get_sync_state(&self.config_id, "history_id")? else {
            debug!("no history_id, skipping incremental sync");
            return Ok(0);
        };
        let api = &self.get_client().await?;
        let mut arrived = 0usize;

        let connection_id = self.account_id();
        let resp = match api.list_history(&history_id, Some("INBOX")).await {
            Ok(resp) => resp,
            Err(e @ (GmailError::HistoryExpired | GmailError::HistoryTruncated)) => {
                // historyId is only valid for a limited window (e.g. daemon
                // offline for a while). Reconcile against the full INBOX
                // listing so local archive state mirrors Gmail again, then
                // resume incremental sync from a fresh historyId.
                warn!(
                    config_id = %self.config_id,
                    "{e}: falling back to full inbox refresh"
                );
                // Read the new cursor *before* the listing, as initial_sync
                // does: a change landing during the refresh is then replayed
                // by the next poll instead of being skipped.
                let profile = api.get_profile().await?;
                self.refresh_inbox(db).await?;
                if let Some(new_id) = profile.history_id {
                    db.set_sync_state(&self.config_id, "history_id", &new_id)?;
                }
                return Ok(0);
            }
            Err(e) => return Err(e.into()),
        };

        // Threads that lost `INBOX` on some message: whether the thread left
        // the inbox depends on its other messages, checked once at the end.
        let mut threads_to_check: HashSet<String> = HashSet::new();
        // Messages and threads that could not be read for a reason that may clear
        // (5xx, 429, network): the cursor must stay put so the next poll
        // retries them.
        let mut transient_failures = 0usize;

        if let Some(records) = resp.history {
            for record in &records {
                if let Some(added) = &record.messages_added {
                    for item in added {
                        match api.get_message(&item.message.id).await {
                            Ok(msg) => {
                                let labels = msg.label_ids.as_deref().unwrap_or(&[]);
                                let is_sent = labels.iter().any(|l| l == "SENT");
                                let is_inbox = labels.iter().any(|l| l == "INBOX");

                                if is_sent && !is_inbox {
                                    debug!(message_id = %item.message.id, "skipping sent-only message");
                                    continue;
                                }

                                if !self.store_fetched(db, api, &msg).await? {
                                    transient_failures += 1;
                                    continue;
                                }
                                arrived += 1;

                                let from = msg.get_header("From").unwrap_or_default();
                                let sender = parse_email_name(&from);
                                let subject = msg
                                    .get_header("Subject")
                                    .unwrap_or_else(|| "(no subject)".into());
                                let time = msg
                                    .internal_date
                                    .as_deref()
                                    .and_then(|d| d.parse::<i64>().ok())
                                    .and_then(|ms| chrono::DateTime::from_timestamp(ms / 1000, 0))
                                    .map(|utc| utc.with_timezone(&chrono::Local))
                                    .map(|local| local.format("%Y-%m-%d %H:%M:%S %Z").to_string())
                                    .unwrap_or_default();
                                let direction = if is_sent { "sent" } else { "new" };
                                void_core::status!(
                                    "[gmail:{}] {} ({direction}) {subject} — {sender}",
                                    self.account_id(),
                                    time,
                                );
                            }
                            Err(e) => {
                                warn!(message_id = %item.message.id, "failed to fetch: {e}");
                                transient_failures += is_transient(&e) as usize;
                            }
                        }
                    }
                }

                // UNREAD added/removed (read on the phone, in Gmail, or by
                // `void` itself through mark_read) → mirror it locally.
                for (changes, unread) in [
                    (&record.labels_added, true),
                    (&record.labels_removed, false),
                ] {
                    for item in changes.iter().flatten() {
                        if item.label_ids.iter().any(|l| l == "UNREAD") {
                            self.set_unread(db, &connection_id, &item.message.id, unread)?;
                        }
                    }
                }

                // INBOX label removed → the thread may have left the inbox
                if let Some(removed) = &record.labels_removed {
                    for item in removed {
                        if item.label_ids.iter().any(|l| l == "INBOX") {
                            threads_to_check.insert(item.message.thread_id.clone());
                        }
                    }
                }

                // INBOX label added → (re)fetch the message, even when it was
                // never stored (e.g. a sent message later filed into INBOX),
                // and bring its thread back into the inbox.
                if let Some(added) = &record.labels_added {
                    for item in added {
                        if item.label_ids.iter().any(|l| l == "INBOX") {
                            match api.get_message(&item.message.id).await {
                                Ok(msg) => {
                                    if self.store_fetched(db, api, &msg).await? {
                                        debug!(message_id = %item.message.id, "stored (INBOX label added)");
                                    } else {
                                        transient_failures += 1;
                                    }
                                }
                                Err(e) => {
                                    warn!(message_id = %item.message.id, "failed to re-fetch: {e}");
                                    transient_failures += is_transient(&e) as usize;
                                }
                            }
                        }
                    }
                }
            }
        }

        for thread_id in &threads_to_check {
            let conv_id = format!("{connection_id}-{thread_id}");
            match api.get_thread_minimal(thread_id).await {
                Ok(thread) => {
                    let in_inbox = thread.messages.iter().flatten().any(has_inbox_label);
                    let changed = db.set_conversation_archived(&conv_id, !in_inbox)?;
                    debug!(thread_id = %thread_id, in_inbox, changed, "thread inbox state updated");
                }
                // Deleted thread: nothing left to show in the inbox.
                Err(e) if e.status() == Some(reqwest::StatusCode::NOT_FOUND) => {
                    db.set_conversation_archived(&conv_id, true)?;
                }
                Err(e) => {
                    warn!(thread_id = %thread_id, "failed to check thread labels: {e}");
                    transient_failures += is_transient(&e) as usize;
                }
            }
        }

        if transient_failures > 0 {
            // Everything else was applied (replaying it is idempotent); keep
            // the old cursor so the failed fetches are retried.
            anyhow::bail!(
                "{transient_failures} Gmail message(s) or thread(s) could not be read; \
                 keeping the history cursor to retry them on the next poll"
            );
        }
        if let Some(new_id) = resp.history_id {
            db.set_sync_state(&self.config_id, "history_id", &new_id)?;
        }

        Ok(arrived)
    }

    /// Store a message fetched from the API, first downloading body parts
    /// that Gmail moved out of line (large bodies carry an `attachmentId`
    /// instead of `data`). Without this, long mail was stored as its
    /// ~100-character snippet.
    ///
    /// Returns `false`, and stores nothing, when a body part cannot be
    /// downloaded for a reason that may clear: a stored message is not
    /// fetched again. After any other failure the snippet stands in for it.
    pub(crate) async fn store_fetched(
        &self,
        db: &Database,
        api: &GmailApiClient,
        msg: &GmailMessage,
    ) -> anyhow::Result<bool> {
        self.store_fetched_as(db, api, msg, Arrival::Sync).await
    }

    async fn store_fetched_as(
        &self,
        db: &Database,
        api: &GmailApiClient,
        msg: &GmailMessage,
        arrival: Arrival,
    ) -> anyhow::Result<bool> {
        let id = msg.id.as_deref().unwrap_or_default();
        let fetch = |inline, attachment_id, mime: &'static str| {
            let charset = msg.body_charset(mime);
            async move {
                super::api_methods::resolve_body_part(
                    api,
                    id,
                    inline,
                    attachment_id,
                    charset.as_deref(),
                )
                .await
                .or_else(|e| {
                    warn!(message_id = %id, "gmail: {mime} body not fetched: {e}");
                    if is_transient(&e) {
                        Err(e)
                    } else {
                        Ok(None)
                    }
                })
            }
        };
        let text = fetch(msg.text_body(), msg.text_body_attachment_id(), "text/plain").await;
        let Ok(text) = text else { return Ok(false) };
        // The HTML part is only needed when there is no text part.
        let html = match msg.html_body() {
            Some(inline) => Some(inline),
            None if text.is_none() => {
                match fetch(None, msg.html_body_attachment_id(), "text/html").await {
                    Ok(html) => html,
                    Err(_) => return Ok(false),
                }
            }
            None => None,
        };
        // Marks the stored body as complete: not when it is only the snippet.
        let has_html =
            html.is_some() || (text.is_some() && msg.html_body_attachment_id().is_some());
        self.store_message_with_bodies(db, msg, text, html, has_html, arrival)?;
        Ok(true)
    }

    /// Read a thread from Gmail and store the messages that are missing:
    /// those that never were in the inbox, such as the account's own answers.
    /// The ones Gmail has in the inbox are left to the sync, which delivers
    /// them as new mail; drafts, spam and deleted mail are left out.
    pub(super) async fn read_thread(
        &self,
        db: &Database,
        message: &Message,
    ) -> anyhow::Result<FetchedThread> {
        let conversation = db
            .get_conversation(&message.conversation_id)?
            .ok_or_else(|| anyhow::anyhow!("no conversation {}", message.conversation_id))?;
        let api = self.get_client().await?;
        // Rows are stored under the account's address.
        self.set_account_email(message.connection_id.clone());
        let thread = api.get_thread(&conversation.external_id).await?;
        let mut done = FetchedThread::default();
        for msg in thread.messages.iter().flatten() {
            let Some(id) = msg.id.as_deref() else {
                continue;
            };
            let skipped = ["DRAFT", "SPAM", "TRASH"].iter().any(|l| has_label(msg, l));
            if skipped || db.message_exists(&message.connection_id, id)? {
                continue;
            }
            if has_inbox_label(msg) {
                done.left_to_sync += 1;
                continue;
            }
            let store = self.store_fetched_as(db, &api, msg, Arrival::History);
            void_core::hooks::without_hooks(store).await?;
            done.stored += 1;
        }
        Ok(done)
    }

    /// Store a message using only its inline body parts.
    #[cfg(test)]
    pub(crate) fn store_message(&self, db: &Database, msg: &GmailMessage) -> anyhow::Result<()> {
        let html = msg.html_body();
        let has_html = html.is_some();
        self.store_message_with_bodies(db, msg, msg.text_body(), html, has_html, Arrival::Sync)
    }

    fn store_message_with_bodies(
        &self,
        db: &Database,
        msg: &GmailMessage,
        text_body: Option<String>,
        html_body: Option<String>,
        has_html: bool,
        arrival: Arrival,
    ) -> anyhow::Result<()> {
        // Without an id every such message would be stored as
        // `{connection}-`, each overwriting the previous one.
        let Some(msg_id) = msg.id.as_deref().filter(|id| !id.is_empty()) else {
            warn!("gmail: skipping a message without an id");
            return Ok(());
        };
        let thread_id = msg.thread_id.as_deref().unwrap_or(msg_id);
        let from = msg.get_header("From").unwrap_or_default();
        let connection_id = self.account_id();
        debug!(message_id = %msg_id, thread_id = %thread_id, from = %from, "storing message");

        let conv_id = format!("{}-{}", connection_id, thread_id);
        let subject = msg
            .get_header("Subject")
            .unwrap_or_else(|| "(no subject)".into());

        let conversation = Conversation {
            id: conv_id.clone(),
            connection_id: connection_id.clone(),
            connector: "gmail".into(),
            external_id: thread_id.to_string(),
            name: Some(subject.clone()),
            kind: ConversationKind::Thread,
            last_message_at: msg
                .internal_date
                .as_deref()
                .and_then(|d| d.parse().ok())
                .map(|ms: i64| ms / 1000),
            unread_count: 0,
            is_muted: false,
            metadata: None,
        };
        // An old message must not rename its thread nor change its date.
        if arrival == Arrival::Sync {
            db.upsert_conversation(&conversation)?;
        }

        let sender_email = parse_email_address(&from);
        let sender_name = parse_email_name(&from);

        let body = display_body(text_body, html_body.as_deref(), msg.snippet.as_deref());

        let attachments = msg.file_attachments();
        let mut metadata = serde_json::Map::new();
        metadata.insert("subject".into(), serde_json::json!(subject));
        // Mail the account sent itself (a reply in an inbox thread, a note
        // to self): the core hook guard skips messages flagged this way.
        let is_sent = msg
            .label_ids
            .as_ref()
            .is_some_and(|labels| labels.iter().any(|l| l == "SENT"));
        if is_sent {
            metadata.insert("is_from_me".into(), serde_json::json!(true));
        }
        // Read state as Gmail has it; the conversation's `unread_count` is
        // derived from these flags.
        metadata.insert("unread".into(), serde_json::json!(has_label(msg, "UNREAD")));
        // Recipients, so reads served from the store keep To/Cc (#119). `to` is
        // always written (empty when absent): its presence marks a row synced
        // with recipients, see `store::stored_has_recipients`.
        metadata.insert(
            super::store::META_TO.into(),
            serde_json::json!(msg.get_header("To").unwrap_or_default()),
        );
        for (header, key) in [
            ("Cc", super::store::META_CC),
            ("Bcc", super::store::META_BCC),
            ("Reply-To", super::store::META_REPLY_TO),
        ] {
            if let Some(v) = msg.get_header(header).filter(|v| !v.is_empty()) {
                metadata.insert(key.into(), serde_json::json!(v));
            }
        }
        if let Some(list_id) = super::unsubscribe::list_id(msg) {
            metadata.insert(super::store::META_LIST_ID.into(), list_id.into());
        }
        if let Some(offer) = super::unsubscribe::Offer::of(msg) {
            metadata.insert(super::store::META_UNSUBSCRIBE.into(), offer.metadata());
        }
        if has_html {
            metadata.insert("has_html".into(), serde_json::json!(true));
            metadata.insert("snippet".into(), serde_json::json!(msg.snippet));
        }
        if !attachments.is_empty() {
            metadata.insert("attachments".into(), serde_json::json!(attachments));
        }
        let metadata = if metadata.is_empty() {
            None
        } else {
            Some(serde_json::Value::Object(metadata))
        };

        let message = Message {
            id: format!("{}-{}", connection_id, msg_id),
            conversation_id: conv_id,
            connection_id: connection_id.clone(),
            connector: "gmail".into(),
            external_id: msg_id.to_string(),
            sender: sender_email,
            sender_name: Some(sender_name),
            sender_avatar_url: None,
            body,
            timestamp: msg
                .internal_date
                .as_deref()
                .and_then(|d| d.parse().ok())
                .map(|ms: i64| ms / 1000)
                .unwrap_or(0),
            synced_at: None,
            is_archived: !has_inbox_label(msg),
            is_saved: false,
            // `In-Reply-To` holds an RFC 5322 Message-ID (`<abc@mail>`), while
            // row ids are `{connection}-{gmail id}`: the two never match, and
            // Message-IDs are not stored to resolve one into the other.
            reply_to_id: None,
            media_type: None,
            metadata,
            context_id: Some(format!("{}-thread-{}", connection_id, thread_id)),
            context: None,
            is_from_me: Some(is_sent),
        };
        db.upsert_message(&message)?;
        // Upserts never touch `is_archived` on existing rows, and Gmail keeps
        // the whole thread in the inbox once one message carries INBOX.
        if has_inbox_label(msg) {
            db.set_conversation_archived(&message.conversation_id, false)?;
        }
        self.recount_unread(db, &message.conversation_id)?;
        Ok(())
    }

    /// Mirror a remote read / unread change on a stored message. Messages
    /// that were never stored are ignored.
    pub(crate) fn set_unread(
        &self,
        db: &Database,
        connection_id: &str,
        message_id: &str,
        unread: bool,
    ) -> anyhow::Result<()> {
        let Some(msg) = db.get_message_exact(&format!("{connection_id}-{message_id}"))? else {
            return Ok(());
        };
        let mut metadata = msg
            .metadata
            .clone()
            .unwrap_or_else(|| serde_json::json!({}));
        if let Some(map) = metadata.as_object_mut() {
            map.insert("unread".into(), serde_json::json!(unread));
        }
        db.update_message_metadata(&msg.id, &metadata)?;
        debug!(message_id, unread, "gmail: read state updated");
        self.recount_unread(db, &msg.conversation_id)
    }

    /// Set the conversation's `unread_count` to the number of its stored
    /// messages Gmail marks `UNREAD`.
    fn recount_unread(&self, db: &Database, conversation_id: &str) -> anyhow::Result<()> {
        let Some(mut conv) = db.get_conversation(conversation_id)? else {
            return Ok(());
        };
        let unread = db
            .list_messages(conversation_id, 500, None, None)?
            .iter()
            .filter(|m| {
                m.metadata
                    .as_ref()
                    .and_then(|v| v.get("unread"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
            })
            .count() as i64;
        if conv.unread_count != unread {
            conv.unread_count = unread;
            db.upsert_conversation(&conv)?;
        }
        Ok(())
    }
}

/// Why a message is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arrival {
    Sync,
    /// Missing from a thread that was read again.
    History,
}

/// Ids of the mail the account sent since `oldest` (unix seconds), and whether
/// it is all of it.
async fn list_sent(
    api: &GmailApiClient,
    oldest: i64,
) -> Result<(HashSet<String>, bool), GmailError> {
    let query = format!("after:{}", (oldest - 86_400).max(0));
    let mut sent = HashSet::new();
    let mut page_token: Option<String> = None;
    for _ in 0..SENT_MAX_PAGES {
        let page = api
            .list_messages(
                INBOX_PAGE_SIZE,
                page_token.as_deref(),
                Some(&["SENT"]),
                Some(&query),
            )
            .await?;
        sent.extend(page.messages.into_iter().flatten().map(|m| m.id));
        page_token = page.next_page_token;
        if page_token.is_none() {
            return Ok((sent, true));
        }
    }
    Ok((sent, false))
}

fn has_label(msg: &GmailMessage, label: &str) -> bool {
    msg.label_ids
        .as_ref()
        .is_some_and(|labels| labels.iter().any(|l| l == label))
}

/// The body shown for a message: the text part (converted when it is really
/// HTML), else the HTML part as Markdown, else the snippet. Sync and
/// [`GmailMessage::display_body`] share this rule, so a thread prints the
/// same body whether it is read from the store or the API.
pub(crate) fn display_body(
    text: Option<String>,
    html: Option<&str>,
    snippet: Option<&str>,
) -> Option<String> {
    match (text, html) {
        (Some(text), _) if !looks_like_html(&text) => Some(text),
        (Some(text), _) => Some(html_to_markdown(&text)),
        (None, Some(html)) => Some(html_to_markdown(html)),
        (None, None) => snippet.map(str::to_string),
    }
}

/// Whether a failed fetch is worth retrying on the next poll. A 404 (message
/// deleted since) or another 4xx is a final answer: retrying it forever would
/// pin the history cursor.
pub(crate) fn is_transient(e: &GmailError) -> bool {
    match e {
        GmailError::Status { status, message } => {
            status.is_server_error()
                // Gmail answers 403, not 429, when the quota is spent.
                || (*status == reqwest::StatusCode::FORBIDDEN
                    && crate::error::is_retryable_quota_body(message))
                || *status == reqwest::StatusCode::TOO_MANY_REQUESTS
                || *status == reqwest::StatusCode::UNAUTHORIZED
        }
        // An answer cut half-way is a body or decode error, as is an
        // answer that is not the expected JSON: only the latter is final.
        GmailError::Http(err) => {
            err.is_timeout()
                || err.is_connect()
                || err.is_request()
                || err.is_body()
                || (err.is_decode() && !is_bad_json(err))
        }
        _ => false,
    }
}

fn is_bad_json(err: &reqwest::Error) -> bool {
    std::error::Error::source(err).is_some_and(|e| e.is::<serde_json::Error>())
}

fn is_unauthorized(e: &GmailError) -> bool {
    e.status() == Some(reqwest::StatusCode::UNAUTHORIZED)
}

fn has_inbox_label(msg: &GmailMessage) -> bool {
    msg.label_ids
        .as_ref()
        .is_some_and(|labels| labels.iter().any(|l| l == "INBOX"))
}
