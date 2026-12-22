//! Shared HTTP plumbing for connectors: one client builder and one retry helper.
//!
//! Every connector used to build its own `reqwest::Client::new()` (no timeout,
//! a different User-Agent each) and either had no retry at all or a private
//! retry loop with its own constants. This module is the single place for both:
//!
//! - [`client_builder`] / [`client`]: a client with a connect timeout, a
//!   whole-request timeout and a `void/<version>` User-Agent, so a stalled
//!   connection can never freeze a connector forever.
//! - [`send_with_retry`]: retries transport errors, `429` and `5xx` with capped
//!   exponential backoff, honours `Retry-After` (capped too), and stops as soon
//!   as the [`CancellationToken`] fires. Non-idempotent requests (`POST`,
//!   `PATCH`) are sent once unless the caller opts in with
//!   [`RetryPolicy::retry_non_idempotent`], so a message is never sent twice.
//! - [`ensure_success`]: turns a non-2xx response into a [`HttpError::Status`]
//!   carrying a *truncated* body, so a multi-kilobyte HTML error page does not
//!   end up in logs.

use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::{Method, Response, StatusCode};
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// User-Agent sent by every client built here: `void/<version> (+<repo>)`.
pub const USER_AGENT: &str = concat!(
    "void/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/MaximeGaudin/void)"
);

/// Default time allowed to establish a TCP + TLS connection.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Default time allowed for a whole request, body included.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Longest error body kept by [`ensure_success`], in characters.
pub const MAX_ERROR_BODY_CHARS: usize = 512;

/// A `reqwest` client builder preconfigured with [`DEFAULT_CONNECT_TIMEOUT`],
/// [`DEFAULT_REQUEST_TIMEOUT`] and [`USER_AGENT`].
///
/// Callers can still override any setting (a longer timeout for downloads, a
/// different User-Agent when an API demands one) before calling `build()`.
pub fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
        .timeout(DEFAULT_REQUEST_TIMEOUT)
        .user_agent(USER_AGENT)
}

/// Build a client with the defaults of [`client_builder`].
pub fn client() -> Result<reqwest::Client, HttpError> {
    Ok(client_builder().build()?)
}

/// Errors returned by [`send_with_retry`] and [`ensure_success`].
#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    /// The cancellation token fired before the request completed.
    #[error("HTTP request cancelled")]
    Cancelled,
    /// Connection, TLS, timeout or body error from `reqwest`.
    #[error("HTTP request failed: {0}")]
    Transport(#[from] reqwest::Error),
    /// The server answered with a non-success status.
    #[error("HTTP {status}: {body}")]
    Status {
        /// The response status.
        status: StatusCode,
        /// The response body, truncated to [`MAX_ERROR_BODY_CHARS`].
        body: String,
    },
}

impl HttpError {
    /// The HTTP status, when the server answered.
    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Status { status, .. } => Some(*status),
            Self::Transport(e) => e.status(),
            Self::Cancelled => None,
        }
    }
}

/// How [`send_with_retry`] retries.
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    /// Retries after the first attempt. `0` sends exactly once.
    pub max_retries: u32,
    /// Delay before the first retry; doubles after each failure (with jitter).
    pub initial_backoff: Duration,
    /// Upper bound of the exponential backoff.
    pub max_backoff: Duration,
    /// Upper bound applied to a server's `Retry-After`. A larger value is
    /// clamped to this, so a `Retry-After: 3600` cannot park a task for an hour.
    pub max_retry_after: Duration,
    /// Also retry non-idempotent methods (`POST`, `PATCH`, …). Leave `false`
    /// for anything with a side effect (sending a message, creating an event):
    /// a timeout does not tell whether the server already acted.
    pub retry_non_idempotent: bool,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            initial_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(30),
            max_retry_after: Duration::from_secs(120),
            retry_non_idempotent: false,
        }
    }
}

impl RetryPolicy {
    /// No retry at all: one attempt, still cancellable.
    pub fn none() -> Self {
        Self {
            max_retries: 0,
            ..Self::default()
        }
    }

    /// Backoff before retry number `retry` (1-based), capped by
    /// [`max_backoff`](Self::max_backoff), with jitter in `[d/2, d]`.
    pub fn backoff(&self, retry: u32) -> Duration {
        let exp = self
            .initial_backoff
            .saturating_mul(2u32.saturating_pow(retry.saturating_sub(1).min(30)));
        jitter(exp.min(self.max_backoff))
    }
}

/// Whether `method` may be repeated without changing the outcome (RFC 9110 §9.2.2).
pub fn is_idempotent(method: &Method) -> bool {
    matches!(
        *method,
        Method::GET | Method::HEAD | Method::PUT | Method::DELETE | Method::OPTIONS | Method::TRACE
    )
}

/// Whether a status is transient: `429 Too Many Requests` or any `5xx`.
pub fn is_retryable_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

/// Whether a transport error is transient (connect failure, timeout, request
/// could not be sent). Builder errors and decode errors are not.
pub fn is_retryable_transport(err: &reqwest::Error) -> bool {
    err.is_timeout() || err.is_connect() || err.is_request()
}

/// Parse a `Retry-After` value: delay in seconds, or an HTTP date relative to
/// `now`. A date in the past means "now" (`Duration::ZERO`).
pub fn parse_retry_after(value: &str, now: DateTime<Utc>) -> Option<Duration> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let when = DateTime::parse_from_rfc2822(value).ok()?;
    let delta = when.with_timezone(&Utc) - now;
    Some(delta.to_std().unwrap_or(Duration::ZERO))
}

/// The `Retry-After` of a response, if present and parseable.
pub fn retry_after(resp: &Response) -> Option<Duration> {
    let raw = resp
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?;
    parse_retry_after(raw, Utc::now())
}

/// Send `request`, retrying transient failures according to `policy`.
///
/// - Retries transport errors ([`is_retryable_transport`]) and
///   [`is_retryable_status`] responses, waiting `Retry-After` (capped by
///   [`RetryPolicy::max_retry_after`]) or the exponential backoff.
/// - Non-idempotent methods are sent once unless
///   [`RetryPolicy::retry_non_idempotent`] is set.
/// - A request whose body cannot be cloned (a stream) is sent once.
/// - Every await (the request and the waits) is raced against `cancel`; a
///   cancelled call returns [`HttpError::Cancelled`] immediately.
///
/// When retries run out on a `429`/`5xx`, the last response is returned as
/// `Ok` so the caller keeps deciding what a status means (use
/// [`ensure_success`] for the common case).
pub async fn send_with_retry(
    request: reqwest::RequestBuilder,
    policy: &RetryPolicy,
    cancel: &CancellationToken,
) -> Result<Response, HttpError> {
    let (client, request) = request.build_split();
    let request = request?;
    let retries_allowed = policy.retry_non_idempotent || is_idempotent(request.method());
    let max_retries = if retries_allowed {
        policy.max_retries
    } else {
        0
    };

    let mut retry = 0u32;
    let mut pending = Some(request);
    loop {
        let original = pending.take().expect("a request is pending each attempt");
        let next = if retry < max_retries {
            original.try_clone()
        } else {
            None
        };
        let can_retry = next.is_some();
        let method = original.method().clone();
        let url = original.url().clone();

        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(HttpError::Cancelled),
            r = client.execute(original) => r,
        };

        let wait = match result {
            Ok(resp) if can_retry && is_retryable_status(resp.status()) => {
                let backoff = policy.backoff(retry + 1);
                let wait = retry_after(&resp)
                    .map(|d| d.min(policy.max_retry_after))
                    .unwrap_or(backoff);
                warn!(
                    %method, %url, status = %resp.status(), retry = retry + 1,
                    wait_ms = wait.as_millis() as u64,
                    "http: transient status, retrying"
                );
                wait
            }
            Ok(resp) => return Ok(resp),
            Err(e) if can_retry && is_retryable_transport(&e) => {
                let wait = policy.backoff(retry + 1);
                warn!(
                    %method, %url, retry = retry + 1,
                    wait_ms = wait.as_millis() as u64,
                    "http: transport error, retrying: {e}"
                );
                wait
            }
            Err(e) => return Err(e.into()),
        };

        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(HttpError::Cancelled),
            _ = tokio::time::sleep(wait) => {}
        }
        retry += 1;
        pending = next;
    }
}

/// Return the response when its status is a success, else
/// [`HttpError::Status`] with the body truncated to [`MAX_ERROR_BODY_CHARS`].
pub async fn ensure_success(resp: Response) -> Result<Response, HttpError> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body = resp.text().await.unwrap_or_default();
    Err(HttpError::Status {
        status,
        body: truncate_chars(body.trim(), MAX_ERROR_BODY_CHARS),
    })
}

/// Keep at most `max` characters of `s` (never splits a UTF-8 character),
/// appending `…` when something was cut.
pub fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((idx, _)) => format!("{}…", &s[..idx]),
        None => s.to_string(),
    }
}

/// Jitter in `[d/2, d]`, from the clock rather than a `rand` dependency: the
/// goal is only that two clients hitting the same 429 do not wake in lockstep.
fn jitter(d: Duration) -> Duration {
    let half = d / 2;
    let spread = d.saturating_sub(half).as_nanos() as u64;
    if spread == 0 {
        return d;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|t| t.subsec_nanos() as u64)
        .unwrap_or(0);
    half + Duration::from_nanos(nanos % spread)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Instant;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    fn fast() -> RetryPolicy {
        RetryPolicy {
            max_retries: 3,
            initial_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(4),
            max_retry_after: Duration::from_millis(20),
            retry_non_idempotent: false,
        }
    }

    /// Answers the given statuses in order, then repeats the last one.
    struct Sequence {
        statuses: Vec<ResponseTemplate>,
        calls: Arc<AtomicUsize>,
    }

    impl Respond for Sequence {
        fn respond(&self, _: &Request) -> ResponseTemplate {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            self.statuses[n.min(self.statuses.len() - 1)].clone()
        }
    }

    async fn server_with(statuses: Vec<ResponseTemplate>) -> (MockServer, Arc<AtomicUsize>) {
        let server = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));
        Mock::given(path("/x"))
            .respond_with(Sequence {
                statuses,
                calls: calls.clone(),
            })
            .mount(&server)
            .await;
        (server, calls)
    }

    #[test]
    fn client_has_void_user_agent() {
        assert!(USER_AGENT.starts_with("void/"));
        assert!(client().is_ok());
    }

    #[test]
    fn idempotency_follows_the_method() {
        assert!(is_idempotent(&Method::GET));
        assert!(is_idempotent(&Method::PUT));
        assert!(is_idempotent(&Method::DELETE));
        assert!(!is_idempotent(&Method::POST));
        assert!(!is_idempotent(&Method::PATCH));
    }

    #[test]
    fn retry_after_seconds_and_http_date() {
        let now = DateTime::parse_from_rfc3339("2026-12-22T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(parse_retry_after("7", now), Some(Duration::from_secs(7)));
        assert_eq!(
            parse_retry_after("Tue, 22 Dec 2026 10:00:30 GMT", now),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            parse_retry_after("Tue, 22 Dec 2026 09:00:00 GMT", now),
            Some(Duration::ZERO)
        );
        assert_eq!(parse_retry_after("soon", now), None);
    }

    #[test]
    fn backoff_is_capped_and_never_overflows() {
        let p = RetryPolicy::default();
        assert!(p.backoff(1) <= Duration::from_millis(500));
        assert!(p.backoff(1) >= Duration::from_millis(250));
        assert!(p.backoff(1000) <= p.max_backoff);
    }

    #[test]
    fn truncate_keeps_char_boundaries() {
        assert_eq!(truncate_chars("héllo", 2), "hé…");
        assert_eq!(truncate_chars("abc", 10), "abc");
    }

    #[tokio::test]
    async fn retries_5xx_then_succeeds() {
        let (server, calls) = server_with(vec![
            ResponseTemplate::new(503),
            ResponseTemplate::new(502),
            ResponseTemplate::new(200).set_body_string("ok"),
        ])
        .await;
        let client = client().unwrap();
        let resp = send_with_retry(
            client.get(format!("{}/x", server.uri())),
            &fast(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn gives_back_last_response_when_retries_run_out() {
        let (server, calls) = server_with(vec![ResponseTemplate::new(500)]).await;
        let resp = send_with_retry(
            client().unwrap().get(format!("{}/x", server.uri())),
            &fast(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), 500);
        assert_eq!(calls.load(Ordering::SeqCst), 4, "1 attempt + 3 retries");
        let err = ensure_success(resp).await.unwrap_err();
        assert_eq!(err.status(), Some(StatusCode::INTERNAL_SERVER_ERROR));
    }

    #[tokio::test]
    async fn does_not_retry_4xx() {
        let (server, calls) = server_with(vec![ResponseTemplate::new(404)]).await;
        let resp = send_with_retry(
            client().unwrap().get(format!("{}/x", server.uri())),
            &fast(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), 404);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn post_is_sent_once_unless_caller_opts_in() {
        let (server, calls) = server_with(vec![
            ResponseTemplate::new(503),
            ResponseTemplate::new(200),
        ])
        .await;
        let c = client().unwrap();
        let url = format!("{}/x", server.uri());
        let resp = send_with_retry(c.post(&url).body("m"), &fast(), &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(resp.status(), 503, "a POST is never retried by default");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let opt_in = RetryPolicy {
            retry_non_idempotent: true,
            ..fast()
        };
        let resp = send_with_retry(c.post(&url).body("m"), &opt_in, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn huge_retry_after_is_capped() {
        let (server, calls) = server_with(vec![
            ResponseTemplate::new(429).insert_header("Retry-After", "100000"),
            ResponseTemplate::new(200),
        ])
        .await;
        let started = Instant::now();
        let resp = send_with_retry(
            client().unwrap().get(format!("{}/x", server.uri())),
            &fast(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn cancellation_interrupts_a_retry_wait() {
        let (server, _) =
            server_with(vec![ResponseTemplate::new(429).insert_header("Retry-After", "3600")])
                .await;
        let policy = RetryPolicy {
            max_retry_after: Duration::from_secs(3600),
            ..fast()
        };
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            trigger.cancel();
        });
        let started = Instant::now();
        let err = send_with_retry(
            client().unwrap().get(format!("{}/x", server.uri())),
            &policy,
            &cancel,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, HttpError::Cancelled), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn cancellation_interrupts_an_in_flight_request() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
            .mount(&server)
            .await;
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            trigger.cancel();
        });
        let started = Instant::now();
        let err = send_with_retry(client().unwrap().get(server.uri()), &fast(), &cancel)
            .await
            .unwrap_err();
        assert!(matches!(err, HttpError::Cancelled));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn request_timeout_is_a_transport_error_after_retries() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
            .mount(&server)
            .await;
        let client = client_builder()
            .timeout(Duration::from_millis(100))
            .build()
            .unwrap();
        let started = Instant::now();
        let err = send_with_retry(
            client.get(server.uri()),
            &RetryPolicy {
                max_retries: 1,
                ..fast()
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        match err {
            HttpError::Transport(e) => assert!(e.is_timeout(), "{e}"),
            other => panic!("expected a timeout, got {other}"),
        }
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn connection_refused_is_retried_then_reported() {
        // Bind then drop a listener: nothing accepts on that port any more.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let err = send_with_retry(
            client().unwrap().get(format!("http://127.0.0.1:{port}/")),
            &fast(),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        match err {
            HttpError::Transport(e) => assert!(e.is_connect(), "{e}"),
            other => panic!("expected a connect error, got {other}"),
        }
    }
}
