use std::sync::Arc;

use async_trait::async_trait;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use grammers_client::client::Client;
use grammers_client::message::Message as TgMessage;
use grammers_mtsender::SenderPoolFatHandle;
use grammers_tl_types as tl;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use void_core::connector::Connector;
use void_core::db::Database;
use void_core::mentions::{Member, MentionTarget};
use void_core::models::{ConnectorType, HealthStatus, MessageContent};
use void_core::own_messages::{DeleteRequest, EditRequest, EditedMessage};
use void_core::reactions::{ReactionChange, ReactionRequest};
use void_core::read_state::ReadRequest;
use void_core::scheduled::{not_sent, ScheduleOp, ScheduleReply, SendFailure};

use crate::mentions::with_entities;
use crate::CONNECTOR_ID;

use super::media;
use super::send;
use super::sync;
use super::{within, TelegramConnector, OP_TIMEOUT, TRANSFER_TIMEOUT};

/// Telegram gives the members of a large group by pages.
const MEMBERS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

#[async_trait]
impl Connector for TelegramConnector {
    fn connector_type(&self) -> ConnectorType {
        ConnectorType::from_static(CONNECTOR_ID)
    }

    fn connection_id(&self) -> &str {
        &self.config_id
    }

    async fn authenticate(&mut self) -> anyhow::Result<()> {
        let conn = self.open()?;

        if within(OP_TIMEOUT, "the authorization check", async {
            Ok(conn.client.is_authorized().await?)
        })
        .await?
        {
            info!(connection_id = %self.config_id, "already authenticated");
            return Ok(());
        }

        eprintln!("Scan this QR code with Telegram on your phone:");
        eprintln!("  Open Telegram > Settings > Devices > Link Desktop Device\n");

        qr_login_loop(&conn.client, &conn.handle, &self.api_hash, self.api_id).await
    }

    async fn start_sync(&self, db: Arc<Database>, cancel: CancellationToken) -> anyhow::Result<()> {
        let mut conn = self.open()?;

        let check = within(OP_TIMEOUT, "the authorization check", async {
            Ok(conn.client.is_authorized().await?)
        });
        let Some(authorized) = cancel.run_until_cancelled(check).await else {
            return Ok(());
        };
        if !authorized? {
            anyhow::bail!(
                "Telegram connection '{}' is not authenticated. Run `void setup` first.",
                self.config_id
            );
        }

        info!(connection_id = %self.config_id, "starting telegram sync");
        if self.uses_builtin_api_credentials() {
            warn!(
                connection_id = %self.config_id,
                "using the built-in Telegram api_id/api_hash; set your own in config.toml \
                 (https://my.telegram.org/apps) — see docs/connectors.md"
            );
        }

        if let Err(e) = super::ids::migrate_message_identity(&db, &self.config_id) {
            warn!(connection_id = %self.config_id, error = %e, "telegram message id migration failed");
        }

        let updates = conn
            .updates
            .take()
            .ok_or_else(|| anyhow::anyhow!("telegram update channel already taken"))?;
        let client = conn.client.clone();
        // Writes made while syncing reuse this connection (one session
        // writer per connection).
        let _live = self.set_live(client.clone());

        // If the connection runner stops (it re-raises panics of its
        // connection tasks), no update will ever arrive again: end the sync
        // with an error so the engine restarts it.
        tokio::select! {
            result = sync::run_sync(
                &client,
                updates,
                &db,
                &self.config_id,
                self.history_cutoff(),
                &cancel,
            ) => result,
            ended = &mut conn.runner => Err(anyhow::anyhow!(
                "telegram connection runner stopped: {}",
                match ended {
                    Ok(()) => "exited".to_string(),
                    Err(e) => e.to_string(),
                }
            )),
        }
    }

    async fn health_check(&self) -> anyhow::Result<HealthStatus> {
        let session_exists = std::path::Path::new(&self.session_path).exists();

        if !session_exists {
            return Ok(HealthStatus {
                connection_id: self.config_id.clone(),
                connector_type: ConnectorType::from_static(CONNECTOR_ID),
                ok: false,
                message: "Session file not found".to_string(),
                last_sync: None,
                message_count: None,
                warning: None,
            });
        }

        let status = |ok: bool, message: String| HealthStatus {
            connection_id: self.config_id.clone(),
            connector_type: ConnectorType::from_static(CONNECTOR_ID),
            ok,
            message,
            last_sync: None,
            message_count: None,
            warning: None,
        };

        let conn = match self.open() {
            Ok(c) => c,
            Err(e) => return Ok(status(false, format!("Connection failed: {e}"))),
        };
        let authorized = within(HEALTH_TIMEOUT, "the authorization check", async {
            Ok(conn.client.is_authorized().await?)
        })
        .await;
        Ok(match authorized {
            Ok(true) => status(true, "Connected and authenticated".to_string()),
            Ok(false) => status(
                false,
                "Session exists but not authorized. Run `void setup`.".to_string(),
            ),
            Err(e) => status(false, format!("Connection failed: {e}")),
        })
    }

    async fn send_message(&self, to: &str, content: MessageContent) -> anyhow::Result<String> {
        let sent = self.deliver(to, None, &content, &[], None).await?;
        let msg_id = sent.id().to_string();
        debug!(msg_id, to, "telegram message sent");
        Ok(msg_id)
    }

    async fn reply(
        &self,
        message_id: &str,
        content: MessageContent,
        _in_thread: bool,
    ) -> anyhow::Result<String> {
        let (chat, reply_to) = self.reply_target(message_id).map_err(not_sent)?;
        let sent = self
            .deliver(&chat, Some(reply_to), &content, &[], None)
            .await?;
        let sent_id = sent.id().to_string();
        debug!(sent_id, reply_to, "telegram reply sent");
        Ok(sent_id)
    }

    async fn send_mentioning(
        &self,
        target: &MentionTarget,
        content: MessageContent,
        mentions: &[String],
    ) -> anyhow::Result<String> {
        let (chat, reply_to) = match target {
            MentionTarget::New { recipient } => (recipient.clone(), None),
            MentionTarget::Reply { message_id, .. } => {
                let (chat, message) = self.reply_target(message_id).map_err(not_sent)?;
                (chat, Some(message))
            }
        };
        let sent = self
            .deliver(&chat, reply_to, &content, mentions, None)
            .await?;
        let sent_id = sent.id().to_string();
        debug!(sent_id, reply_to, "telegram message with mentions sent");
        Ok(sent_id)
    }

    async fn members(&self, conversation_external_id: &str) -> anyhow::Result<Vec<Member>> {
        let raw_chat_id: i64 =
            send::strip_telegram_prefix(conversation_external_id, &self.config_id)
                .parse()
                .map_err(|_| {
                    anyhow::anyhow!("invalid conversation ID: {conversation_external_id}")
                })?;
        let conn = self.op_client()?;
        within(MEMBERS_TIMEOUT, "listing the members", async {
            super::members::list(&conn.client, raw_chat_id).await
        })
        .await
    }

    /// The daemon must not open a second connection beside its own.
    fn ready_to_send(&self) -> bool {
        self.live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    fn send_failure(&self, error: &anyhow::Error) -> SendFailure {
        super::scheduled::failure(error)
    }

    async fn scheduling(&self, op: &ScheduleOp) -> anyhow::Result<ScheduleReply> {
        self.scheduled(op).await
    }

    async fn react(&self, request: &ReactionRequest) -> anyhow::Result<Option<ReactionChange>> {
        let reaction = super::reactions::wanted_reaction(request)?;
        let (raw_chat_id, raw_msg_id) =
            self.numeric_ids(&request.conversation_external_id, &request.external_id)?;

        let conn = self.op_client()?;
        let client = &conn.client;
        within(OP_TIMEOUT, "the reaction", async {
            let peer = send::resolve_numeric_peer(client, raw_chat_id).await?;
            let peer_ref = send::peer_ref(&peer).await?;
            super::reactions::send(client, peer_ref, raw_msg_id, reaction).await
        })
        .await
    }

    async fn download_media(
        &self,
        external_id: &str,
        conversation_external_id: &str,
    ) -> anyhow::Result<Vec<u8>> {
        let message_id = super::ids::parse_message_external_id(external_id, &self.config_id)
            .map(|r| r.msg_id())
            .ok_or_else(|| anyhow::anyhow!("invalid message ID: {external_id}"))?;
        let chat_id = send::strip_telegram_prefix(conversation_external_id, &self.config_id)
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid conversation ID: {conversation_external_id}"))?;
        Ok(self.download_by_id(message_id, chat_id).await?)
    }

    async fn edit(&self, request: &EditRequest) -> anyhow::Result<EditedMessage> {
        let (raw_chat_id, raw_msg_id) =
            self.numeric_ids(&request.conversation_external_id, &request.external_id)?;
        let conn = self.op_client()?;
        let client = &conn.client;
        within(OP_TIMEOUT, "the edit", async {
            let peer = send::resolve_numeric_peer(client, raw_chat_id).await?;
            let peer_ref = send::peer_ref(&peer).await?;
            super::own_messages::edit(client, peer_ref, raw_msg_id, &request.text).await
        })
        .await
    }

    async fn delete(&self, request: &DeleteRequest) -> anyhow::Result<()> {
        let (raw_chat_id, raw_msg_id) =
            self.numeric_ids(&request.conversation_external_id, &request.external_id)?;
        let conn = self.op_client()?;
        let client = &conn.client;
        within(OP_TIMEOUT, "the deletion", async {
            let peer = send::resolve_numeric_peer(client, raw_chat_id).await?;
            let peer_ref = send::peer_ref(&peer).await?;
            super::own_messages::delete(client, peer_ref, raw_msg_id, request.for_me).await
        })
        .await
    }

    async fn mark_read(&self, request: &ReadRequest) -> anyhow::Result<Option<String>> {
        let external_id = &request.external_id;
        let max_id = super::ids::parse_message_external_id(external_id, &self.config_id)
            .map(|r| r.msg_id())
            .ok_or_else(|| anyhow::anyhow!("invalid message ID: {external_id}"))?;
        let chat_id = self.chat_id_of(&request.conversation_external_id)?;

        let conn = self.op_client()?;
        let client = &conn.client;
        within(OP_TIMEOUT, "mark as read", async {
            let peer = send::resolve_numeric_peer(client, chat_id).await?;
            let peer_ref = send::peer_ref(&peer).await?;
            super::read_state::mark_read(client, peer_ref, max_id).await
        })
        .await?;
        Ok(None)
    }

    async fn mark_unread(&self, request: &ReadRequest) -> anyhow::Result<Option<String>> {
        let chat_id = self.chat_id_of(&request.conversation_external_id)?;

        let conn = self.op_client()?;
        let client = &conn.client;
        within(OP_TIMEOUT, "mark as unread", async {
            let peer = send::resolve_numeric_peer(client, chat_id).await?;
            let peer_ref = send::peer_ref(&peer).await?;
            super::read_state::set_mark(client, peer_ref, true).await
        })
        .await?;
        Ok(Some(
            "Telegram marks the chat as unread, not its messages: the last one is shown as \
             unread in void"
                .into(),
        ))
    }

    async fn forward(
        &self,
        external_id: &str,
        conversation_external_id: &str,
        to: &str,
        _options: void_core::connector::ForwardOptions<'_>,
    ) -> anyhow::Result<String> {
        let raw_msg_id: i32 = super::ids::parse_message_external_id(external_id, &self.config_id)
            .map(|r| r.msg_id())
            .ok_or_else(|| anyhow::anyhow!("invalid message ID: {external_id}"))?;

        let raw_chat_id: i64 =
            send::strip_telegram_prefix(conversation_external_id, &self.config_id)
                .parse()
                .map_err(|_| {
                    anyhow::anyhow!("invalid conversation ID: {conversation_external_id}")
                })?;

        let conn = self.op_client()?;
        let client = &conn.client;
        within(OP_TIMEOUT, "the forward", async {
            let source = send::resolve_numeric_peer(client, raw_chat_id).await?;
            let source_ref = send::peer_ref(&source).await?;

            let dest = send::resolve_peer(client, to).await?;
            let dest_ref = send::peer_ref(&dest).await?;

            let forwarded: Vec<Option<TgMessage>> = client
                .forward_messages(dest_ref, &[raw_msg_id], source_ref)
                .await?;

            Ok(forwarded
                .into_iter()
                .flatten()
                .next()
                .map(|m| m.id().to_string())
                .unwrap_or_else(|| "forwarded".to_string()))
        })
        .await
    }
}

impl TelegramConnector {
    /// The chat and the message of a reply id.
    pub(super) fn reply_target(&self, reply_id: &str) -> anyhow::Result<(String, i32)> {
        let (conv_ext_id, msg_ext_id) = void_core::models::parse_reply_id(reply_id)?;
        let (chat, message) = self.numeric_ids(&conv_ext_id, &msg_ext_id)?;
        Ok((chat.to_string(), message))
    }

    /// Send a message, or leave it with Telegram until `send_at`. An error
    /// raised before the request that sends it is marked as such.
    pub(super) async fn deliver(
        &self,
        to: &str,
        reply_to: Option<i32>,
        content: &MessageContent,
        mentions: &[String],
        send_at: Option<i64>,
    ) -> anyhow::Result<TgMessage> {
        let conn = self.op_client().map_err(not_sent)?;
        let client = &conn.client;
        let (peer, message) = within(op_timeout(content), "the send", async {
            let peer = send::resolve_peer(client, to).await?;
            let peer = send::peer_ref(&peer).await?;
            // Before the upload: it can fail.
            let people = send::people(client, mentions).await?;
            let mut message = match content {
                MessageContent::File {
                    path,
                    caption,
                    mime_type,
                    ..
                } => {
                    media::upload_and_build_media_message(
                        client,
                        path,
                        caption.as_deref(),
                        mime_type.as_deref(),
                    )
                    .await?
                }
                _ => send::build_input_message(content),
            };
            if !people.is_empty() {
                let (text, entities) = with_entities(content.text(), &people);
                message = message.text(text).fmt_entities(entities);
            }
            let at = send_at.and_then(|at| u64::try_from(at).ok());
            let at = at.map(|at| std::time::UNIX_EPOCH + std::time::Duration::from_secs(at));
            Ok((peer, message.reply_to(reply_to).schedule_date(at)))
        })
        .await
        .map_err(not_sent)?;
        within(OP_TIMEOUT, "the send", async {
            Ok(client.send_message(peer, message).await?)
        })
        .await
    }

    /// Telegram's numbers for a stored conversation and one of its messages.
    fn numeric_ids(&self, conversation: &str, message: &str) -> anyhow::Result<(i64, i32)> {
        let msg_id = super::ids::parse_message_external_id(message, &self.config_id)
            .map(|r| r.msg_id())
            .ok_or_else(|| anyhow::anyhow!("invalid message ID: {message}"))?;
        let chat_id = send::strip_telegram_prefix(conversation, &self.config_id)
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid conversation ID: {conversation}"))?;
        Ok((chat_id, msg_id))
    }
}

/// Health checks must answer quickly, even with the network down.
const HEALTH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Sending a file uploads it first: give it the transfer limit.
fn op_timeout(content: &MessageContent) -> std::time::Duration {
    match content {
        MessageContent::File { .. } => TRANSFER_TIMEOUT,
        _ => OP_TIMEOUT,
    }
}

async fn qr_login_loop(
    client: &Client,
    handle: &SenderPoolFatHandle,
    api_hash: &str,
    api_id: i32,
) -> anyhow::Result<()> {
    const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3);
    const MAX_ATTEMPTS: usize = 60;

    for attempt in 0..MAX_ATTEMPTS {
        let export = tl::functions::auth::ExportLoginToken {
            api_id,
            api_hash: api_hash.to_string(),
            except_ids: vec![],
        };

        let response = client.invoke(&export).await?;

        match response {
            tl::enums::auth::LoginToken::Token(token) => {
                if attempt % 5 == 0 {
                    let encoded = URL_SAFE_NO_PAD.encode(&token.token);
                    let url = format!("tg://login?token={encoded}");
                    render_qr(&url);
                }
                debug!(attempt, "polling for QR code scan");
                tokio::time::sleep(POLL_INTERVAL).await;
            }
            tl::enums::auth::LoginToken::MigrateTo(migrate) => {
                let old_dc = handle
                    .session
                    .home_dc_id()
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                debug!(
                    old_dc,
                    new_dc = migrate.dc_id,
                    "QR scan detected, migrating home DC"
                );
                handle.thin.disconnect_from_dc(old_dc);
                handle
                    .session
                    .set_home_dc_id(migrate.dc_id)
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;

                let import = tl::functions::auth::ImportLoginToken {
                    token: migrate.token,
                };
                match client.invoke_in_dc(migrate.dc_id, &import).await {
                    Ok(tl::enums::auth::LoginToken::Success(success)) => {
                        log_auth_success(&success);
                        return Ok(());
                    }
                    Ok(_) => anyhow::bail!("unexpected response after DC migration"),
                    Err(e) => {
                        warn!(error = %e, "DC migration import failed, retrying with fresh token");
                        continue;
                    }
                }
            }
            tl::enums::auth::LoginToken::Success(success) => {
                log_auth_success(&success);
                return Ok(());
            }
        }
    }
    anyhow::bail!("QR login timed out after {MAX_ATTEMPTS} attempts — please retry")
}

fn log_auth_success(success: &tl::types::auth::LoginTokenSuccess) {
    match &success.authorization {
        tl::enums::auth::Authorization::Authorization(auth) => {
            if let tl::enums::User::User(user) = &auth.user {
                let name = user.first_name.as_deref().unwrap_or("Unknown");
                info!(user = %name, "telegram QR sign-in successful");
                eprintln!("\nSigned in as {name}");
            }
        }
        tl::enums::auth::Authorization::SignUpRequired(_) => {
            warn!("QR login returned sign-up required (unexpected)");
        }
    }
}

fn render_qr(url: &str) {
    if let Err(e) = qr2term::print_qr(url) {
        eprintln!("Could not render QR code: {e}");
        eprintln!("Open this URL in a QR reader: {url}");
    }
}
