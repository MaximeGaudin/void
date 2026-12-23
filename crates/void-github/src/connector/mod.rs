mod sync;

use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use void_core::connector::Connector;
use void_core::db::Database;
use void_core::models::{ConnectorType, HealthStatus};
use void_core::poll::PollHealth;

use crate::reasons::DEFAULT_REASONS;
use crate::CONNECTOR_ID;

pub struct GitHubConnector {
    config_id: String,
    token: String,
    username: String,
    poll_interval_secs: u64,
    reasons: Vec<&'static str>,
    health: PollHealth,
}

impl GitHubConnector {
    pub fn new(
        connection_id: &str,
        token: String,
        username: String,
        poll_interval_secs: u64,
    ) -> Self {
        Self {
            config_id: connection_id.to_string(),
            token,
            username,
            poll_interval_secs,
            reasons: DEFAULT_REASONS.to_vec(),
            health: PollHealth::new(),
        }
    }

    /// Notification reasons to sync, from [`crate::reasons::parse_reasons`].
    pub fn with_reasons(mut self, reasons: Vec<&'static str>) -> Self {
        self.reasons = reasons;
        self
    }
}

#[async_trait]
impl Connector for GitHubConnector {
    fn connector_type(&self) -> ConnectorType {
        ConnectorType::from_static(CONNECTOR_ID)
    }

    fn connection_id(&self) -> &str {
        &self.config_id
    }

    async fn authenticate(&mut self) -> anyhow::Result<()> {
        let client = crate::api::GitHubClient::new(&self.token);
        let user = client.current_user().await?;
        if !self.username.eq_ignore_ascii_case(&user.login) {
            tracing::warn!(
                configured = %self.username,
                actual = %user.login,
                "GitHub username differs from configured value; using configured username"
            );
        }
        client.check_notifications_access().await
    }

    async fn start_sync(&self, db: Arc<Database>, cancel: CancellationToken) -> anyhow::Result<()> {
        sync::run_sync(
            &db,
            &self.config_id,
            &crate::api::GitHubClient::new(&self.token),
            &self.reasons,
            self.poll_interval_secs,
            self.health.clone(),
            cancel,
        )
        .await
    }

    async fn health_check(&self) -> anyhow::Result<HealthStatus> {
        let client = crate::api::GitHubClient::new(&self.token);
        let checked = async {
            let user = client.current_user().await?;
            client.check_notifications_access().await?;
            anyhow::Ok(user)
        };
        let ok_message = match checked.await {
            Ok(user) => format!("Authenticated as @{}", user.login),
            Err(e) => {
                let mut status = void_core::poll::health_status(
                    &self.config_id,
                    ConnectorType::from_static(CONNECTOR_ID),
                    &self.health,
                    "",
                );
                status.ok = false;
                status.message = format!("{e:#}");
                return Ok(status);
            }
        };
        Ok(void_core::poll::health_status(
            &self.config_id,
            ConnectorType::from_static(CONNECTOR_ID),
            &self.health,
            &ok_message,
        ))
    }
}
