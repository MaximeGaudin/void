mod sync;

use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use void_core::connector::Connector;
use void_core::db::Database;
use void_core::models::{ConnectorType, HealthStatus, MessageContent};
use void_core::poll::PollHealth;

use crate::api::HnClient;
use crate::CONNECTOR_ID;

pub struct HackerNewsConnector {
    config_id: String,
    keywords: Vec<String>,
    min_score: u32,
    poll_interval_secs: u64,
    health: PollHealth,
}

impl HackerNewsConnector {
    pub fn new(
        connection_id: &str,
        keywords: Vec<String>,
        min_score: u32,
        poll_interval_secs: u64,
    ) -> Self {
        Self {
            config_id: connection_id.to_string(),
            keywords: keywords.iter().map(|k| k.to_lowercase()).collect(),
            min_score,
            poll_interval_secs,
            health: PollHealth::new(),
        }
    }
}

#[async_trait]
impl Connector for HackerNewsConnector {
    fn connector_type(&self) -> ConnectorType {
        ConnectorType::from_static(CONNECTOR_ID)
    }

    fn connection_id(&self) -> &str {
        &self.config_id
    }

    async fn authenticate(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn start_sync(&self, db: Arc<Database>, cancel: CancellationToken) -> anyhow::Result<()> {
        let feed = sync::Feed {
            connection_id: &self.config_id,
            keywords: &self.keywords,
            min_score: self.min_score,
        };
        sync::run_sync(
            &db,
            &HnClient::new(),
            &feed,
            self.poll_interval_secs,
            self.health.clone(),
            cancel,
        )
        .await
    }

    async fn health_check(&self) -> anyhow::Result<HealthStatus> {
        Ok(void_core::poll::health_status(
            &self.config_id,
            ConnectorType::from_static(CONNECTOR_ID),
            &self.health,
            "HN API is public, no auth required",
        ))
    }

    async fn send_message(&self, _to: &str, _content: MessageContent) -> anyhow::Result<String> {
        anyhow::bail!("Hacker News is a read-only connector")
    }

    async fn reply(
        &self,
        _message_id: &str,
        _content: MessageContent,
        _in_thread: bool,
    ) -> anyhow::Result<String> {
        anyhow::bail!("Hacker News is a read-only connector")
    }
}
