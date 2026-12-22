use thiserror::Error;

#[derive(Debug, Error)]
pub enum CalendarError {
    #[error("API error: {0}")]
    Api(String),
    /// Google answered with a non-2xx status; `message` is Google's reason.
    #[error("Calendar API returned {status}: {message}")]
    Status {
        status: reqwest::StatusCode,
        message: String,
    },
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("{0}")]
    Other(String),
}

impl CalendarError {
    /// The HTTP status behind this error, when there is one.
    pub fn status(&self) -> Option<reqwest::StatusCode> {
        match self {
            Self::Status { status, .. } => Some(*status),
            Self::Http(e) => e.status(),
            _ => None,
        }
    }
}
