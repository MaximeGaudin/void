//! HTTP transport: GET/POST helpers with automatic retry on transient failures.

use std::time::Duration;

use reqwest::Response;
use serde::de::DeserializeOwned;
use tracing::warn;

use super::types::SlackResponse;
use super::SlackApiClient;
use crate::error::SlackError;

use void_core::http::{is_retryable_status, is_retryable_transport, RetryPolicy};

pub(crate) const MAX_RETRIES: u32 = 5;
/// Wait used when a `429` / `5xx` / `ratelimited` answer has no
/// `Retry-After`.
const DEFAULT_RETRY_WAIT: Duration = Duration::from_secs(5);

/// Transport-error retries for idempotent calls: the shared policy (capped
/// `Retry-After`, jittered exponential backoff) with 3 retries starting at
/// 1 s, short enough that a CLI command on a dead network fails fast.
fn transport_policy() -> RetryPolicy {
    RetryPolicy {
        max_retries: 3,
        initial_backoff: Duration::from_secs(1),
        ..RetryPolicy::default()
    }
}

/// Seconds to wait before retrying, from a `Retry-After` value (seconds or
/// HTTP date), defaulted and capped like every other connector.
pub(crate) fn retry_wait(header: Option<&str>) -> Duration {
    let cap = RetryPolicy::default().max_retry_after;
    header
        .and_then(|v| void_core::http::parse_retry_after(v, chrono::Utc::now()))
        .unwrap_or(DEFAULT_RETRY_WAIT)
        .min(cap)
}

tokio::task_local! {
    static AT_MOST_ONCE: ();
}

/// Run `fut` without ever repeating a write Slack answered with an error, even
/// one that looks temporary: it may have been applied. For what leaves with
/// nobody watching.
pub(crate) async fn at_most_once<F: std::future::Future>(fut: F) -> F::Output {
    AT_MOST_ONCE.scope((), fut).await
}

fn is_retryable_json(err: &str) -> bool {
    matches!(err, "ratelimited" | "internal_error" | "fatal_error")
}

impl SlackApiClient {
    /// `Retry-After` of a response, defaulted and capped.
    fn retry_after(resp: &Response) -> Duration {
        retry_wait(
            resp.headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
        )
    }

    /// Send with automatic retry on 429, 5xx, and retryable Slack JSON errors.
    ///
    /// POST calls (including `chat.postMessage`) are retried too: a 5xx that
    /// already applied the write can produce a duplicate message. This is an
    /// accepted trade-off — the same policy as the Gmail connector.
    /// Transport failures (no response at all) are retried only when
    /// `idempotent` is set: a POST may have been applied before the
    /// connection dropped. Inside [`at_most_once`], a POST is made once.
    pub(crate) async fn request_with_retry<T, F, Fut>(
        &self,
        label: &str,
        idempotent: bool,
        mut send: F,
    ) -> Result<T, SlackError>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<Response, reqwest::Error>>,
        T: DeserializeOwned,
    {
        let once = !idempotent && AT_MOST_ONCE.try_with(|_| ()).is_ok();
        let retries = if once { 0 } else { MAX_RETRIES };
        for attempt in 0..=retries {
            let resp = match send().await {
                Ok(resp) => resp,
                Err(e)
                    if idempotent
                        && attempt < transport_policy().max_retries
                        && is_retryable_transport(&e) =>
                {
                    let wait = transport_policy().backoff(attempt + 1);
                    warn!(error = %e, attempt, label, wait_secs = wait.as_secs(), "slack: transport error, retrying");
                    tokio::time::sleep(wait).await;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let status = resp.status();
            let wait = Self::retry_after(&resp);

            if is_retryable_status(status) {
                if attempt < retries {
                    warn!(
                        %status,
                        wait_secs = wait.as_secs(),
                        attempt,
                        label,
                        "slack: transient HTTP failure, backing off"
                    );
                    tokio::time::sleep(wait).await;
                    continue;
                }
                if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                    return Err(SlackError::RateLimited(retries, label.to_string()));
                }
                return Err(resp.error_for_status().expect_err("retryable 5xx").into());
            }

            let slack_resp = SlackResponse::from_value(resp.json().await?);
            if let Some(ref err) = slack_resp.error {
                if is_retryable_json(err) && attempt < retries {
                    warn!(
                        error = %err,
                        wait_secs = wait.as_secs(),
                        attempt,
                        label,
                        "slack: transient API error, backing off"
                    );
                    tokio::time::sleep(wait).await;
                    continue;
                }
            }
            return slack_resp.into_result();
        }
        unreachable!()
    }

    /// GET with retry on 429, 5xx, and retryable Slack JSON errors.
    pub(crate) async fn get_with_retry<T: DeserializeOwned>(
        &self,
        url: &str,
        params: &[(&str, String)],
        label: &str,
    ) -> Result<T, SlackError> {
        self.request_with_retry(label, true, || {
            self.http
                .get(url)
                .bearer_auth(&self.user_token)
                .query(params)
                .send()
        })
        .await
    }

    /// POST (JSON body) with the same retry policy as GET, including sends.
    pub(crate) async fn post_with_retry<T: DeserializeOwned>(
        &self,
        url: &str,
        body: &serde_json::Value,
        label: &str,
    ) -> Result<T, SlackError> {
        self.request_with_retry(label, false, || {
            self.http
                .post(url)
                .bearer_auth(&self.user_token)
                .json(body)
                .send()
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryable_status_covers_quota_and_backend() {
        assert!(is_retryable_status(reqwest::StatusCode::TOO_MANY_REQUESTS));
        assert!(is_retryable_status(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR
        ));
        assert!(is_retryable_status(reqwest::StatusCode::BAD_GATEWAY));
        assert!(is_retryable_status(
            reqwest::StatusCode::SERVICE_UNAVAILABLE
        ));
        assert!(!is_retryable_status(reqwest::StatusCode::UNAUTHORIZED));
        assert!(!is_retryable_status(reqwest::StatusCode::NOT_FOUND));
        assert!(!is_retryable_status(reqwest::StatusCode::OK));
    }

    #[test]
    fn retry_after_is_capped_and_defaulted() {
        assert_eq!(retry_wait(Some("0")), Duration::ZERO);
        assert_eq!(retry_wait(Some("30")), Duration::from_secs(30));
        assert_eq!(retry_wait(Some("100000")), Duration::from_secs(120));
        assert_eq!(retry_wait(Some("soon")), DEFAULT_RETRY_WAIT);
        assert_eq!(retry_wait(None), DEFAULT_RETRY_WAIT);
        // HTTP-date form, now supported through void_core::http.
        assert_eq!(
            retry_wait(Some("Wed, 21 Oct 2015 07:28:00 GMT")),
            Duration::ZERO
        );
    }

    #[test]
    fn retryable_json_covers_slack_transients() {
        assert!(is_retryable_json("ratelimited"));
        assert!(is_retryable_json("internal_error"));
        assert!(is_retryable_json("fatal_error"));
        assert!(!is_retryable_json("invalid_auth"));
        assert!(!is_retryable_json("channel_not_found"));
    }
}
