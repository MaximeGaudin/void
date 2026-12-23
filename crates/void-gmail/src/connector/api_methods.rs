use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use tracing::debug;
use tracing::warn;

use crate::api::GmailApiClient;
use crate::auth;
use void_core::db::Database;
use void_core::read_state::ReadRequest;

use super::GmailConnector;

impl GmailConnector {
    pub(crate) async fn get_client(&self) -> anyhow::Result<GmailApiClient> {
        #[cfg(test)]
        if let Some(base_url) = &self.api_base_url {
            return Ok(GmailApiClient::with_base_url("test-token", base_url));
        }
        let cached = self
            .token
            .lock()
            .expect("token mutex")
            .clone()
            .filter(|t| !t.expires_within(60));
        let token = match cached {
            Some(token) => token,
            None => {
                let token = auth::fresh_token(
                    &self.http,
                    &self.store_path,
                    &self.config_id,
                    self.credentials_file.as_deref(),
                )
                .await?;
                *self.token.lock().expect("token mutex") = Some(token.clone());
                token
            }
        };
        let limiter = self
            .limiter_store
            .get_or_init(|| crate::api::open_limiter_store(&self.store_path))
            .clone()
            .map(|db| crate::api::StoreRateLimiter::new(db, self.config_id.clone()));
        let api = GmailApiClient::with_http(self.http.clone(), &token.access_token);
        Ok(match limiter {
            Some(limiter) => api.with_limiter(limiter),
            None => api,
        })
    }

    /// The account's email address: known after a sync, else read once from
    /// the profile. Falls back to the connection id when Gmail cannot say.
    pub(crate) async fn account_email(&self, api: &GmailApiClient) -> String {
        if let Some(email) = self.account.lock().expect("mutex").clone() {
            return email;
        }
        match api.get_profile().await {
            Ok(profile) => {
                if let Some(email) = profile.email_address {
                    self.set_account_email(email.clone());
                    return email;
                }
            }
            Err(e) => warn!(config_id = %self.config_id, "gmail: cannot read account address: {e}"),
        }
        self.config_id.clone()
    }

    /// Connection ids this account's rows can be stored under: its address
    /// (what sync uses once the profile is known) and the connection name.
    async fn account_ids(&self, api: &GmailApiClient) -> Vec<String> {
        let mut ids = vec![self.account_email(api).await];
        if !ids.contains(&self.config_id) {
            ids.push(self.config_id.clone());
        }
        ids
    }

    /// Forget the in-memory access token (after a 401), so the next
    /// [`Self::get_client`] reloads or refreshes it.
    pub(crate) fn invalidate_token(&self) {
        *self.token.lock().expect("token mutex") = None;
    }

    pub async fn search_api(
        &self,
        query: &str,
        max_results: u32,
        live: bool,
    ) -> anyhow::Result<Vec<crate::api::GmailMessage>> {
        let api = self.get_client().await?;
        let db = if live {
            None
        } else {
            super::store::open_store(&self.store_path)?
        };
        let accounts = if db.is_some() {
            self.account_ids(&api).await
        } else {
            Vec::new()
        };
        search_with_api(&api, db.as_ref(), &accounts, query, max_results).await
    }

    pub async fn get_thread(
        &self,
        thread_id: &str,
        live: bool,
    ) -> anyhow::Result<crate::api::GmailThread> {
        let api = self.get_client().await?;
        if !live {
            if let Some(db) = super::store::open_store(&self.store_path)? {
                let accounts = self.account_ids(&api).await;
                if let Some(thread) = super::store::load_stored_thread(&db, thread_id, &accounts) {
                    if let Some(thread) = complete_stored_thread(&api, thread_id, thread).await {
                        return Ok(thread);
                    }
                }
            }
        }
        get_thread_resolving_message_id(&api, thread_id).await
    }

    /// The HTML body of each message of `thread`, in order: `Ok(None)` when it
    /// has none, an error when it has one that cannot be read. `thread` must
    /// come from the API (`get_thread(_, true)`): the store keeps no HTML.
    pub async fn thread_html(
        &self,
        thread: &crate::api::GmailThread,
    ) -> anyhow::Result<Vec<anyhow::Result<Option<String>>>> {
        use futures_util::stream::{self, StreamExt};

        let api = &self.get_client().await?;
        Ok(stream::iter(thread.messages.as_deref().unwrap_or_default())
            .map(|msg| read_html(api, msg))
            .buffered(HTML_FETCH_CONCURRENCY)
            .collect()
            .await)
    }

    /// Messages to un-INBOX so archiving `external_ids` takes their thread out
    /// of the Gmail inbox: the requested ids plus every thread message still
    /// labelled INBOX that is not newer than the newest requested one. Newer
    /// messages (arrived after the caller looked) stay in the inbox.
    ///
    /// Falls back to the requested ids alone when the thread cannot be read.
    pub(crate) async fn thread_archive_ids(
        &self,
        api: &GmailApiClient,
        external_ids: &[&str],
        thread_id: &str,
    ) -> Vec<String> {
        let mut ids: Vec<String> = external_ids.iter().map(|id| id.to_string()).collect();
        let thread = match api.get_thread_minimal(thread_id).await {
            Ok(thread) => thread,
            Err(e) => {
                warn!(
                    thread_id,
                    "gmail: cannot read thread for archive, archiving ids only: {e}"
                );
                return ids;
            }
        };
        let messages = thread.messages.unwrap_or_default();
        let date = |m: &crate::api::GmailMessage| {
            m.internal_date
                .as_deref()
                .and_then(|d| d.parse::<i64>().ok())
        };
        let cutoff = messages
            .iter()
            .filter(|m| m.id.as_deref().is_some_and(|id| external_ids.contains(&id)))
            .filter_map(date)
            .max();
        let Some(cutoff) = cutoff else {
            return ids;
        };
        for m in &messages {
            let Some(id) = m.id.as_deref() else { continue };
            let in_inbox = m
                .label_ids
                .as_ref()
                .is_some_and(|l| l.iter().any(|l| l == "INBOX"));
            if in_inbox && date(m).is_some_and(|d| d <= cutoff) && !ids.iter().any(|i| i == id) {
                ids.push(id.to_string());
            }
        }
        ids
    }

    /// Take the `UNREAD` label off the messages of a thread up to one of them,
    /// or put it on those from that one on. The thread is read first: void may
    /// not have all of it. The user's own messages are not marked unread.
    pub(crate) async fn change_unread(
        &self,
        request: &ReadRequest,
        unread: bool,
    ) -> anyhow::Result<()> {
        let api = self.get_client().await?;
        let thread = api
            .get_thread_minimal(&request.conversation_external_id)
            .await?;
        let messages = thread.messages.unwrap_or_default();
        let ids: Vec<&str> = messages
            .iter()
            .filter_map(|m| {
                let id = m.id.as_deref()?;
                let labels = m.label_ids.as_deref().unwrap_or_default();
                let has = |label: &str| labels.iter().any(|l| l == label);
                let date = m.internal_date.as_deref()?.parse::<i64>().ok()? / 1000;
                let wanted = if unread {
                    date >= request.timestamp && !has("SENT") && !has("DRAFT") && !has("UNREAD")
                } else {
                    date <= request.timestamp && has("UNREAD")
                };
                (wanted || id == request.external_id).then_some(id)
            })
            .collect();
        if ids.is_empty() {
            anyhow::bail!("the message is not in its Gmail thread any more");
        }
        tracing::info!(thread = %request.conversation_external_id, count = ids.len(), unread, "changing the read state of Gmail messages");
        let (add, remove): (&[&str], &[&str]) = if unread {
            (&["UNREAD"], &[])
        } else {
            (&[], &["UNREAD"])
        };
        for chunk in ids.chunks(1000) {
            api.batch_modify_messages(chunk, add, remove).await?;
        }
        Ok(())
    }

    pub async fn get_attachment_data(
        &self,
        message_id: &str,
        attachment_id: &str,
    ) -> anyhow::Result<Vec<u8>> {
        let api = self.get_client().await?;
        let resp = api.get_attachment(message_id, attachment_id).await?;
        Ok(resp.bytes()?)
    }

    pub async fn list_labels(&self) -> anyhow::Result<Vec<crate::api::GmailLabel>> {
        let api = self.get_client().await?;
        let resp = api.list_labels().await?;
        Ok(resp.labels.unwrap_or_default())
    }

    pub async fn modify_thread_labels(
        &self,
        thread_id: &str,
        add: &[&str],
        remove: &[&str],
    ) -> anyhow::Result<()> {
        let api = self.get_client().await?;
        api.modify_thread(thread_id, add, remove).await?;
        Ok(())
    }

    pub async fn batch_modify(
        &self,
        message_ids: &[&str],
        add: &[&str],
        remove: &[&str],
    ) -> anyhow::Result<()> {
        let api = self.get_client().await?;
        api.batch_modify_messages(message_ids, add, remove)
            .await
            .map_err(Into::into)
    }

    /// Draft ids with their message and thread ids, paginated up to `max_results`.
    /// One list call per 500 drafts and nothing else: use this when only ids are
    /// needed (e.g. "which threads already have a draft?").
    pub async fn list_draft_refs(
        &self,
        max_results: u32,
        query: Option<&str>,
    ) -> anyhow::Result<Vec<crate::api::DraftRef>> {
        let api = self.get_client().await?;
        let mut refs = Vec::new();
        let mut page: Option<String> = None;
        while (refs.len() as u32) < max_results {
            let want = (max_results - refs.len() as u32).min(500);
            let resp = api.list_drafts(want, page.as_deref(), query).await?;
            refs.extend(resp.drafts.unwrap_or_default());
            match resp.next_page_token {
                Some(t) if !t.is_empty() => page = Some(t),
                _ => break,
            }
        }
        refs.truncate(max_results as usize);
        Ok(refs)
    }

    /// Drafts with To / Subject / snippet. Details are fetched with
    /// `format=metadata` and [`DRAFT_FETCH_CONCURRENCY`] requests in flight
    /// (was: one `format=full` request at a time, ~100 s for 170 drafts).
    /// Order follows the list call (most recent first). A draft whose details
    /// fail to load is still returned, with ids only.
    pub async fn list_drafts(
        &self,
        max_results: u32,
        query: Option<&str>,
    ) -> anyhow::Result<Vec<crate::api::GmailDraft>> {
        use futures_util::stream::{self, StreamExt};

        let refs = self.list_draft_refs(max_results, query).await?;
        let api = &self.get_client().await?;
        let drafts = stream::iter(refs)
            .map(|r| async move {
                match api.get_draft_metadata(&r.id).await {
                    Ok(d) => d,
                    Err(e) => {
                        warn!(draft_id = %r.id, "failed to fetch draft: {e}");
                        crate::api::GmailDraft::from_ref(r)
                    }
                }
            })
            .buffered(DRAFT_FETCH_CONCURRENCY)
            .collect::<Vec<_>>()
            .await;
        Ok(drafts)
    }

    /// Create a draft, optionally as a reply.
    ///
    /// When `reply_to_message_id` is provided the original message is fetched
    /// once to derive both the Gmail `threadId` (for API association) and the
    /// reply-all recipient list (when `to` is `None`).
    ///
    /// When `signature` is not [`ComposeSignature::None`], the HTML signature for the
    /// chosen send-as (or account default/primary) is fetched and appended to `body`.
    /// Pass `body` without an existing signature — append is not idempotent.
    pub async fn create_draft(
        &self,
        recipients: super::compose::DraftRecipients<'_>,
        subject: &str,
        body: &str,
        reply_to_message_id: Option<&str>,
        files: &[&std::path::Path],
        signature: super::compose::ComposeSignature<'_>,
    ) -> anyhow::Result<crate::api::GmailDraft> {
        let body = maybe_append_signature(self, body, signature).await?;
        let api = self.get_client().await?;
        // Reply-all must leave the account owner out: that needs the account
        // address, not the connection name (often just "gmail").
        let own_email = if reply_to_message_id.is_some() && recipients.to.is_none() {
            self.account_email(&api).await
        } else {
            self.config_id.clone()
        };
        create_draft_with_api(
            &api,
            &own_email,
            recipients,
            subject,
            &body,
            reply_to_message_id,
            files,
        )
        .await
    }

    /// Replace a draft. When `signature` is not [`ComposeSignature::None`], the HTML
    /// signature is appended to `body` (same non-idempotent append as
    /// [`Self::create_draft`] — pass a body without an existing signature).
    ///
    /// See [`update_draft_with_api`] for what is carried over from the
    /// existing draft.
    #[allow(clippy::too_many_arguments)]
    pub async fn update_draft(
        &self,
        draft_id: &str,
        recipients: super::compose::ComposeRecipients<'_>,
        subject: &str,
        body: &str,
        reply_to_message_id: Option<&str>,
        files: &[&std::path::Path],
        signature: super::compose::ComposeSignature<'_>,
    ) -> anyhow::Result<crate::api::GmailDraft> {
        let body = maybe_append_signature(self, body, signature).await?;
        let api = self.get_client().await?;
        update_draft_with_api(
            &api,
            draft_id,
            recipients,
            subject,
            &body,
            reply_to_message_id,
            files,
        )
        .await
    }

    pub async fn delete_draft(&self, draft_id: &str) -> anyhow::Result<()> {
        let api = self.get_client().await?;
        api.delete_draft(draft_id).await.map_err(Into::into)
    }

    /// Re-auth with `gmail.settings.basic` (plus previously granted scopes).
    ///
    /// Only opens a browser when stdin and stderr are TTYs. Otherwise returns a
    /// clear error directing the user to run one interactive `--signature`
    /// command (normal `void setup` re-auth only requests base scopes).
    /// Preserves an existing refresh token if the incremental exchange omits one.
    async fn ensure_settings_scope(&self) -> anyhow::Result<()> {
        use std::io::IsTerminal;

        if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
            anyhow::bail!(
                "Gmail signature requires the gmail.settings.basic OAuth scope. \
                 Run one interactive command with --signature in a terminal \
                 (e.g. `void gmail draft create --subject 'Grant' --body 'x' --signature`) \
                 to grant it, then retry. (`void setup` re-auth does not request this scope.)"
            );
        }

        eprintln!(
            "Gmail signature needs the gmail.settings.basic permission; opening browser to grant it..."
        );
        let token_path = self.token_path();
        let prior_refresh = auth::TokenCache::load(&token_path)
            .ok()
            .and_then(|c| c.refresh_token);
        let creds = auth::load_client_credentials(self.credentials_file.as_deref())?;
        let mut scopes = auth::scopes_with_settings();
        if self.push.is_some() {
            scopes = format!("{scopes} {}", auth::MAIL_SCOPE);
        }
        let mut cache = auth::authorize_interactive(&creds, Some(&scopes)).await?;
        cache.preserve_refresh_token(prior_refresh);
        cache.save(&token_path)?;
        self.invalidate_token();
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Free helpers — pub(super) so tests.rs can reach them directly.
// ---------------------------------------------------------------------------

/// Resolve send-as signature HTML when requested.
///
/// On missing `gmail.settings.basic`, prompts an incremental OAuth grant when
/// interactive and retries once. Other 403s are returned as-is.
pub(crate) async fn resolve_signature_html(
    connector: &GmailConnector,
    signature: super::compose::ComposeSignature<'_>,
) -> anyhow::Result<Option<String>> {
    use super::compose::ComposeSignature;
    if matches!(signature, ComposeSignature::None) {
        return Ok(None);
    }
    let send_as = signature.send_as_email();

    let api = connector.get_client().await?;
    match api.resolve_signature(send_as).await {
        Ok(html) => Ok(Some(html)),
        Err(crate::error::GmailError::InsufficientScope) => {
            connector.ensure_settings_scope().await?;
            let api = connector.get_client().await?;
            let html = api.resolve_signature(send_as).await.map_err(|e| {
                anyhow::anyhow!("failed to fetch Gmail signature after re-auth: {e}")
            })?;
            Ok(Some(html))
        }
        Err(e) => Err(anyhow::anyhow!("failed to fetch Gmail signature: {e}")),
    }
}

pub(crate) async fn maybe_append_signature(
    connector: &GmailConnector,
    body: &str,
    signature: super::compose::ComposeSignature<'_>,
) -> anyhow::Result<String> {
    match resolve_signature_html(connector, signature).await? {
        None => Ok(body.to_string()),
        Some(html) => Ok(super::compose::append_gmail_signature(body, &html)),
    }
}

/// Reply association for an outgoing draft: the Gmail thread plus the RFC
/// 5322 `In-Reply-To` / `References` headers other mail clients thread on.
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct ReplyContext {
    pub thread_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
}

impl ReplyContext {
    /// Headers for a reply to `msg`. Falls back to the Gmail id when the
    /// message has no `Message-ID` header (only seen on mocked messages).
    pub(super) fn replying_to(msg: &crate::api::GmailMessage) -> Self {
        let message_id = msg.get_header("Message-ID").or_else(|| msg.id.clone());
        let references = match (msg.get_header("References"), &message_id) {
            (Some(refs), Some(mid)) => Some(format!("{refs} {mid}")),
            (None, mid) => mid.clone(),
            (refs, None) => refs,
        };
        Self {
            thread_id: msg.thread_id.clone(),
            in_reply_to: message_id,
            references,
        }
    }

    /// What an existing draft already carries, so a rewrite keeps it.
    pub(super) fn of_draft(msg: &crate::api::GmailMessage) -> Self {
        Self {
            thread_id: msg.thread_id.clone(),
            in_reply_to: msg.get_header("In-Reply-To"),
            references: msg.get_header("References"),
        }
    }
}

/// Core draft-creation logic, decoupled from token acquisition so that tests
/// can pass a pre-configured `GmailApiClient` (e.g. pointed at a wiremock server).
/// Parallel detail fetches for `list_drafts`. The client's retry/rate limiter
/// still applies to each request.
pub const DRAFT_FETCH_CONCURRENCY: usize = 8;

pub(super) async fn create_draft_with_api(
    api: &GmailApiClient,
    own_email: &str,
    recipients: super::compose::DraftRecipients<'_>,
    subject: &str,
    body: &str,
    reply_to_message_id: Option<&str>,
    files: &[&std::path::Path],
) -> anyhow::Result<crate::api::GmailDraft> {
    // When replying, fetch the original message once to derive both the
    // thread ID (for Gmail API association) and reply-all recipients (when
    // --to is omitted). A single fetch avoids two round-trips.
    let (reply_all_recipients, reply) = if let Some(msg_id) = reply_to_message_id {
        let msg = api
            .get_message(msg_id)
            .await
            .map_err(|e| anyhow::anyhow!("failed to fetch reply-to message: {e}"))?;

        let derived = if recipients.to.is_none() {
            let r = build_reply_all_recipients(&msg, own_email);
            if r.is_empty() {
                anyhow::bail!(
                    "could not determine recipients from message {msg_id}; provide --to explicitly"
                );
            }
            debug!(to = %r, "auto-derived reply-all recipients");
            Some(r)
        } else {
            None
        };

        (derived, ReplyContext::replying_to(&msg))
    } else {
        (None, ReplyContext::default())
    };

    let to_str: &str = if let Some(t) = recipients.to {
        t
    } else if let Some(ref r) = reply_all_recipients {
        r.as_str()
    } else {
        anyhow::bail!("--to is required when --reply-to is not set");
    };

    let recipients = super::compose::ComposeRecipients {
        to: to_str,
        cc: recipients.cc,
        bcc: recipients.bcc,
    };

    let attachments = load_attachments(files)?;
    let raw = super::compose::compose_rfc2822_with_attachments(
        recipients,
        subject,
        body,
        &attachments,
        reply.in_reply_to.as_deref(),
        reply.references.as_deref(),
    )?;

    let encoded = URL_SAFE_NO_PAD.encode(raw.as_bytes());
    api.create_draft(&encoded, reply.thread_id.as_deref())
        .await
        .map_err(Into::into)
}

/// Core draft-update logic (see [`create_draft_with_api`] for why it is split out).
///
/// Gmail's `drafts.update` replaces the whole message, so anything not resent
/// is lost. The existing draft is fetched first and, unless overridden:
/// - its `threadId`, `In-Reply-To` and `References` are kept, so a reply
///   draft stays in its conversation (`reply_to_message_id` re-targets it);
/// - its attachments are downloaded and re-attached when `files` is empty.
///   Passing `files` replaces them with those files.
pub(super) async fn update_draft_with_api(
    api: &GmailApiClient,
    draft_id: &str,
    recipients: super::compose::ComposeRecipients<'_>,
    subject: &str,
    body: &str,
    reply_to_message_id: Option<&str>,
    files: &[&std::path::Path],
) -> anyhow::Result<crate::api::GmailDraft> {
    let existing = api
        .get_draft(draft_id)
        .await
        .map_err(|e| anyhow::anyhow!("failed to fetch draft {draft_id}: {e}"))?;
    let existing_msg = existing.message.as_ref();

    let reply = match reply_to_message_id {
        Some(msg_id) => {
            let msg = api
                .get_message(msg_id)
                .await
                .map_err(|e| anyhow::anyhow!("failed to fetch reply-to message: {e}"))?;
            ReplyContext::replying_to(&msg)
        }
        None => existing_msg.map(ReplyContext::of_draft).unwrap_or_default(),
    };

    let attachments = if !files.is_empty() {
        load_attachments(files)?
    } else if let Some(msg) = existing_msg {
        download_attachments(api, msg).await?
    } else {
        Vec::new()
    };

    let raw = super::compose::compose_rfc2822_with_attachments(
        recipients,
        subject,
        body,
        &attachments,
        reply.in_reply_to.as_deref(),
        reply.references.as_deref(),
    )?;

    let encoded = URL_SAFE_NO_PAD.encode(raw.as_bytes());
    api.update_draft(draft_id, &encoded, reply.thread_id.as_deref())
        .await
        .map_err(Into::into)
}

/// Read local files to attach, in the order given.
fn load_attachments(
    files: &[&std::path::Path],
) -> anyhow::Result<Vec<super::compose::OutgoingAttachment>> {
    files
        .iter()
        .map(|path| super::compose::OutgoingAttachment::from_path(path, None))
        .collect()
}

/// Fetch every file attachment of `msg` so it can be re-embedded.
pub(super) async fn download_attachments(
    api: &GmailApiClient,
    msg: &crate::api::GmailMessage,
) -> anyhow::Result<Vec<super::compose::OutgoingAttachment>> {
    let files = msg.file_attachments();
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let msg_id = msg
        .id
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("draft message has no id; cannot keep attachments"))?;
    let mut out = Vec::with_capacity(files.len());
    for att in files {
        let resp = api
            .get_attachment(msg_id, &att.attachment_id)
            .await
            .map_err(|e| {
                anyhow::anyhow!("failed to fetch draft attachment {}: {e}", att.filename)
            })?;
        let data = resp
            .bytes()
            .map_err(|e| anyhow::anyhow!("{e} ({})", att.filename))?;
        out.push(super::compose::OutgoingAttachment {
            filename: att.filename,
            mime_type: att
                .mime_type
                .unwrap_or_else(|| "application/octet-stream".into()),
            data,
        });
    }
    Ok(out)
}

/// Where a reply to `msg` goes: its `Reply-To` when set (mailing lists,
/// ticketing systems, "noreply" senders), else its `From`. A reply to a
/// message the user sent themselves (`SENT` label) goes to its recipients.
pub(super) fn reply_recipient(msg: &crate::api::GmailMessage) -> String {
    let is_own = msg
        .label_ids
        .as_ref()
        .is_some_and(|labels| labels.iter().any(|l| l == "SENT"));
    if is_own {
        if let Some(to) = msg.get_header("To").filter(|v| !v.trim().is_empty()) {
            return to;
        }
    }
    msg.get_header("Reply-To")
        .filter(|v| !v.trim().is_empty())
        .or_else(|| msg.get_header("From"))
        .unwrap_or_default()
}

/// Build a reply-all recipient string from From + To + CC headers, excluding `own_email`.
pub(super) fn build_reply_all_recipients(
    msg: &crate::api::GmailMessage,
    own_email: &str,
) -> String {
    let own = own_email.to_lowercase();
    let mut seen: Vec<String> = Vec::new();
    let mut recipients: Vec<String> = Vec::new();

    // The sender's slot honours Reply-To, as a single reply does.
    let sender = msg
        .get_header("Reply-To")
        .filter(|v| !v.trim().is_empty())
        .or_else(|| msg.get_header("From"));
    let headers = [sender, msg.get_header("To"), msg.get_header("Cc")];
    for val in headers.into_iter().flatten() {
        // Quoted display names may contain commas ("Doe, John" <j@x>).
        for raw_addr in super::compose::split_address_list(&val) {
            let raw_addr = raw_addr.trim();
            if raw_addr.is_empty() {
                continue;
            }
            let email = super::compose::parse_email_address(raw_addr).to_lowercase();
            if email == own || seen.contains(&email) {
                continue;
            }
            seen.push(email);
            recipients.push(raw_addr.to_string());
        }
    }

    recipients.join(", ")
}

pub(super) async fn search_with_api(
    api: &GmailApiClient,
    db: Option<&Database>,
    accounts: &[String],
    query: &str,
    max_results: u32,
) -> anyhow::Result<Vec<crate::api::GmailMessage>> {
    let resp = api
        .list_messages(max_results, None, None, Some(query))
        .await?;
    let mut messages = Vec::new();
    if let Some(refs) = resp.messages {
        for r in &refs {
            if let Some(db) = db {
                if let Some(stored) = super::store::load_stored_message(db, &r.id, accounts) {
                    debug!(message_id = %r.id, "gmail: serving message from local store");
                    messages.push(stored);
                    continue;
                }
            }
            match api.get_message(&r.id).await {
                Ok(msg) => messages.push(msg),
                Err(e) => warn!(message_id = %r.id, "failed to fetch: {e}"),
            }
        }
    }
    Ok(messages)
}

/// Serve a thread from the store only when it holds every message Gmail has.
///
/// Sync stores INBOX mail only, so the user's own replies (`SENT`) and mail
/// that never had `INBOX` are missing from the store. One cheap
/// `threads.get?format=minimal` (ids and labels) tells whether the stored
/// copy is complete; it also restores the real labels, which the store does
/// not keep. `None` means "read the thread from the API".
async fn complete_stored_thread(
    api: &GmailApiClient,
    thread_id: &str,
    mut stored: crate::api::GmailThread,
) -> Option<crate::api::GmailThread> {
    let remote = match api.get_thread_minimal(thread_id).await {
        Ok(remote) => remote,
        Err(e) => {
            debug!(
                thread_id,
                "gmail: cannot check stored thread, reading it live: {e}"
            );
            return None;
        }
    };
    let remote_messages = remote.messages.unwrap_or_default();
    let remote_ids: std::collections::HashSet<&str> = remote_messages
        .iter()
        .filter_map(|m| m.id.as_deref())
        .collect();
    let stored_messages = stored.messages.as_mut()?;
    let stored_ids: std::collections::HashSet<&str> = stored_messages
        .iter()
        .filter_map(|m| m.id.as_deref())
        .collect();
    if remote_ids != stored_ids {
        debug!(
            thread_id,
            remote = remote_ids.len(),
            stored = stored_ids.len(),
            "gmail: stored thread is incomplete, reading it live"
        );
        return None;
    }
    for msg in stored_messages.iter_mut() {
        if let Some(remote) = remote_messages.iter().find(|r| r.id == msg.id) {
            msg.label_ids = remote.label_ids.clone();
            msg.stored_from_me = None;
        }
    }
    Some(stored)
}

/// Fetch a thread; when Gmail 404s, treat `thread_id` as a message id (what
/// `inbox` and `search` print), resolve its thread and retry once.
pub(crate) async fn get_thread_resolving_message_id(
    api: &GmailApiClient,
    thread_id: &str,
) -> anyhow::Result<crate::api::GmailThread> {
    match api.get_thread(thread_id).await {
        Err(e) if e.status() == Some(reqwest::StatusCode::NOT_FOUND) => {
            let msg = api.get_message(thread_id).await.map_err(|_| e)?;
            let resolved = msg
                .thread_id
                .filter(|t| t != thread_id)
                .ok_or_else(|| anyhow::anyhow!("gmail thread {thread_id} not found"))?;
            debug!(message_id = thread_id, thread_id = %resolved, "gmail: resolved message id to thread");
            api.get_thread(&resolved).await.map_err(Into::into)
        }
        other => other.map_err(Into::into),
    }
}

/// Parallel fetches of large HTML bodies for `thread_html`.
const HTML_FETCH_CONCURRENCY: usize = 8;

async fn read_html(
    api: &GmailApiClient,
    msg: &crate::api::GmailMessage,
) -> anyhow::Result<Option<String>> {
    use crate::api::HtmlSource;

    let (attachment_id, charset) = match msg.html_source()? {
        None => return Ok(None),
        Some(HtmlSource::Inline(html)) => return Ok(Some(html)),
        Some(HtmlSource::External {
            attachment_id,
            charset,
        }) => (attachment_id, charset),
    };
    let message_id = msg
        .id
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("message has no id; cannot fetch its HTML body"))?;
    let bytes = api
        .get_attachment(message_id, &attachment_id)
        .await
        .and_then(|resp| resp.bytes())
        .map_err(|e| anyhow::anyhow!("failed to fetch the HTML body: {e}"))?;
    Ok(Some(crate::api::decode_text(&bytes, charset.as_deref())))
}

/// Add the `INBOX` label back to a thread (end of a snooze). Labelling the
/// thread, not one message, matches what Gmail does when a snooze ends.
pub(crate) async fn move_thread_to_inbox(
    api: &GmailApiClient,
    thread_id: &str,
) -> anyhow::Result<()> {
    api.modify_thread(thread_id, &["INBOX"], &[]).await?;
    Ok(())
}

/// A body part's text: the inline data when present, else the separately
/// stored part (`messages.attachments.get`), decoded in `charset`.
pub(crate) async fn resolve_body_part(
    api: &GmailApiClient,
    message_id: &str,
    inline: Option<String>,
    attachment_id: Option<String>,
    charset: Option<&str>,
) -> anyhow::Result<Option<String>> {
    if let Some(body) = inline.filter(|s| !s.is_empty()) {
        return Ok(Some(body));
    }
    let Some(attachment_id) = attachment_id else {
        return Ok(None);
    };
    let resp = api
        .get_attachment(message_id, &attachment_id)
        .await
        .map_err(|e| anyhow::anyhow!("failed to fetch message body attachment: {e}"))?;
    let data = resp
        .data
        .ok_or_else(|| anyhow::anyhow!("message body attachment has no data"))?;
    Ok(crate::api::decode_attachment_data(&data, charset))
}
