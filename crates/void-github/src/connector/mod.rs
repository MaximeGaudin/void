mod done;
mod sync;

use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use void_core::connector::Connector;
use void_core::db::Database;
use void_core::models::{ConnectorType, HealthStatus, Message};
use void_core::poll::PollHealth;

use crate::reasons::DEFAULT_REASONS;
use crate::CONNECTOR_ID;

pub struct GitHubConnector {
    config_id: String,
    token: String,
    username: String,
    poll_interval_secs: u64,
    reasons: Vec<&'static str>,
    archive_marks_done: bool,
    /// Threads marked as done by this instance, for [`done::archived`].
    marked: tokio::sync::Mutex<usize>,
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
            archive_marks_done: true,
            marked: tokio::sync::Mutex::new(0),
            health: PollHealth::new(),
        }
    }

    /// Notification reasons to sync, from [`crate::reasons::parse_reasons`].
    pub fn with_reasons(mut self, reasons: Vec<&'static str>) -> Self {
        self.reasons = reasons;
        self
    }

    /// Whether archiving marks the notification as done on GitHub, and a
    /// notification handled on GitHub is archived. Default: `true`.
    pub fn with_archive_marks_done(mut self, on: bool) -> Self {
        self.archive_marks_done = on;
        self
    }

    async fn check(&self, client: &crate::api::GitHubClient) -> anyhow::Result<HealthStatus> {
        let checked = async {
            let (user, scopes) = client.current_user_with_scopes().await?;
            let warning = client.check_notifications_access().await?;
            anyhow::Ok((user, scopes, warning))
        };
        let (ok_message, warning) = match checked.await {
            Ok((user, scopes, warning)) => {
                // Not a warning: a token limited to public repositories is a
                // choice, `repo` also gives the right to write.
                let limits = match scopes {
                    Some(scopes) if !scopes.iter().any(|s| s == "repo") => {
                        " (public repositories only: the token has no `repo` scope)"
                    }
                    _ => "",
                };
                let message = format!("Authenticated as @{}{limits}", user.login);
                (message, warning)
            }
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
        )
        .with_warning(warning))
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

    fn own_identity(&self) -> Option<void_core::models::Identity> {
        let login = self.username.trim().trim_start_matches('@');
        (!login.is_empty()).then(|| void_core::models::Identity::new([login.to_string()]))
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
        if let Some(warning) = client.check_notifications_access().await? {
            eprintln!("  ⚠️  {warning}");
        }
        Ok(())
    }

    async fn start_sync(&self, db: Arc<Database>, cancel: CancellationToken) -> anyhow::Result<()> {
        sync::run_sync(
            &db,
            &self.config_id,
            &crate::api::GitHubClient::new(&self.token),
            &self.reasons,
            self.archive_marks_done,
            self.poll_interval_secs,
            self.health.clone(),
            cancel,
        )
        .await
    }

    // `archive` and `unarchive` keep their no-op: a snooze calls them too, and
    // GitHub has no way back from "done".
    async fn archived_for_good(&self, db: &Database, messages: &[Message]) -> anyhow::Result<()> {
        if !self.archive_marks_done {
            return Ok(());
        }
        let client = crate::api::GitHubClient::new(&self.token);
        let mut marked = self.marked.lock().await;
        done::archived(&client, db, &self.config_id, messages, &mut marked).await
    }

    fn remote_archive_is_final(&self) -> bool {
        self.archive_marks_done
    }

    async fn health_check(&self) -> anyhow::Result<HealthStatus> {
        self.check(&crate::api::GitHubClient::new(&self.token))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// #169: missing SSO organizations are a warning, the connection is fine.
    #[tokio::test]
    async fn the_health_check_warns_about_sso_and_stays_ok() {
        let server = MockServer::start().await;
        Mock::given(path("/user"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"login": "octo"})),
            )
            .mount(&server)
            .await;
        Mock::given(path("/notifications"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("x-github-sso", "partial-results; organizations=11")
                    .set_body_json(serde_json::json!([])),
            )
            .mount(&server)
            .await;
        let connector = GitHubConnector::new("gh", "t".into(), "octo".into(), 120);
        let client = crate::api::GitHubClient::with_base_url(server.uri(), "t");
        let status = connector.check(&client).await.unwrap();
        assert!(status.ok);
        assert!(status.warning.unwrap().contains("1 organization using SSO"));
    }

    #[tokio::test]
    async fn the_health_check_says_when_private_repositories_are_left_out() {
        for (scopes, limited) in [("notifications", true), ("notifications, repo", false)] {
            let server = MockServer::start().await;
            Mock::given(path("/user"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("x-oauth-scopes", scopes)
                        .set_body_json(serde_json::json!({"login": "octo"})),
                )
                .mount(&server)
                .await;
            Mock::given(path("/notifications"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
                .mount(&server)
                .await;
            let connector = GitHubConnector::new("gh", "t".into(), "octo".into(), 120);
            let client = crate::api::GitHubClient::with_base_url(server.uri(), "t");
            let status = connector.check(&client).await.unwrap();
            assert!(status.ok && status.warning.is_none());
            assert_eq!(status.message.contains("public repositories only"), limited);
        }
    }
}
