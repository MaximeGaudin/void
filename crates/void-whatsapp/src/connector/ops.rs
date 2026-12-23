//! Send/reply/download using the sync daemon's live WhatsApp client.

use std::sync::Arc;

use anyhow::Context;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use tracing::{debug, info, warn};
use void_core::models::MessageContent;
use void_core::reactions::{ReactionChange, ReactionRequest};
use wa_rs::client::Client;
use wa_rs::send::SendOptions;
use wa_rs::Jid;
use wa_rs_proto::whatsapp::Message as WaMessage;

use super::delivery::{confirm_stream_past_write, precheck, with_send_timeout};
use super::media::{download_media_with_client, text_after_file, upload_and_build_media_message};
use super::quote::quote_context;
use super::reaction::{build_reaction, own_reaction, reaction_emoji};
use super::self_chat::OwnIdentity;
use super::send::{address_dm_by_phone, build_wa_message, normalize_recipient, parse_jid};
use super::{SentTo, WhatsAppConnector};
use crate::rpc::{check_rpc_content, rpc_to_message_content};
use crate::rpc::{RpcMethod, RpcResult};
use void_core::models::parse_reply_id;

impl WhatsAppConnector {
    pub(crate) async fn require_sync_client(&self) -> anyhow::Result<Arc<Client>> {
        self.client.lock().await.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "WhatsApp sync connection not ready for '{}'. Wait for sync to connect.",
                self.config_id
            )
        })
    }

    pub async fn dispatch_rpc(&self, method: RpcMethod) -> anyhow::Result<RpcResult> {
        match method {
            RpcMethod::Send { to, content } => {
                check_rpc_content(&content)?;
                let message_id = self
                    .send_via_sync(&to, rpc_to_message_content(content))
                    .await?;
                Ok(RpcResult::MessageId { message_id })
            }
            RpcMethod::Reply {
                message_id,
                content,
                in_thread,
            } => {
                check_rpc_content(&content)?;
                let sent_id = self
                    .reply_via_sync(&message_id, rpc_to_message_content(content), in_thread)
                    .await?;
                Ok(RpcResult::MessageId {
                    message_id: sent_id,
                })
            }
            RpcMethod::Forward {
                external_id,
                conversation_external_id,
                to,
                email,
            } => {
                let message_id = void_core::connector::Connector::forward(
                    self,
                    &external_id,
                    &conversation_external_id,
                    &to,
                    email.forward_options(),
                )
                .await?;
                Ok(RpcResult::MessageId { message_id })
            }
            RpcMethod::React { request } => {
                let change = self.react_via_sync(&request).await?;
                Ok(RpcResult::Reacted {
                    change: Some(change),
                })
            }
            RpcMethod::DownloadMedia { params } => {
                let data = self
                    .download_media_via_sync(
                        &params.direct_path,
                        &params.media_key,
                        &params.file_sha256,
                        &params.file_enc_sha256,
                        params.file_length,
                        &params.media_type,
                    )
                    .await?;
                Ok(RpcResult::MediaBytes {
                    data_base64: STANDARD.encode(data),
                })
            }
            RpcMethod::DownloadMessage { .. } => {
                anyhow::bail!("a WhatsApp file is downloaded with the keys of its message")
            }
            RpcMethod::DownloadMediaToFile { params, path } => {
                let out = std::path::PathBuf::from(&path);
                if !out.is_absolute() {
                    anyhow::bail!(
                        "output path '{path}' is relative; the daemon needs an absolute path"
                    );
                }
                let client = self.require_sync_client().await?;
                let bytes = super::media::download_params_to_path(&client, &params, &out).await?;
                Ok(RpcResult::FileWritten { path, bytes })
            }
        }
    }

    pub async fn send_via_sync(&self, to: &str, content: MessageContent) -> anyhow::Result<String> {
        info!(connection_id = %self.config_id, "sending WhatsApp message via sync");
        self.send_to(to, content, None).await
    }

    pub async fn reply_via_sync(
        &self,
        message_id: &str,
        content: MessageContent,
        in_thread: bool,
    ) -> anyhow::Result<String> {
        let (chat_jid, quoted_msg_id) = parse_reply_id(message_id)?;
        info!(
            connection_id = %self.config_id,
            quoted_msg_id = %quoted_msg_id,
            in_thread,
            "sending WhatsApp reply via sync"
        );
        self.send_to(&chat_jid, content, in_thread.then_some(quoted_msg_id))
            .await
    }

    /// The one send sequence behind send, reply and notes-to-self: liveness
    /// precheck, build (quoting `quote` when given), write, barrier, record.
    async fn send_to(
        &self,
        target: &str,
        content: MessageContent,
        quote: Option<String>,
    ) -> anyhow::Result<String> {
        let client = self.require_sync_client().await?;
        let identity = self.own_identity.lock().expect("mutex").clone();

        // Refuse to write into a dead socket. See `delivery` for why the
        // library's own `Ok(id)` is not evidence that anything was sent.
        precheck(&client, &self.config_id).await?;

        let self_chat = identity.should_route_as_self_chat(target);
        let (chat_jid, jid) = self.address(&client, &identity, target).await?;

        let db = self.store_db.lock().expect("mutex").clone();
        let context_info = quote.map(|id| {
            quote_context(
                db.as_deref(),
                &self.config_id,
                &identity,
                &chat_jid,
                &jid,
                id,
            )
        });
        let msg = match &content {
            MessageContent::File {
                path,
                caption,
                mime_type,
                ..
            } => {
                upload_and_build_media_message(
                    &client,
                    path,
                    mime_type.as_deref(),
                    caption.as_deref(),
                    context_info,
                )
                .await?
            }
            _ => build_wa_message(&content, context_info)?,
        };
        let text_after = match &content {
            MessageContent::File { path, caption, .. } => text_after_file(path, caption.as_deref()),
            MessageContent::Text { .. } => None,
        };

        let sent_to = if self_chat {
            SentTo::SelfChat(target)
        } else {
            SentTo::Chat(&chat_jid)
        };
        let msg_id = self.deliver(&client, jid.clone(), msg, sent_to).await?;
        if let Some(text) = text_after {
            let msg = build_wa_message(&MessageContent::from_text(&text), None)?;
            self.deliver(&client, jid, msg, sent_to)
                .await
                .context("the audio file was sent, but not the text that goes with it")?;
        }
        super::presence::schedule_unavailable(Arc::clone(&client));
        Ok(msg_id)
    }

    /// Write one message, make sure the server read it, and store it.
    async fn deliver(
        &self,
        client: &Client,
        jid: Jid,
        msg: WaMessage,
        sent_to: SentTo<'_>,
    ) -> anyhow::Result<String> {
        // The timeout covers the stanza write; a media upload has its own
        // size-proportional deadline.
        let msg_id = with_send_timeout(
            &self.config_id,
            client.send_message_with_options(jid, msg.clone(), SendOptions::default()),
        )
        .await?;
        confirm_stream_past_write(client, &self.config_id, &msg_id).await?;
        debug!(connection_id = %self.config_id, message_id = %msg_id, "WhatsApp message sent via sync");
        self.record_sent(client, sent_to, &msg_id, &msg).await;
        Ok(msg_id)
    }

    /// The chat a send to `target` is filed under, and the JID its stanza is
    /// addressed to.
    async fn address(
        &self,
        client: &Client,
        identity: &OwnIdentity,
        target: &str,
    ) -> anyhow::Result<(String, Jid)> {
        let jid = if identity.should_route_as_self_chat(target) {
            // Notes-to-self go out through the regular DM path to my own
            // phone JID: the LID-targeted stanza of 0.10.1 encrypted only for
            // linked devices and never reached the phone.
            let identity = identity.enrich_from_client(client).await;
            let own_pn = identity.phone_jid.as_deref().ok_or_else(|| {
                anyhow::anyhow!("WhatsApp phone JID not available for notes-to-self send")
            })?;
            parse_jid(own_pn)?
        } else {
            normalize_recipient(target)?
        };
        // Filed under the chat as given, whatever address the stanza uses.
        let chat_jid = jid.to_string();
        let jid = if jid.is_lid() {
            let phone = client.get_phone_number_from_lid(&jid.user).await;
            if phone.is_none() {
                warn!(connection_id = %self.config_id, "no phone number known for this LID chat; the message may not show on your phone");
            }
            address_dm_by_phone(jid, phone.as_deref())
        } else {
            jid
        };
        Ok((chat_jid, jid))
    }

    /// Send a reaction, or an empty one, which removes it.
    pub(crate) async fn react_via_sync(
        &self,
        request: &ReactionRequest,
    ) -> anyhow::Result<ReactionChange> {
        let emoji = reaction_emoji(request)?;
        info!(connection_id = %self.config_id, message_id = %request.external_id, remove = request.remove, "sending WhatsApp reaction via sync");
        let client = self.require_sync_client().await?;
        let identity = self.own_identity.lock().expect("mutex").clone();
        let identity = identity.enrich_from_client(&client).await;
        precheck(&client, &self.config_id).await?;

        let (_, jid) = self
            .address(&client, &identity, &request.conversation_external_id)
            .await?;
        let msg = build_reaction(request, emoji.as_deref(), &identity, &jid)?;
        let msg_id = with_send_timeout(
            &self.config_id,
            client.send_message_with_options(jid, msg, SendOptions::default()),
        )
        .await?;
        confirm_stream_past_write(&client, &self.config_id, &msg_id).await?;
        super::presence::schedule_unavailable(Arc::clone(&client));
        Ok(own_reaction(&identity, &self.config_id, None, emoji))
    }

    pub async fn download_media_via_sync(
        &self,
        direct_path: &str,
        media_key_b64: &str,
        file_sha256_b64: &str,
        file_enc_sha256_b64: &str,
        file_length: u64,
        media_type_str: &str,
    ) -> Result<Vec<u8>, crate::error::WhatsAppError> {
        let client = self.require_sync_client().await.map_err(|e| {
            crate::error::WhatsAppError::Connection(format!(
                "WhatsApp sync connection not ready for '{}': {e}",
                self.config_id
            ))
        })?;
        download_media_with_client(
            &client,
            direct_path,
            media_key_b64,
            file_sha256_b64,
            file_enc_sha256_b64,
            file_length,
            media_type_str,
        )
        .await
    }
}
