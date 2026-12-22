//! Socket Mode: WebSocket connection, event handling, conversation creation.

use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use void_core::db::Database;
use void_core::models::{Conversation, ConversationKind, Message};

use crate::connector::mapping::{map_conversation, parse_ts};
use crate::connector::SlackConnector;

/// Wall-clock idle timeout for the WebSocket connection. We use `SystemTime`
/// rather than monotonic `Instant` because macOS pauses the monotonic clock
/// during sleep — a 1-hour hibernation would look like 0 elapsed seconds.
const IDLE_TIMEOUT: Duration = Duration::from_secs(3 * 60);

/// How often we check the wall clock to detect stale connections.
const HEALTH_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// Pause before reopening the socket after a disconnect.
const RECONNECT_DELAY: Duration = Duration::from_millis(500);

/// Work handed from the socket loop to the catch-up worker on disconnect.
#[derive(Default)]
struct ReconnectWork {
    notify: tokio::sync::Notify,
    /// Re-verify event subscriptions (set after an idle timeout).
    repair: std::sync::atomic::AtomicBool,
}

impl SlackConnector {
    /// Run Socket Mode until cancelled.
    ///
    /// After a disconnect the socket is reopened right away; the catch-up of
    /// what was missed (history, saved items, event-subscription repair)
    /// runs concurrently in a worker, so real-time delivery is never down
    /// for the length of a workspace re-poll. Upserts are idempotent, so the
    /// overlap between the catch-up and the live socket is harmless.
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
        let worker = self.reconnect_worker(db, &stop, &work);
        let (result, ()) = tokio::join!(socket, worker);
        result
    }

    /// Catch-up worker: waits for a disconnect signal, then catches up.
    /// Signals that arrive while it is busy are coalesced into one more run.
    async fn reconnect_worker(
        &self,
        db: &Database,
        stop: &CancellationToken,
        work: &ReconnectWork,
    ) {
        loop {
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = work.notify.notified() => {}
            }
            let repair = work.repair.swap(false, std::sync::atomic::Ordering::SeqCst);
            let job = async {
                if repair {
                    self.repair_event_subscriptions().await;
                }
                if let Err(e) = self.catch_up(db).await {
                    warn!(
                        connection_id = %self.connection_id,
                        error = %e,
                        "catch-up after reconnect failed"
                    );
                }
                if let Err(e) = self.sync_saved(db).await {
                    warn!(
                        connection_id = %self.connection_id,
                        error = %e,
                        "saved sync after reconnect failed"
                    );
                }
            };
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = job => {}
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
        self.users().await;

        loop {
            if cancel.is_cancelled() {
                info!(connection_id = %self.connection_id, "Slack sync cancelled");
                return Ok(());
            }

            let wss_url = match self.api.connections_open(&self.app_token).await {
                Ok(resp) => resp.url,
                Err(e) => {
                    error!(connection_id = %self.connection_id, error = %e, "failed to open Socket Mode connection");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            };

            info!(connection_id = %self.connection_id, "connecting to Slack Socket Mode");

            let (ws_stream, _) = match tokio_tungstenite::connect_async(&wss_url).await {
                Ok(conn) => conn,
                Err(e) => {
                    error!(connection_id = %self.connection_id, error = %e, "WebSocket connect failed");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            };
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
                                    }
                                    "disconnect" => {
                                        let reason = envelope.get("reason").and_then(|v| v.as_str()).unwrap_or("unknown");
                                        void_core::status!("[slack:{}] disconnect requested: {}", self.connection_id, reason);
                                        break true;
                                    }
                                    "events_api" => {
                                        if let Some(payload) = envelope.get("payload") {
                                            self.handle_socket_event(payload, db).await;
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
            // Catch up concurrently; reconnect now.
            work.notify.notify_one();

            void_core::status!(
                "[slack:{}] reconnecting Socket Mode (catching up missed messages in the background)",
                self.connection_id
            );
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                _ = tokio::time::sleep(RECONNECT_DELAY) => {}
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
        if let Err(e) = self.run_event_subscription_check().await {
            warn!(
                connection_id = %self.connection_id,
                error = %e,
                "event subscription repair failed after stale connection"
            );
            void_core::status!(
                "[slack:{}] event subscription repair failed: {e}",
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
            self.apply_user_event(event);
            return;
        }
        if event_type != "message" {
            void_core::status!(
                "[slack:{}] event type '{}' (not message, skipping)",
                self.connection_id,
                event_type
            );
            return;
        }

        let subtype = event.get("subtype").and_then(|v| v.as_str());
        match subtype {
            None | Some("file_share") | Some("me_message") | Some("thread_broadcast") => {}
            Some(st) => {
                debug!(subtype = st, "ignoring message subtype");
                return;
            }
        }

        let channel_id = match event.get("channel").and_then(|v| v.as_str()) {
            Some(c) => c,
            None => return,
        };
        let ts = match event.get("ts").and_then(|v| v.as_str()) {
            Some(t) => t,
            None => return,
        };
        let user_id = event
            .get("user")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let text = event.get("text").and_then(|v| v.as_str()).unwrap_or("");

        let (file_summary, file_metadata, media_type) = if subtype == Some("file_share") {
            let raw_files = event
                .get("files")
                .and_then(|f| f.as_array())
                .cloned()
                .unwrap_or_default();

            let summary: Option<String> = if raw_files.is_empty() {
                None
            } else {
                let descs: Vec<String> = raw_files
                    .iter()
                    .map(|f| {
                        let name = f
                            .get("name")
                            .or_else(|| f.get("title"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("file");
                        let icon = match f.get("mimetype").and_then(|v| v.as_str()) {
                            Some(m) if m.starts_with("image/") => "🖼️",
                            Some(m) if m.starts_with("video/") => "🎬",
                            Some(m) if m.starts_with("audio/") => "🎵",
                            _ => "📎",
                        };
                        format!("{icon} {name}")
                    })
                    .collect();
                Some(descs.join(", ")).filter(|s| !s.is_empty())
            };

            let mtype = raw_files.first().and_then(|f| {
                f.get("mimetype").and_then(|v| v.as_str()).map(|m| {
                    if m.starts_with("image/") {
                        "image"
                    } else if m.starts_with("video/") {
                        "video"
                    } else if m.starts_with("audio/") {
                        "audio"
                    } else {
                        "file"
                    }
                    .to_string()
                })
            });

            let files_json: Vec<serde_json::Value> = raw_files
                .iter()
                .map(super::files::file_metadata_entry_from_event)
                .collect();

            (summary, Some(files_json), mtype)
        } else {
            (None, None, None)
        };

        if text.is_empty() && file_summary.is_none() {
            return;
        }

        let cached = self.lookup_user(user_id).await;
        let sender_name = cached
            .as_ref()
            .map(|u| u.name.clone())
            .unwrap_or_else(|| user_id.to_string());
        let sender_avatar_url = cached.and_then(|u| u.avatar_url);

        let conv_id = format!("{}-{}", self.connection_id, channel_id);

        let conv = match self
            .ensure_conversation_exists(db, channel_id, &conv_id)
            .await
        {
            Ok(c) => c,
            Err(_) => return,
        };

        let thread_ts = event.get("thread_ts").and_then(|v| v.as_str());
        let context_id = thread_ts.map(|tts| format!("{}-thread-{tts}", self.connection_id));

        let body = match (&file_summary, text.is_empty()) {
            (Some(files), true) => files.clone(),
            (Some(files), false) => format!("{text}\n{files}"),
            _ => text.to_string(),
        };

        let timestamp = parse_ts(ts).unwrap_or(0);

        // Build full metadata so downstream consumers (CLI, hooks) always see
        // `channel_name` / `channel_kind` regardless of whether the message
        // arrived via real-time WebSocket or backfill. Files (when present)
        // are merged into the same object.
        let metadata = Some(build_socket_metadata(
            &conv,
            channel_id,
            thread_ts,
            file_metadata,
        ));

        let mut message = Message {
            id: format!("{}-{}", self.connection_id, ts),
            conversation_id: conv_id.clone(),
            connection_id: self.connection_id.clone(),
            connector: "slack".into(),
            external_id: ts.to_string(),
            sender: user_id.to_string(),
            sender_name: Some(sender_name.clone()),
            sender_avatar_url,
            body: Some(body),
            timestamp,
            synced_at: None,
            is_archived: false,
            is_saved: false,
            reply_to_id: thread_ts.map(|tts| format!("{}-{tts}", self.connection_id)),
            media_type,
            metadata,
            context_id,
            context: None,
        };

        self.download_message_files(std::slice::from_mut(&mut message))
            .await;

        match db.upsert_message(&message) {
            Ok(_) => {
                let conv_name = conv.name.clone().unwrap_or_else(|| channel_id.to_string());
                let time = chrono::DateTime::from_timestamp(timestamp, 0)
                    .map(|utc| utc.with_timezone(&chrono::Local))
                    .map(|local| local.format("%Y-%m-%d %H:%M:%S %Z").to_string())
                    .unwrap_or_default();
                let preview: String = message
                    .body
                    .as_deref()
                    .unwrap_or("")
                    .chars()
                    .take(80)
                    .collect();
                void_core::status!(
                    "[slack:{}] {} {} — {}: {}",
                    self.connection_id,
                    time,
                    conv_name,
                    sender_name,
                    preview
                );
            }
            Err(e) => {
                void_core::status!(
                    "[slack:{}] error storing message {}: {}",
                    self.connection_id,
                    ts,
                    e
                );
            }
        }
    }

    /// Ensure the conversation row exists locally and return it.
    ///
    /// Callers need the local Conversation (name + kind) to build message
    /// metadata, so we always read it back from the DB whether or not we had
    /// to fetch from Slack first.
    async fn ensure_conversation_exists(
        &self,
        db: &Database,
        channel_id: &str,
        conv_id: &str,
    ) -> anyhow::Result<Conversation> {
        if let Some(existing) = db.get_conversation(conv_id)? {
            return Ok(existing);
        }

        debug!(
            channel_id,
            "conversation not in DB, fetching via conversations.info"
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
                debug!(conv_id, "created conversation from Socket Mode event");
                Ok(conversation)
            }
            Err(e) => {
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
}

/// Build the metadata JSON attached to a message ingested via the WebSocket
/// path. Always populates `channel_id`, `channel_name`, and `channel_kind`,
/// merges `thread_ts` when the message is part of a thread, and embeds any
/// file metadata when present.
pub(crate) fn build_socket_metadata(
    conv: &Conversation,
    channel_id: &str,
    thread_ts: Option<&str>,
    files: Option<Vec<serde_json::Value>>,
) -> serde_json::Value {
    let channel_kind = match conv.kind {
        ConversationKind::Dm => "dm",
        ConversationKind::Group => "group_dm",
        ConversationKind::Channel => "channel",
        ConversationKind::Thread => "thread",
        ConversationKind::SelfChat => "dm",
    };
    let channel_name = conv.name.as_deref().unwrap_or(channel_id);
    let mut meta = serde_json::json!({
        "channel_id": channel_id,
        "channel_name": channel_name,
        "channel_kind": channel_kind,
    });
    if let Some(tts) = thread_ts {
        meta["thread_ts"] = serde_json::Value::String(tts.to_string());
    }
    if let Some(f) = files {
        meta["files"] = serde_json::Value::Array(f);
    }
    meta
}
