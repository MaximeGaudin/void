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
    /// HTTP 410 on a `syncToken` request: Google invalidated the token and a
    /// full sync of that calendar is required.
    #[error("calendar sync token expired; full sync required")]
    SyncTokenExpired,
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
            Self::SyncTokenExpired => Some(reqwest::StatusCode::GONE),
            Self::Http(e) => e.status(),
            _ => None,
        }
    }

    /// Whether Google refused the request itself: the same one later gets the
    /// same answer.
    pub(crate) fn is_final(&self) -> bool {
        use reqwest::StatusCode;
        match self {
            Self::Status { status, message } => {
                status.is_client_error()
                    && *status != StatusCode::UNAUTHORIZED
                    && *status != StatusCode::TOO_MANY_REQUESTS
                    && !void_gmail::error::is_retryable_quota_body(message)
            }
            _ => false,
        }
    }
}
