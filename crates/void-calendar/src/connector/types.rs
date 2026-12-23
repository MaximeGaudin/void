/// Parameters for creating a new calendar event.
#[derive(Debug, Clone)]
pub struct CreateEventParams<'a> {
    pub title: &'a str,
    pub description: Option<&'a str>,
    pub start: &'a str,
    pub end: &'a str,
    pub meet: bool,
    pub attendees: Option<&'a str>,
    /// Google `visibility`: `default`, `public`, `private` or `confidential`.
    /// `None` leaves the field out (calendar default).
    pub visibility: Option<&'a str>,
    /// Google `transparency`: `opaque` (busy) or `transparent` (free).
    /// `None` leaves the field out (busy).
    pub transparency: Option<&'a str>,
}

/// Parameters for updating an existing calendar event.
#[derive(Debug, Clone)]
pub struct UpdateEventParams<'a> {
    pub event_id: &'a str,
    pub title: Option<&'a str>,
    pub description: Option<&'a str>,
    pub start: Option<&'a str>,
    pub end: Option<&'a str>,
    pub send_updates: Option<&'a str>,
    /// New Google `visibility`; `None` keeps the current value.
    pub visibility: Option<&'a str>,
    /// New Google `transparency`; `None` keeps the current value.
    pub transparency: Option<&'a str>,
}

/// Syncs Google Calendar for a single configured connection (OAuth via Gmail auth stack).
pub struct CalendarConnector {
    pub(crate) connection_id: String,
    pub(crate) credentials_file: Option<String>,
    pub(crate) calendar_ids: Vec<String>,
    pub(crate) store_path: std::path::PathBuf,
    pub(crate) poll_interval_secs: u64,
    /// One HTTP client for the connector's lifetime (keep-alive between polls).
    pub(crate) http: reqwest::Client,
    /// The current access token, reused until a minute before it expires.
    pub(crate) token: std::sync::Mutex<Option<void_gmail::auth::TokenCache>>,
    /// Push notifications (`events.watch`); `None` (the default) polls only.
    pub(crate) push: Option<super::push::PushConfig>,
    /// Push channels the notification listener accepts.
    pub(crate) push_channels: super::push::Registry,
    /// Test-only: point API calls at a mock server instead of Google,
    /// skipping the token cache.
    #[cfg(test)]
    pub(crate) api_base_url: Option<String>,
}

impl CalendarConnector {
    pub fn new(
        connection_id: &str,
        credentials_file: Option<&str>,
        calendar_ids: Vec<String>,
        store_path: &std::path::Path,
        poll_interval_secs: u64,
    ) -> Self {
        Self {
            connection_id: connection_id.to_string(),
            credentials_file: credentials_file.map(|s| s.to_string()),
            calendar_ids: if calendar_ids.is_empty() {
                vec!["primary".to_string()]
            } else {
                calendar_ids
            },
            store_path: store_path.to_path_buf(),
            poll_interval_secs,
            http: void_gmail::api::build_http_client(),
            token: std::sync::Mutex::new(None),
            push: None,
            push_channels: Default::default(),
            #[cfg(test)]
            api_base_url: None,
        }
    }

    /// Turn on push notifications (see [`super::PushConfig`]).
    pub fn with_push(mut self, push: Option<super::PushConfig>) -> Self {
        self.push = push;
        self
    }

    /// Test-only: send every API call to `base_url` with a dummy token.
    #[cfg(test)]
    pub(crate) fn with_api_base_url(mut self, base_url: &str) -> Self {
        self.api_base_url = Some(base_url.to_string());
        self
    }
}
