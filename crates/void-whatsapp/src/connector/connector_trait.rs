use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};
use wa_rs::types::events::Event;

use void_core::connector::Connector;
use void_core::db::Database;
use void_core::mentions::{Member, MentionTarget};
use void_core::models::*;
use void_core::own_messages::{DeleteRequest, EditRequest, EditedMessage};
use void_core::reactions::{ReactionChange, ReactionRequest};
use void_core::read_state::ReadRequest;
use void_core::scheduled::{common_failure, not_sent, SendFailure};

use crate::CONNECTOR_ID;

use super::lifecycle::classify_bot_exit;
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
        // Pairing is followed by the first login, where WhatsApp pushes the
        // history. Store it rather than letting the setup process ack and
        // drop it. (Disconnecting right after `PairSuccess` is not an option:
        // wa-rs keeps "run the initial full sync" in memory only.)
        let db = self.store_for_connection();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
        let mut bot_task = self.host(db, Some(tx)).await?.run().await?;
        self.await_ready(&mut bot_task, &mut rx, true).await
    }

    async fn start_sync(&self, db: Arc<Database>, cancel: CancellationToken) -> anyhow::Result<()> {
        info!(config_id = %self.config_id, "starting WhatsApp sync");
        self.attach_store(Arc::clone(&db));
        super::jid_alias::merge_known_duplicates(&db, &self.config_id);
        *self.terminal.lock().expect("mutex") = None;

        let opening = self.host(Some(Arc::clone(&db)), None);
        let Some(host) = cancel.run_until_cancelled(opening).await else {
            return Ok(());
        };
        let host = host?;

        let _refreshers = self.spawn_refreshers(db, &cancel);

        // Starting asks WhatsApp for its current version: a stop must not
        // wait for that. An interrupted start leaves an unusable client.
        let Some(started) = cancel.run_until_cancelled(host.run()).await else {
            self.client.lock().await.take();
            super::host::forget(&self.session_db_path).await;
            return Ok(());
        };
        let mut bot_task = started?;

        let (cancelled, task_result) = tokio::select! {
            result = &mut bot_task => (false, result),
            _ = cancel.cancelled() => {
                info!("WhatsApp sync cancelled");
                (true, Ok(()))
            }
        };
        // Return only once the connection is closed: after a config change the
        // next run connects right away, and two connections with one session
        // make WhatsApp drop the first with "stream replaced" (#167).
        if let Some(client) = self.client.lock().await.take() {
            if !super::lifecycle::close(client.disconnect(), &mut bot_task).await {
                super::host::forget(&self.session_db_path).await;
            }
        }
        task_result.map_err(|e| anyhow::anyhow!("WhatsApp bot error: {e}"))?;
        let terminal = self.terminal.lock().expect("mutex").clone();
        if matches!(
            terminal,
            Some(super::lifecycle::TerminalReason::LoggedOut(_))
        ) {
            super::host::forget(&self.session_db_path).await;
        }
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
            (None, None) => (
                false,
                "no session found. Run `void setup` to pair.".to_string(),
            ),
        };
        Ok(HealthStatus {
            connection_id: self.config_id.clone(),
            connector_type: ConnectorType::from_static(CONNECTOR_ID),
            ok,
            message,
            last_sync: None,
            message_count: None,
            warning: None,
        })
    }

    async fn send_message(&self, to: &str, content: MessageContent) -> anyhow::Result<String> {
        let connection = self.connect().await.map_err(not_sent)?;
        let sent = self.send_via_sync(to, content).await;
        connection.close().await;
        sent
    }

    /// Reply to a WhatsApp message. `message_id` format: `chat_jid:wa_msg_id`.
    /// When `in_thread` is true, the reply quotes the original message.
    async fn reply(
        &self,
        message_id: &str,
        content: MessageContent,
        in_thread: bool,
    ) -> anyhow::Result<String> {
        let connection = self.connect().await.map_err(not_sent)?;
        let sent = self.reply_via_sync(message_id, content, in_thread).await;
        connection.close().await;
        sent
    }

    async fn send_mentioning(
        &self,
        target: &MentionTarget,
        content: MessageContent,
        mentioned: &[String],
    ) -> anyhow::Result<String> {
        super::mentions::check_all(&content, mentioned)?;
        let connection = self.connect().await.map_err(not_sent)?;
        let done = self
            .send_mentioning_via_sync(target, content, mentioned)
            .await;
        connection.close().await;
        done
    }

    async fn members(&self, conversation_external_id: &str) -> anyhow::Result<Vec<Member>> {
        let connection = self.connect().await?;
        let done = self.members_via_sync(conversation_external_id).await;
        connection.close().await;
        done
    }

    async fn react(&self, request: &ReactionRequest) -> anyhow::Result<Option<ReactionChange>> {
        super::reaction::reaction_emoji(request)?;
        let connection = self.connect().await?;
        let change = self.react_via_sync(request).await;
        connection.close().await;
        change.map(Some)
    }

    async fn mark_read(&self, request: &ReadRequest) -> anyhow::Result<Option<String>> {
        let connection = self.connect().await?;
        let done = self.mark_read_via_sync(request).await;
        connection.close().await;
        done
    }

    async fn edit(&self, request: &EditRequest) -> anyhow::Result<EditedMessage> {
        super::own_messages::check_edit(request, chrono::Utc::now().timestamp())?;
        let connection = self.connect().await?;
        let done = self.edit_via_sync(request).await;
        connection.close().await;
        done
    }

    async fn delete(&self, request: &DeleteRequest) -> anyhow::Result<()> {
        super::own_messages::check_delete(request, chrono::Utc::now().timestamp())?;
        let connection = self.connect().await?;
        let done = self.delete_via_sync(request).await;
        connection.close().await;
        done
    }

    /// The daemon must not open a second connection beside its own.
    fn ready_to_send(&self) -> bool {
        self.client.try_lock().is_ok_and(|client| {
            client
                .as_ref()
                .is_some_and(|c| c.is_connected() && c.is_logged_in())
        })
    }

    fn send_failure(&self, error: &anyhow::Error) -> SendFailure {
        match error.downcast_ref::<super::delivery::SendFailure>() {
            // Nothing was written.
            Some(super::delivery::SendFailure::NotLive { .. }) => {
                SendFailure::NotSent { retry_in: None }
            }
            Some(_) => SendFailure::Unknown,
            None => common_failure(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connector::delivery::SendFailure as Delivery;

    #[test]
    fn only_what_was_not_written_is_sent_again() {
        let wa = WhatsAppConnector::new("wa", "nowhere.db");
        assert!(!wa.ready_to_send(), "no connection yet");
        let later = SendFailure::NotSent { retry_in: None };
        assert_eq!(
            wa.send_failure(&not_sent(anyhow::anyhow!("no session"))),
            later
        );
        assert_eq!(
            wa.send_failure(&anyhow::anyhow!("socket closed")),
            SendFailure::Unknown
        );
        let aborted = Delivery::NotLive {
            connection_id: "wa".into(),
            reason: "stale stream",
        };
        assert_eq!(wa.send_failure(&aborted.into()), later);
    }
}
