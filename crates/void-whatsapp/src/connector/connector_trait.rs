use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use wa_rs::bot::Bot;
use wa_rs::types::events::Event;
use wa_rs_tokio_transport::TokioWebSocketTransportFactory;
use wa_rs_ureq_http::UreqHttpClient;

use void_core::connector::Connector;
use void_core::db::Database;
use void_core::models::*;

use crate::CONNECTOR_ID;

use super::lifecycle::{classify_bot_exit, TerminalReason};
use super::presence::schedule_unavailable;
use super::sync::{handle_history_sync, handle_message, render_qr, store_conversation};
use super::WhatsAppConnector;

#[async_trait]
impl Connector for WhatsAppConnector {
    fn connector_type(&self) -> ConnectorType {
        ConnectorType::from_static(CONNECTOR_ID)
    }

    fn connection_id(&self) -> &str {
        &self.config_id
    }

    async fn authenticate(&mut self) -> anyhow::Result<()> {
        let backend = super::open_session_store(&self.session_db_path).await?;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();

        let mut bot = Bot::builder()
            .with_backend(backend)
            .with_transport_factory(TokioWebSocketTransportFactory::new())
            .with_http_client(UreqHttpClient::new())
            .on_event(move |event, _client| {
                let tx = tx.clone();
                async move {
                    let _ = tx.send(event);
                }
            })
            .build()
            .await?;

        let bot_future = bot.run().await?;

        tokio::select! {
            _ = bot_future => {
                error!(connection_id = %self.config_id, "WhatsApp disconnected before authentication completed");
                anyhow::bail!("WhatsApp disconnected before authentication completed");
            }
            result = async {
                loop {
                    match rx.recv().await {
                        Some(Event::PairingQrCode { code, .. }) => {
                            eprintln!("Scan this QR code with WhatsApp > Linked Devices > Link a Device:\n");
                            render_qr(&code);
                        }
                        Some(Event::PairSuccess(_)) => {
                            info!(connection_id = %self.config_id, "WhatsApp paired successfully");
                            return Ok::<(), anyhow::Error>(());
                        }
                        Some(Event::Connected(_)) => {
                            info!(connection_id = %self.config_id, "WhatsApp connected (session exists)");
                            return Ok(());
                        }
                        Some(Event::PairError(e)) => {
                            warn!(connection_id = %self.config_id, error = ?e, "WhatsApp authenticate PairError");
                            return Err(anyhow::anyhow!("Pairing error: {:?}", e));
                        }
                        None => {
                            error!(connection_id = %self.config_id, "WhatsApp authenticate event channel closed");
                            return Err(anyhow::anyhow!("Event channel closed"));
                        }
                        _ => {}
                    }
                }
            } => {
                result?;
            }
        }
        Ok(())
    }

    async fn start_sync(&self, db: Arc<Database>, cancel: CancellationToken) -> anyhow::Result<()> {
        info!(config_id = %self.config_id, "starting WhatsApp sync");
        self.attach_store(Arc::clone(&db));

        *self.terminal.lock().expect("mutex") = None;
        let backend = super::open_session_store(&self.session_db_path).await?;
        let db_clone = Arc::clone(&db);
        let config_id = self.config_id.clone();
        let terminal_holder = Arc::clone(&self.terminal);
        let own_identity_holder = Arc::clone(&self.own_identity);
        // Cumulative counter of imported history messages, shared across handler
        // calls (one per conversation during a backfill).
        let history_count = Arc::new(AtomicU64::new(0));
        // wa-rs Bot spawns one tokio task per event. Serialize decode+store so
        // a hundreds-of-conversations backfill does not decode every payload
        // at once while they convoy on Database's mutex.
        let history_gate = Arc::new(tokio::sync::Mutex::new(()));

        let mut bot = Bot::builder()
            .with_backend(backend)
            .with_transport_factory(TokioWebSocketTransportFactory::new())
            .with_http_client(UreqHttpClient::new())
            .on_event(move |event, client| {
                let db = Arc::clone(&db_clone);
                let config_id = config_id.clone();
                let terminal_holder = Arc::clone(&terminal_holder);
                let own_identity_holder = Arc::clone(&own_identity_holder);
                let history_count = Arc::clone(&history_count);
                let history_gate = Arc::clone(&history_gate);
                async move {
                    if let Some(reason) = TerminalReason::from_event(&event) {
                        error!(connection_id = %config_id, %reason, "WhatsApp connection ended");
                        void_core::status!("[whatsapp:{config_id}] [error] {reason}");
                        *terminal_holder.lock().expect("mutex") = Some(reason);
                    }

                    match event {
                        Event::PairingQrCode { code, .. } => {
                            eprintln!("Scan this QR code with WhatsApp:\n");
                            render_qr(&code);
                        }
                        Event::Connected(_) => {
                            info!("WhatsApp connected");
                            let pn = client.get_pn().await;
                            let lid = client.get_lid().await;
                            own_identity_holder
                                .lock()
                                .expect("mutex")
                                .update_from_connected(pn, lid);
                            // wa-rs marks available just before Connected; override it.
                            schedule_unavailable(Arc::clone(&client));
                        }
                        Event::SelfPushNameUpdated(_) => {
                            // wa-rs may call set_available after pushname sync; beat that race.
                            schedule_unavailable(Arc::clone(&client));
                        }
                        Event::Message(msg, info) => {
                            if info.source.is_from_me {
                                own_identity_holder
                                    .lock()
                                    .expect("mutex")
                                    .update_from_message(&info.source);
                            }
                            let own_identity = own_identity_holder.lock().expect("mutex").clone();
                            match handle_message(&db, &config_id, &msg, &info, &own_identity) {
                                Ok(Some(stored)) => {
                                    let sender = if info.source.is_from_me {
                                        "me".to_string()
                                    } else {
                                        info.push_name.clone()
                                    };
                                    if !stored.body_preview.is_empty() {
                                        let time =
                                            chrono::DateTime::from_timestamp(stored.timestamp, 0)
                                                .map(|utc| utc.with_timezone(&chrono::Local))
                                                .map(|local| {
                                                    local.format("%Y-%m-%d %H:%M:%S %Z").to_string()
                                                })
                                                .unwrap_or_default();
                                        eprintln!(
                                            "[whatsapp:{}] {} {} — {}: {}",
                                            config_id,
                                            time,
                                            stored.conv_name,
                                            sender,
                                            stored.body_preview
                                        );
                                    }
                                }
                                Ok(None) => {}
                                Err(e) => {
                                    warn!("Failed to store WA message: {e}");
                                }
                            }
                        }
                        Event::MuteUpdate(mute) => {
                            let external_id = mute.jid.to_string();
                            let is_muted = mute.action.muted.unwrap_or(false);
                            debug!(
                                jid = %external_id,
                                is_muted,
                                from_full_sync = mute.from_full_sync,
                                "WhatsApp mute update ignored (mute list is managed in config.toml)"
                            );
                        }
                        Event::JoinedGroup(lazy_conv) => {
                            // wa-rs 0.2 delivers history sync here, one
                            // conversation per event, not through
                            // Event::HistorySync (never dispatched).
                            //
                            // Use get(), not conversation(): the latter clears
                            // conv.messages after decoding to save memory, so it
                            // would hand us metadata with an empty message list.
                            // get() keeps the messages and returns None when
                            // decode yields an empty id (empty or undecodable
                            // payload).
                            let _guard = history_gate.lock().await;
                            let own_identity = own_identity_holder.lock().expect("mutex").clone();
                            if let Some(conv) = lazy_conv.get() {
                                match store_conversation(&db, &config_id, &own_identity, conv) {
                                    Ok(0) => {}
                                    Ok(n) => {
                                        let hist =
                                            history_count.fetch_add(n, Ordering::Relaxed) + n;
                                        // Cumulative counter rather than one line per
                                        // conversation: a backfill carries hundreds.
                                        if hist % 250 < n {
                                            eprintln!(
                                                "[whatsapp:{config_id}] history sync: {hist} messages imported"
                                            );
                                        }
                                    }
                                    Err(e) => warn!("Failed to store history conversation: {e}"),
                                }
                            } else {
                                warn!(
                                    connection_id = %config_id,
                                    "skipping history conversation with empty or undecodable id"
                                );
                            }
                        }
                        Event::HistorySync(history) => {
                            let own_identity = own_identity_holder.lock().expect("mutex").clone();
                            let sync_type = history.sync_type;
                            let conv_count = history.conversations.len();
                            let msg_count: usize =
                                history.conversations.iter().map(|c| c.messages.len()).sum();
                            eprintln!(
                                "[whatsapp:{}] history sync type={} conversations={} messages={}",
                                config_id, sync_type, conv_count, msg_count
                            );
                            if let Err(e) =
                                handle_history_sync(&db, &config_id, &own_identity, &history)
                            {
                                warn!("Failed to process history sync: {e}");
                            }
                        }
                        Event::Disconnected(_) => {
                            warn!("WhatsApp disconnected, waiting for reconnect");
                        }
                        _ => {
                            debug!(event = ?std::mem::discriminant(&event), "WhatsApp event");
                        }
                    }
                }
            })
            .build()
            .await?;

        // Always publish this run's client: a restarted sync must not keep
        // serving RPC sends through the dead client of the previous run.
        *self.client.lock().await = Some(bot.client());

        super::presence::spawn_unavailable_refresher(Arc::clone(&self.client), cancel.clone());

        let bot_future = bot.run().await?;

        let (cancelled, task_result) = tokio::select! {
            result = bot_future => (false, result),
            _ = cancel.cancelled() => {
                info!("WhatsApp sync cancelled");
                (true, Ok(()))
            }
        };
        *self.client.lock().await = None;
        task_result.map_err(|e| anyhow::anyhow!("WhatsApp bot error: {e}"))?;
        let terminal = self.terminal.lock().expect("mutex").clone();
        classify_bot_exit(terminal.as_ref(), cancelled)
    }

    async fn health_check(&self) -> anyhow::Result<HealthStatus> {
        let has_session = std::path::Path::new(&self.session_db_path).exists();
        let terminal = self.terminal.lock().expect("mutex").clone();
        let client = self.client.lock().await.clone();
        // A client object existing is not the same as being connected: report
        // the live state of the socket and the login.
        let live = client
            .as_ref()
            .map(|c| c.is_connected() && c.is_logged_in());
        debug!(connection_id = %self.config_id, ?live, has_session, ?terminal, "WhatsApp health check");
        let (ok, message) = match (&terminal, live) {
            (Some(reason), _) => (false, reason.to_string()),
            (None, Some(true)) => (true, "connected".to_string()),
            (None, Some(false)) => (false, "disconnected, reconnecting".to_string()),
            (None, None) if has_session => {
                (true, "session found, will connect on sync".to_string())
            }
            (None, None) => (false, "no session found. Run `void setup` to pair.".to_string()),
        };
        Ok(HealthStatus {
            connection_id: self.config_id.clone(),
            connector_type: ConnectorType::from_static(CONNECTOR_ID),
            ok,
            message,
            last_sync: None,
            message_count: None,
        })
    }

    async fn send_message(&self, to: &str, content: MessageContent) -> anyhow::Result<String> {
        self.ensure_connected().await?;
        self.send_via_sync(to, content).await
    }

    /// Reply to a WhatsApp message. `message_id` format: `chat_jid:wa_msg_id`.
    /// When `in_thread` is true, the reply quotes the original message.
    async fn reply(
        &self,
        message_id: &str,
        content: MessageContent,
        in_thread: bool,
    ) -> anyhow::Result<String> {
        self.ensure_connected().await?;
        self.reply_via_sync(message_id, content, in_thread).await
    }
}
