mod api_methods;
mod compose;
mod connector_trait;
mod store;
mod sync;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_drafts;
#[cfg(test)]
mod tests_regressions;

use crate::auth;

pub(crate) use sync::display_body;

pub use compose::{
    append_gmail_signature, apply_signature_to_forward, build_forward_body, compose_rfc2822,
    compose_rfc2822_ex, compose_rfc2822_with_attachment, compose_rfc2822_with_attachments,
    encode_rfc2047, html_to_markdown, looks_like_html, looks_like_html_for_compose,
    parse_email_address, parse_email_name, ComposeRecipients, ComposeSignature, DraftRecipients,
    OutgoingAttachment,
};

pub struct GmailConnector {
    config_id: String,
    credentials_file: Option<String>,
    store_path: std::path::PathBuf,
    poll_interval_secs: u64,
    /// The account's address, learnt from the profile. It is the identity
    /// of every stored row (`messages.connection_id`); `config_id` names the
    /// connection in the config, `sync_state`, the token file and the limiter.
    account: std::sync::Mutex<Option<String>>,
    /// One HTTP client for the connector's lifetime: keep-alive instead of a
    /// new TCP + TLS handshake on every poll.
    http: reqwest::Client,
    /// The store backing the shared rate limiter, opened once.
    limiter_store: std::sync::OnceLock<Option<std::sync::Arc<void_core::db::Database>>>,
    /// The current access token, so a poll does not re-read the token file
    /// until it is about to expire.
    token: std::sync::Mutex<Option<auth::TokenCache>>,
    /// Test-only: point API calls at a mock server instead of Google,
    /// skipping the token cache.
    #[cfg(test)]
    api_base_url: Option<String>,
}

impl GmailConnector {
    pub fn new(
        connection_id: &str,
        credentials_file: Option<&str>,
        store_path: &std::path::Path,
        poll_interval_secs: u64,
    ) -> Self {
        Self {
            config_id: connection_id.to_string(),
            credentials_file: credentials_file.map(|s| s.to_string()),
            store_path: store_path.to_path_buf(),
            poll_interval_secs,
            account: std::sync::Mutex::new(None),
            http: crate::api::build_http_client(),
            limiter_store: std::sync::OnceLock::new(),
            token: std::sync::Mutex::new(None),
            #[cfg(test)]
            api_base_url: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_api_base_url(mut self, base_url: &str) -> Self {
        self.api_base_url = Some(base_url.to_string());
        self
    }

    fn token_path(&self) -> std::path::PathBuf {
        auth::token_cache_path(&self.store_path, &self.config_id)
    }

    /// The connection id rows are stored under: the account address, or the
    /// connection name until the profile was read (tests, offline CLI reads).
    fn account_id(&self) -> String {
        self.account
            .lock()
            .expect("mutex")
            .clone()
            .unwrap_or_else(|| self.config_id.clone())
    }

    fn set_account_email(&self, email: String) {
        *self.account.lock().expect("mutex") = Some(email);
    }

    pub fn gmail_url(thread_id: &str) -> String {
        format!("https://mail.google.com/mail/u/0/#inbox/{thread_id}")
    }
}
