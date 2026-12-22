mod sync;

use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use void_core::connector::Connector;
use void_core::db::Database;
use void_core::models::{ConnectorType, HealthStatus, MessageContent};
use void_core::poll::PollHealth;

use crate::api::CirclebackClient;
use crate::CONNECTOR_ID;

pub use sync::{
    build_action_items_message, build_conversation, build_notes_message, build_transcript_messages,
};

pub struct CirclebackConnector {
    config_id: String,
    api_key: String,
    backfill_days: u32,
    include_transcript: bool,
    poll_interval_secs: u64,
    health: PollHealth,
}

impl CirclebackConnector {
    /// Clamp the first sync to the database's retention window
    /// ([`crate::effective_backfill_days`]).
    pub fn with_retention_days(mut self, retention_days: u64) -> Self {
        self.backfill_days = crate::effective_backfill_days(self.backfill_days, retention_days);
        self
    }

    pub fn new(
        connection_id: &str,
        api_key: impl Into<String>,
        backfill_days: u32,
        include_transcript: bool,
        poll_interval_secs: u64,
    ) -> Self {
        Self {
            config_id: connection_id.to_string(),
            api_key: api_key.into(),
            backfill_days,
            include_transcript,
            poll_interval_secs,
            health: PollHealth::new(),
        }
    }

    fn client(&self) -> CirclebackClient {
        CirclebackClient::new(self.api_key.clone())
    }
}

#[async_trait]
impl Connector for CirclebackConnector {
    fn connector_type(&self) -> ConnectorType {
        ConnectorType::from_static(CONNECTOR_ID)
    }

    fn connection_id(&self) -> &str {
        &self.config_id
    }

    async fn authenticate(&mut self) -> anyhow::Result<()> {
        self.client().list_meetings(None).await.map(|_| ())
    }

    async fn start_sync(&self, db: Arc<Database>, cancel: CancellationToken) -> anyhow::Result<()> {
        let import = sync::Import {
            connection_id: &self.config_id,
            backfill_days: self.backfill_days,
            include_transcript: self.include_transcript,
        };
        sync::run_sync(
            &db,
            &self.client(),
            &import,
            self.poll_interval_secs,
            self.health.clone(),
            cancel,
        )
        .await
    }

    async fn health_check(&self) -> anyhow::Result<HealthStatus> {
        let (ok, message) = match self.client().list_meetings(None).await {
            Ok(page) => (
                true,
                format!(
                    "API key valid ({} meetings on the first page)",
                    page.meetings.len()
                ),
            ),
            Err(e) => (false, format!("Circleback API unreachable: {e:#}")),
        };
        let mut status = void_core::poll::health_status(
            &self.config_id,
            ConnectorType::from_static(CONNECTOR_ID),
            &self.health,
            &message,
        );
        if !ok {
            status.ok = false;
            status.message = message;
        }
        Ok(status)
    }

    async fn send_message(&self, _to: &str, _content: MessageContent) -> anyhow::Result<String> {
        anyhow::bail!("Circleback is a read-only connector")
    }

    async fn reply(
        &self,
        _message_id: &str,
        _content: MessageContent,
        _in_thread: bool,
    ) -> anyhow::Result<String> {
        anyhow::bail!("Circleback is a read-only connector")
    }
}
