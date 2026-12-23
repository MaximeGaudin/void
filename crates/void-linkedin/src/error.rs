use thiserror::Error;

#[derive(Debug, Error)]
pub enum LinkedInError {
    #[error("authentication error: {0}")]
    Auth(String),
    #[error("connection error: {0}")]
    Connection(String),
    #[error("media error: {0}")]
    Media(String),
    #[error("decode error: {0}")]
    Decode(String),
    /// LinkedIn answers without data, or with HTTP 429 or 999, over its limits.
    #[error("LinkedIn is limiting requests")]
    Throttled,
    /// A response is not what void knows; see `voyager::ApiReport`.
    #[error("LinkedIn changed its API ({0}): update void")]
    ApiChanged(String),
    /// void's own limits: the request was not made.
    #[error("no LinkedIn request for {} min: {reason}", wait.as_secs() / 60 + 1)]
    Paused {
        reason: &'static str,
        wait: std::time::Duration,
    },
}
