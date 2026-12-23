use std::path::Path;

use std::time::Duration;

use reqwest::multipart::{Form, Part};
use reqwest::Client;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use void_core::http::{self, HttpError, RetryPolicy};

use super::types::{
    AccountResponse, ListResponse, SendMessageResponse, UnipileChat, UnipileChatAttendee,
    UnipileInvitation, UnipileMessage, UnipileUserProfile,
};
use crate::error::LinkedInError;

/// Normalize a Unipile DSN (base URL) to `https://{host}/api/v1`.
pub fn normalize_api_base(dsn: &str) -> String {
    let mut trimmed = dsn.trim().trim_end_matches('/').to_string();
    if !trimmed.contains("://") {
        trimmed = format!("https://{trimmed}");
    }
    if trimmed.ends_with("/api/v1") {
        trimmed
    } else {
        format!("{trimmed}/api/v1")
    }
}

/// Whole-request limit for an attachment download (larger than the default).
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub struct UnipileClient {
    pub(in crate::api) base_url: String,
    pub(in crate::api) api_key: String,
    pub(in crate::api) http: Client,
    retry: RetryPolicy,
    cancel: CancellationToken,
}

impl UnipileClient {
    pub fn new(dsn: &str, api_key: &str) -> Self {
        Self::with_api_base(&normalize_api_base(dsn), api_key)
    }

    /// Build a client against an explicit API base (for tests and wiremock).
    /// `base_url` must include `/api/v1`, e.g. `http://127.0.0.1:PORT/api/v1`.
    ///
    /// The client has a connect and a request timeout; GETs retry transient
    /// failures, sends go out once (`void_core::http`).
    pub fn with_api_base(base_url: &str, api_key: &str) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
            http: http::client_builder()
                .build()
                .expect("HTTP client (TLS backend) initialises"),
            retry: RetryPolicy::default(),
            cancel: CancellationToken::new(),
        }
    }

    /// Replace the retry policy (tests use a fast one).
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Send through `void_core::http` (retries only for idempotent methods).
    pub(in crate::api) async fn send(
        &self,
        req: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, LinkedInError> {
        http::send_with_retry(req, &self.retry, &self.cancel)
            .await
            .map_err(|e| LinkedInError::Connection(e.to_string()))
    }

    /// Send what others will see, once. [`LinkedInError::Connection`]: Unipile
    /// was not reached; [`LinkedInError::Unconfirmed`]: it may have been.
    pub(in crate::api) async fn send_once(
        &self,
        req: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, LinkedInError> {
        http::send_with_retry(req, &self.retry, &self.cancel)
            .await
            .map_err(|e| match &e {
                HttpError::Transport(t) if t.is_connect() || t.is_builder() => {
                    LinkedInError::Connection(e.to_string())
                }
                _ => LinkedInError::Unconfirmed(e.to_string()),
            })
    }

    /// `Ok(resp)` for a 2xx; `401` as [`LinkedInError::Auth`]; anything else
    /// as `make(status-and-truncated-body)`.
    async fn checked(
        resp: reqwest::Response,
        make: impl FnOnce(String) -> LinkedInError,
    ) -> Result<reqwest::Response, LinkedInError> {
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err(LinkedInError::Auth(
                "Invalid Unipile API key (401 Unauthorized)".into(),
            ));
        }
        match http::ensure_success(resp).await {
            Ok(resp) => Ok(resp),
            Err(HttpError::Status { status, body }) => Err(make(format!("({status}): {body}"))),
            Err(e) => Err(LinkedInError::Connection(e.to_string())),
        }
    }

    pub(in crate::api) fn url(&self, path: &str) -> String {
        format!(
            "{}/{}",
            self.base_url.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }

    pub(in crate::api) async fn get_json(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<Value, LinkedInError> {
        let mut req = self
            .http
            .get(self.url(path))
            .header("X-API-KEY", &self.api_key)
            .header("accept", "application/json");

        for (key, value) in query {
            req = req.query(&[(key, value)]);
        }

        let resp = self.send(req).await?;
        let resp = Self::checked(resp, |detail| {
            LinkedInError::Connection(format!("GET {path} failed {detail}"))
        })
        .await?;

        resp.json()
            .await
            .map_err(|e| LinkedInError::Decode(e.to_string()))
    }

    pub async fn get_user_profile(
        &self,
        account_id: &str,
        provider_id: &str,
    ) -> Result<UnipileUserProfile, LinkedInError> {
        let value = self
            .get_json(
                &format!("users/{}", urlencoding::encode(provider_id)),
                &[("account_id", account_id.to_string())],
            )
            .await?;
        serde_json::from_value(value).map_err(|e| LinkedInError::Decode(e.to_string()))
    }

    pub async fn get_chat_attendee(
        &self,
        attendee_id: &str,
    ) -> Result<UnipileChatAttendee, LinkedInError> {
        let value = self
            .get_json(&format!("chat_attendees/{attendee_id}"), &[])
            .await?;
        serde_json::from_value(value).map_err(|e| LinkedInError::Decode(e.to_string()))
    }

    /// Who is in a chat, one page.
    pub async fn list_chat_attendees(
        &self,
        chat_id: &str,
        cursor: Option<&str>,
    ) -> Result<ListResponse<UnipileChatAttendee>, LinkedInError> {
        let mut query = vec![("limit", "250".to_string())];
        query.extend(cursor.map(|c| ("cursor", c.to_string())));
        let path = format!("chats/{}/attendees", urlencoding::encode(chat_id));
        let value = self.get_json(&path, &query).await?;
        serde_json::from_value(value).map_err(|e| LinkedInError::Decode(e.to_string()))
    }

    pub async fn get_account(&self, account_id: &str) -> Result<AccountResponse, LinkedInError> {
        let value = self
            .get_json(&format!("accounts/{account_id}"), &[])
            .await?;
        serde_json::from_value(value).map_err(|e| LinkedInError::Decode(e.to_string()))
    }

    pub async fn list_chats(
        &self,
        account_id: &str,
        cursor: Option<&str>,
        after: Option<&str>,
        limit: u32,
    ) -> Result<ListResponse<UnipileChat>, LinkedInError> {
        let mut query = vec![
            ("account_id", account_id.to_string()),
            ("account_type", "LINKEDIN".to_string()),
            ("limit", limit.to_string()),
        ];
        if let Some(c) = cursor {
            query.push(("cursor", c.to_string()));
        }
        if let Some(a) = after {
            query.push(("after", a.to_string()));
        }

        let value = self.get_json("chats", &query).await?;
        serde_json::from_value(value).map_err(|e| LinkedInError::Decode(e.to_string()))
    }

    pub async fn list_chat_messages(
        &self,
        chat_id: &str,
        cursor: Option<&str>,
        after: Option<&str>,
        limit: u32,
    ) -> Result<ListResponse<UnipileMessage>, LinkedInError> {
        let mut query = vec![("limit", limit.to_string())];
        if let Some(c) = cursor {
            query.push(("cursor", c.to_string()));
        }
        if let Some(a) = after {
            query.push(("after", a.to_string()));
        }

        let value = self
            .get_json(&format!("chats/{chat_id}/messages"), &query)
            .await?;
        serde_json::from_value(value).map_err(|e| LinkedInError::Decode(e.to_string()))
    }

    /// One page of the invitations to connect that were received and wait for
    /// an answer.
    pub async fn list_received_invitations(
        &self,
        account_id: &str,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<ListResponse<UnipileInvitation>, LinkedInError> {
        let mut query = vec![
            ("account_id", account_id.to_string()),
            ("limit", limit.to_string()),
        ];
        if let Some(c) = cursor {
            query.push(("cursor", c.to_string()));
        }
        let value = self.get_json("users/invite/received", &query).await?;
        // Taken for an empty list, it would end every invitation.
        if !value["items"].is_array() {
            return Err(LinkedInError::Decode("no `items` in the list".into()));
        }
        serde_json::from_value(value).map_err(|e| LinkedInError::Decode(e.to_string()))
    }

    /// Accept or decline a received invitation, once.
    pub async fn answer_invitation(
        &self,
        account_id: &str,
        id: &str,
        secret: &str,
        accept: bool,
    ) -> Result<(), LinkedInError> {
        let path = format!("users/invite/received/{}", urlencoding::encode(id));
        let request = self.http.post(self.url(&path)).json(&serde_json::json!({
            "provider": "LINKEDIN",
            "account_id": account_id,
            "shared_secret": secret,
            "action": if accept { "accept" } else { "decline" },
        }));
        self.change(request).await
    }

    pub async fn get_chat(&self, chat_id: &str) -> Result<UnipileChat, LinkedInError> {
        let path = format!("chats/{}", urlencoding::encode(chat_id));
        let value = self.get_json(&path, &[]).await?;
        serde_json::from_value(value).map_err(|e| LinkedInError::Decode(e.to_string()))
    }

    /// Mark a chat as read, all of it.
    /// <https://developer.unipile.com/reference/chatscontroller_patchchat>
    pub async fn mark_read(&self, chat_id: &str) -> Result<(), LinkedInError> {
        let url = self.url(&format!("chats/{}", urlencoding::encode(chat_id)));
        let action = serde_json::json!({"action": "setReadStatus", "value": true});
        self.change(self.http.patch(url).json(&action)).await
    }

    /// Add the user's reaction to a message, or remove it.
    /// <https://developer.unipile.com/reference/messagescontroller_addreaction>
    /// and `messagescontroller_removereaction`.
    pub async fn set_reaction(
        &self,
        message_id: &str,
        emoji: &str,
        added: bool,
    ) -> Result<(), LinkedInError> {
        let url = self.url(&format!(
            "messages/{}/reaction",
            urlencoding::encode(message_id)
        ));
        let request = if added {
            self.http.post(url)
        } else {
            self.http.delete(url)
        };
        self.change(request.json(&serde_json::json!({"reaction": emoji})))
            .await
    }

    /// Make a change that can be asked for again later.
    async fn change(&self, request: reqwest::RequestBuilder) -> Result<(), LinkedInError> {
        let request = request
            .header("X-API-KEY", &self.api_key)
            .header("accept", "application/json");
        let resp = self
            .send(request)
            .await
            .map_err(|e| LinkedInError::Unconfirmed(e.to_string()))?;
        if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(LinkedInError::Throttled);
        }
        let uncertain = resp.status().is_server_error();
        Self::checked(resp, |detail| {
            if uncertain {
                LinkedInError::Unconfirmed(detail)
            } else {
                LinkedInError::Rejected(detail)
            }
        })
        .await?;
        Ok(())
    }

    /// `quoted`: Unipile's id of the message it answers. See
    /// <https://developer.unipile.com/reference/chatscontroller_sendmessageinchat>.
    pub async fn send_message_in_chat(
        &self,
        chat_id: &str,
        text: &str,
        file_path: Option<&Path>,
        quoted: Option<&str>,
    ) -> Result<String, LinkedInError> {
        let mut form = Form::new().text("text", text.to_string());
        if let Some(id) = quoted {
            form = form.text("quote_id", id.to_string());
        }
        if let Some(path) = file_path {
            let bytes = std::fs::read(path)
                .map_err(|e| LinkedInError::Media(format!("read file {}: {e}", path.display())))?;
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("attachment");
            let part = Part::bytes(bytes)
                .file_name(file_name.to_string())
                .mime_str("application/octet-stream")
                .map_err(|e| LinkedInError::Media(e.to_string()))?;
            form = form.part("attachments", part);
        }

        let resp = self
            .send_once(
                self.http
                    .post(self.url(&format!("chats/{chat_id}/messages")))
                    .header("X-API-KEY", &self.api_key)
                    .header("accept", "application/json")
                    .multipart(form),
            )
            .await?;

        Self::parse_send_response(resp, "send message in chat").await
    }

    pub async fn start_new_chat(
        &self,
        account_id: &str,
        attendee_id: &str,
        text: &str,
        file_path: Option<&Path>,
    ) -> Result<String, LinkedInError> {
        let mut form = Form::new()
            .text("account_id", account_id.to_string())
            .text("text", text.to_string())
            .text("attendees_ids", attendee_id.to_string());

        if let Some(path) = file_path {
            let bytes = std::fs::read(path)
                .map_err(|e| LinkedInError::Media(format!("read file {}: {e}", path.display())))?;
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("attachment");
            let part = Part::bytes(bytes)
                .file_name(file_name.to_string())
                .mime_str("application/octet-stream")
                .map_err(|e| LinkedInError::Media(e.to_string()))?;
            form = form.part("attachments", part);
        }

        let resp = self
            .send_once(
                self.http
                    .post(self.url("chats"))
                    .header("X-API-KEY", &self.api_key)
                    .header("accept", "application/json")
                    .multipart(form),
            )
            .await?;

        Self::parse_send_response(resp, "start new chat").await
    }

    pub async fn download_attachment(
        &self,
        message_id: &str,
        attachment_id: &str,
    ) -> Result<Vec<u8>, LinkedInError> {
        let resp = self
            .send(
                self.http
                    .get(self.url(&format!(
                        "messages/{message_id}/attachments/{attachment_id}"
                    )))
                    .header("X-API-KEY", &self.api_key)
                    .timeout(DOWNLOAD_TIMEOUT),
            )
            .await?;
        let resp = Self::checked(resp, |detail| {
            LinkedInError::Media(format!("download attachment failed {detail}"))
        })
        .await?;

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        let bytes = resp
            .bytes()
            .await
            .map_err(|e| LinkedInError::Media(e.to_string()))?;

        if content_type.contains("application/json") {
            let value: Value =
                serde_json::from_slice(&bytes).map_err(|e| LinkedInError::Decode(e.to_string()))?;
            if let Some(b64) = value.get("data").and_then(|v| v.as_str()) {
                use base64::Engine;
                return base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .map_err(|e| LinkedInError::Decode(e.to_string()));
            }
        }

        Ok(bytes.to_vec())
    }

    pub(super) async fn parse_send_response(
        resp: reqwest::Response,
        action: &str,
    ) -> Result<String, LinkedInError> {
        if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(LinkedInError::Throttled);
        }
        let uncertain = resp.status().is_server_error();
        let resp = Self::checked(resp, |detail| {
            let detail = format!("{action} failed {detail}");
            if uncertain {
                LinkedInError::Unconfirmed(detail)
            } else {
                LinkedInError::Rejected(detail)
            }
        })
        .await?;

        let value: Value = resp
            .json()
            .await
            .map_err(|e| LinkedInError::Decode(e.to_string()))?;

        if let Some(id) = value.get("id").and_then(|v| v.as_str()) {
            return Ok(id.to_string());
        }
        if let Some(id) = value.get("message_id").and_then(|v| v.as_str()) {
            return Ok(id.to_string());
        }

        let parsed: SendMessageResponse = serde_json::from_value(value.clone())
            .map_err(|e| LinkedInError::Decode(e.to_string()))?;
        parsed
            .id
            .ok_or_else(|| LinkedInError::Decode(format!("no message id in response: {value}")))
    }
}
