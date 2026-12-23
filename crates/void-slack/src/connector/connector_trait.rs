use std::sync::Arc;

use async_trait::async_trait;
use tracing::{debug, info, warn};

use void_core::connector::Connector;
use void_core::db::Database;
use void_core::mentions::{clean_name, Member};
use void_core::models::*;
use void_core::own_messages::{DeleteRequest, EditRequest, EditedMessage};
use void_core::reactions::{ReactionChange, ReactionRequest};
use void_core::read_state::ReadRequest;
use void_core::scheduled::{not_sent, ScheduleOp, ScheduleReply, SendFailure};

use crate::CONNECTOR_ID;

use super::SlackConnector;

#[async_trait]
impl Connector for SlackConnector {
    fn connector_type(&self) -> ConnectorType {
        ConnectorType::from_static(CONNECTOR_ID)
    }

    fn connection_id(&self) -> &str {
        &self.connection_id
    }

    async fn authenticate(&mut self) -> anyhow::Result<()> {
        let resp = self.api.auth_test().await?;
        info!(
            user = resp.user.as_deref().unwrap_or("?"),
            team = resp.team.as_deref().unwrap_or("?"),
            "Slack authenticated"
        );
        Ok(())
    }

    async fn start_sync(
        &self,
        db: Arc<Database>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<()> {
        if let Err(e) = super::ids::migrate_message_identity(&db, &self.connection_id) {
            warn!(connection_id = %self.connection_id, error = %e, "slack message id migration failed");
        }
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            _ = self.load_self_user_id() => {}
        }
        if let Err(e) = self.store_own_id(&db) {
            warn!(connection_id = %self.connection_id, error = %e, "cannot tell which old messages are the user's");
        }

        self.caught_up.disconnected(&db, &self.connection_id);
        let needs_backfill = db
            .get_sync_state(&self.connection_id, "backfill_done")?
            .is_none();

        // Start Socket Mode immediately alongside backfill/catch-up so that
        // real-time messages arriving during backfill are not lost. The
        // event-subscription check runs first in that task, bounded in
        // time, so a hung manifest call can never keep the socket down.
        let backfill_task = async {
            if self.app_id.is_some() {
                self.check_event_subscriptions_bounded().await;
            }
            if needs_backfill {
                match self.backfill(&db).await {
                    Ok(0) => {
                        db.set_sync_state(&self.connection_id, "backfill_done", "1")
                            .ok();
                        self.caught_up.read_all(&db, &self.connection_id);
                    }
                    Ok(failed) => {
                        warn!(
                            connection_id = %self.connection_id,
                            failed,
                            "Slack backfill incomplete, will retry on next start"
                        )
                    }
                    Err(e) => {
                        warn!(connection_id = %self.connection_id, error = %e, "Slack backfill failed")
                    }
                }
            } else {
                info!(
                    connection_id = %self.connection_id,
                    "Slack backfill already complete, catching up missed messages"
                );
                match self.catch_up(&db).await {
                    Ok(0) => self.caught_up.read_all(&db, &self.connection_id),
                    Ok(_) => {}
                    Err(e) => {
                        warn!(connection_id = %self.connection_id, error = %e, "Slack catch-up failed");
                    }
                }
            }
            if let Err(e) = self.sync_saved(&db).await {
                warn!(
                    connection_id = %self.connection_id,
                    error = %e,
                    "saved sync failed (non-fatal)"
                );
            }
        };

        // Dropping the backfill on cancellation also interrupts any
        // rate-limit sleep inside it.
        let backfill_task = async {
            tokio::select! {
                _ = cancel.cancelled() => {}
                _ = backfill_task => {}
            }
        };

        let (_, socket_result) = tokio::join!(backfill_task, self.run_socket_mode(&db, &cancel));
        socket_result
    }

    async fn health_check(&self) -> anyhow::Result<HealthStatus> {
        let auth_resp = match self.api.auth_test().await {
            Ok(resp) => resp,
            Err(e) => {
                warn!(connection_id = %self.connection_id, error = %e, "Slack health check failed");
                return Ok(HealthStatus {
                    connection_id: self.connection_id.clone(),
                    connector_type: ConnectorType::from_static(CONNECTOR_ID),
                    ok: false,
                    message: format!("Auth failed: {e}"),
                    last_sync: None,
                    message_count: None,
                    warning: None,
                });
            }
        };

        if let Some(err) = self.config_token_error() {
            return Ok(HealthStatus {
                connection_id: self.connection_id.clone(),
                connector_type: ConnectorType::from_static(CONNECTOR_ID),
                ok: false,
                message: format!(
                    "Auth OK, but Slack rejected config_refresh_token ({err}); run void setup again to restore auto-repair"
                ),
                last_sync: None,
                message_count: None,
                warning: None,
            });
        }

        if self.app_id.is_some() && !self.has_config_refresh_token() {
            return Ok(HealthStatus {
                connection_id: self.connection_id.clone(),
                connector_type: ConnectorType::from_static(CONNECTOR_ID),
                ok: false,
                message: "Auth OK, but missing config_refresh_token (run void setup again to restore auto-repair)".to_string(),
                last_sync: None,
                message_count: None,
                warning: None,
            });
        }

        Ok(HealthStatus {
            connection_id: self.connection_id.clone(),
            connector_type: ConnectorType::from_static(CONNECTOR_ID),
            ok: true,
            message: format!(
                "Authenticated as {} in {}",
                auth_resp.user.as_deref().unwrap_or("?"),
                auth_resp.team.as_deref().unwrap_or("?")
            ),
            last_sync: None,
            message_count: None,
            warning: None,
        })
    }

    async fn mark_read(&self, request: &ReadRequest) -> anyhow::Result<Option<String>> {
        self.mark_read_there(request).await?;
        Ok(None)
    }

    async fn mark_unread(&self, request: &ReadRequest) -> anyhow::Result<Option<String>> {
        self.mark_unread_there(request).await?;
        Ok(None)
    }

    async fn send_message(&self, to: &str, content: MessageContent) -> anyhow::Result<String> {
        match &content {
            MessageContent::File { caption, .. } => {
                let files = content.files();
                let paths: Vec<_> = files.iter().map(|f| f.path.as_path()).collect();
                let channel = self.resolve_channel_for_file(to).await.map_err(not_sent)?;
                self.upload_files(&channel, &paths, caption.as_deref(), None)
                    .await
            }
            MessageContent::Text { body, .. } => {
                let channel = if to.contains(',') {
                    let users: Vec<&str> = to.split(',').map(|s| s.trim()).collect();
                    let channel_id = self.open_conversation(&users).await.map_err(not_sent)?;
                    info!(users = ?users, channel_id = %channel_id, "opened group conversation");
                    channel_id
                } else {
                    to.to_string()
                };
                let resp = self.api.chat_post_message(&channel, body, None).await?;
                Ok(resp.ts.unwrap_or_default())
            }
        }
    }

    async fn reply(
        &self,
        message_id: &str,
        content: MessageContent,
        in_thread: bool,
    ) -> anyhow::Result<String> {
        info!(connection_id = %self.connection_id, message_id = %message_id, in_thread, "sending Slack reply");

        // `channel_id:ts`; the ts part may itself be a stored
        // `channel_id:ts` external id.
        let Some((channel_id, ts)) = message_id.split_once(':') else {
            anyhow::bail!("invalid message_id format, expected 'channel_id:ts'");
        };
        let ts = super::ids::message_ts(ts);

        match &content {
            MessageContent::File { caption, .. } => {
                let files = content.files();
                let paths: Vec<_> = files.iter().map(|f| f.path.as_path()).collect();
                let thread_ts = if in_thread { Some(ts) } else { None };
                self.upload_files(channel_id, &paths, caption.as_deref(), thread_ts)
                    .await
            }
            MessageContent::Text { body, .. } => {
                let thread_ts = if in_thread { Some(ts) } else { None };
                let resp = self
                    .api
                    .chat_post_message(channel_id, body, thread_ts)
                    .await?;
                let reply_ts = resp.ts.clone().unwrap_or_default();
                debug!(connection_id = %self.connection_id, ts = %reply_ts, "Slack reply sent");
                Ok(reply_ts)
            }
        }
    }

    async fn members(&self, conversation_external_id: &str) -> anyhow::Result<Vec<Member>> {
        self.list_members(conversation_external_id).await
    }

    async fn fetch_thread(
        &self,
        db: &Database,
        message: &Message,
    ) -> anyhow::Result<void_core::connector::FetchedThread> {
        self.read_thread(db, message).await
    }

    async fn react(&self, request: &ReactionRequest) -> anyhow::Result<Option<ReactionChange>> {
        let Some(emoji) = request.emoji.as_deref() else {
            anyhow::bail!("Slack needs --emoji to know which reaction to remove");
        };
        let name = void_core::emoji::to_name(emoji)?;
        info!(connection_id = %self.connection_id, message_id = %request.external_id, name, remove = request.remove, "changing Slack reaction");

        let channel = &request.conversation_external_id;
        let ts = super::ids::message_ts(&request.external_id);
        let changed = if request.remove {
            self.api.reactions_remove(channel, ts, &name).await?
        } else {
            self.api.reactions_add(channel, ts, &name).await?
        };
        // Only the store needs the user's id: the reaction is already done.
        self.load_self_user_id().await;
        Ok(self.self_user_id.get().map(|user| ReactionChange::Named {
            name,
            user: user.clone(),
            is_from_me: true,
            added: !request.remove,
            changed,
        }))
    }

    async fn edit(&self, request: &EditRequest) -> anyhow::Result<EditedMessage> {
        info!(connection_id = %self.connection_id, message_id = %request.external_id, "editing Slack message");
        let ts = super::ids::message_ts(&request.external_id);
        let updated = self
            .api
            .chat_update(&request.conversation_external_id, ts, &request.text)
            .await
            .map_err(super::own_messages::refusal)?;
        Ok(super::own_messages::edited(updated))
    }

    async fn delete(&self, request: &DeleteRequest) -> anyhow::Result<()> {
        anyhow::ensure!(
            !request.for_me,
            "Slack has no deletion only for you: leave out --for-me to delete the message for \
             everyone"
        );
        info!(connection_id = %self.connection_id, message_id = %request.external_id, "deleting Slack message");
        let ts = super::ids::message_ts(&request.external_id);
        self.api
            .chat_delete(&request.conversation_external_id, ts)
            .await
            .map_err(super::own_messages::refusal)
    }

    async fn send_scheduled(
        &self,
        message: void_core::scheduled::Outgoing<'_>,
    ) -> anyhow::Result<String> {
        let reply = message.reply.map(|r| r.in_thread);
        crate::api::at_most_once(async {
            match reply {
                Some(in_thread) => self.reply(message.target, message.content, in_thread).await,
                None => self.send_message(message.target, message.content).await,
            }
        })
        .await
    }

    fn send_failure(&self, error: &anyhow::Error) -> SendFailure {
        super::scheduled::failure(error)
    }

    async fn scheduling(&self, op: &ScheduleOp) -> anyhow::Result<ScheduleReply> {
        self.scheduled(op).await
    }

    async fn forward(
        &self,
        external_id: &str,
        conversation_external_id: &str,
        to: &str,
        options: void_core::connector::ForwardOptions<'_>,
    ) -> anyhow::Result<String> {
        let comment = options.comment;
        info!(
            connection_id = %self.connection_id,
            message_ts = %external_id,
            channel = %conversation_external_id,
            to = %to,
            "forwarding Slack message"
        );

        let orig = self
            .api
            .get_single_message(
                conversation_external_id,
                super::ids::message_ts(external_id),
            )
            .await?
            .ok_or_else(|| anyhow::anyhow!("Original message not found (ts={external_id})"))?;

        let sender_name = if let Some(ref user_id) = orig.user {
            self.api
                .users_info(user_id)
                .await
                .ok()
                .and_then(|r| r.user)
                .and_then(|u| clean_name(&u.real_name.unwrap_or(u.name)))
                .unwrap_or_else(|| user_id.clone())
        } else {
            "someone".into()
        };

        let orig_text = self.text_to_quote(orig.text.as_deref().unwrap_or("")).await;

        let mut forwarded = String::new();
        if let Some(c) = comment {
            forwarded.push_str(c);
            forwarded.push_str("\n\n");
        }
        forwarded.push_str(&format!("_Forwarded from {sender_name}:_\n"));
        for line in orig_text.lines() {
            forwarded.push_str(&format!("> {line}\n"));
        }

        let target = if to.contains(',') {
            let users: Vec<&str> = to.split(',').map(|s| s.trim()).collect();
            self.open_conversation(&users).await?
        } else {
            to.to_string()
        };

        let resp = self
            .api
            .chat_post_message(&target, &forwarded, None)
            .await?;
        let ts = resp.ts.unwrap_or_default();
        debug!(connection_id = %self.connection_id, ts = %ts, "Slack message forwarded");
        Ok(ts)
    }
}
