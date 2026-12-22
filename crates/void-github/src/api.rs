use reqwest::header::{ACCEPT, AUTHORIZATION};
use reqwest::{Client, Response, StatusCode};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;
use void_core::http::{self, HttpError, RetryPolicy};

const DEFAULT_BASE_URL: &str = "https://api.github.com";

/// The token was refused (`401`): retrying cannot help until the user
/// replaces it.
#[derive(Debug, thiserror::Error)]
#[error("GitHub token is invalid or expired")]
pub struct InvalidToken;

#[derive(Debug, Clone, Deserialize)]
pub struct GhUser {
    pub login: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GhRepository {
    pub full_name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GhSubject {
    pub title: String,
    #[serde(rename = "type")]
    pub subject_type: String,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GhNotification {
    pub id: String,
    pub reason: String,
    pub updated_at: String,
    pub subject: GhSubject,
    pub repository: Option<GhRepository>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GhSearchUser {
    pub login: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GhSearchIssue {
    pub id: u64,
    pub number: u64,
    pub title: String,
    pub html_url: String,
    pub repository_url: String,
    pub user: GhSearchUser,
    pub updated_at: String,
}

#[derive(Debug, Clone, Deserialize)]
struct GhSearchResponse {
    items: Vec<GhSearchIssue>,
}

pub struct GitHubClient {
    http: Client,
    base_url: String,
    token: String,
    retry: RetryPolicy,
    cancel: CancellationToken,
}

impl GitHubClient {
    pub fn new(token: impl Into<String>) -> Self {
        Self::with_base_url(DEFAULT_BASE_URL, token)
    }

    /// Override the API base URL (used by tests to point at a mock server).
    ///
    /// The client has a connect and a request timeout and retries transient
    /// failures (`void_core::http`).
    pub fn with_base_url(base_url: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            http: http::client_builder()
                .build()
                .expect("HTTP client (TLS backend) initialises"),
            base_url: base_url.into(),
            token: token.into(),
            retry: RetryPolicy::default(),
            cancel: CancellationToken::new(),
        }
    }

    /// Replace the retry policy (tests use a fast one).
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    fn auth_request(&self, method: reqwest::Method, url: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, url)
            .header(AUTHORIZATION, format!("Bearer {}", self.token))
            .header(ACCEPT, "application/vnd.github+json")
    }

    /// Send a GET, retrying transient failures; `401` becomes [`InvalidToken`]
    /// and any other non-2xx an error with a truncated body.
    async fn get(&self, url: &str, what: &str) -> anyhow::Result<Response> {
        let req = self.auth_request(reqwest::Method::GET, url);
        let resp = http::send_with_retry(req, &self.retry, &self.cancel).await?;
        match http::ensure_success(resp).await {
            Ok(resp) => Ok(resp),
            Err(HttpError::Status {
                status: StatusCode::UNAUTHORIZED,
                ..
            }) => Err(InvalidToken.into()),
            Err(e) => Err(anyhow::Error::new(e).context(format!("GitHub {what} failed"))),
        }
    }

    pub async fn current_user(&self) -> anyhow::Result<GhUser> {
        let url = format!("{}/user", self.base_url);
        Ok(self.get(&url, "/user").await?.json().await?)
    }

    pub async fn review_requested_prs(&self) -> anyhow::Result<Vec<GhSearchIssue>> {
        let mut page = 1;
        let mut all = Vec::new();

        loop {
            let url = format!(
                "{}/search/issues?q=is:pr+is:open+review-requested:@me&per_page=100&page={page}",
                self.base_url
            );
            let resp = self.get(&url, "search").await?;
            let body: GhSearchResponse = resp.json().await?;
            if body.items.is_empty() {
                break;
            }
            let count = body.items.len();
            all.extend(body.items);
            if count < 100 {
                break;
            }
            page += 1;
        }

        Ok(all)
    }

    pub async fn notifications(&self, since: Option<&str>) -> anyhow::Result<Vec<GhNotification>> {
        let mut page = 1;
        let mut all = Vec::new();

        loop {
            let mut url = format!(
                "{}/notifications?all=false&participating=true&per_page=100&page={page}",
                self.base_url
            );
            if let Some(since) = since {
                url.push_str("&since=");
                url.push_str(since);
            }

            let resp = self.get(&url, "notifications").await?;
            let body: Vec<GhNotification> = resp.json().await?;
            if body.is_empty() {
                break;
            }
            let count = body.len();
            all.extend(body);
            if count < 100 {
                break;
            }
            page += 1;
        }

        Ok(all)
    }
}

pub fn repo_full_name_from_url(repository_url: &str) -> Option<String> {
    let prefix = "https://api.github.com/repos/";
    repository_url
        .strip_prefix(prefix)
        .map(|rest| rest.trim_end_matches('/').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn fast() -> RetryPolicy {
        RetryPolicy {
            initial_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(2),
            ..RetryPolicy::default()
        }
    }

    #[tokio::test]
    async fn transient_failure_is_retried_and_a_user_agent_is_sent() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user"))
            .respond_with(ResponseTemplate::new(502))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/user"))
            .and(wiremock::matchers::header_regex("user-agent", "^void/"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"login": "octo"})),
            )
            .mount(&server)
            .await;

        let client = GitHubClient::with_base_url(server.uri(), "t").with_retry_policy(fast());
        assert_eq!(client.current_user().await.unwrap().login, "octo");
    }

    #[tokio::test]
    async fn error_body_is_truncated() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/notifications"))
            .respond_with(ResponseTemplate::new(422).set_body_string("e".repeat(20_000)))
            .mount(&server)
            .await;

        let client = GitHubClient::with_base_url(server.uri(), "t").with_retry_policy(fast());
        let err = format!("{:#}", client.notifications(None).await.unwrap_err());
        assert!(err.contains("422"), "{err}");
        assert!(err.len() < 1_000, "not truncated: {} chars", err.len());
    }

    #[test]
    fn repo_full_name_from_url_parses_owner_repo() {
        assert_eq!(
            repo_full_name_from_url("https://api.github.com/repos/octocat/Hello-World"),
            Some("octocat/Hello-World".to_string())
        );
    }

    #[tokio::test]
    async fn current_user_returns_login_from_mock_server() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "login": "octocat"
            })))
            .mount(&server)
            .await;

        let client =
            GitHubClient::with_base_url(server.uri(), "test-token").with_retry_policy(fast());
        let user = client.current_user().await.unwrap();
        assert_eq!(user.login, "octocat");
    }

    #[tokio::test]
    async fn review_requested_prs_paginates() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search/issues"))
            .and(query_param("page", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": [{
                    "id": 1,
                    "number": 42,
                    "title": "Fix bug",
                    "html_url": "https://github.com/octocat/Hello-World/pull/42",
                    "repository_url": "https://api.github.com/repos/octocat/Hello-World",
                    "user": { "login": "octocat" },
                    "updated_at": "2024-01-01T12:00:00Z"
                }]
            })))
            .mount(&server)
            .await;

        let client =
            GitHubClient::with_base_url(server.uri(), "test-token").with_retry_policy(fast());
        let prs = client.review_requested_prs().await.unwrap();
        assert_eq!(prs.len(), 1);
        assert_eq!(prs[0].number, 42);
    }

    #[tokio::test]
    async fn notifications_sends_bearer_token() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/notifications"))
            .and(header("authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;

        let client =
            GitHubClient::with_base_url(server.uri(), "test-token").with_retry_policy(fast());
        let notifs = client.notifications(None).await.unwrap();
        assert!(notifs.is_empty());
    }

    #[tokio::test]
    async fn current_user_errors_on_unauthorized() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let client =
            GitHubClient::with_base_url(server.uri(), "bad-token").with_retry_policy(fast());
        let err = client.current_user().await.unwrap_err();
        assert!(err.to_string().contains("invalid or expired"));
    }

    #[tokio::test]
    async fn current_user_errors_on_server_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let client =
            GitHubClient::with_base_url(server.uri(), "test-token").with_retry_policy(fast());
        let err = client.current_user().await.unwrap_err();
        assert!(format!("{err:#}").contains("500"));
    }

    #[tokio::test]
    async fn review_requested_prs_errors_on_unauthorized() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search/issues"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let client =
            GitHubClient::with_base_url(server.uri(), "bad-token").with_retry_policy(fast());
        let err = client.review_requested_prs().await.unwrap_err();
        assert!(err.to_string().contains("invalid or expired"));
    }

    #[tokio::test]
    async fn review_requested_prs_errors_on_rate_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search/issues"))
            .respond_with(ResponseTemplate::new(403).set_body_string("rate limit exceeded"))
            .mount(&server)
            .await;

        let client =
            GitHubClient::with_base_url(server.uri(), "test-token").with_retry_policy(fast());
        let err = client.review_requested_prs().await.unwrap_err();
        assert!(format!("{err:#}").contains("403"));
    }

    #[tokio::test]
    async fn notifications_errors_on_server_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/notifications"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;

        let client =
            GitHubClient::with_base_url(server.uri(), "test-token").with_retry_policy(fast());
        let err = client.notifications(None).await.unwrap_err();
        assert!(format!("{err:#}").contains("500"));
    }

    #[tokio::test]
    async fn current_user_errors_on_malformed_json() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&server)
            .await;

        let client =
            GitHubClient::with_base_url(server.uri(), "test-token").with_retry_policy(fast());
        assert!(client.current_user().await.is_err());
    }
}
