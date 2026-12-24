use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use void_core::connector::Connector;
use void_core::db::Database;
use void_core::models::*;
use void_core::sync::{run_with_grace, IN_FLIGHT_GRACE};

use crate::CONNECTOR_ID;

use super::types::CalendarConnector;
use crate::api::CalendarApiClient;

impl CalendarConnector {
    /// Poll every `poll_interval_secs` until cancelled.
    pub(crate) async fn run_polling(&self, db: &Database, cancel: CancellationToken) {
        let mut interval =
            tokio::time::interval(std::time::Duration::from_secs(self.poll_interval_secs));
        // After a slow poll (re-sync, window extension), wait a full period
        // instead of firing the missed ticks back to back.
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    info!(connection_id = %self.connection_id, "Calendar sync cancelled");
                    break;
                }
                _ = interval.tick() => {
                    if let Err(e) = self.incremental_sync(db).await {
                        error!(connection_id = %self.connection_id, "incremental sync error: {e}");
                    }
                }
            }
        }
    }
}

#[async_trait]
impl Connector for CalendarConnector {
    fn connector_type(&self) -> ConnectorType {
        ConnectorType::from_static(CONNECTOR_ID)
    }

    fn connection_id(&self) -> &str {
        &self.connection_id
    }

    async fn authenticate(&mut self) -> anyhow::Result<()> {
        let creds = void_gmail::auth::load_client_credentials(self.credentials_file.as_deref())?;
        let token_path = super::calendar_token_path(&self.store_path, &self.connection_id);

        let cache = void_gmail::auth::authorize_interactive(&creds, Some(super::SCOPES)).await?;
        cache.save(&token_path)?;
        self.token.forget();

        let api = CalendarApiClient::new(&cache.access_token);
        let cals = api.list_calendars().await?;
        let count = cals.items.as_ref().map(|i| i.len()).unwrap_or(0);
        let calendar_list: Vec<&str> = cals
            .items
            .as_ref()
            .map(|items| items.iter().filter_map(|c| c.summary.as_deref()).collect())
            .unwrap_or_default();
        debug!(connection_id = %self.connection_id, calendars = count, calendar_list = ?calendar_list, "Calendar authenticated");
        info!(calendars = count, "Calendar authenticated");
        Ok(())
    }

    async fn start_sync(&self, db: Arc<Database>, cancel: CancellationToken) -> anyhow::Result<()> {
        let sync = async {
            if let Err(e) = self.learn_own_id(&db).await {
                warn!(connection_id = %self.connection_id, error = %e, "cannot read the calendar account's address");
            }
            // A failed first sync (no network at daemon start) is not fatal:
            // every poll bootstraps the calendars that still have no token.
            if let Err(e) = self.initial_sync(&db).await {
                warn!(connection_id = %self.connection_id, "Calendar initial sync failed, will retry: {e}");
            }

            match self.push.clone() {
                Some(push) => self.run_with_push(&db, cancel.clone(), &push).await,
                None => {
                    self.stop_stored_channels(&db).await;
                    self.run_polling(&db, cancel.clone()).await;
                }
            }
        };
        // The requests above, and their retries, do not follow `cancel`.
        run_with_grace(&cancel, IN_FLIGHT_GRACE, sync).await;
        Ok(())
    }

    async fn health_check(&self) -> anyhow::Result<HealthStatus> {
        match self.get_client().await {
            Ok(api) => match api.list_calendars().await {
                Ok(cals) => {
                    let count = cals.items.as_ref().map(|i| i.len()).unwrap_or(0);
                    Ok(HealthStatus::healthy(
                        &self.connection_id,
                        ConnectorType::from_static(CONNECTOR_ID),
                        format!("{count} calendar(s) accessible"),
                    )
                    .with_warning(api.permission_warning().await))
                }
                Err(e) => {
                    warn!(connection_id = %self.connection_id, error = %e, "Calendar health check API error");
                    Ok(HealthStatus::unhealthy(
                        &self.connection_id,
                        ConnectorType::from_static(CONNECTOR_ID),
                        format!("API error: {e}"),
                    ))
                }
            },
            Err(e) => {
                warn!(connection_id = %self.connection_id, error = %e, "Calendar health check auth error");
                Ok(HealthStatus::unhealthy(
                    &self.connection_id,
                    ConnectorType::from_static(CONNECTOR_ID),
                    format!("Auth error: {e}"),
                ))
            }
        }
    }

    async fn send_message(&self, _to: &str, _content: MessageContent) -> anyhow::Result<String> {
        anyhow::bail!("Calendar does not support send_message; use create_event instead")
    }

    async fn reply(
        &self,
        _message_id: &str,
        _content: MessageContent,
        _in_thread: bool,
    ) -> anyhow::Result<String> {
        anyhow::bail!("Calendar does not support reply")
    }
}
