use std::time::Duration;

use chrono::{DateTime, Utc};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum GmailError {
    #[error("API error: {0}")]
    Api(String),
    #[error("Auth error: {0}")]
    Auth(String),
    /// Token lacks `gmail.settings.basic` (or similar) for send-as / signature reads.
    #[error(
        "insufficient OAuth scope for Gmail settings (need gmail.settings.basic); re-authenticate"
    )]
    InsufficientScope,
    /// The stored `historyId` is too old: Gmail purges history after a limited
    /// window, so incremental sync must fall back to a full INBOX refresh.
    #[error("gmail history expired; full inbox refresh required")]
    HistoryExpired,
    /// More history than [`crate::api::GmailApiClient::list_history`] reads in
    /// one call: advancing the cursor would skip the rest, so the caller must
    /// fall back to a full INBOX refresh, as for an expired cursor.
    #[error("gmail history too long to page through; full inbox refresh required")]
    HistoryTruncated,
    /// Google answered with a non-2xx status. `message` is Google's own
    /// explanation (`error.message`), or the start of the body when it has none.
    #[error("Gmail API returned {status}: {message}")]
    Status {
        status: reqwest::StatusCode,
        message: String,
    },
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Parse error: {0}")]
    Parse(String),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}

impl GmailError {
    /// The HTTP status behind this error, when there is one.
    pub fn status(&self) -> Option<reqwest::StatusCode> {
        match self {
            Self::Status { status, .. } => Some(*status),
            Self::Http(e) => e.status(),
            _ => None,
        }
    }
}

/// Human-readable reason from a Google error body.
///
/// API errors carry `{"error":{"message":…}}`; the OAuth token endpoint uses
/// `{"error":"invalid_grant","error_description":…}`. Anything else (HTML from a
/// proxy, plain text) is returned trimmed and cut to a readable length, so the
/// user always sees something more useful than a bare status code.
pub fn google_error_message(body: &str) -> String {
    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(body) {
        let error = parsed.get("error");
        if let Some(msg) = error
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
        {
            return msg.to_string();
        }
        if let Some(code) = error.and_then(|e| e.as_str()) {
            return match parsed.get("error_description").and_then(|d| d.as_str()) {
                Some(desc) => format!("{code}: {desc}"),
                None => code.to_string(),
            };
        }
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return "(empty response body)".into();
    }
    const MAX: usize = 300;
    match trimmed.char_indices().nth(MAX) {
        Some((idx, _)) => format!("{}…", &trimmed[..idx]),
        None => trimmed.to_string(),
    }
}

/// [`google_error_message`], with the reason of a 403 that means "come back
/// later": it tells it from a refusal ([`is_retryable_quota_body`]).
pub fn google_status_message(status: reqwest::StatusCode, body: &str) -> String {
    let message = google_error_message(body);
    match retryable_quota_reason(body) {
        Some(reason) if status == reqwest::StatusCode::FORBIDDEN => format!("{message} ({reason})"),
        _ => message,
    }
}

/// The `reason` values carried by a Google API error body, lowercased.
///
/// Google uses two shapes for the same field: the classic
/// `error.errors[].reason` and the newer `error.details[].reason`. Both are read
/// here so every caller matches against one list instead of learning the shapes
/// again. A body that is not JSON yields nothing, and callers fall back to
/// matching the reason token in the raw text.
fn google_error_reasons(body: &str) -> Vec<String> {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let Some(error) = parsed.get("error") else {
        return Vec::new();
    };
    ["errors", "details"]
        .iter()
        .filter_map(|key| error.get(key)?.as_array())
        .flatten()
        .filter_map(|item| item.get("reason")?.as_str())
        .map(|reason| reason.to_ascii_lowercase())
        .collect()
}

/// Google reasons that mean "the request was fine, come back later".
///
/// `rateLimitExceeded` and `userRateLimitExceeded` are the per-user quota,
/// `quotaExceeded` the project quota, `backendError` a transient Gmail fault.
const RETRYABLE_REASONS: [&str; 4] = [
    "ratelimitexceeded",
    "userratelimitexceeded",
    "quotaexceeded",
    "backenderror",
];

/// Whether a quota error body proves the request was rejected before Google
/// acted on it (rate or quota limits). Unlike [`is_retryable_quota_body`] this
/// excludes `backendError`, which can follow a request that was processed.
pub fn is_unprocessed_quota_body(body: &str) -> bool {
    if is_insufficient_scope_body(body) {
        return false;
    }
    let unprocessed = &RETRYABLE_REASONS[..3];
    if google_error_reasons(body)
        .iter()
        .any(|r| unprocessed.contains(&r.as_str()))
    {
        return true;
    }
    let lower = body.to_ascii_lowercase();
    unprocessed.iter().any(|r| lower.contains(r))
}

/// Whether a Gmail API error body indicates missing OAuth scopes (vs other 403s).
///
/// Matches Google's `ACCESS_TOKEN_SCOPE_INSUFFICIENT` reason and the common
/// "insufficient authentication scopes" message. Avoids broad phrases like
/// "insufficient permissions", which appear on unrelated 403s.
pub fn is_insufficient_scope_body(body: &str) -> bool {
    let reasons = google_error_reasons(body);
    if reasons
        .iter()
        .any(|r| r == "access_token_scope_insufficient" || r == "insufficientpermissions")
    {
        return true;
    }
    let lower = body.to_ascii_lowercase();
    lower.contains("access_token_scope_insufficient")
        || lower.contains("insufficientpermissions")
        || lower.contains("insufficient authentication scopes")
}

/// Whether a Gmail API error body says the quota was hit, so the call is worth
/// retrying after a backoff.
///
/// Needed because Gmail does not answer 429 for the per-user quota: it answers
/// **403 with `reason: rateLimitExceeded`**. The status alone therefore cannot
/// decide, and every other 403 (missing scope, denied permission, domain policy)
/// is a real answer that must keep failing fast. Retrying those burns quota and
/// hides an auth problem.
pub fn is_retryable_quota_body(body: &str) -> bool {
    retryable_quota_reason(body).is_some()
}

/// Google's reason, in lower case, when [`is_retryable_quota_body`].
fn retryable_quota_reason(body: &str) -> Option<&'static str> {
    // A scope error wins: it is a 403 that will never clear on its own, and some
    // bodies mention both a permission reason and quota-looking prose.
    if is_insufficient_scope_body(body) {
        return None;
    }
    let reasons = google_error_reasons(body);
    // Non-JSON or an unparsed shape: match the reason token itself, never loose
    // prose like "quota", which shows up in unrelated messages.
    let lower = body.to_ascii_lowercase();
    let given = |r: &&str| reasons.iter().any(|given| given == *r);
    RETRYABLE_REASONS
        .into_iter()
        .find(given)
        .or_else(|| RETRYABLE_REASONS.into_iter().find(|r| lower.contains(r)))
}

/// How long to wait before retrying a quota 403, taken from the error body.
///
/// Gmail's per-user quota is a per-minute window. The payload it actually sends
/// does not put that wait in a `Retry-After` header: it puts
/// `Retry after 2026-09-11T20:00:00.000Z` in `error.message`, or a protobuf
/// `retryDelay` (`"30s"`) on `google.rpc.RetryInfo`. Honouring only a 500 ms
/// exponential curve retries inside the same minute and burns more quota.
///
/// `now` is injected so tests do not depend on the wall clock.
pub fn retry_delay_from_quota_body(body: &str, now: DateTime<Utc>) -> Option<Duration> {
    retry_delay_from_json(body).or_else(|| retry_delay_from_retry_after_text(body, now))
}

fn retry_delay_from_json(body: &str) -> Option<Duration> {
    let parsed: serde_json::Value = serde_json::from_str(body).ok()?;
    let details = parsed.get("error")?.get("details")?.as_array()?;
    for item in details {
        if let Some(d) = item
            .get("retryDelay")
            .and_then(|v| v.as_str())
            .and_then(protobuf_duration)
        {
            return Some(d);
        }
        if let Some(d) = item
            .get("metadata")
            .and_then(|m| m.get("retryDelay"))
            .and_then(|v| v.as_str())
            .and_then(protobuf_duration)
        {
            return Some(d);
        }
    }
    None
}

/// JSON encoding of `google.protobuf.Duration`: `"30s"`, `"1.5s"`.
fn protobuf_duration(raw: &str) -> Option<Duration> {
    let secs: f64 = raw.trim().strip_suffix('s')?.parse().ok()?;
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    Duration::try_from_secs_f64(secs).ok()
}

fn retry_delay_from_retry_after_text(body: &str, now: DateTime<Utc>) -> Option<Duration> {
    let lower = body.to_ascii_lowercase();
    let idx = lower.find("retry after")?;
    let rest = body[idx + "retry after".len()..].trim_start();
    // Timestamp sits inside JSON (`...000Z","errors"`), so stop at the first
    // character that cannot appear in RFC 3339.
    let token: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | ':' | '.' | '+' | 'T' | 'Z'))
        .collect();
    if token.is_empty() {
        return None;
    }
    let when = DateTime::parse_from_rfc3339(&token)
        .ok()?
        .with_timezone(&Utc);
    let secs = when.signed_duration_since(now).num_seconds();
    (secs > 0).then(|| Duration::from_secs(secs as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use std::time::Duration;

    #[test]
    fn google_error_message_reads_api_and_oauth_shapes() {
        assert_eq!(
            google_error_message(r#"{"error":{"code":400,"message":"Invalid To header"}}"#),
            "Invalid To header"
        );
        assert_eq!(
            google_error_message(
                r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#
            ),
            "invalid_grant: Token has been expired or revoked."
        );
        assert_eq!(google_error_message("  Bad Gateway \n"), "Bad Gateway");
        assert_eq!(google_error_message(""), "(empty response body)");
        assert!(google_error_message(&"x".repeat(1000)).chars().count() < 400);
    }

    #[test]
    fn insufficient_scope_body_detects_google_reason() {
        assert!(is_insufficient_scope_body(
            r#"{"error":{"details":[{"reason":"ACCESS_TOKEN_SCOPE_INSUFFICIENT"}]}}"#
        ));
        assert!(is_insufficient_scope_body(
            "Request had insufficient authentication scopes."
        ));
        assert!(is_insufficient_scope_body(
            r#"{"error":{"errors":[{"reason":"insufficientPermissions"}]}}"#
        ));
        assert!(!is_insufficient_scope_body(
            "Admin has disabled this API for the domain."
        ));
        assert!(!is_insufficient_scope_body(
            "You do not have permission to access this resource."
        ));
        assert!(!is_insufficient_scope_body("insufficient permissions"));
        assert!(!is_insufficient_scope_body(""));
    }

    #[test]
    fn google_error_reasons_reads_both_shapes() {
        assert_eq!(
            google_error_reasons(r#"{"error":{"errors":[{"reason":"rateLimitExceeded"}]}}"#),
            vec!["ratelimitexceeded"]
        );
        assert_eq!(
            google_error_reasons(r#"{"error":{"details":[{"reason":"backendError"}]}}"#),
            vec!["backenderror"]
        );
        assert!(google_error_reasons("not json at all").is_empty());
        assert!(google_error_reasons(r#"{"something":"else"}"#).is_empty());
    }

    #[test]
    fn retryable_quota_body_detects_the_403_gmail_actually_sends() {
        // The real payload, trimmed: this is what the per-user quota looks like.
        assert!(is_retryable_quota_body(
            r#"{"error":{"code":403,"message":"User-rate limit exceeded.  Retry after 2026-09-11T20:00:00.000Z","errors":[{"message":"User-rate limit exceeded.","domain":"usageLimits","reason":"rateLimitExceeded"}],"status":"PERMISSION_DENIED"}}"#
        ));
        assert!(is_retryable_quota_body(
            r#"{"error":{"errors":[{"reason":"userRateLimitExceeded"}]}}"#
        ));
        assert!(is_retryable_quota_body(
            r#"{"error":{"errors":[{"reason":"quotaExceeded"}]}}"#
        ));
        assert!(is_retryable_quota_body(
            r#"{"error":{"details":[{"reason":"backendError"}]}}"#
        ));
    }

    #[test]
    fn retryable_quota_body_rejects_real_answers() {
        // A scope error must keep failing fast: retrying hides the auth problem.
        assert!(!is_retryable_quota_body(
            r#"{"error":{"message":"Request had insufficient authentication scopes.","status":"PERMISSION_DENIED","details":[{"reason":"ACCESS_TOKEN_SCOPE_INSUFFICIENT"}]}}"#
        ));
        assert!(!is_retryable_quota_body(
            r#"{"error":{"errors":[{"reason":"insufficientPermissions"}]}}"#
        ));
        assert!(!is_retryable_quota_body(
            r#"{"error":{"errors":[{"reason":"forbidden"}]}}"#
        ));
        assert!(!is_retryable_quota_body(
            "Admin has disabled this API for the domain."
        ));
        // Prose about quotas is not a reason. Only the reason token counts.
        assert!(!is_retryable_quota_body(
            "You have exceeded your daily quota of patience."
        ));
        assert!(!is_retryable_quota_body(""));
    }

    #[test]
    fn retry_delay_from_quota_body_reads_the_message_gmail_sends() {
        let now = DateTime::parse_from_rfc3339("2026-09-11T19:59:30Z")
            .unwrap()
            .with_timezone(&Utc);
        let body = r#"{"error":{"code":403,"message":"User-rate limit exceeded.  Retry after 2026-09-11T20:00:00.000Z","errors":[{"reason":"rateLimitExceeded"}]}}"#;
        assert_eq!(
            retry_delay_from_quota_body(body, now),
            Some(Duration::from_secs(30))
        );
    }

    #[test]
    fn retry_delay_from_quota_body_reads_retryinfo() {
        let now = Utc::now();
        let body = r#"{"error":{"details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"45s"}]}}"#;
        assert_eq!(
            retry_delay_from_quota_body(body, now),
            Some(Duration::from_secs(45))
        );
        let nested = r#"{"error":{"details":[{"metadata":{"retryDelay":"1.5s"}}]}}"#;
        assert_eq!(
            retry_delay_from_quota_body(nested, now),
            Some(Duration::from_millis(1500))
        );
    }

    #[test]
    fn retry_delay_from_quota_body_ignores_past_and_prose() {
        let now = DateTime::parse_from_rfc3339("2026-09-13T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let past = r#"{"error":{"message":"Retry after 2026-09-11T20:00:00.000Z"}}"#;
        assert_eq!(retry_delay_from_quota_body(past, now), None);
        assert_eq!(
            retry_delay_from_quota_body("You have exceeded your daily quota of patience.", now),
            None
        );
        assert_eq!(retry_delay_from_quota_body("", now), None);
    }
}
