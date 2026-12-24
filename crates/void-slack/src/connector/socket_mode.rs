//! Socket Mode: WebSocket connection, event handling, conversation creation.

use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use void_core::db::{ChangeAuthor, ChangeOutcome, ChangeTarget, Database, MessageChange};
use void_core::models::{Conversation, ConversationKind, Identity, Message};
use void_core::reactions::ReactionChange;
use void_core::sync::{run_with_grace, IN_FLIGHT_GRACE};

use crate::api::{SlackConversation, SlackMessage};
use crate::connector::mapping::{
    assign_time_window_context, map_conversation, map_message_cached, TIME_WINDOW_SECS,
};
use crate::connector::sync::BACKFILL_DONE_KEY;
use crate::connector::SlackConnector;

/// Wall-clock idle timeout for the WebSocket connection. We use `SystemTime`
/// rather than monotonic `Instant` because macOS pauses the monotonic clock
/// during sleep — a 1-hour hibernation would look like 0 elapsed seconds.
const IDLE_TIMEOUT: Duration = Duration::from_secs(3 * 60);

/// How often we check the wall clock to detect stale connections.
const HEALTH_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// Overall limit for the rotate + export + update manifest sequence.
const EVENT_SUBSCRIPTION_CHECK_TIMEOUT: Duration = Duration::from_secs(90);

/// Pause before reopening the socket after a disconnect.
const RECONNECT_DELAY: Duration = Duration::from_millis(500);

/// A connection that ends sooner than this counts as a failed one, but for the
/// first: Slack accepts and drops at once an app that has too many of them.
const STABLE_AFTER: Duration = Duration::from_secs(30);

/// Socket connection timing (overridable in tests).
#[derive(Debug, Clone, Copy)]
pub(crate) struct SocketTiming {
    /// Limit for the WebSocket TCP + TLS + upgrade handshake.
    pub connect_timeout: Duration,
    /// First reconnect delay after a failure; doubles up to `backoff_max`.
    pub backoff_base: Duration,
    pub backoff_max: Duration,
    /// How long the first pass over the history waits for the socket, so that
    /// no message falls between the two.
    pub socket_wait: Duration,
    /// Shortest time between the starts of two passes over the history, so
    /// that a socket that keeps dropping does not re-poll the workspace each
    /// time.
    pub history_gap: Duration,
    /// Wait before a failed pass is tried again; doubles up to
    /// `history_retry_max`.
    pub history_retry: Duration,
    pub history_retry_max: Duration,
    /// Time between two passes over what could not be read several times.
    pub history_slow_retry: Duration,
}

impl Default for SocketTiming {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(15),
            backoff_base: Duration::from_secs(5),
            backoff_max: Duration::from_secs(300),
            socket_wait: Duration::from_secs(15),
            history_gap: Duration::from_secs(60),
            history_retry: Duration::from_secs(10),
            history_retry_max: Duration::from_secs(600),
            history_slow_retry: Duration::from_secs(600),
        }
    }
}

impl SocketTiming {
    /// Delay before the next attempt after `failures` consecutive failures.
    pub(crate) fn backoff(&self, failures: u32) -> Duration {
        doubling(self.backoff_base, failures).min(self.backoff_max)
    }

    fn history_backoff(&self, failures: u32) -> Duration {
        doubling(self.history_retry, failures).min(self.history_retry_max)
    }
}

fn doubling(base: Duration, failures: u32) -> Duration {
    base.saturating_mul(1u32 << failures.saturating_sub(1).min(16))
}

/// Passes that read everything but some conversations are soon tried again
/// this many times, then slowly: a conversation can fail for good.
const INCOMPLETE_RETRIES: u32 = 3;

/// `apps.connections.open` errors that retrying cannot fix.
pub(crate) fn is_fatal_socket_error(err: &crate::error::SlackError) -> bool {
    const FATAL: &[&str] = &[
        "invalid_auth",
        "not_authed",
        "not_allowed_token_type",
        "account_inactive",
        "token_revoked",
        "token_expired",
    ];
    matches!(err, crate::error::SlackError::Api(msg) if FATAL.iter().any(|f| msg.contains(f)))
}

/// Work handed from the socket loop to the history worker.
#[derive(Default)]
struct ReconnectWork {
    /// The socket is connected: what was sent before is to be read from the
    /// history.
    connected: tokio::sync::Notify,
    /// Re-verify event subscriptions (set after an idle timeout).
    repair: std::sync::atomic::AtomicBool,
}

impl SlackConnector {
    /// Run Socket Mode until cancelled.
    ///
    /// The history (backfill or catch-up, saved items, event-subscription
    /// repair) is read by a worker beside the socket, at start and after each
    /// reconnection, so real-time delivery is never down for the length of a
    /// workspace re-poll. It starts once the socket is connected: before, the
    /// network can still be down, and what is sent until then would be
    /// missed. Upserts are idempotent, so the overlap is harmless.
    pub(crate) async fn run_socket_mode(
        &self,
        db: &Database,
        cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        if cancel.is_cancelled() {
            return Ok(());
        }

        let stop = cancel.child_token();
        let work = ReconnectWork::default();
        let socket = async {
            let result = self.socket_loop(db, &stop, &work).await;
            stop.cancel();
            result
        };
        let worker = self.history_worker(db, &stop, &work);
        let downloader = self.download_worker(db, &stop);
        let emoji = self.emoji_worker(db, &stop);
        let reads = self.read_state_worker(db, &stop);
        let mentions = self.mentions_worker(db, &stop);
        let (result, (), (), (), (), ()) =
            tokio::join!(socket, worker, downloader, emoji, reads, mentions);
        result
    }

    /// Read the history until stopped (which also interrupts any rate-limit
    /// wait).
    async fn history_worker(&self, db: &Database, stop: &CancellationToken, work: &ReconnectWork) {
        tokio::select! {
            _ = stop.cancelled() => {}
            _ = self.read_history(db, work) => {}
        }
    }

    /// One pass at start, then one after each connection of the socket. A
    /// failed pass is tried again after a growing delay, or as soon as the
    /// socket is back. Connections during a pass count for one more pass.
    async fn read_history(&self, db: &Database, work: &ReconnectWork) {
        let timing = self.socket_timing;
        // Bounded in time, so a hung manifest call only delays the history.
        if self.app_id.is_some() {
            self.check_event_subscriptions_bounded().await;
        }
        let _ = tokio::time::timeout(timing.socket_wait, work.connected.notified()).await;

        // A sync that was stopped may have left only a few conversations.
        self.scope_next_pass(false);
        let mut failures = 0u32;
        // Only the start (and its retries) imports the first week.
        let mut starting = true;
        loop {
            let started = tokio::time::Instant::now();
            if work.repair.swap(false, std::sync::atomic::Ordering::SeqCst) {
                self.repair_event_subscriptions().await;
            }
            let session = self.pass_session();
            let mut left = 0;
            let retry = match self.history_pass(db, starting).await {
                Ok(failed) => {
                    if self.only_refusals(failed) {
                        let as_of = self.pass_started();
                        self.caught_up
                            .read_all(db, &self.connection_id, session, as_of);
                    }
                    left = failed;
                    failed > 0 && failures < INCOMPLETE_RETRIES
                }
                Err(e) => {
                    warn!(connection_id = %self.connection_id, error = %e, "reading the Slack history failed, will retry");
                    true
                }
            };
            if retry {
                failures += 1;
                let delay = timing.history_backoff(failures);
                let reconnected = tokio::time::timeout(delay, work.connected.notified()).await;
                self.scope_next_pass(reconnected.is_err());
                tokio::time::sleep_until(started + timing.history_retry).await;
            } else {
                if left > 0 {
                    // `--unless-reply` messages wait for these conversations.
                    let slow = timing.history_slow_retry;
                    let reconnected = tokio::time::timeout(slow, work.connected.notified()).await;
                    self.scope_next_pass(reconnected.is_err());
                    if reconnected.is_ok() {
                        failures = 0;
                        starting = false;
                        tokio::time::sleep_until(started + timing.history_gap).await;
                    }
                    continue;
                }
                failures = 0;
                starting = false;
                self.scope_next_pass(false);
                work.connected.notified().await;
                tokio::time::sleep_until(started + timing.history_gap).await;
            }
        }
    }

    /// Read what the socket did not deliver. Returns the number of
    /// conversations that could not be read.
    pub(crate) async fn history_pass(
        &self,
        db: &Database,
        starting: bool,
    ) -> anyhow::Result<usize> {
        let backfill_done = db
            .get_sync_state(&self.connection_id, BACKFILL_DONE_KEY)?
            .is_some();
        let failed = if starting && !backfill_done {
            let failed = self.backfill(db).await?;
            if failed == 0 {
                db.set_sync_state(&self.connection_id, BACKFILL_DONE_KEY, "1")?;
            }
            failed
        } else {
            self.catch_up(db).await?
        };
        if let Err(e) = self.sync_saved(db).await {
            warn!(connection_id = %self.connection_id, error = %e, "saved sync failed (non-fatal)");
        }
        Ok(failed)
    }

    /// Background file downloader: fetches attachments of stored messages
    /// whenever a live message with files was stored.
    async fn download_worker(&self, db: &Database, stop: &CancellationToken) {
        loop {
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = self.downloads_wanted.notified() => {}
            }
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = self.download_pending_files(db) => {}
            }
        }
    }

    async fn socket_loop(
        &self,
        db: &Database,
        cancel: &CancellationToken,
        work: &ReconnectWork,
    ) -> anyhow::Result<()> {
        // Warm the shared user directory (deduplicated with the catch-up).
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            _ = self.users() => {}
        }

        let timing = self.socket_timing;
        let mut failures = 0u32;
        let mut short_lived = 0u32;
        loop {
            if cancel.is_cancelled() {
                info!(connection_id = %self.connection_id, "Slack sync cancelled");
                return Ok(());
            }
            if failures > 0 {
                let delay = timing.backoff(failures);
                tokio::select! {
                    _ = cancel.cancelled() => return Ok(()),
                    _ = tokio::time::sleep(delay) => {}
                }
            }

            let opened = tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                r = self.api.connections_open(&self.app_token) => r,
            };
            let wss_url = match opened {
                Ok(resp) => resp.url,
                Err(e) if is_fatal_socket_error(&e) => {
                    // Retrying cannot fix a rejected app token: let the sync
                    // engine report it and apply its own backoff.
                    return Err(anyhow::anyhow!(
                        "Slack rejected the app token for Socket Mode ({e}). Run `void setup` to fix the Slack connection."
                    ));
                }
                Err(e) => {
                    failures += 1;
                    error!(connection_id = %self.connection_id, error = %e, failures, "failed to open Socket Mode connection");
                    continue;
                }
            };

            // Unless it is known already: Slack answers now, while it may not
            // have at start. Without it the user's own messages look like
            // those of others.
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                _ = self.load_self_user_id() => {}
            }

            info!(connection_id = %self.connection_id, "connecting to Slack Socket Mode");

            let connect = tokio::time::timeout(
                timing.connect_timeout,
                tokio_tungstenite::connect_async(&wss_url),
            );
            let connected = tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                r = connect => r,
            };
            let (ws_stream, _) = match connected {
                Ok(Ok(conn)) => conn,
                Ok(Err(e)) => {
                    failures += 1;
                    error!(connection_id = %self.connection_id, error = %e, failures, "WebSocket connect failed");
                    continue;
                }
                Err(_) => {
                    failures += 1;
                    error!(connection_id = %self.connection_id, timeout_secs = timing.connect_timeout.as_secs(), failures, "WebSocket connect timed out");
                    continue;
                }
            };
            failures = 0;
            let connected_at = tokio::time::Instant::now();
            void_core::status!("[slack:{}] Socket Mode connected", self.connection_id);
            let (mut ws_tx, mut ws_rx) = ws_stream.split();

            let mut last_activity = SystemTime::now();
            let mut health_tick = tokio::time::interval(HEALTH_CHECK_INTERVAL);
            health_tick.tick().await;
            let mut idle_timeout_triggered = false;

            let disconnect = loop {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        info!(connection_id = %self.connection_id, "Slack sync cancelled");
                        return Ok(());
                    }
                    _ = health_tick.tick() => {
                        if let Ok(elapsed) = last_activity.elapsed() {
                            if elapsed > IDLE_TIMEOUT {
                                warn!(
                                    connection_id = %self.connection_id,
                                    idle_secs = elapsed.as_secs(),
                                    "no WebSocket activity, forcing reconnect"
                                );
                                void_core::status!(
                                    "[slack:{}] no activity for {}s, forcing reconnect",
                                    self.connection_id,
                                    elapsed.as_secs(),
                                );
                                idle_timeout_triggered = true;
                                break true;
                            }
                        }
                    }
                    frame = ws_rx.next() => {
                        last_activity = SystemTime::now();
                        match frame {
                            Some(Ok(tungstenite::Message::Text(text))) => {
                                let envelope: serde_json::Value = match serde_json::from_str(&text) {
                                    Ok(v) => v,
                                    Err(e) => {
                                        void_core::status!("[slack:{}] failed to parse frame: {}", self.connection_id, e);
                                        continue;
                                    }
                                };

                                let msg_type = envelope.get("type").and_then(|v| v.as_str()).unwrap_or("");

                                if let Some(envelope_id) = envelope.get("envelope_id").and_then(|v| v.as_str()) {
                                    let ack = serde_json::json!({"envelope_id": envelope_id});
                                    if let Err(e) = ws_tx.send(tungstenite::Message::Text(ack.to_string().into())).await {
                                        void_core::status!("[slack:{}] failed to send ack: {}", self.connection_id, e);
                                    }
                                }

                                match msg_type {
                                    "hello" => {
                                        void_core::status!("[slack:{}] Socket Mode handshake OK", self.connection_id);
                                        self.caught_up.connected();
                                        work.connected.notify_one();
                                    }
                                    "disconnect" => {
                                        let reason = envelope.get("reason").and_then(|v| v.as_str()).unwrap_or("unknown");
                                        void_core::status!("[slack:{}] disconnect requested: {}", self.connection_id, reason);
                                        break true;
                                    }
                                    "events_api" => {
                                        if let Some(payload) = envelope.get("payload") {
                                            // Looking up a sender or a channel can wait for a
                                            // rate limit. The next start catches up.
                                            let handling = self.handle_socket_event(payload, db);
                                            let handled = run_with_grace(cancel, IN_FLIGHT_GRACE, handling);
                                            if handled.await.is_none() {
                                                return Ok(());
                                            }
                                        }
                                    }
                                    other => {
                                        void_core::status!("[slack:{}] unhandled envelope type: {}", self.connection_id, other);
                                    }
                                }
                            }
                            Some(Ok(tungstenite::Message::Ping(_data))) => {
                                let _ = ws_tx.send(tungstenite::Message::Pong(_data)).await;
                            }
                            Some(Ok(tungstenite::Message::Close(reason))) => {
                                void_core::status!("[slack:{}] WebSocket closed by server: {:?}", self.connection_id, reason);
                                break true;
                            }
                            Some(Err(e)) => {
                                void_core::status!("[slack:{}] WebSocket error: {}", self.connection_id, e);
                                break true;
                            }
                            None => {
                                void_core::status!("[slack:{}] WebSocket stream ended", self.connection_id);
                                break true;
                            }
                            _ => {}
                        }
                    }
                }
            };

            if !disconnect || cancel.is_cancelled() {
                return Ok(());
            }

            if idle_timeout_triggered {
                work.repair.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            self.caught_up.disconnected(db, &self.connection_id);
            short_lived = match connected_at.elapsed() < STABLE_AFTER {
                true => short_lived + 1,
                false => 0,
            };
            let pause = match short_lived {
                0 | 1 => RECONNECT_DELAY,
                n => timing.backoff(n - 1),
            };
            void_core::status!("[slack:{}] reconnecting Socket Mode", self.connection_id);
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                _ = tokio::time::sleep(pause) => {}
            }
        }
    }

    async fn repair_event_subscriptions(&self) {
        if self.app_id.is_none() || !self.has_config_refresh_token() {
            return;
        }
        void_core::status!(
            "[slack:{}] re-verifying event subscriptions after stale connection",
            self.connection_id
        );
        self.check_event_subscriptions_bounded().await;
    }

    /// Run the event-subscription check with an overall time limit; a
    /// failure or timeout is reported and sync continues.
    pub(crate) async fn check_event_subscriptions_bounded(&self) {
        let result = match tokio::time::timeout(
            EVENT_SUBSCRIPTION_CHECK_TIMEOUT,
            self.run_event_subscription_check(),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => Err(anyhow::anyhow!(
                "timed out after {}s",
                EVENT_SUBSCRIPTION_CHECK_TIMEOUT.as_secs()
            )),
        };
        if let Err(e) = result {
            warn!(
                connection_id = %self.connection_id,
                error = %e,
                "event subscription check failed (non-fatal, continuing sync)"
            );
            void_core::status!(
                "[slack:{}] Warning: event subscription check failed: {e}",
                self.connection_id
            );
        }
    }

    pub(crate) async fn handle_socket_event(&self, payload: &serde_json::Value, db: &Database) {
        let event = match payload.get("event") {
            Some(e) => e,
            None => {
                void_core::status!(
                    "[slack:{}] event payload has no 'event' field",
                    self.connection_id
                );
                return;
            }
        };

        let event_type = event.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if event_type == "user_change" || event_type == "team_join" {
            self.apply_user_event(db, event);
            return;
        }
        if event_type == "emoji_changed" {
            self.emoji_changed.notify_one();
            return;
        }
        if event_type == "reaction_added" || event_type == "reaction_removed" {
            self.apply_reaction_event(db, event, event_type == "reaction_added");
            return;
        }
        if event_type != "message" {
            debug!(connection_id = %self.connection_id, event_type, "ignored Slack event");
            return;
        }

        let subtype = event.get("subtype").and_then(|v| v.as_str());
        let Some(channel_id) = event.get("channel").and_then(|v| v.as_str()) else {
            return;
        };
        match subtype {
            // An edit: the new version is in `event.message` (same `ts`).
            // Only a stored message is updated: storing the edit of one that
            // is not (past retention, older than the backfill) would put it
            // in the inbox and run hooks as if it were new.
            Some("message_changed") => {
                let Some(inner) = event.get("message") else {
                    return;
                };
                let inner_subtype = inner.get("subtype").and_then(|v| v.as_str());
                let ts = inner.get("ts").and_then(|v| v.as_str()).unwrap_or("");
                let external_id = super::ids::message_external_id(channel_id, ts);
                if inner_subtype == Some(TOMBSTONE_SUBTYPE) {
                    // The head of a thread: Slack keeps its place.
                    self.delete_live_message(db, channel_id, ts, event_time(event));
                } else if !is_ingestable_subtype(inner_subtype) {
                    debug!(subtype = ?inner_subtype, "ignoring message subtype");
                } else if matches!(
                    db.message_exists(&self.connection_id, &external_id),
                    Ok(false)
                ) {
                    self.keep_edit(db, inner, channel_id, &external_id);
                } else {
                    self.store_live_message(inner, channel_id, db).await;
                }
            }
            Some("message_deleted") => {
                if let Some(ts) = event.get("deleted_ts").and_then(|v| v.as_str()) {
                    self.delete_live_message(db, channel_id, ts, event_time(event));
                }
            }
            st if is_ingestable_subtype(st) => {
                self.store_live_message(event, channel_id, db).await;
            }
            st => debug!(subtype = ?st, "ignoring message subtype"),
        }
    }

    /// The edit of a message that is not stored: its history page may have been
    /// read before the edit, and be stored after it. The new text waits.
    fn keep_edit(
        &self,
        db: &Database,
        edited: &serde_json::Value,
        channel_id: &str,
        external_id: &str,
    ) {
        debug!(external_id, "edit of a message that is not stored");
        let conversation_id = format!("{}-{}", self.connection_id, channel_id);
        let edited = serde_json::from_value::<SlackMessage>(edited.clone()).ok();
        let Some((body, at)) = edited.and_then(|msg| {
            let conv = SlackConversation::default();
            let nobody = HashMap::new();
            let msg =
                map_message_cached(&msg, &conv, &conversation_id, &self.connection_id, &nobody)?;
            // Without a date it is not an edit: a link preview, for example.
            Some((msg.body.clone().unwrap_or_default(), msg.edited_at()?))
        }) else {
            return;
        };
        let target = ChangeTarget {
            connection_id: &self.connection_id,
            external_id,
            conversation_id: &conversation_id,
        };
        let change = MessageChange::Edited {
            body,
            at,
            mentions: None,
        };
        if let Err(e) = db.apply_message_change(target, &ChangeAuthor::Trusted, &change) {
            warn!(connection_id = %self.connection_id, external_id, error = %e, "failed to record a Slack edit");
        }
    }

    /// Update the reactions of a stored message.
    fn apply_reaction_event(&self, db: &Database, event: &serde_json::Value, added: bool) {
        let text = |path: &str| event.pointer(path).and_then(|v| v.as_str());
        // `item` can also be a file.
        let (Some(name), Some(user), Some(channel_id), Some(ts)) = (
            text("/reaction"),
            text("/user"),
            text("/item/channel"),
            text("/item/ts"),
        ) else {
            return;
        };
        let change = ReactionChange::Named {
            name: name.to_string(),
            user: user.to_string(),
            is_from_me: self.self_user_id.get().map(|me| me == user),
            added,
            changed: true,
        };
        let id = super::ids::message_row_id(&self.connection_id, channel_id, ts);
        match db.apply_reaction_change(&id, &change) {
            Ok(true) => {}
            Ok(false) => debug!(id, "reaction to a message that is not stored"),
            Err(e) => {
                warn!(connection_id = %self.connection_id, ts, error = %e, "failed to store Slack reaction")
            }
        }
    }

    /// Leave a tombstone where a message was deleted in Slack. One that is
    /// not stored yet (its history page is on its way) becomes one on arrival.
    fn delete_live_message(&self, db: &Database, channel_id: &str, ts: &str, deleted_at: i64) {
        match self.delete_stored_message(db, channel_id, ts, deleted_at) {
            Ok(true) => void_core::status!(
                "[slack:{}] message {} deleted in {}",
                self.connection_id,
                ts,
                channel_id
            ),
            Ok(false) => {
                let waiting = db.apply_message_change(
                    ChangeTarget {
                        connection_id: &self.connection_id,
                        external_id: &super::ids::message_external_id(channel_id, ts),
                        conversation_id: &format!("{}-{}", self.connection_id, channel_id),
                    },
                    &ChangeAuthor::Trusted,
                    &MessageChange::Deleted { at: deleted_at },
                );
                if let Err(e) = waiting {
                    warn!(connection_id = %self.connection_id, ts, error = %e, "failed to record a Slack deletion");
                }
            }
            Err(e) => {
                warn!(connection_id = %self.connection_id, ts, error = %e, "failed to delete Slack message")
            }
        }
    }

    /// Returns `false` when the message is not stored in `channel_id`.
    pub(crate) fn delete_stored_message(
        &self,
        db: &Database,
        channel_id: &str,
        ts: &str,
        deleted_at: i64,
    ) -> anyhow::Result<bool> {
        let conv_id = format!("{}-{}", self.connection_id, channel_id);
        let external_id = super::ids::message_external_id(channel_id, ts);
        // A row not yet migrated still carries the bare ts.
        let found = match db.find_message_by_external_id(&self.connection_id, &external_id)? {
            Some(msg) => Some(msg),
            None => db.find_message_by_external_id(&self.connection_id, ts)?,
        };
        let Some(msg) = found.filter(|m| m.conversation_id == conv_id) else {
            return Ok(false);
        };
        if db.mark_message_deleted(&msg.id, deleted_at)? == ChangeOutcome::Applied {
            self.uncount_deleted_reply(db, channel_id, &msg, ts)?;
        }
        Ok(true)
    }

    /// Map a live `message` event through the same code as history, so a
    /// message gets the same row whichever way it arrived.
    pub(crate) async fn store_live_message(
        &self,
        event: &serde_json::Value,
        channel_id: &str,
        db: &Database,
    ) {
        let slack_msg: SlackMessage = match serde_json::from_value(event.clone()) {
            Ok(m) => m,
            Err(e) => {
                warn!(connection_id = %self.connection_id, error = %e, "unparseable Slack message event");
                return;
            }
        };

        let (conv, slack_conv) = match self.conversation_for_channel(db, channel_id).await {
            Ok(c) => c,
            Err(_) => return,
        };

        // Only the people this message needs: its sender and, in a DM, the
        // other participant (the conversation name).
        let mut people = HashMap::new();
        for uid in [slack_msg.user.as_deref(), slack_conv.user.as_deref()]
            .into_iter()
            .flatten()
        {
            if let Some(u) = self.lookup_user(uid).await {
                people.insert(uid.to_string(), u);
            }
        }

        let Some(mut message) = map_message_cached(
            &slack_msg,
            &slack_conv,
            &conv.id,
            &self.connection_id,
            &people,
        ) else {
            return;
        };
        if event.get("reactions").is_none() {
            // An event does not list them: keep the stored ones.
            if let Some(meta) = message.metadata.as_mut().and_then(|m| m.as_object_mut()) {
                meta.remove("reactions");
            }
        }
        if slack_msg.reply_count.is_none() {
            // Nor how many replies the message has.
            self.keep_reply_state(db, &mut message);
        }
        let mut batch = [message];
        self.assign_group_context(db, &conv.id, channel_id, &mut batch);
        let [message] = batch;
        // Before it is stored: a hook that starts now reads the names.
        self.learn_live_mentions(db, message.body.as_deref()).await;

        // Store first; files are fetched by the background downloader, so
        // a large attachment never stalls the socket read loop.
        match self.upsert_slack_message(db, &message) {
            Ok(is_new) => {
                if is_new {
                    if let Err(e) = self.count_new_reply(db, channel_id, &slack_msg) {
                        warn!(connection_id = %self.connection_id, error = %e, "failed to count a Slack reply");
                    }
                }
                if let Err(e) = db.touch_conversation(&conv.id, message.timestamp) {
                    warn!(connection_id = %self.connection_id, error = %e, "failed to date the Slack conversation");
                }
                if message
                    .metadata
                    .as_ref()
                    .is_some_and(|m| m.get("files").is_some())
                {
                    self.downloads_wanted.notify_one();
                }
                // Message text stays out of the daemon log (a plain file in
                // the store) unless debug logging is on.
                let preview: String = message
                    .body
                    .iter()
                    .flat_map(|b| b.chars())
                    .take(80)
                    .collect();
                debug!(
                    connection_id = %self.connection_id,
                    timestamp = message.timestamp,
                    conversation = %conv.name.as_deref().unwrap_or(channel_id),
                    sender = %message.sender_name.as_deref().unwrap_or(&message.sender),
                    preview,
                    "stored Slack message"
                );
            }
            Err(e) => {
                void_core::status!(
                    "[slack:{}] error storing message {}: {}",
                    self.connection_id,
                    message.external_id,
                    e
                );
            }
        }
    }

    /// The local conversation and the Slack flags needed to map its
    /// messages. Flags come from the stored conversation metadata; a
    /// conversation stored without them (or not stored yet) is fetched with
    /// `conversations.info` once and stored with them.
    pub(crate) async fn conversation_for_channel(
        &self,
        db: &Database,
        channel_id: &str,
    ) -> anyhow::Result<(Conversation, SlackConversation)> {
        let conv_id = format!("{}-{}", self.connection_id, channel_id);
        let existing = db.get_conversation(&conv_id)?;
        if let Some(conv) = &existing {
            if let Some(flags) = slack_flags_from_metadata(conv) {
                return Ok((conv.clone(), flags));
            }
        }

        debug!(
            channel_id,
            "fetching conversation flags via conversations.info"
        );
        match self.api.conversations_info(channel_id).await {
            Ok(slack_conv) => {
                // A DM is named after the other person.
                let mut dm_user = HashMap::new();
                if let Some(uid) = slack_conv.user.as_deref() {
                    if let Some(u) = self.lookup_user(uid).await {
                        dm_user.insert(uid.to_string(), u);
                    }
                }
                let conversation = map_conversation(&slack_conv, &self.connection_id, &dm_user);
                db.upsert_conversation(&conversation)?;
                Ok((conversation, slack_conv))
            }
            Err(e) => {
                if let Some(conv) = existing {
                    // Keep going with flags derived from the stored kind.
                    let flags = slack_flags_from_kind(&conv, channel_id);
                    return Ok((conv, flags));
                }
                void_core::status!(
                    "[slack:{}] failed to fetch conversation {}: {}",
                    self.connection_id,
                    channel_id,
                    e
                );
                Err(e.into())
            }
        }
    }

    /// Give non-threaded messages the 1-hour group id they would get in a
    /// history batch: stored messages keep theirs, and the first one joins
    /// the group of the message stored just before it.
    pub(crate) fn assign_group_context(
        &self,
        db: &Database,
        conv_id: &str,
        channel_id: &str,
        messages: &mut [Message],
    ) {
        let seed = messages
            .iter()
            .find(|m| m.context_id.is_none())
            .and_then(|first| preceding_group(db, conv_id, first));
        assign_time_window_context(messages, &self.connection_id, channel_id, seed, |m| {
            db.get_message(&m.id)
                .ok()
                .flatten()
                .and_then(|stored| stored.context_id)
                .filter(|c| c.contains("-group-"))
        });
    }
}

impl SlackConnector {
    /// Store a Slack message (flagging the user's own). A `ts` is only
    /// unique within a channel; the database keeps a message already stored
    /// for another conversation instead of overwriting it (DB-03 guard).
    pub(crate) fn upsert_slack_message(
        &self,
        db: &Database,
        message: &Message,
    ) -> anyhow::Result<bool> {
        Ok(db.upsert_message(&self.flag_own(message))?)
    }

    /// Mark a message sent by the authorizing user (`is_from_me`), so
    /// `new_message` hooks skip the user's own messages, and the user's own
    /// reactions.
    pub(crate) fn flag_own(&self, message: &Message) -> Message {
        let mut message = message.clone();
        let Some(me) = self.self_user_id.get() else {
            return message;
        };
        let reactions = message
            .metadata
            .as_mut()
            .and_then(|m| m.get_mut("reactions"))
            .and_then(|r| r.as_array_mut());
        for reaction in reactions.into_iter().flatten() {
            let users = reaction["users"].as_array().map_or(&[][..], Vec::as_slice);
            let mine = users.iter().any(|u| u.as_str() == Some(me));
            // Slack cuts long user lists: not listed can mean not shown.
            if mine || users.len() as u64 >= reaction["count"].as_u64().unwrap_or(0) {
                reaction["is_from_me"] = serde_json::Value::Bool(mine);
            }
        }
        message.is_from_me = Some(*me == message.sender);
        if *me == message.sender {
            let meta = message
                .metadata
                .get_or_insert_with(|| serde_json::json!({}));
            if let Some(obj) = meta.as_object_mut() {
                obj.insert("is_from_me".into(), serde_json::Value::Bool(true));
            }
        }
        message
    }

    /// Remember the user's id, and say who sent the messages stored before
    /// `is_from_me` was. Slack names the author of every message but those of
    /// apps, which are not the user's.
    pub(crate) fn store_own_id(&self, db: &Database) -> anyhow::Result<()> {
        let Some(id) = self.self_user_id.get() else {
            return Ok(());
        };
        let me = Identity::new([id.clone()]);
        db.record_identity(&self.connection_id, crate::CONNECTOR_ID, &me)?;
        db.fill_is_from_me(&self.connection_id, |m| Some(me.has_id(m.sender)))?;
        Ok(())
    }

    /// Learn the authorizing user's id once (best effort).
    pub(crate) async fn load_self_user_id(&self) {
        if self.self_user_id.get().is_some() {
            return;
        }
        match tokio::time::timeout(Duration::from_secs(15), self.api.auth_test()).await {
            Ok(Ok(resp)) => {
                if let Some(id) = resp.user_id {
                    let _ = self.self_user_id.set(id);
                }
            }
            Ok(Err(e)) => {
                warn!(connection_id = %self.connection_id, error = %e, "auth.test failed; own messages are not flagged")
            }
            Err(_) => {
                warn!(connection_id = %self.connection_id, "auth.test timed out; own messages are not flagged")
            }
        }
    }
}

/// What Slack leaves of the deleted head of a thread that has replies.
pub(crate) const TOMBSTONE_SUBTYPE: &str = "tombstone";

/// When an event happened (its own `ts`), else now.
fn event_time(event: &serde_json::Value) -> i64 {
    event
        .get("ts")
        .and_then(|v| v.as_str())
        .and_then(super::mapping::parse_ts)
        .unwrap_or_else(|| chrono::Utc::now().timestamp())
}

/// Message subtypes stored as messages (the rest are channel events).
pub(crate) fn is_ingestable_subtype(subtype: Option<&str>) -> bool {
    matches!(
        subtype,
        None | Some("file_share") | Some("me_message") | Some("thread_broadcast")
    )
}

/// Group id and timestamp of the message stored just before `first` in
/// the conversation, when that message is a grouped (non-thread) one less
/// than an hour older.
fn preceding_group(db: &Database, conv_id: &str, first: &Message) -> Option<(String, i64)> {
    let since = first.timestamp - TIME_WINDOW_SECS;
    let previous = db
        .list_messages(conv_id, 10_000, Some(since), Some(first.timestamp))
        .ok()?
        .into_iter()
        .rfind(|m| m.id != first.id && m.conversation_id == conv_id)?;
    let group = previous.context_id.filter(|c| c.contains("-group-"))?;
    Some((group, previous.timestamp))
}

fn slack_flags_from_metadata(conv: &Conversation) -> Option<SlackConversation> {
    let flags = conv.metadata.as_ref()?.get("slack")?;
    serde_json::from_value(flags.clone()).ok()
}

fn slack_flags_from_kind(conv: &Conversation, channel_id: &str) -> SlackConversation {
    SlackConversation {
        id: channel_id.to_string(),
        name: conv.name.clone(),
        is_channel: Some(conv.kind == ConversationKind::Channel),
        is_group: Some(false),
        is_im: Some(conv.kind == ConversationKind::Dm),
        is_mpim: Some(conv.kind == ConversationKind::Group),
        is_private: None,
        user: None,
        updated: None,
        is_member: None,
    }
}
