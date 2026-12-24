mod sync;

use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use void_core::connector::Connector;
use void_core::db::Database;
use void_core::models::{parse_reply_id, ConnectorType, HealthStatus, MessageContent};
use void_core::poll::PollHealth;

pub struct RedditConnector {
    config_id: String,
    client_id: String,
    client_secret: String,
    refresh_token: Option<String>,
    subreddits: Vec<String>,
    keywords: Vec<String>,
    min_score: u32,
    poll_interval_secs: u64,
    health: PollHealth,
}

impl RedditConnector {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        connection_id: &str,
        client_id: String,
        client_secret: String,
        refresh_token: Option<String>,
        subreddits: Vec<String>,
        keywords: Vec<String>,
        min_score: u32,
        poll_interval_secs: u64,
    ) -> Self {
        Self {
            config_id: connection_id.to_string(),
            client_id,
            client_secret,
            refresh_token,
            subreddits: subreddits
                .iter()
                .map(|s| crate::api::sanitize_subreddit(s))
                .filter(|s| !s.is_empty())
                .collect(),
            keywords: keywords.iter().map(|k| k.to_lowercase()).collect(),
            min_score,
            poll_interval_secs,
            health: PollHealth::new(),
        }
    }

    fn client(&self) -> crate::api::RedditClient {
        crate::api::RedditClient::with_refresh_token(
            &self.client_id,
            &self.client_secret,
            self.refresh_token.clone(),
        )
    }
}

#[async_trait]
impl Connector for RedditConnector {
    fn connector_type(&self) -> ConnectorType {
        ConnectorType::from_static(crate::CONNECTOR_ID)
    }

    fn connection_id(&self) -> &str {
        &self.config_id
    }

    /// Nobody writes through this connection: no message is the user's.
    fn own_identity(&self) -> Option<void_core::models::Identity> {
        Some(void_core::models::Identity::default())
    }

    async fn authenticate(&mut self) -> anyhow::Result<()> {
        let client = self.client();
        let _ = client.subreddit_hot("all", 1).await?;
        Ok(())
    }

    async fn start_sync(&self, db: Arc<Database>, cancel: CancellationToken) -> anyhow::Result<()> {
        let subs = sync::Subscriptions {
            connection_id: &self.config_id,
            subreddits: &self.subreddits,
            keywords: &self.keywords,
            min_score: self.min_score,
            comment_sync_enabled: self.refresh_token.is_some(),
        };
        sync::run_sync(
            &db,
            &self.client(),
            &subs,
            self.poll_interval_secs,
            self.health.clone(),
            cancel,
        )
        .await
    }

    async fn health_check(&self) -> anyhow::Result<HealthStatus> {
        let client = self.client();
        let check = client.subreddit_hot("all", 1).await;
        let ok_message = if self.refresh_token.is_some() {
            "Reddit OAuth credentials valid (commenting enabled)"
        } else {
            "Reddit OAuth credentials valid (read-only)"
        };
        let mut status = void_core::poll::health_status(
            &self.config_id,
            ConnectorType::from_static(crate::CONNECTOR_ID),
            &self.health,
            ok_message,
        );
        if let Err(e) = check {
            status.ok = false;
            // The reason used to be discarded ("Reddit OAuth check failed").
            status.message = format!("Reddit OAuth check failed: {e:#}");
        }
        Ok(status.with_warning(client.permission_warning()))
    }

    async fn send_message(&self, to: &str, content: MessageContent) -> anyhow::Result<String> {
        let text = content.text();
        let post_id = crate::api::extract_post_id(to)?;
        let client = self.client();
        client.post_comment(&format!("t3_{post_id}"), text).await
    }

    async fn reply(
        &self,
        message_id: &str,
        content: MessageContent,
        _in_thread: bool,
    ) -> anyhow::Result<String> {
        let (conv_external_id, msg_external_id) = parse_reply_id(message_id)?;
        let text = content.text();
        let client = self.client();

        let thing_id = if msg_external_id.contains("_postbody_") {
            let post_id = crate::api::extract_post_id_from_postbody_external(
                &msg_external_id,
                &self.config_id,
            )?;
            format!("t3_{post_id}")
        } else if msg_external_id.contains("_comment_") {
            let comment_id =
                crate::api::extract_comment_id_from_external(&msg_external_id, &self.config_id)?;
            format!("t1_{comment_id}")
        } else if conv_external_id.contains("_post_") {
            let post_id = crate::api::extract_post_id(&conv_external_id)?;
            format!("t3_{post_id}")
        } else {
            anyhow::bail!(
                "Reddit reply target must be a post thread comment or post body (got {message_id})"
            );
        };

        client.post_comment(&thing_id, text).await
    }
}
