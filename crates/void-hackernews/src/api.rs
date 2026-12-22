use reqwest::{Client, StatusCode};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;
use void_core::http::{self, HttpError, RetryPolicy};

const DEFAULT_BASE_URL: &str = "https://hacker-news.firebaseio.com/v0";

#[derive(Debug, Clone, Deserialize)]
pub struct HnItem {
    pub id: u64,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub score: Option<u32>,
    #[serde(default)]
    pub by: Option<String>,
    #[serde(default)]
    pub time: Option<i64>,
    #[serde(default, rename = "type")]
    pub item_type: Option<String>,
    #[serde(default)]
    pub descendants: Option<u32>,
}

pub struct HnClient {
    http: Client,
    base_url: String,
    retry: RetryPolicy,
    cancel: CancellationToken,
}

impl Default for HnClient {
    fn default() -> Self {
        Self::new()
    }
}

impl HnClient {
    pub fn new() -> Self {
        Self::with_base_url(DEFAULT_BASE_URL)
    }

    /// Override the API base URL (used by tests to point at a mock server).
    ///
    /// The client has a connect and a request timeout and retries transient
    /// failures (`void_core::http`), so one stalled request cannot freeze the
    /// connector.
    pub fn with_base_url(base_url: impl Into<String>) -> Self {
        Self {
            http: http::client_builder()
                .build()
                .expect("HTTP client (TLS backend) initialises"),
            base_url: base_url.into(),
            retry: RetryPolicy::default(),
            cancel: CancellationToken::new(),
        }
    }

    /// Replace the retry policy (tests use a fast one).
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    async fn get(&self, url: &str) -> Result<reqwest::Response, HttpError> {
        http::send_with_retry(self.http.get(url), &self.retry, &self.cancel).await
    }

    pub async fn top_stories(&self) -> anyhow::Result<Vec<u64>> {
        let url = format!("{}/topstories.json", self.base_url);
        let resp = http::ensure_success(self.get(&url).await?).await?;
        let ids: Vec<u64> = resp.json().await?;
        Ok(ids)
    }

    pub async fn get_item(&self, id: u64) -> anyhow::Result<Option<HnItem>> {
        let url = format!("{}/item/{id}.json", self.base_url);
        let resp = self.get(&url).await?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let item: Option<HnItem> = http::ensure_success(resp).await?.json().await?;
        Ok(item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn fast() -> RetryPolicy {
        RetryPolicy {
            initial_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(2),
            ..RetryPolicy::default()
        }
    }

    #[tokio::test]
    async fn transient_failure_is_retried() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/topstories.json"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/topstories.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(vec![7_u64]))
            .mount(&server)
            .await;

        let client = HnClient::with_base_url(server.uri()).with_retry_policy(fast());
        assert_eq!(client.top_stories().await.unwrap(), vec![7]);
    }

    #[tokio::test]
    async fn error_body_is_truncated() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/topstories.json"))
            .respond_with(ResponseTemplate::new(400).set_body_string("x".repeat(10_000)))
            .mount(&server)
            .await;

        let client = HnClient::with_base_url(server.uri()).with_retry_policy(fast());
        let err = client.top_stories().await.unwrap_err().to_string();
        assert!(err.contains("400"), "{err}");
        assert!(
            err.len() < 1_000,
            "error message not truncated: {} chars",
            err.len()
        );
    }

    #[tokio::test]
    async fn top_stories_returns_ids_from_mock_server() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/topstories.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(vec![1_u64, 2, 3]))
            .mount(&server)
            .await;

        let client = HnClient::with_base_url(server.uri()).with_retry_policy(fast());
        let ids = client.top_stories().await.unwrap();

        assert_eq!(ids, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn top_stories_errors_on_server_failure() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/topstories.json"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let client = HnClient::with_base_url(server.uri()).with_retry_policy(fast());
        let result = client.top_stories().await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn get_item_returns_none_on_404() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/item/42.json"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let client = HnClient::with_base_url(server.uri()).with_retry_policy(fast());
        let item = client.get_item(42).await.unwrap();

        assert!(item.is_none());
    }

    #[tokio::test]
    async fn get_item_errors_on_server_failure() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/item/99.json"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let client = HnClient::with_base_url(server.uri()).with_retry_policy(fast());
        let result = client.get_item(99).await;

        assert!(result.is_err());
    }
}
