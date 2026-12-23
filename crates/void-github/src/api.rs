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
    #[serde(default)]
    pub avatar_url: Option<String>,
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

/// The token is valid but GitHub refuses it on the notifications API.
#[derive(Debug, thiserror::Error)]
#[error(
    "this GitHub token cannot read notifications: create a classic token (ghp_...) with the \
     `notifications` scope at https://github.com/settings/tokens (fine-grained tokens, \
     github_pat_..., are not supported by GitHub's notifications API)"
)]
pub struct NotificationsDenied;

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
        let resp = self.get_raw(url, None).await?;
        Self::checked(resp, what).await
    }

    /// Send a GET (optionally conditional) and return the raw response.
    async fn get_raw(
        &self,
        url: &str,
        if_modified_since: Option<&str>,
    ) -> anyhow::Result<Response> {
        let mut req = self.auth_request(reqwest::Method::GET, url);
        if let Some(value) = if_modified_since {
            req = req.header(reqwest::header::IF_MODIFIED_SINCE, value);
        }
        Ok(http::send_with_retry(req, &self.retry, &self.cancel).await?)
    }

    async fn checked(resp: Response, what: &str) -> anyhow::Result<Response> {
        let rate_limit = rate_limit_note(&resp);
        match http::ensure_success(resp).await {
            Ok(resp) => Ok(resp),
            Err(HttpError::Status {
                status: StatusCode::UNAUTHORIZED,
                ..
            }) => Err(InvalidToken.into()),
            Err(e) => {
                Err(anyhow::Error::new(e).context(format!("GitHub {what} failed{rate_limit}")))
            }
        }
    }

    pub async fn current_user(&self) -> anyhow::Result<GhUser> {
        let url = format!("{}/user", self.base_url);
        Ok(self.get(&url, "/user").await?.json().await?)
    }

    /// Check that the token can read notifications, which `/user` does not
    /// tell: a fine-grained token passes there and gets a 403 here.
    pub async fn check_notifications_access(&self) -> anyhow::Result<()> {
        let url = format!("{}/notifications?per_page=1", self.base_url);
        let resp = self.get_raw(&url, None).await?;
        if resp.status() == StatusCode::FORBIDDEN && !is_rate_limited(&resp) {
            return Err(NotificationsDenied.into());
        }
        Self::checked(resp, "notifications").await?;
        Ok(())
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
            // The search API serves at most 1,000 results (page 11 is a 422).
            if page >= MAX_SEARCH_PAGES {
                break;
            }
            page += 1;
        }

        Ok(all)
    }

    pub async fn notifications(&self, since: Option<&str>) -> anyhow::Result<Vec<GhNotification>> {
        Ok(self.notifications_since(since, None).await?.items)
    }

    /// Unread participating notifications updated after `since`.
    ///
    /// With `if_modified_since` (the `Last-Modified` of the previous answer)
    /// the first request is conditional: GitHub answers `304 Not Modified`
    /// when nothing changed, which costs no rate limit. A server that ignores
    /// the header simply answers `200`.
    pub async fn notifications_since(
        &self,
        since: Option<&str>,
        if_modified_since: Option<&str>,
    ) -> anyhow::Result<NotificationsPage> {
        let mut page = 1;
        let mut out = NotificationsPage::default();

        loop {
            let mut url = format!(
                "{}/notifications?all=false&participating=true&per_page=100&page={page}",
                self.base_url
            );
            if let Some(since) = since {
                url.push_str("&since=");
                url.push_str(since);
            }

            let conditional = if page == 1 { if_modified_since } else { None };
            let resp = self.get_raw(&url, conditional).await?;
            if page == 1 {
                out.poll_interval_secs =
                    header_str(&resp, "x-poll-interval").and_then(|v| v.parse().ok());
                out.last_modified = header_str(&resp, "last-modified").map(String::from);
                if resp.status() == StatusCode::NOT_MODIFIED {
                    out.not_modified = true;
                    return Ok(out);
                }
            }
            let resp = Self::checked(resp, "notifications").await?;
            let body: Vec<GhNotification> = resp.json().await?;
            if body.is_empty() {
                break;
            }
            let count = body.len();
            out.items.extend(body);
            if count < 100 {
                break;
            }
            page += 1;
        }

        Ok(out)
    }
}

/// Pages of 100 the search API serves at most.
const MAX_SEARCH_PAGES: u32 = 10;

/// One answer of [`GitHubClient::notifications_since`].
#[derive(Debug, Default)]
pub struct NotificationsPage {
    pub items: Vec<GhNotification>,
    /// `true` on `304 Not Modified`: nothing changed since `If-Modified-Since`.
    pub not_modified: bool,
    /// `Last-Modified` of the first page, for the next conditional request.
    pub last_modified: Option<String>,
    /// `X-Poll-Interval`: the shortest poll interval GitHub asks for.
    pub poll_interval_secs: Option<u64>,
}

fn header_str<'a>(resp: &'a Response, name: &str) -> Option<&'a str> {
    resp.headers().get(name)?.to_str().ok()
}

/// GitHub also answers 403 to a rate-limited request.
fn is_rate_limited(resp: &Response) -> bool {
    header_str(resp, "x-ratelimit-remaining") == Some("0")
        || resp.headers().contains_key(reqwest::header::RETRY_AFTER)
}

/// " (rate limit exhausted, resets at …)" when the response says so.
fn rate_limit_note(resp: &Response) -> String {
    if header_str(resp, "x-ratelimit-remaining") != Some("0") {
        return String::new();
    }
    let reset = header_str(resp, "x-ratelimit-reset")
        .and_then(|v| v.parse::<i64>().ok())
        .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
        .map(|t| t.to_rfc3339())
        .unwrap_or_else(|| "an unknown time".into());
    format!(" (rate limit exhausted, resets at {reset})")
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

    /// #164: `/user` accepts a fine-grained token, notifications do not.
    #[tokio::test]
    async fn a_token_without_notifications_access_is_refused_with_advice() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/notifications"))
            .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "message": "Resource not accessible by personal access token"
            })))
            .mount(&server)
            .await;
        let client = GitHubClient::with_base_url(server.uri(), "t").with_retry_policy(fast());
        let err = client.check_notifications_access().await.unwrap_err();
        assert!(err.is::<NotificationsDenied>(), "{err:#}");
        assert!(err.to_string().contains("classic token"));
    }

    #[tokio::test]
    async fn a_rate_limited_notifications_check_does_not_blame_the_token() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/notifications"))
            .respond_with(
                ResponseTemplate::new(403)
                    .insert_header("x-ratelimit-remaining", "0")
                    .set_body_string("API rate limit exceeded"),
            )
            .mount(&server)
            .await;
        let client = GitHubClient::with_base_url(server.uri(), "t").with_retry_policy(fast());
        let err = client.check_notifications_access().await.unwrap_err();
        assert!(!err.is::<NotificationsDenied>(), "{err:#}");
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

    /// POLL-29: a full page of 100 is followed by the next page.
    #[tokio::test]
    async fn review_requested_prs_follows_full_pages() {
        let item = |n: u64| {
            serde_json::json!({
                "id": n, "number": n, "title": "PR",
                "html_url": format!("https://github.com/o/r/pull/{n}"),
                "repository_url": "https://api.github.com/repos/o/r",
                "user": { "login": "a" }, "updated_at": "2024-01-01T00:00:00Z"
            })
        };
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search/issues"))
            .and(query_param("page", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({ "items": (0..100).map(item).collect::<Vec<_>>() }),
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/search/issues"))
            .and(query_param("page", "2"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "items": [item(100)] })),
            )
            .mount(&server)
            .await;
        let client = GitHubClient::with_base_url(server.uri(), "t").with_retry_policy(fast());
        assert_eq!(client.review_requested_prs().await.unwrap().len(), 101);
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
