mod sync;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use void_core::connector::Connector;
use void_core::db::Database;
use void_core::models::{ConnectorType, HealthStatus};
use void_core::permissions::{missing_warning, permission, split_scopes};
use void_core::poll::PollHealth;

use crate::api::WithingsClient;
use crate::auth::token_cache_path;
use crate::{Stream, CONNECTOR_ID};

pub struct WithingsConnector {
    config_id: String,
    client_id: String,
    client_secret: String,
    token_path: PathBuf,
    streams: Vec<Stream>,
    backfill_days: u32,
    poll_interval_secs: u64,
    health: PollHealth,
}

impl WithingsConnector {
    /// Clamp the first sync to the database's retention window
    /// ([`crate::effective_backfill_days`]).
    pub fn with_retention_days(mut self, retention_days: u64) -> Self {
        self.backfill_days = crate::effective_backfill_days(self.backfill_days, retention_days);
        self
    }

    pub fn new(
        connection_id: &str,
        client_id: String,
        client_secret: String,
        store_path: &Path,
        streams: Vec<Stream>,
        backfill_days: u32,
        poll_interval_secs: u64,
    ) -> Self {
        Self {
            config_id: connection_id.to_string(),
            client_id,
            client_secret,
            token_path: token_cache_path(store_path, connection_id),
            streams,
            backfill_days,
            poll_interval_secs,
            health: PollHealth::new(),
        }
    }

    pub fn client(&self) -> WithingsClient {
        WithingsClient::new(&self.client_id, &self.client_secret, &self.token_path)
    }

    pub fn token_path(&self) -> &Path {
        &self.token_path
    }
}

/// Withings answers a stream it was not allowed to give with an empty one.
fn permission_warning(granted: &str, streams: &[Stream]) -> Option<String> {
    let needed = [
        (
            permission("user.metrics", "sync body measurements"),
            &[Stream::Measures][..],
        ),
        (
            permission(
                "user.activity",
                "sync activity, sleep, workouts and heart data",
            ),
            &[
                Stream::Activity,
                Stream::Sleep,
                Stream::Workouts,
                Stream::Heart,
            ],
        ),
        (
            permission("user.info", "sync the devices"),
            &[Stream::Devices],
        ),
    ];
    let granted = split_scopes(granted);
    let used = needed
        .iter()
        .filter(|(_, of)| of.iter().any(|s| streams.contains(s)));
    missing_warning(
        used.map(|(permission, _)| permission),
        |scope| granted.is_empty() || granted.iter().any(|g| g == scope),
        "Add it to your application at https://developer.withings.com/dashboard, then run \
         `void setup` and re-authenticate this connection",
    )
}

#[async_trait]
impl Connector for WithingsConnector {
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

    /// Re-run the browser flow. Withings rotates the refresh token on every
    /// refresh, so a dead grant can only be replaced by a fresh authorization.
    async fn authenticate(&mut self) -> anyhow::Result<()> {
        let client = self.client();
        client.authorize_interactive().await?;
        client.probe().await?;
        Ok(())
    }

    async fn start_sync(&self, db: Arc<Database>, cancel: CancellationToken) -> anyhow::Result<()> {
        sync::run_sync(
            &db,
            &self.config_id,
            &self.client(),
            &self.streams,
            self.backfill_days,
            self.poll_interval_secs,
            self.health.clone(),
            cancel,
        )
        .await
    }

    async fn health_check(&self) -> anyhow::Result<HealthStatus> {
        let message = match self.client().probe().await {
            Ok(()) => None,
            Err(e) => Some(e.to_string()),
        };
        let ok_message = format!(
            "Withings credentials valid ({})",
            self.streams
                .iter()
                .map(|s| s.id())
                .collect::<Vec<_>>()
                .join(", ")
        );
        let mut status = void_core::poll::health_status(
            &self.config_id,
            ConnectorType::from_static(CONNECTOR_ID),
            &self.health,
            &ok_message,
        );
        if let Some(message) = message {
            status.ok = false;
            status.message = message;
        }
        // After the probe, which may have renewed the token.
        let scopes = crate::auth::TokenCache::load(&self.token_path)
            .ok()
            .and_then(|token| token.scope);
        let warning = scopes.and_then(|s| permission_warning(&s, &self.streams));
        Ok(status.with_warning(warning))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ALL_STREAMS;

    fn connector(store: &Path) -> WithingsConnector {
        WithingsConnector::new(
            "health",
            "cid".into(),
            "secret".into(),
            store,
            ALL_STREAMS.to_vec(),
            365,
            3_600,
        )
    }

    #[test]
    fn token_path_is_scoped_to_the_connection() {
        let dir = tempfile::tempdir().unwrap();
        let connector = connector(dir.path());
        assert!(connector
            .token_path()
            .ends_with("health-withings-token.json"));
        assert_eq!(connector.connector_type().as_str(), "withings");
        assert_eq!(connector.connection_id(), "health");
    }

    #[tokio::test]
    async fn sending_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let connector = connector(dir.path());
        let err = connector
            .send_message("anyone", void_core::models::MessageContent::from_text("hi"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("read-only"));
    }

    #[tokio::test]
    async fn health_check_without_a_token_explains_itself() {
        let dir = tempfile::tempdir().unwrap();
        let health = connector(dir.path()).health_check().await.unwrap();
        assert!(!health.ok);
        assert!(health.message.contains("void setup"));
    }

    #[test]
    fn only_the_scopes_of_the_synced_streams_are_missed() {
        let warning = permission_warning("user.info,user.metrics", &ALL_STREAMS).unwrap();
        assert!(warning.starts_with("1 missing permission: `user.activity`"));
        assert_eq!(
            permission_warning("user.metrics", &[Stream::Measures]),
            None
        );
        assert_eq!(
            permission_warning(crate::auth::OAUTH_SCOPES, &ALL_STREAMS),
            None
        );
        assert_eq!(
            permission_warning("", &ALL_STREAMS),
            None,
            "Withings did not say"
        );
    }
}
