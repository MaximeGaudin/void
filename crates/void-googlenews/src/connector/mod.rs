mod sync;

use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use void_core::connector::Connector;
use void_core::db::Database;
use void_core::models::{ConnectorType, HealthStatus};
use void_core::poll::PollHealth;

use crate::api::GoogleNewsClient;
use crate::CONNECTOR_ID;

pub struct GoogleNewsConnector {
    config_id: String,
    keywords: Vec<String>,
    when: String,
    language: String,
    country: String,
    poll_interval_secs: u64,
    health: PollHealth,
}

impl GoogleNewsConnector {
    pub fn new(
        connection_id: &str,
        keywords: Vec<String>,
        when: &str,
        language: &str,
        country: &str,
        poll_interval_secs: u64,
    ) -> Self {
        Self {
            config_id: connection_id.to_string(),
            keywords: keywords
                .iter()
                .map(|k| k.trim().to_string())
                .filter(|k| !k.is_empty())
                .collect(),
            when: when.to_string(),
            language: language.to_string(),
            country: country.to_string(),
            poll_interval_secs,
            health: PollHealth::new(),
        }
    }
}

#[async_trait]
impl Connector for GoogleNewsConnector {
    fn connector_type(&self) -> ConnectorType {
        ConnectorType::from_static(CONNECTOR_ID)
    }

    fn connection_id(&self) -> &str {
        &self.config_id
    }

    /// Nobody writes through this connection: no message is the user's.
    fn own_identity(&self) -> Option<void_core::models::Identity> {
        Some(void_core::models::Identity::default())
    }

    async fn start_sync(&self, db: Arc<Database>, cancel: CancellationToken) -> anyhow::Result<()> {
        let searches = sync::Searches {
            connection_id: &self.config_id,
            keywords: &self.keywords,
            when: &self.when,
            language: &self.language,
            country: &self.country,
        };
        sync::run_sync(
            &db,
            &GoogleNewsClient::new(),
            &searches,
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
            "Google News RSS is public, no auth required",
        ))
    }
}
