mod api_methods;
mod compose;
mod connector_trait;
mod draft_send;
mod push;
mod store;
mod sync;
mod unsubscribe;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_draft_send;
#[cfg(test)]
mod tests_drafts;
#[cfg(test)]
mod tests_html;
#[cfg(test)]
mod tests_push;
#[cfg(test)]
mod tests_regressions;
#[cfg(test)]
mod tests_unsubscribe;

use crate::auth;

pub(crate) use sync::display_body;

pub use draft_send::{OutgoingDraft, SentDraft};

pub use unsubscribe::{
    ListMessages, OneClickOutcome, UnsubscribeMail, UnsubscribeMethod, UnsubscribePlan,
};

pub use push::{
    load_push_status, PushPhase, PushSettings, PushStatus, DEFAULT_PUSH_POLL_SECS, PUSH_IMAP_IDLE,
    PUSH_STATUS_KEY,
};

pub use connector_trait::ReplyTarget;

pub use compose::{
    append_gmail_signature, apply_signature_to_forward, build_forward_body, compose_rfc2822,
    compose_rfc2822_ex, compose_rfc2822_with_attachment, compose_rfc2822_with_attachments,
    encode_rfc2047, html_to_markdown, looks_like_html, looks_like_html_for_compose,
    mailbox_address, parse_email_address, parse_email_name, ComposeRecipients, ComposeSignature,
    DraftRecipients, OutgoingAttachment, MAX_ATTACHMENTS_BYTES,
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
    /// Opt-in IMAP IDLE push trigger (`push = "imap_idle"`); `None` = poll only.
    push: Option<PushSettings>,
    /// What the push task shares with the sync loop.
    push_state: push::PushState,
    /// Test-only: point API calls at a mock server instead of Google,
    /// skipping the token cache.
    #[cfg(test)]
    api_base_url: Option<String>,
    /// Test-only: where one-click requests go.
    #[cfg(test)]
    fake_network: Option<unsubscribe::FakeNetwork>,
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
            push: None,
            push_state: push::PushState::default(),
            #[cfg(test)]
            api_base_url: None,
            #[cfg(test)]
            fake_network: None,
        }
    }

    /// Enable the IMAP IDLE push trigger (see [`PushSettings`]).
    pub fn with_push(mut self, push: Option<PushSettings>) -> Self {
        self.push = push;
        self
    }

    /// OAuth scopes this connection asks for at setup: the base ones, plus
    /// full mail access when IMAP push is enabled.
    fn setup_scopes(&self) -> String {
        if self.push.is_some() {
            auth::scopes_with_push()
        } else {
            auth::scopes().to_string()
        }
    }

    #[cfg(test)]
    pub(crate) fn with_api_base_url(mut self, base_url: &str) -> Self {
        self.api_base_url = Some(base_url.to_string());
        self
    }

    #[cfg(test)]
    pub(crate) fn with_fake_network(mut self, network: unsubscribe::FakeNetwork) -> Self {
        self.fake_network = Some(network);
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
