use std::path::Path;
use std::time::Duration;

use crate::error::GmailError;
use tracing::{debug, info};
use void_core::db::Database;

use super::quota;
use super::rate_limit::StoreRateLimiter;
use super::retry::{RetryPolicy, SendRetrying, SendRetryingNonIdempotent};

use super::types::{
    AttachmentResponse, DraftListResponse, GmailDraft, GmailMessage, GmailProfile, GmailThread,
    HistoryListResponse, HistoryRecord, LabelListResponse, MessageListResponse, RawDraft,
    SendAsAlias, SendAsListResponse,
};

const DEFAULT_BASE_URL: &str = "https://gmail.googleapis.com";
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// To download a whole message, attachments included (at most about 35 MB).
const RAW_TIMEOUT: Duration = Duration::from_secs(5 * 60);

pub fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .expect("failed to build HTTP client")
}

/// Low-level Gmail API client.
pub struct GmailApiClient {
    http: reqwest::Client,
    access_token: String,
    base_url: String,
    retry: RetryPolicy,
    limiter: Option<StoreRateLimiter>,
    /// Timeout of a non-idempotent upload before its size is added.
    upload_timeout_base: Duration,
}

impl GmailApiClient {
    pub fn new(access_token: &str) -> Self {
        Self::with_http(build_http_client(), access_token)
    }

    #[cfg(test)]
    pub fn with_base_url(access_token: &str, base_url: &str) -> Self {
        Self {
            http: build_http_client(),
            access_token: access_token.to_string(),
            base_url: base_url.to_string(),
            retry: RetryPolicy::fast(),
            limiter: None,
            upload_timeout_base: HTTP_TIMEOUT,
        }
    }

    /// Test-only: shorten the base timeout of sends.
    #[cfg(test)]
    pub(crate) fn with_upload_timeout_base(mut self, base: Duration) -> Self {
        self.upload_timeout_base = base;
        self
    }

    /// Share a SQLite token bucket with other processes using the same store.
    ///
    /// Missing or unreadable `void.db` fails open (no limiter). Tests using
    /// [`Self::with_base_url`] never attach one.
    pub fn with_store_limiter(self, store_path: &Path, connection_id: &str) -> Self {
        match open_limiter_store(store_path) {
            Some(db) => self.with_limiter(StoreRateLimiter::new(db, connection_id.to_string())),
            None => self,
        }
    }

    /// A client reusing an existing HTTP client (and its connection pool).
    pub fn with_http(http: reqwest::Client, access_token: &str) -> Self {
        Self {
            http,
            access_token: access_token.to_string(),
            base_url: DEFAULT_BASE_URL.to_string(),
            retry: RetryPolicy::default(),
            limiter: None,
            upload_timeout_base: HTTP_TIMEOUT,
        }
    }

    pub fn with_limiter(mut self, limiter: StoreRateLimiter) -> Self {
        self.limiter = Some(limiter);
        self
    }

    pub fn set_token(&mut self, token: &str) {
        self.access_token = token.to_string();
    }

    /// Send through the retry policy and the shared limiter, check the
    /// status, and decode the JSON body.
    ///
    /// Every call site goes through here (or [`Self::send_ok`]): a non-2xx
    /// answer must never be decoded as success. Google error bodies are JSON
    /// objects and every response type is all-`Option`, so skipping the status
    /// check turns `{"error":…}` into an empty, "successful" value.
    async fn send_json<T: serde::de::DeserializeOwned>(
        &self,
        units: u32,
        req: reqwest::RequestBuilder,
    ) -> Result<T, GmailError> {
        let resp = self.send_ok(units, req).await?;
        Ok(resp.json().await?)
    }

    /// Like [`Self::send_json`] for calls whose body is not needed.
    ///
    /// `units` is the call's cost in Gmail quota units (see [`super::quota`]),
    /// charged to the shared limiter before each attempt.
    async fn send_ok(
        &self,
        units: u32,
        req: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, GmailError> {
        let limiter = self.charged(units);
        let resp = req
            .bearer_auth(&self.access_token)
            .send_retrying(&self.retry, limiter.as_ref())
            .await?;
        ensure_success(resp).await
    }

    /// [`Self::send_json`] for requests Gmail cannot de-duplicate
    /// (`messages.send`, `drafts.create`, `drafts.send`): retried only when the failure
    /// proves Google did not process them, never on a timeout or a 5xx.
    ///
    /// The timeout grows with the upload: a flat 30 s cut off large
    /// attachments on a slow uplink mid-way, which is exactly the case where
    /// the outcome is unknown.
    async fn send_json_once<T: serde::de::DeserializeOwned>(
        &self,
        units: u32,
        req: reqwest::RequestBuilder,
        upload_bytes: usize,
    ) -> Result<T, GmailError> {
        let limiter = self.charged(units);
        let resp = req
            .bearer_auth(&self.access_token)
            .timeout(upload_timeout(self.upload_timeout_base, upload_bytes))
            .send_retrying_non_idempotent(&self.retry, limiter.as_ref())
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    GmailError::Other(format!(
                        "Gmail did not answer in time; the outcome is unknown. \
                         Check the Sent folder (or drafts) before retrying: {e}"
                    ))
                } else {
                    GmailError::Http(e)
                }
            })?;
        Ok(ensure_success(resp).await?.json().await?)
    }

    /// The shared limiter, charging `units` per attempt.
    fn charged(&self, units: u32) -> Option<StoreRateLimiter> {
        self.limiter.as_ref().map(|l| l.charging(units))
    }

    fn url(&self, path: &str) -> String {
        format!("{}/gmail/v1/users/me/{path}", self.base_url)
    }

    pub async fn get_profile(&self) -> Result<GmailProfile, GmailError> {
        debug!("gmail: get_profile");
        let resp: GmailProfile = self
            .send_json(quota::GET_PROFILE, self.http.get(self.url("profile")))
            .await?;
        debug!(email = ?resp.email_address, "gmail: got profile");
        Ok(resp)
    }

    pub async fn list_messages(
        &self,
        max_results: u32,
        page_token: Option<&str>,
        label_ids: Option<&[&str]>,
        query: Option<&str>,
    ) -> Result<MessageListResponse, GmailError> {
        debug!(
            max_results,
            has_page_token = page_token.is_some(),
            query,
            "gmail: list_messages"
        );
        let mut params = vec![("maxResults", max_results.to_string())];
        if let Some(pt) = page_token {
            params.push(("pageToken", pt.to_string()));
        }
        if let Some(labels) = label_ids {
            for label in labels {
                params.push(("labelIds", label.to_string()));
            }
        }
        if let Some(q) = query {
            params.push(("q", q.to_string()));
        }
        let resp: MessageListResponse = self
            .send_json(
                quota::MESSAGES_LIST,
                self.http.get(self.url("messages")).query(&params),
            )
            .await?;
        let count = resp.messages.as_ref().map(|m| m.len()).unwrap_or(0);
        debug!(
            message_count = count,
            has_more = resp.next_page_token.is_some(),
            "gmail: listed messages"
        );
        Ok(resp)
    }

    pub async fn get_message(&self, message_id: &str) -> Result<GmailMessage, GmailError> {
        debug!(message_id, "gmail: get_message");
        self.send_json(
            quota::MESSAGES_GET_FULL,
            self.http
                .get(self.url(&format!("messages/{}", seg(message_id))))
                .query(&[("format", "full")]),
        )
        .await
    }

    /// A message with only its header `name`.
    pub async fn get_message_header(
        &self,
        message_id: &str,
        name: &str,
    ) -> Result<GmailMessage, GmailError> {
        debug!(message_id, name, "gmail: get_message_header");
        self.send_json(
            quota::MESSAGES_GET_METADATA,
            self.http
                .get(self.url(&format!("messages/{}", seg(message_id))))
                .query(&[("format", "metadata"), ("metadataHeaders", name)]),
        )
        .await
    }

    pub async fn list_history(
        &self,
        start_history_id: &str,
        label_id: Option<&str>,
    ) -> Result<HistoryListResponse, GmailError> {
        debug!(start_history_id, ?label_id, "gmail: list_history");
        let mut all_records: Vec<HistoryRecord> = Vec::new();
        let mut page_token: Option<String> = None;
        let mut latest_history_id: Option<String> = None;
        // Generous safety net against a server that never stops paging. The
        // limiter, not this cap, bounds the request rate.
        let max_pages = 100u32;

        for page in 0..max_pages {
            let mut params = vec![("startHistoryId", start_history_id.to_string())];
            if let Some(label) = label_id {
                params.push(("labelId", label.to_string()));
            }
            if let Some(pt) = &page_token {
                params.push(("pageToken", pt.clone()));
            }
            let resp = self
                .http
                .get(self.url("history"))
                .bearer_auth(&self.access_token)
                .query(&params)
                .send_retrying(&self.retry, self.charged(quota::HISTORY_LIST).as_ref())
                .await?;
            // Gmail returns 404 once the startHistoryId is too old (history is
            // only kept for a limited window). Surface that distinctly so the
            // sync loop can fall back to a full INBOX refresh.
            if resp.status() == reqwest::StatusCode::NOT_FOUND {
                return Err(GmailError::HistoryExpired);
            }
            let page_resp: HistoryListResponse = ensure_success(resp).await?.json().await?;

            if let Some(records) = page_resp.history {
                let count = records.len();
                all_records.extend(records);
                debug!(page, record_count = count, "gmail: listed history page");
            }
            latest_history_id = page_resp.history_id.or(latest_history_id);
            page_token = page_resp.next_page_token;
            if page_token.is_none() {
                break;
            }
        }
        if page_token.is_some() {
            // Returning what was read with the newest historyId would move the
            // cursor past the unread pages.
            tracing::warn!(pages = max_pages, "gmail: history listing hit the page cap");
            return Err(GmailError::HistoryTruncated);
        }

        debug!(
            total_records = all_records.len(),
            "gmail: listed history (all pages)"
        );
        Ok(HistoryListResponse {
            history: if all_records.is_empty() {
                None
            } else {
                Some(all_records)
            },
            history_id: latest_history_id,
            next_page_token: None,
        })
    }

    pub async fn modify_message(
        &self,
        message_id: &str,
        add_labels: &[&str],
        remove_labels: &[&str],
    ) -> Result<GmailMessage, GmailError> {
        debug!(
            message_id,
            ?add_labels,
            ?remove_labels,
            "gmail: modify_message"
        );
        let body = serde_json::json!({
            "addLabelIds": add_labels,
            "removeLabelIds": remove_labels,
        });
        let resp: GmailMessage = self
            .send_json(
                quota::MESSAGES_MODIFY,
                self.http
                    .post(self.url(&format!("messages/{}/modify", seg(message_id))))
                    .json(&body),
            )
            .await?;
        debug!(message_id, "gmail: message modified");
        Ok(resp)
    }

    pub async fn send_message(&self, raw: &str) -> Result<GmailMessage, GmailError> {
        self.send_message_in_thread(raw, None).await
    }

    /// Send a message, filed into `thread_id` when given. Gmail only threads a
    /// sent message into an existing conversation when `threadId` is set (the
    /// `In-Reply-To` / `References` headers alone are not enough).
    pub async fn send_message_in_thread(
        &self,
        raw: &str,
        thread_id: Option<&str>,
    ) -> Result<GmailMessage, GmailError> {
        info!(?thread_id, "gmail: send_message");
        let mut body = serde_json::json!({ "raw": raw });
        if let Some(tid) = thread_id {
            body["threadId"] = serde_json::Value::String(tid.to_string());
        }
        let resp: GmailMessage = self
            .send_json_once(
                quota::MESSAGES_SEND,
                self.http.post(self.url("messages/send")).json(&body),
                raw.len(),
            )
            .await?;
        debug!(message_id = ?resp.id, "gmail: sent message");
        Ok(resp)
    }

    pub async fn get_thread(&self, thread_id: &str) -> Result<GmailThread, GmailError> {
        self.get_thread_with_format(thread_id, "full").await
    }

    /// Fetch a thread with only ids, labels and dates (`format=minimal`).
    pub async fn get_thread_minimal(&self, thread_id: &str) -> Result<GmailThread, GmailError> {
        self.get_thread_with_format(thread_id, "minimal").await
    }

    async fn get_thread_with_format(
        &self,
        thread_id: &str,
        format: &str,
    ) -> Result<GmailThread, GmailError> {
        debug!(thread_id, format, "gmail: get_thread");
        let thread_cost = if format == "full" {
            quota::THREADS_GET_FULL
        } else {
            quota::THREADS_GET_MINIMAL
        };
        let resp: GmailThread = self
            .send_json(
                thread_cost,
                self.http
                    .get(self.url(&format!("threads/{}", seg(thread_id))))
                    .query(&[("format", format)]),
            )
            .await?;
        let msg_count = resp.messages.as_ref().map(|m| m.len()).unwrap_or(0);
        debug!(thread_id, msg_count, "gmail: get_thread ok");
        Ok(resp)
    }

    pub async fn get_attachment(
        &self,
        message_id: &str,
        attachment_id: &str,
    ) -> Result<AttachmentResponse, GmailError> {
        debug!(message_id, attachment_id, "gmail: get_attachment");
        let resp: AttachmentResponse = self
            .send_json(
                quota::ATTACHMENTS_GET,
                self.http.get(self.url(&format!(
                    "messages/{}/attachments/{}",
                    seg(message_id),
                    seg(attachment_id)
                ))),
            )
            .await?;
        debug!(message_id, attachment_id, "gmail: get_attachment ok");
        Ok(resp)
    }

    pub async fn list_labels(&self) -> Result<LabelListResponse, GmailError> {
        debug!("gmail: list_labels");
        let resp: LabelListResponse = self
            .send_json(quota::LABELS_LIST, self.http.get(self.url("labels")))
            .await?;
        let count = resp.labels.as_ref().map(|l| l.len()).unwrap_or(0);
        debug!(count, "gmail: list_labels ok");
        Ok(resp)
    }

    pub async fn modify_thread(
        &self,
        thread_id: &str,
        add_labels: &[&str],
        remove_labels: &[&str],
    ) -> Result<GmailThread, GmailError> {
        debug!(
            thread_id,
            ?add_labels,
            ?remove_labels,
            "gmail: modify_thread"
        );
        let body = serde_json::json!({
            "addLabelIds": add_labels,
            "removeLabelIds": remove_labels,
        });
        let resp: GmailThread = self
            .send_json(
                quota::THREADS_MODIFY,
                self.http
                    .post(self.url(&format!("threads/{}/modify", seg(thread_id))))
                    .json(&body),
            )
            .await?;
        debug!(thread_id, "gmail: modify_thread ok");
        Ok(resp)
    }

    pub async fn batch_modify_messages(
        &self,
        message_ids: &[&str],
        add_labels: &[&str],
        remove_labels: &[&str],
    ) -> Result<(), GmailError> {
        debug!(
            ?message_ids,
            ?add_labels,
            ?remove_labels,
            "gmail: batch_modify"
        );
        let body = serde_json::json!({
            "ids": message_ids,
            "addLabelIds": add_labels,
            "removeLabelIds": remove_labels,
        });
        self.send_ok(
            quota::BATCH_MODIFY,
            self.http.post(self.url("messages/batchModify")).json(&body),
        )
        .await?;
        debug!("gmail: batch_modify ok");
        Ok(())
    }

    /// One page of `users.drafts.list`. The list call is cheap (5 quota units) and
    /// already carries each draft's `message.id` and `message.threadId`.
    /// `query` uses Gmail search syntax (e.g. `to:alice`, `subject:invoice`).
    pub async fn list_drafts(
        &self,
        max_results: u32,
        page_token: Option<&str>,
        query: Option<&str>,
    ) -> Result<DraftListResponse, GmailError> {
        debug!(max_results, ?page_token, ?query, "gmail: list_drafts");
        let mut params = vec![("maxResults", max_results.to_string())];
        if let Some(t) = page_token {
            params.push(("pageToken", t.to_string()));
        }
        if let Some(q) = query {
            params.push(("q", q.to_string()));
        }
        let resp: DraftListResponse = self
            .send_json(
                quota::DRAFTS_LIST,
                self.http.get(self.url("drafts")).query(&params),
            )
            .await?;
        let count = resp.drafts.as_ref().map(|d| d.len()).unwrap_or(0);
        debug!(count, "gmail: list_drafts ok");
        Ok(resp)
    }

    /// A draft with headers only (`format=metadata`): enough for listing
    /// (To, Subject, snippet) without downloading bodies and attachments.
    pub async fn get_draft_metadata(&self, draft_id: &str) -> Result<GmailDraft, GmailError> {
        debug!(draft_id, "gmail: get_draft_metadata");
        let resp: GmailDraft = self
            .send_json(
                quota::DRAFTS_GET_METADATA,
                self.http
                    .get(self.url(&format!("drafts/{}", seg(draft_id))))
                    .query(&[
                        ("format", "metadata"),
                        ("metadataHeaders", "To"),
                        ("metadataHeaders", "Cc"),
                        ("metadataHeaders", "Bcc"),
                        ("metadataHeaders", "Subject"),
                    ]),
            )
            .await?;
        debug!(draft_id, "gmail: get_draft_metadata ok");
        Ok(resp)
    }

    pub async fn get_draft(&self, draft_id: &str) -> Result<GmailDraft, GmailError> {
        debug!(draft_id, "gmail: get_draft");
        let resp: GmailDraft = self
            .send_json(
                quota::DRAFTS_GET_FULL,
                self.http
                    .get(self.url(&format!("drafts/{}", seg(draft_id))))
                    .query(&[("format", "full")]),
            )
            .await?;
        debug!(draft_id, "gmail: get_draft ok");
        Ok(resp)
    }

    /// A draft's source, attachments included (`format=raw`).
    pub async fn get_draft_raw(&self, draft_id: &str) -> Result<RawDraft, GmailError> {
        debug!(draft_id, "gmail: get_draft_raw");
        self.send_json(
            quota::DRAFTS_GET_FULL,
            self.http
                .get(self.url(&format!("drafts/{}", seg(draft_id))))
                .query(&[("format", "raw")])
                .timeout(RAW_TIMEOUT),
        )
        .await
    }

    /// Send a draft as Gmail has it or, with `content` (its source, base64url,
    /// and its thread), with that in place of what it holds.
    pub async fn send_draft(
        &self,
        draft_id: &str,
        content: Option<(&str, Option<&str>)>,
    ) -> Result<GmailMessage, GmailError> {
        info!(draft_id, "gmail: send_draft");
        let mut body = serde_json::json!({ "id": draft_id });
        if let Some((raw, thread_id)) = content {
            body["message"] = serde_json::json!({ "raw": raw });
            if let Some(tid) = thread_id {
                body["message"]["threadId"] = tid.into();
            }
        }
        let resp: GmailMessage = self
            .send_json_once(
                quota::DRAFTS_SEND,
                self.http.post(self.url("drafts/send")).json(&body),
                content.map_or(0, |(raw, _)| raw.len()),
            )
            .await?;
        debug!(message_id = ?resp.id, "gmail: sent draft");
        Ok(resp)
    }

    pub async fn create_draft(
        &self,
        raw: &str,
        thread_id: Option<&str>,
    ) -> Result<GmailDraft, GmailError> {
        info!("gmail: create_draft");
        let mut message = serde_json::json!({ "raw": raw });
        if let Some(tid) = thread_id {
            message["threadId"] = serde_json::Value::String(tid.to_string());
        }
        let body = serde_json::json!({ "message": message });
        let resp: GmailDraft = self
            .send_json_once(
                quota::DRAFTS_CREATE,
                self.http.post(self.url("drafts")).json(&body),
                raw.len(),
            )
            .await?;
        debug!(draft_id = ?resp.id, "gmail: create_draft ok");
        Ok(resp)
    }

    /// Replace a draft's message. Gmail drops the thread association unless
    /// `threadId` is sent again, so pass the draft's current thread to keep a
    /// reply draft in its conversation.
    pub async fn update_draft(
        &self,
        draft_id: &str,
        raw: &str,
        thread_id: Option<&str>,
    ) -> Result<GmailDraft, GmailError> {
        debug!(draft_id, ?thread_id, "gmail: update_draft");
        let mut message = serde_json::json!({ "raw": raw });
        if let Some(tid) = thread_id {
            message["threadId"] = serde_json::Value::String(tid.to_string());
        }
        let body = serde_json::json!({ "message": message });
        let resp: GmailDraft = self
            .send_json(
                quota::DRAFTS_UPDATE,
                self.http
                    .put(self.url(&format!("drafts/{}", seg(draft_id))))
                    .json(&body),
            )
            .await?;
        debug!(draft_id, "gmail: update_draft ok");
        Ok(resp)
    }

    pub async fn delete_draft(&self, draft_id: &str) -> Result<(), GmailError> {
        debug!(draft_id, "gmail: delete_draft");
        self.send_ok(
            quota::DRAFTS_DELETE,
            self.http
                .delete(self.url(&format!("drafts/{}", seg(draft_id)))),
        )
        .await?;
        debug!(draft_id, "gmail: delete_draft ok");
        Ok(())
    }

    /// List send-as aliases (including HTML signatures) for the authenticated user.
    pub async fn list_send_as(&self) -> Result<SendAsListResponse, GmailError> {
        debug!("gmail: list_send_as");
        let resp: SendAsListResponse = self
            .send_json_settings(self.http.get(self.url("settings/sendAs")))
            .await?;
        let count = resp.send_as.as_ref().map(|s| s.len()).unwrap_or(0);
        debug!(count, "gmail: list_send_as ok");
        Ok(resp)
    }

    /// Get a specific send-as alias (including its HTML signature).
    pub async fn get_send_as(&self, send_as_email: &str) -> Result<SendAsAlias, GmailError> {
        debug!(send_as_email, "gmail: get_send_as");
        let resp: SendAsAlias = self
            .send_json_settings(
                self.http
                    .get(self.url(&format!("settings/sendAs/{}", seg(send_as_email)))),
            )
            .await?;
        debug!(send_as_email, "gmail: get_send_as ok");
        Ok(resp)
    }

    /// [`Self::send_json`] for settings reads: a 403 caused by a missing
    /// scope becomes [`GmailError::InsufficientScope`], so the caller can ask
    /// for `gmail.settings.basic` and retry.
    async fn send_json_settings<T: serde::de::DeserializeOwned>(
        &self,
        req: reqwest::RequestBuilder,
    ) -> Result<T, GmailError> {
        match self.send_json(quota::SETTINGS, req).await {
            Err(GmailError::Status { status, message })
                if status == reqwest::StatusCode::FORBIDDEN
                    && crate::error::is_insufficient_scope_body(&message) =>
            {
                Err(GmailError::InsufficientScope)
            }
            other => other,
        }
    }

    /// Resolve the HTML signature for a send-as alias.
    ///
    /// When `send_as_email` is `None`, prefers the default alias, then primary, then first listed.
    pub async fn resolve_signature(
        &self,
        send_as_email: Option<&str>,
    ) -> Result<String, GmailError> {
        if let Some(email) = send_as_email {
            let alias = self.get_send_as(email).await?;
            return Ok(alias.signature.unwrap_or_default());
        }

        let list = self.list_send_as().await?;
        let aliases = list.send_as.unwrap_or_default();
        let alias = aliases
            .iter()
            .find(|a| a.is_default.unwrap_or(false))
            .or_else(|| aliases.iter().find(|a| a.is_primary.unwrap_or(false)))
            .or_else(|| aliases.first());

        Ok(alias.and_then(|a| a.signature.clone()).unwrap_or_default())
    }
}

/// Percent-encode one path segment. Ids come from CLI / MCP arguments, i.e.
/// possibly from an agent acting on untrusted content: `abc/../../labels` or
/// `x?y` must not reach a different endpoint.
fn seg(id: &str) -> std::borrow::Cow<'_, str> {
    urlencoding::encode(id)
}

/// Open the store backing the shared rate limiter. A missing or unreadable
/// `void.db` fails open (no limiter).
pub fn open_limiter_store(store_path: &Path) -> Option<std::sync::Arc<Database>> {
    let path = store_path.join("void.db");
    if !path.exists() {
        return None;
    }
    match Database::open(&path) {
        Ok(db) => Some(std::sync::Arc::new(db)),
        Err(e) => {
            tracing::warn!(
                error = %e,
                path = %path.display(),
                "gmail: rate limiter unavailable, failing open"
            );
            None
        }
    }
}

/// Request timeout for an upload of `bytes`: the normal 30 s plus one second
/// per 64 KiB (an uplink of about 0.5 Mbit/s), capped at 15 minutes.
fn upload_timeout(base: Duration, bytes: usize) -> Duration {
    let extra = Duration::from_secs((bytes / (64 * 1024)) as u64);
    (base + extra).min(Duration::from_secs(15 * 60))
}

/// Turn a non-2xx response into [`GmailError::Status`] carrying Google's reason.
pub(crate) async fn ensure_success(
    resp: reqwest::Response,
) -> Result<reqwest::Response, GmailError> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body = resp.text().await.unwrap_or_default();
    // Keep the raw body when it names a scope problem: the message alone
    // ("Request had insufficient authentication scopes.") is enough for
    // `is_insufficient_scope_body`, but the reason token is more reliable.
    let message = if crate::error::is_insufficient_scope_body(&body) {
        body
    } else {
        crate::error::google_status_message(status, &body)
    };
    Err(GmailError::Status { status, message })
}
