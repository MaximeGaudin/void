//! Send/reply/download using the sync daemon's live WhatsApp client.

use std::sync::Arc;

use anyhow::Context;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use tracing::{debug, info, warn};
use void_core::connector::Connector;
use void_core::mentions::{Member, MentionTarget};
use void_core::models::MessageContent;
use void_core::own_messages::{DeleteRequest, EditRequest, EditedMessage};
use void_core::reactions::{ReactionChange, ReactionRequest};
use void_core::read_state::ReadRequest;
use void_core::scheduled::not_sent;
use wa_rs::client::Client;
use wa_rs::send::{RevokeType, SendOptions};
use wa_rs::Jid;
use wa_rs_proto::whatsapp::Message as WaMessage;

use super::delivery::{confirm_stream_past_write, precheck, with_send_timeout};
use super::media::{download_media_with_client, text_after_file, upload_and_build_media_message};
use super::mentions;
use super::own_messages::{check_chat, check_delete, check_edit};
use super::quote::quote_context;
use super::reaction::{build_reaction, own_reaction, reaction_emoji};
use super::read_state::{receipts, receipts_setting, tick_for};
use super::self_chat::OwnIdentity;
use super::send::{address_dm_by_phone, build_wa_message, normalize_recipient, parse_jid};
use super::{SentTo, WhatsAppConnector};
use crate::rpc::{check_rpc_content, rpc_to_message_content};
use crate::rpc::{RpcMethod, RpcResult};
use void_core::models::parse_reply_id;

impl WhatsAppConnector {
    pub(crate) async fn require_sync_client(&self) -> anyhow::Result<Arc<Client>> {
        self.client.lock().await.clone().ok_or_else(|| {
            not_sent(anyhow::anyhow!(
                "WhatsApp sync connection not ready for '{}'. Wait for sync to connect.",
                self.config_id
            ))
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
                let message_id = Connector::forward(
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
            RpcMethod::MarkRead { request, unread } => {
                let warning = if unread {
                    Connector::mark_unread(self, &request).await?
                } else {
                    self.mark_read_via_sync(&request).await?
                };
                Ok(RpcResult::Marked { warning })
            }
            RpcMethod::SendMentioning {
                target,
                content,
                mentions,
            } => {
                check_rpc_content(&content)?;
                let content = rpc_to_message_content(content);
                let message_id = self
                    .send_mentioning_via_sync(&target, content, &mentions)
                    .await?;
                Ok(RpcResult::MessageId { message_id })
            }
            RpcMethod::Members {
                conversation_external_id,
            } => Ok(RpcResult::Members {
                members: self.members_via_sync(&conversation_external_id).await?,
            }),
            RpcMethod::Edit { request } => {
                let edited = self.edit_via_sync(&request).await?;
                Ok(RpcResult::Edited { edited })
            }
            RpcMethod::Delete { request } => {
                self.delete_via_sync(&request).await?;
                Ok(RpcResult::Deleted)
            }
            RpcMethod::Scheduling { .. } | RpcMethod::SendScheduled { .. } => {
                anyhow::bail!("WhatsApp does not hold scheduled messages")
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
        self.send_to(to, content, None, &[]).await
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
        let quote = in_thread.then_some(quoted_msg_id);
        self.send_to(&chat_jid, content, quote, &[]).await
    }

    /// Send or reply, notifying `mentioned`.
    pub(crate) async fn send_mentioning_via_sync(
        &self,
        target: &MentionTarget,
        content: MessageContent,
        mentioned: &[String],
    ) -> anyhow::Result<String> {
        mentions::check_all(&content, mentioned)?;
        info!(connection_id = %self.config_id, mentions = mentioned.len(), "sending WhatsApp message with mentions via sync");
        match target {
            MentionTarget::New { recipient } => {
                self.send_to(recipient, content, None, mentioned).await
            }
            MentionTarget::Reply {
                message_id,
                in_thread,
            } => {
                let (chat_jid, quoted) = parse_reply_id(message_id)?;
                let quote = in_thread.then_some(quoted);
                self.send_to(&chat_jid, content, quote, mentioned).await
            }
        }
    }

    pub(crate) async fn members_via_sync(&self, chat: &str) -> anyhow::Result<Vec<Member>> {
        let client = self.require_sync_client().await?;
        let identity = self.own_identity.lock().expect("mutex").clone();
        let identity = identity.enrich_from_client(&client).await;
        let db = self.store_db.lock().expect("mutex").clone();
        mentions::members(&client, db.as_deref(), &self.config_id, &identity, chat).await
    }

    /// The one send sequence behind send, reply and notes-to-self: liveness
    /// precheck, build (quoting `quote` when given), write, barrier, record.
    async fn send_to(
        &self,
        target: &str,
        content: MessageContent,
        quote: Option<String>,
        mentioned: &[String],
    ) -> anyhow::Result<String> {
        let client = self.require_sync_client().await?;
        let identity = self.own_identity.lock().expect("mutex").clone();

        // Refuse to write into a dead socket. See `delivery` for why the
        // library's own `Ok(id)` is not evidence that anything was sent.
        precheck(&client, &self.config_id).await?;

        let self_chat = identity.should_route_as_self_chat(target);
        let (chat_jid, jid) = self
            .address(&client, &identity, target)
            .await
            .map_err(not_sent)?;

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
        let (content, context_info) = if mentioned.is_empty() {
            (content, context_info)
        } else {
            let db = self.store_db.lock().expect("mutex").clone();
            let people =
                mentions::addresses(&client, db.as_deref(), &self.config_id, &jid, mentioned)
                    .await
                    .map_err(not_sent)?;
            let (content, jids) = mentions::render(content, &people);
            (content, mentions::notifying(context_info, jids))
        };
        let msg = match &content {
            MessageContent::File {
                path,
                caption,
                mime_type,
                ..
            } => upload_and_build_media_message(
                &client,
                path,
                mime_type.as_deref(),
                caption.as_deref(),
                context_info,
            )
            .await
            .map_err(not_sent)?,
            _ => build_wa_message(&content, context_info).map_err(not_sent)?,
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

    /// Send the read receipts of `request`'s messages. Only what the user asked
    /// for with `void read` comes here.
    pub(crate) async fn mark_read_via_sync(
        &self,
        request: &ReadRequest,
    ) -> anyhow::Result<Option<String>> {
        if request.messages.is_empty() {
            return Ok(None);
        }
        let client = self.require_sync_client().await?;
        let identity = self.own_identity.lock().expect("mutex").clone();
        let identity = identity.enrich_from_client(&client).await;
        precheck(&client, &self.config_id).await?;

        let (_, jid) = self
            .address(&client, &identity, &request.conversation_external_id)
            .await?;
        let (tick, warning) = tick_for(receipts_setting(&client).await.as_ref());
        let now = chrono::Utc::now().timestamp();
        info!(connection_id = %self.config_id, messages = request.messages.len(), ?tick, "sending WhatsApp read receipts");
        for node in receipts(request, &jid, tick, now)? {
            with_send_timeout(&self.config_id, async {
                client.send_node(node).await.map_err(anyhow::Error::from)
            })
            .await?;
        }
        confirm_stream_past_write(&client, &self.config_id, &request.external_id).await?;
        super::presence::schedule_unavailable(Arc::clone(&client));
        Ok(warning)
    }

    /// Give a message the user sent a new text.
    pub(crate) async fn edit_via_sync(
        &self,
        request: &EditRequest,
    ) -> anyhow::Result<EditedMessage> {
        check_edit(request, chrono::Utc::now().timestamp())?;
        let content = build_wa_message(&MessageContent::from_text(&request.text), None)?;
        info!(connection_id = %self.config_id, message_id = %request.external_id, "editing a WhatsApp message via sync");
        self.change_own_message(
            &request.conversation_external_id,
            &request.external_id,
            |client, jid| async move {
                client
                    .edit_message(jid, &request.external_id, content)
                    .await
                    .map(drop)
            },
        )
        .await?;
        Ok(EditedMessage::default())
    }

    /// Delete a message the user sent, for everyone.
    pub(crate) async fn delete_via_sync(&self, request: &DeleteRequest) -> anyhow::Result<()> {
        check_delete(request, chrono::Utc::now().timestamp())?;
        info!(connection_id = %self.config_id, message_id = %request.external_id, "deleting a WhatsApp message via sync");
        self.change_own_message(
            &request.conversation_external_id,
            &request.external_id,
            |client, jid| async move {
                client
                    .revoke_message(jid, &request.external_id, RevokeType::Sender)
                    .await
            },
        )
        .await
    }

    /// The send sequence of [`Self::send_to`], for a change of the message
    /// `message_id` of `chat`.
    async fn change_own_message<F>(
        &self,
        chat: &str,
        message_id: &str,
        change: impl FnOnce(Arc<Client>, Jid) -> F,
    ) -> anyhow::Result<()>
    where
        F: std::future::Future<Output = anyhow::Result<()>>,
    {
        let client = self.require_sync_client().await?;
        let identity = self.own_identity.lock().expect("mutex").clone();
        precheck(&client, &self.config_id).await?;
        let (_, jid) = self.address(&client, &identity, chat).await?;
        check_chat(&jid)?;
        with_send_timeout(&self.config_id, change(Arc::clone(&client), jid)).await?;
        confirm_stream_past_write(&client, &self.config_id, message_id).await?;
        super::presence::schedule_unavailable(client);
        Ok(())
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
