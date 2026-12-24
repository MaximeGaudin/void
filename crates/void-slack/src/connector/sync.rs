//! Sync operations: prefetch users, list conversations, backfill, catch-up, fetch history.

use std::collections::HashMap;

use tracing::{info, warn};

use void_core::db::Database;
use void_core::models::Message;

use crate::api::SlackConversation;
use crate::connector::deletions::{is_thread_gone, is_unanswered, StoredBefore};
use crate::connector::mapping::{map_conversation, map_message_cached, CachedUser};
use crate::connector::socket_mode::TOMBSTONE_SUBTYPE;
use crate::connector::SlackConnector;

/// `sync_state` key holding the newest fully ingested `ts` of a conversation.
pub(crate) fn history_cursor_key(channel_id: &str) -> String {
    format!("hist:{channel_id}")
}

/// `sync_state` key set once the first week of history was imported.
pub(crate) const BACKFILL_DONE_KEY: &str = "backfill_done";

/// `sync_state` key holding the time of the first pass, in Unix seconds. What
/// was sent before is history; what was sent since is news, although the
/// import of a conversation can succeed much later.
const IMPORT_STARTED_KEY: &str = "import_started";

/// Conversations in a row that fail without an answer from Slack (network
/// down, rate limit that does not end) before a pass over the history stops.
const MAX_UNANSWERED: usize = 3;

/// Locally known threads with activity in this many days are re-read on
/// catch-up, to pick up replies posted while void was offline.
const THREAD_REFRESH_DAYS: i64 = 7;

/// A catch-up reads this much of the history before its cursor again. A
/// message stored without replies may have got its first one, been edited,
/// deleted or reacted to while void was offline; nothing else tells.
const OVERLAP_SECS: i64 = 2 * 86_400;
/// A stored message that is older than all the history Slack returned, or whose
/// thread is not found, counts as deleted only this far back: Slack hides old
/// messages (free plan, retention rules of a workspace), and void keeps them.
const DELETED_DAYS: i64 = 7;
/// Pages read before the cursor at most, in a busy conversation.
const OVERLAP_PAGES: usize = 2;

/// A pass that is tried again reads only what the last one could not: the
/// socket delivers the rest.
#[derive(Default)]
pub(crate) struct PassScope {
    /// Ids of the conversations to read; empty for all of them.
    only: Vec<String>,
    /// Ids of those that the last pass could not read.
    unread: Vec<String>,
    /// How many of them Slack refuses to show.
    refused: usize,
    /// The connection of the socket when everything was last read.
    session: Option<u64>,
    /// When that reading started, in Unix seconds.
    started: i64,
}

/// The start of the window to read for a cursor.
fn overlap_start(cursor: &str) -> String {
    let (secs, _) = ts_sort_key(cursor);
    secs.saturating_sub(OVERLAP_SECS).max(0).to_string()
}

/// Order Slack `ts` strings (`"<secs>.<micros>"`) numerically without
/// parsing them as floats.
pub(crate) fn ts_sort_key(ts: &str) -> (i64, i64) {
    let mut parts = ts.splitn(2, '.');
    let secs = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let frac = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    (secs, frac)
}

impl SlackConnector {
    fn pass_scope(&self) -> std::sync::MutexGuard<'_, PassScope> {
        self.pass_scope.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Choose what the next pass reads: what the last one could not
    /// (`unread_only`), or everything.
    pub(crate) fn scope_next_pass(&self, unread_only: bool) {
        let mut scope = self.pass_scope();
        let unread = std::mem::take(&mut scope.unread);
        scope.only = if unread_only { unread } else { Vec::new() };
    }

    /// The connection of the socket whose events, with the pass that starts
    /// now, make up everything. A pass over a few conversations only completes
    /// the one before: the socket must not have changed since.
    pub(crate) fn pass_session(&self) -> Option<u64> {
        let mut scope = self.pass_scope();
        if scope.only.is_empty() {
            scope.session = self.caught_up.session();
            scope.started = self.now();
        }
        scope.session
    }

    /// When the pass that [`Self::pass_session`] is about started.
    pub(crate) fn pass_started(&self) -> i64 {
        self.pass_scope().started
    }

    /// Whether the last pass, which could not read `failed` conversations,
    /// missed nothing that matters to `--unless-reply`: nothing can be sent to
    /// a conversation that Slack refuses to show.
    pub(crate) fn only_refusals(&self, failed: usize) -> bool {
        self.pass_scope().refused == failed
    }

    /// Start of the 7-day backfill window, in Unix seconds.
    fn backfill_window_start(&self) -> i64 {
        self.now() - 7 * 86_400
    }

    pub(crate) async fn prefetch_users(&self) -> anyhow::Result<HashMap<String, CachedUser>> {
        info!(connection_id = %self.connection_id, "prefetching Slack users");
        let mut cache = HashMap::new();
        let mut cursor: Option<String> = None;

        loop {
            let resp = self.api.users_list(cursor.as_deref(), 200).await?;
            for user in &resp.members {
                cache.insert(user.id.clone(), super::users::cached_user_from(user));
            }

            cursor = resp
                .response_metadata
                .and_then(|m| m.next_cursor)
                .filter(|c| !c.is_empty());
            if cursor.is_none() {
                break;
            }
        }

        info!(connection_id = %self.connection_id, users = cache.len(), "user prefetch complete");
        Ok(cache)
    }

    pub(crate) async fn list_all_conversations(&self) -> anyhow::Result<Vec<SlackConversation>> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;

        loop {
            let resp = self.api.conversations_list(cursor.as_deref(), 200).await?;
            all.extend(resp.channels);

            cursor = resp
                .response_metadata
                .and_then(|m| m.next_cursor)
                .filter(|c| !c.is_empty());
            if cursor.is_none() {
                break;
            }
        }

        Ok(all)
    }

    /// First sync: fetch the last 7 days of every conversation.
    ///
    /// Returns the number of conversations whose history could not be fetched
    /// completely; the caller only records `backfill_done` when it is zero.
    pub(crate) async fn backfill(&self, db: &Database) -> anyhow::Result<usize> {
        let oldest_ts = self.backfill_window_start().to_string();

        info!(connection_id = %self.connection_id, since = %oldest_ts, "starting Slack backfill (last 7 days)");
        self.fetch_history(db, &oldest_ts, "backfill").await
    }

    /// Fetch what was missed since the last sync.
    ///
    /// Each conversation resumes from its own cursor (`hist:<channel_id>` in
    /// `sync_state`), so a conversation that failed or was interrupted keeps
    /// its gap until a later run fetches it. Conversations without a cursor
    /// (first catch-up after an upgrade, or a conversation whose backfill
    /// failed) start from the older of the newest stored message and the
    /// 7-day backfill window.
    pub(crate) async fn catch_up(&self, db: &Database) -> anyhow::Result<usize> {
        let window_start = self.backfill_window_start();
        // Nothing stored: a quiet workspace, or all past retention.
        let latest = db.latest_message_timestamp(&self.connection_id, "slack")?;
        let oldest_ts = latest
            .map_or(window_start, |ts| ts.min(window_start))
            .to_string();

        info!(connection_id = %self.connection_id, since = %oldest_ts, "catching up missed Slack messages");
        self.fetch_history(db, &oldest_ts, "catch-up").await
    }

    /// When the first import started; `None` once it is complete.
    fn import_started(&self, db: &Database) -> anyhow::Result<Option<i64>> {
        let get = |key| db.get_sync_state(&self.connection_id, key);
        if get(BACKFILL_DONE_KEY)?.is_some() {
            return Ok(None);
        }
        if let Some(at) = get(IMPORT_STARTED_KEY)?.and_then(|at| at.parse().ok()) {
            return Ok(Some(at));
        }
        let now = self.now();
        db.set_sync_state(&self.connection_id, IMPORT_STARTED_KEY, &now.to_string())?;
        Ok(Some(now))
    }

    /// Fetch history for every conversation, each from its own cursor (or
    /// `default_oldest` when it has none). Returns the number of
    /// conversations that failed; their cursor is left untouched.
    async fn fetch_history(
        &self,
        db: &Database,
        default_oldest: &str,
        label: &str,
    ) -> anyhow::Result<usize> {
        let import_started = self.import_started(db)?;
        let user_cache = self.users().await;

        self.backfill_avatars(db, &user_cache).await;

        let conversations = self.list_all_conversations().await?;

        // Slack's `updated` field tracks changes to the channel's settings
        // (not new messages), so it cannot tell which conversations have
        // something to catch up. Public channels the user never joined are
        // skipped: real-time delivery does not cover them either, and
        // reading them stored (and fired hooks for) whole channels the user
        // is not in.
        let only = self.pass_scope().only.clone();
        let active: Vec<_> = conversations
            .iter()
            .filter(|c| c.is_member != Some(false))
            .filter(|c| only.is_empty() || only.contains(&c.id))
            .collect();

        void_core::status!(
            "[slack:{}] {} — {}/{} conversations active since {}, fetching…",
            self.connection_id,
            label,
            active.len(),
            conversations.len(),
            default_oldest
        );

        let mut progress = void_core::progress::BackfillProgress::new(
            &format!("slack:{}", self.connection_id),
            "conversations",
        )
        .with_secondary("messages");
        progress.set_items_total(active.len() as u64);

        let mut failed: Vec<String> = Vec::new();
        let mut refused = 0usize;
        let mut unanswered = 0usize;
        for conv in &active {
            let conversation = map_conversation(conv, &self.connection_id, &user_cache);
            db.upsert_conversation(&conversation)?;
            progress.inc(1);

            let cursor_key = history_cursor_key(&conv.id);
            let stored_cursor = db.get_sync_state(&self.connection_id, &cursor_key)?;
            let oldest = stored_cursor
                .clone()
                .unwrap_or_else(|| default_oldest.to_string());

            // What is before the cursor was read by an earlier pass.
            let read_before = stored_cursor.as_deref().map(ts_sort_key);
            let is_read = |ts: &str| read_before.is_some_and(|cursor| ts_sort_key(ts) <= cursor);
            let window_start = stored_cursor
                .as_deref()
                .map_or_else(|| oldest.clone(), overlap_start);

            let mut complete = true;
            let mut whole_window = false;
            let mut overlap_pages = 0usize;
            let mut all_messages = Vec::new();
            let mut cursor: Option<String> = None;
            // A reaction stored after this is newer than the pages below.
            let read_at = self.now();
            let stored_before =
                StoredBefore::load(db, &conversation.id, ts_sort_key(&window_start).0)?;
            // Newest pages first, so that the overlap comes last. A minute
            // more for a clock that is late.
            let latest = (read_at + 60).to_string();

            loop {
                match self
                    .api
                    .conversations_history(
                        &conv.id,
                        200,
                        Some(&window_start),
                        Some(&latest),
                        cursor.as_deref(),
                    )
                    .await
                {
                    Ok(history) => {
                        unanswered = 0;
                        // Newest first: once at the cursor, all the rest is
                        // before it.
                        if let [first, .., last] = history.messages.as_slice() {
                            if ts_sort_key(&first.ts) > ts_sort_key(&last.ts) && is_read(&last.ts) {
                                overlap_pages += 1;
                            }
                        }
                        all_messages.extend(history.messages);

                        cursor = history
                            .response_metadata
                            .and_then(|m| m.next_cursor)
                            .filter(|c| !c.is_empty());

                        whole_window = cursor.is_none() || !history.has_more.unwrap_or(false);
                        if whole_window || overlap_pages >= OVERLAP_PAGES {
                            break;
                        }
                    }
                    Err(e) => {
                        warn!(channel_id = %conv.id, "{label}: failed to fetch history: {e}");
                        if is_unanswered(&e) {
                            unanswered += 1;
                            if unanswered >= MAX_UNANSWERED {
                                return Err(e.into());
                            }
                        }
                        refused += usize::from(super::read_state::is_about_one(&e));
                        complete = false;
                        break;
                    }
                }
            }

            // Newest top-level message of this conversation: the next run
            // resumes from it. Computed before replies are appended, because
            // replies of an old thread can be newer than the channel's last
            // top-level message.
            let newest_ts = all_messages
                .iter()
                .map(|m| m.ts.as_str())
                .filter(|ts| !is_read(ts))
                .max_by_key(|ts| ts_sort_key(ts))
                .map(str::to_string);

            // Deleted messages: stored, but not in the stretch just read.
            let mut read_from = all_messages.iter().map(|m| ts_sort_key(&m.ts)).min();
            let visible = (read_at - DELETED_DAYS * 86_400, 0);
            if whole_window {
                let from = visible.max(ts_sort_key(&window_start));
                read_from = Some(read_from.map_or(from, |oldest| oldest.min(from)));
            }
            let mut missing = read_from.map_or_else(Vec::new, |from| {
                stored_before.missing_from_history(&all_messages, from)
            });

            // Threads to (re)fetch: parents returned by this history window,
            // plus threads already stored locally whose parent is older than
            // the window. Replies posted while void was offline in such a
            // thread never show up in `conversations.history`.
            // A parent before the cursor says when its last reply was, and how
            // many there are: most of those threads need no request. The edit
            // of a reply is not told: finding it would take a request for each
            // thread of the last days, at each pass.
            let mut unchanged: Vec<String> = Vec::new();
            let mut threads: Vec<(String, Option<&str>)> = Vec::new();
            for parent in &all_messages {
                let has_replies = parent.is_thread_parent_with_replies();
                if !has_replies && !stored_before.has_replies(&parent.ts) {
                    continue;
                }
                if !is_read(&parent.ts) {
                    threads.push((parent.ts.clone(), None));
                } else if has_replies
                    && parent.latest_reply.as_deref().is_some_and(is_read)
                    && !stored_before.lost_reply(parent)
                {
                    unchanged.push(parent.ts.clone());
                } else {
                    threads.push((parent.ts.clone(), Some(window_start.as_str())));
                }
            }
            for thread_ts in self.recent_local_threads(db, &conversation.id)? {
                if !unchanged.contains(&thread_ts) && !threads.iter().any(|(t, _)| *t == thread_ts)
                {
                    threads.push((thread_ts, Some(window_start.as_str())));
                }
            }
            let mut unreachable = false;
            for (thread_ts, replies_oldest) in &threads {
                if unreachable {
                    break;
                }
                let mut replies = Vec::new();
                let mut reply_cursor: Option<String> = None;
                let whole_thread = loop {
                    match self
                        .api
                        .conversations_replies(
                            &conv.id,
                            thread_ts,
                            200,
                            *replies_oldest,
                            reply_cursor.as_deref(),
                        )
                        .await
                    {
                        Ok(resp) => {
                            // Skip the parent (already in `all_messages` or stored),
                            // but keep what it says of its replies.
                            for mut msg in resp.messages {
                                if msg.ts != *thread_ts {
                                    replies.push(msg);
                                } else if replies_oldest.is_some() {
                                    // No count: no reply is left.
                                    msg.reply_count.get_or_insert(0);
                                    let id = super::ids::message_row_id(
                                        &self.connection_id,
                                        &conv.id,
                                        thread_ts,
                                    );
                                    db.edit_message_metadata(&id, |metadata| {
                                        super::threads::set_reply_state(metadata, &msg)
                                    })?;
                                }
                            }
                            reply_cursor = resp
                                .response_metadata
                                .and_then(|m| m.next_cursor)
                                .filter(|c| !c.is_empty());
                            if reply_cursor.is_none() || !resp.has_more.unwrap_or(false) {
                                break true;
                            }
                        }
                        // Deleted, or too old for Slack to show it.
                        Err(e) if is_thread_gone(&e) => break ts_sort_key(thread_ts) > visible,
                        Err(e) => {
                            warn!(channel_id = %conv.id, thread_ts, "{label}: failed to fetch replies: {e}");
                            complete = false;
                            unreachable = is_unanswered(&e);
                            break false;
                        }
                    }
                };
                if whole_thread {
                    let from = ts_sort_key(replies_oldest.unwrap_or(thread_ts));
                    missing.extend(stored_before.missing_from_thread(thread_ts, &replies, from));
                }
                all_messages.extend(replies);
            }
            if unreachable || !self.delete_missing(db, &conv.id, &missing, read_at).await {
                complete = false;
            }

            // Of the messages before the cursor, only those that are stored
            // are updated: the others were not wanted, or are past retention.
            let mut known = Vec::with_capacity(all_messages.len());
            for msg in all_messages {
                // Also after the cursor, which live messages do not move.
                if msg.subtype.as_deref() == Some(TOMBSTONE_SUBTYPE) {
                    self.delete_stored_message(db, &conv.id, &msg.ts, read_at)?;
                    continue;
                }
                if is_read(&msg.ts) {
                    let external_id = super::ids::message_external_id(&conv.id, &msg.ts);
                    if !db.message_exists(&self.connection_id, &external_id)? {
                        continue;
                    }
                }
                known.push(msg);
            }
            let mut all_messages = known;

            // The cursor of a quiet conversation can be older than what is kept:
            // the replies of its active threads came back at each pass, in the
            // inbox, once deleted for their age.
            if let Some(cutoff) = self.history_cutoff() {
                let mut kept = Vec::with_capacity(all_messages.len());
                for msg in all_messages {
                    let external_id = super::ids::message_external_id(&conv.id, &msg.ts);
                    if ts_sort_key(&msg.ts).0 >= cutoff
                        || db.message_exists(&self.connection_id, &external_id)?
                    {
                        kept.push(msg);
                    }
                }
                all_messages = kept;
            }

            if !all_messages.is_empty() {
                let mut mapped: Vec<Message> = all_messages
                    .iter()
                    .filter_map(|msg| {
                        map_message_cached(
                            msg,
                            conv,
                            &conversation.id,
                            &self.connection_id,
                            &user_cache,
                        )
                    })
                    .collect();
                mapped.sort_by_key(|m| m.timestamp);
                self.assign_group_context(db, &conversation.id, &conv.id, &mut mapped);
                // One transaction per conversation page set.
                let mut batch: Vec<Message> = mapped.iter().map(|m| self.flag_own(m)).collect();
                for message in &mut batch {
                    message.synced_at = Some(read_at);
                }
                self.learn_history_mentions(db, &batch).await;
                // The first week is not news, unlike what comes after the
                // cursor of a conversation, also while another one keeps the
                // import from being complete.
                let old = match import_started {
                    Some(at) if stored_cursor.is_none() => {
                        batch.partition_point(|m| m.timestamp <= at)
                    }
                    _ => 0,
                };
                void_core::hooks::without_hooks_sync(|| db.upsert_messages(&batch[..old]))?;
                db.upsert_messages(&batch[old..])?;
                progress.inc_secondary(batch.len() as u64);
                if let Some(last) = batch.iter().map(|m| m.timestamp).max() {
                    db.touch_conversation(&conversation.id, last)?;
                }
            }

            if !complete {
                // Keep the old cursor: the next run fetches this gap again.
                failed.push(conv.id.clone());
                continue;
            }
            let next_cursor = match (newest_ts, stored_cursor) {
                (Some(newest), _) => Some(newest),
                // Nothing new: pin the cursor at the start of the window we
                // just covered, so later runs never start after it.
                (None, None) => Some(oldest.clone()),
                (None, Some(_)) => None,
            };
            if let Some(next) = next_cursor {
                db.set_sync_state(&self.connection_id, &cursor_key, &next)?;
            }
        }

        progress.finish();
        let unread = failed;
        let failed = unread.len();
        {
            let mut scope = self.pass_scope();
            scope.unread = unread;
            scope.refused = refused;
        }
        info!(
            connection_id = %self.connection_id,
            conversations = progress.items,
            messages = progress.secondary,
            failed,
            "{label} complete"
        );
        if failed > 0 {
            void_core::status!(
                "[slack:{}] {label}: {failed} conversation(s) failed, will retry on the next sync",
                self.connection_id
            );
        }

        self.download_pending_files(db).await;

        Ok(failed)
    }

    /// Sync saved-for-later items. Saved items are old messages: storing
    /// them fires no `new_message` hook.
    pub(crate) async fn sync_saved(&self, db: &Database) -> anyhow::Result<()> {
        void_core::hooks::without_hooks(self.sync_saved_inner(db)).await
    }

    async fn sync_saved_inner(&self, db: &Database) -> anyhow::Result<()> {
        use std::collections::HashSet;

        use tracing::warn;

        info!(connection_id = %self.connection_id, "syncing Slack saved-for-later items");

        let user_cache = self.users().await;

        let mut saved_external_ids = HashSet::new();
        let mut cursor: Option<String> = None;
        let mut page: Option<u32> = None;
        let page_size = 100u32;
        let mut slack_matches = 0usize;
        let mut ingested = 0usize;
        // Only a complete crawl may mark items as no longer saved.
        let mut complete = true;

        loop {
            let resp = match self
                .api
                .search_messages_saved(cursor.as_deref(), page, page_size)
                .await
            {
                Ok(r) => r,
                // Nothing read yet: report the error as before.
                Err(e) if slack_matches == 0 && cursor.is_none() && page.is_none() => {
                    return Err(e.into())
                }
                Err(e) => {
                    warn!(connection_id = %self.connection_id, error = %e, "saved items page failed, keeping existing saved flags");
                    complete = false;
                    break;
                }
            };

            for m in &resp.messages.matches {
                slack_matches += 1;
                let external_id = super::ids::message_external_id(&m.channel.id, &m.ts);
                match db.find_message_by_external_id(&self.connection_id, &external_id) {
                    Ok(Some(stored)) => {
                        saved_external_ids.insert(stored.external_id);
                    }
                    Ok(None) => match self
                        .ingest_saved_match(db, &m.channel.id, &m.ts, &user_cache)
                        .await
                    {
                        Ok(true) => {
                            ingested += 1;
                            saved_external_ids.insert(external_id);
                        }
                        Ok(false) => {
                            complete = false;
                            warn!(
                                connection_id = %self.connection_id,
                                channel_id = %m.channel.id,
                                ts = %m.ts,
                                "saved message could not be ingested"
                            );
                        }
                        Err(e) => {
                            complete = false;
                            warn!(
                                connection_id = %self.connection_id,
                                channel_id = %m.channel.id,
                                ts = %m.ts,
                                error = %e,
                                "failed to fetch saved message; skipping"
                            );
                        }
                    },
                    Err(e) => {
                        complete = false;
                        warn!(
                            connection_id = %self.connection_id,
                            ts = %m.ts,
                            error = %e,
                            "saved lookup failed; skipping"
                        );
                    }
                }
            }

            let next_cursor = resp
                .response_metadata
                .as_ref()
                .and_then(|m| m.next_cursor.as_ref())
                .or_else(|| {
                    resp.messages
                        .pagination
                        .as_ref()
                        .and_then(|p| p.next_cursor.as_ref())
                })
                .filter(|c| !c.is_empty())
                .cloned();
            let next_page = resp.messages.paging.as_ref().and_then(|p| {
                let current = p.page.unwrap_or(1);
                (current < p.pages.unwrap_or(1)).then_some(current + 1)
            });

            if let Some(next) = next_cursor {
                if cursor.as_deref() == Some(next.as_str()) {
                    break;
                }
                cursor = Some(next);
                page = None;
            } else if let Some(next) = next_page {
                if page.is_some_and(|p| p >= next) {
                    break;
                }
                page = Some(next);
                cursor = None;
            } else {
                break;
            }
        }

        if !complete {
            // Keep every currently saved message saved: an item missing from
            // an incomplete crawl may still be saved in Slack.
            let (already, _) =
                db.list_saved_messages(Some(&self.connection_id), Some("slack"), i64::MAX, 0)?;
            saved_external_ids.extend(already.into_iter().map(|m| m.external_id));
        }

        let (newly_saved, newly_unsaved) =
            db.reconcile_saved(&self.connection_id, "slack", &saved_external_ids)?;

        void_core::status!(
            "[slack:{}] saved sync — {} matched ({} fetched), {} newly saved, {} unsaved",
            self.connection_id,
            saved_external_ids.len(),
            ingested,
            newly_saved,
            newly_unsaved
        );

        info!(
            connection_id = %self.connection_id,
            slack_matches,
            matched = saved_external_ids.len(),
            ingested,
            newly_saved,
            newly_unsaved,
            "saved-for-later sync complete"
        );

        Ok(())
    }

    /// Fetch a saved-for-later message from Slack and store it locally.
    async fn ingest_saved_match(
        &self,
        db: &Database,
        channel_id: &str,
        ts: &str,
        user_cache: &HashMap<String, CachedUser>,
    ) -> anyhow::Result<bool> {
        use tracing::debug;

        debug!(
            connection_id = %self.connection_id,
            channel_id,
            ts,
            "fetching saved message not in local DB"
        );

        let slack_conv = self.api.conversations_info(channel_id).await?;
        let conversation = map_conversation(&slack_conv, &self.connection_id, user_cache);
        db.upsert_conversation(&conversation)?;

        let conv_id = conversation.id.clone();
        let Some(slack_msg) = self.api.get_single_message(channel_id, ts).await? else {
            return Ok(false);
        };

        let Some(message) = map_message_cached(
            &slack_msg,
            &slack_conv,
            &conv_id,
            &self.connection_id,
            user_cache,
        ) else {
            return Ok(false);
        };

        let mut batch = [message];
        self.assign_group_context(db, &conv_id, channel_id, &mut batch);
        self.learn_history_mentions(db, &batch).await;
        self.upsert_slack_message(db, &batch[0])?;
        self.downloads_wanted.notify_one();
        Ok(true)
    }

    /// Thread roots (`thread_ts`) of messages stored for this conversation in
    /// the last [`THREAD_REFRESH_DAYS`] days.
    pub(super) fn recent_local_threads(
        &self,
        db: &Database,
        conversation_id: &str,
    ) -> anyhow::Result<Vec<String>> {
        let since = self.now() - THREAD_REFRESH_DAYS * 86_400;
        let prefix = format!("{}-thread-", self.connection_id);
        let mut threads: Vec<String> = Vec::new();
        for msg in db.list_messages(conversation_id, 10_000, Some(since), None)? {
            if let Some(ts) = msg
                .context_id
                .as_deref()
                .and_then(|c| c.strip_prefix(&prefix))
            {
                if !threads.iter().any(|t| t == ts) {
                    threads.push(ts.to_string());
                }
            }
        }
        Ok(threads)
    }

    /// Backfill avatar URLs: first from the prefetched user cache, then resolve
    /// remaining unknown senders individually via `users.info`.
    async fn backfill_avatars(&self, db: &Database, user_cache: &HashMap<String, CachedUser>) {
        let avatar_map: HashMap<String, String> = user_cache
            .iter()
            .filter_map(|(id, u)| u.avatar_url.as_ref().map(|url| (id.clone(), url.clone())))
            .collect();
        if !avatar_map.is_empty() {
            match db.backfill_avatar_urls(&self.connection_id, "slack", &avatar_map) {
                Ok(n) if n > 0 => {
                    info!(connection_id = %self.connection_id, updated = n, "backfilled avatar URLs from cache")
                }
                Err(e) => {
                    warn!(connection_id = %self.connection_id, error = %e, "avatar backfill failed")
                }
                _ => {}
            }
        }

        let missing = match db.senders_missing_avatar(&self.connection_id, "slack") {
            Ok(ids) => ids,
            Err(e) => {
                warn!(connection_id = %self.connection_id, error = %e, "failed to query missing avatars");
                return;
            }
        };
        if missing.is_empty() {
            return;
        }

        info!(connection_id = %self.connection_id, count = missing.len(), "resolving unknown senders via users.info");
        let mut resolved = HashMap::new();
        for user_id in &missing {
            match self.api.users_info(user_id).await {
                Ok(resp) => {
                    if let Some(user) = resp.user {
                        if let Some(url) = user.profile.as_ref().and_then(|p| p.image_72.clone()) {
                            resolved.insert(user_id.clone(), url);
                        }
                    }
                }
                Err(e) => {
                    warn!(user_id, error = %e, "users.info lookup failed, skipping");
                }
            }
        }
        if !resolved.is_empty() {
            match db.backfill_avatar_urls(&self.connection_id, "slack", &resolved) {
                Ok(n) => {
                    info!(connection_id = %self.connection_id, resolved = resolved.len(), updated = n, "resolved unknown sender avatars")
                }
                Err(e) => {
                    warn!(connection_id = %self.connection_id, error = %e, "failed to store resolved avatars")
                }
            }
        }
    }

    /// Download files for previously synced messages that are missing a local copy.
    pub(crate) async fn download_pending_files(&self, db: &Database) {
        let _one_pass = self.download_lock.lock().await;
        let mut pending = match db.messages_pending_file_download(&self.connection_id, "slack", 500)
        {
            Ok(msgs) => msgs,
            Err(e) => {
                warn!(error = %e, "failed to query messages pending file download");
                return;
            }
        };
        if pending.is_empty() {
            return;
        }

        info!(
            connection_id = %self.connection_id,
            count = pending.len(),
            "downloading files for previously synced messages"
        );

        self.download_message_files(&mut pending).await;

        for msg in &pending {
            let files = msg.metadata.as_ref().and_then(|m| m.get("files"));
            if let Some(files) = files {
                // Only the files: a reaction can have arrived meanwhile.
                let stored = db.edit_message_metadata(&msg.id, |meta| {
                    if let Some(meta) = meta.as_object_mut() {
                        meta.insert("files".into(), files.clone());
                    }
                });
                if let Err(e) = stored {
                    warn!(message_id = %msg.id, error = %e, "failed to update metadata after file download");
                }
            }
        }
    }
}
