use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// Minimum wall-clock gap treated as a hibernation (same rationale as Slack:
/// `SystemTime` survives macOS sleep where the monotonic clock pauses).
const MIN_IDLE_THRESHOLD: Duration = Duration::from_secs(3 * 60);

/// Gap between two ticks that means the machine slept: three poll periods,
/// and never less than [`MIN_IDLE_THRESHOLD`]. A fixed 3 minutes made every
/// tick of a 5-minute poll look like a wake-up and run a full INBOX refresh.
fn idle_threshold(poll: Duration) -> Duration {
    (poll * 3).max(MIN_IDLE_THRESHOLD)
}
/// Full INBOX reconciliation cadence. Incremental history can miss label
/// changes (filtered history, dropped fetches), so local archive state is
/// re-aligned with Gmail on this interval.
const FULL_REFRESH_INTERVAL: Duration = Duration::from_secs(60 * 60);

use void_core::connector::{Connector, ForwardOptions};
use void_core::db::Database;
use void_core::models::*;
use void_core::read_state::ReadRequest;
use void_core::scheduled::{common_failure, not_sent, unmarked, Outgoing, SendFailure};

use crate::api::GmailApiClient;
use crate::auth;
use crate::error::GmailError;
use crate::CONNECTOR_ID;

use super::compose::{
    apply_signature_to_forward, attachments_of, build_forward_body, compose_rfc2822_ex,
    compose_rfc2822_with_attachments, ComposeRecipients, ComposeSignature,
};
use super::sync::Refresh;
use super::GmailConnector;

/// A message to reply to, read once: what is checked before a reply is what
/// the reply is then sent to.
pub struct ReplyTarget {
    original: crate::api::GmailMessage,
    /// The `To` header of the reply.
    to: String,
}

impl ReplyTarget {
    /// The `To` header of the reply.
    pub fn header(&self) -> &str {
        &self.to
    }

    /// Every address the reply goes to.
    pub fn addresses(&self) -> Vec<String> {
        super::compose::split_address_list(&self.to)
            .into_iter()
            .map(|entry| super::compose::mailbox_address(entry).to_string())
            .filter(|address| !address.is_empty())
            .collect()
    }
}

#[async_trait]
impl Connector for GmailConnector {
    fn connector_type(&self) -> ConnectorType {
        ConnectorType::from_static(CONNECTOR_ID)
    }

    fn connection_id(&self) -> &str {
        &self.config_id
    }

    async fn authenticate(&mut self) -> anyhow::Result<()> {
        let creds = auth::load_client_credentials(self.credentials_file.as_deref())?;
        let token_path = self.token_path();

        let cache = auth::authorize_interactive(&creds, Some(&self.setup_scopes())).await?;
        cache.save(&token_path)?;
        self.token.forget();

        let api = GmailApiClient::new(&cache.access_token)
            .with_store_limiter(&self.store_path, &self.config_id);
        let profile = api.get_profile().await?;
        info!(
            email = profile.email_address.as_deref().unwrap_or("?"),
            "Gmail authenticated"
        );
        eprintln!(
            "Authenticated as {}",
            profile.email_address.unwrap_or_else(|| "?".into())
        );
        Ok(())
    }

    async fn start_sync(&self, db: Arc<Database>, cancel: CancellationToken) -> anyhow::Result<()> {
        // The optional IMAP IDLE trigger runs beside the poll loop and wakes
        // it through `push_state`; both stop on `cancel`.
        let push = async {
            if let Some(settings) = &self.push {
                self.run_push(settings, &db, &cancel).await;
            }
        };
        // A first sync of a large inbox takes minutes: do not wait for it.
        let poll = cancel.run_until_cancelled(self.poll_loop(&db, &cancel));
        let (_, result) = tokio::join!(push, poll);
        result.unwrap_or(Ok(()))
    }

    async fn health_check(&self) -> anyhow::Result<HealthStatus> {
        match self.get_client().await {
            Ok(api) => match api.get_profile().await {
                Ok(profile) => Ok(HealthStatus {
                    connection_id: self.config_id.clone(),
                    connector_type: ConnectorType::from_static(CONNECTOR_ID),
                    ok: true,
                    message: format!(
                        "Authenticated as {}",
                        profile.email_address.unwrap_or_else(|| "?".into())
                    ),
                    last_sync: None,
                    message_count: None,
                    warning: api.permission_warning().await,
                }),
                Err(e) => {
                    warn!(connection_id = %self.config_id, error = %e, "Gmail health check API error");
                    Ok(HealthStatus {
                        connection_id: self.config_id.clone(),
                        connector_type: ConnectorType::from_static(CONNECTOR_ID),
                        ok: false,
                        message: format!("API error: {e}"),
                        last_sync: None,
                        message_count: None,
                        warning: None,
                    })
                }
            },
            Err(e) => {
                warn!(connection_id = %self.config_id, error = %e, "Gmail health check auth error");
                Ok(HealthStatus {
                    connection_id: self.config_id.clone(),
                    connector_type: ConnectorType::from_static(CONNECTOR_ID),
                    ok: false,
                    message: format!("Auth error: {e}"),
                    last_sync: None,
                    message_count: None,
                    warning: None,
                })
            }
        }
    }

    async fn send_message(&self, to: &str, content: MessageContent) -> anyhow::Result<String> {
        let signature =
            ComposeSignature::from_flags(content.append_signature(), content.signature_from());

        let compose = async {
            anyhow::Ok(match &content {
                MessageContent::Text { body, subject, .. } => {
                    let subject = subject.as_deref().unwrap_or("(no subject)");
                    let body =
                        super::api_methods::maybe_append_signature(self, body, signature).await?;
                    info!(recipient = %to, subject = %subject, "sending Gmail message");
                    compose_rfc2822_ex(
                        ComposeRecipients {
                            to,
                            cc: content.cc(),
                            bcc: content.bcc(),
                        },
                        subject,
                        &body,
                        None,
                        None,
                        None,
                    )?
                }
                MessageContent::File {
                    path,
                    caption,
                    subject,
                    ..
                } => {
                    let subject = subject
                        .as_deref()
                        .or_else(|| path.file_name().and_then(|n| n.to_str()))
                        .unwrap_or("(attachment)");
                    let body = caption.clone().unwrap_or_default();
                    let body =
                        super::api_methods::maybe_append_signature(self, &body, signature).await?;
                    info!(recipient = %to, subject = %subject, "sending Gmail message with attachment");
                    compose_rfc2822_with_attachments(
                        ComposeRecipients {
                            to,
                            cc: content.cc(),
                            bcc: content.bcc(),
                        },
                        subject,
                        &body,
                        &attachments_of(&content)?,
                        None,
                        None,
                    )?
                }
            })
        };
        let raw = compose.await.map_err(not_sent)?;

        let encoded = URL_SAFE_NO_PAD.encode(raw.as_bytes());
        let api = self.get_client().await.map_err(not_sent)?;
        let resp = api.send_message(&encoded).await?;
        let message_id = sent_message_id(resp)?;
        debug!(message_id = %message_id, "Gmail message sent");
        Ok(message_id)
    }

    async fn fetch_thread(
        &self,
        db: &Database,
        message: &Message,
    ) -> anyhow::Result<void_core::connector::FetchedThread> {
        self.read_thread(db, message).await
    }

    async fn mark_read(&self, request: &ReadRequest) -> anyhow::Result<Option<String>> {
        self.change_unread(request, false).await?;
        Ok(None)
    }

    async fn mark_unread(&self, request: &ReadRequest) -> anyhow::Result<Option<String>> {
        self.change_unread(request, true).await?;
        Ok(None)
    }

    async fn archive(
        &self,
        external_id: &str,
        conversation_external_id: &str,
    ) -> anyhow::Result<()> {
        self.archive_batch(&[external_id], conversation_external_id)
            .await
    }

    async fn archive_batch(
        &self,
        external_ids: &[&str],
        conversation_external_id: &str,
    ) -> anyhow::Result<()> {
        if external_ids.is_empty() {
            return Ok(());
        }
        info!(
            count = external_ids.len(),
            thread_id = %conversation_external_id,
            "archiving Gmail messages"
        );
        let api = self.get_client().await?;
        let ids = self
            .thread_archive_ids(&api, external_ids, conversation_external_id)
            .await;
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        // batchModify caps each request at 1000 ids.
        for chunk in ids.chunks(1000) {
            api.batch_modify_messages(chunk, &[], &["INBOX"]).await?;
        }
        Ok(())
    }

    async fn unarchive(
        &self,
        _external_id: &str,
        conversation_external_id: &str,
    ) -> anyhow::Result<()> {
        info!(thread_id = %conversation_external_id, "moving Gmail thread back to inbox");
        let api = self.get_client().await?;
        super::api_methods::move_thread_to_inbox(&api, conversation_external_id).await
    }

    async fn reply(
        &self,
        message_id: &str,
        content: MessageContent,
        _in_thread: bool,
    ) -> anyhow::Result<String> {
        let target = self.reply_target(message_id).await?;
        self.reply_to(&target, content).await
    }

    async fn send_scheduled(&self, message: Outgoing<'_>) -> anyhow::Result<String> {
        let Some(reply) = message.reply else {
            return self.send_message(message.target, message.content).await;
        };
        let read = self.read_reply_target(message.target, reply.address);
        let target = read.await.map_err(not_sent)?;
        self.reply_to(&target, message.content).await
    }

    fn send_failure(&self, error: &anyhow::Error) -> SendFailure {
        failure(error)
    }

    async fn forward(
        &self,
        external_id: &str,
        _conversation_external_id: &str,
        to: &str,
        options: ForwardOptions<'_>,
    ) -> anyhow::Result<String> {
        info!(message_id = %external_id, to = %to, "forwarding Gmail message");

        let api = self.get_client().await?;
        let orig = api.get_message(external_id).await?;

        let orig_from = orig.get_header("From").unwrap_or_else(|| "unknown".into());
        let orig_to = orig.get_header("To").unwrap_or_default();
        let orig_date = orig.get_header("Date").unwrap_or_default();
        let orig_subject = orig
            .get_header("Subject")
            .unwrap_or_else(|| "(no subject)".into());

        let subject = if has_prefix_ci(&orig_subject, &["Fwd:", "Fw:"]) {
            orig_subject.clone()
        } else {
            format!("Fwd: {orig_subject}")
        };

        let html_body = super::api_methods::resolve_body_part(
            &api,
            external_id,
            orig.html_body(),
            orig.html_body_attachment_id(),
            orig.body_charset("text/html").as_deref(),
        )
        .await
        .map_err(|e| anyhow::anyhow!("failed to fetch message body attachment: {e}"))?;
        let text_body = super::api_methods::resolve_body_part(
            &api,
            external_id,
            orig.text_body(),
            orig.text_body_attachment_id(),
            orig.body_charset("text/plain").as_deref(),
        )
        .await
        .map_err(|e| anyhow::anyhow!("failed to fetch message body attachment: {e}"))?;

        let (mut body, mut is_html) = build_forward_body(
            options.comment,
            &orig_from,
            &orig_date,
            &orig_subject,
            &orig_to,
            html_body.as_deref(),
            text_body.as_deref(),
        );

        let signature =
            ComposeSignature::from_flags(options.append_signature, options.signature_from);
        if let Some(sig_html) = super::api_methods::resolve_signature_html(self, signature).await? {
            (body, is_html) = apply_signature_to_forward(&body, is_html, &sig_html);
        }

        // A forward carries the original's attachments, as Gmail's own does.
        let attachments = super::api_methods::download_attachments(&api, &orig).await?;
        if !attachments.is_empty() {
            info!(count = attachments.len(), "forwarding Gmail attachments");
        }
        let raw = super::compose::compose_with_attachments_ex(
            ComposeRecipients {
                to,
                cc: options.cc,
                bcc: options.bcc,
            },
            &subject,
            &body,
            &attachments,
            None,
            None,
            Some(is_html),
        )?;
        let encoded = URL_SAFE_NO_PAD.encode(raw.as_bytes());

        // Fresh client in case signature resolve triggered settings-scope re-auth.
        let api = self.get_client().await?;
        let resp = api.send_message(&encoded).await?;
        let fwd_id = sent_message_id(resp)?;
        debug!(fwd_id = %fwd_id, "Gmail message forwarded");
        Ok(fwd_id)
    }
}

impl GmailConnector {
    /// Read the message to reply to, and who the reply goes to: see
    /// [`ReplyTarget`]. An error when that cannot be told.
    pub async fn reply_target(&self, message_id: &str) -> anyhow::Result<ReplyTarget> {
        self.read_reply_target(message_id, None).await
    }

    /// With `address`, the reply goes there whatever the message says now.
    async fn read_reply_target(
        &self,
        message_id: &str,
        address: Option<&str>,
    ) -> anyhow::Result<ReplyTarget> {
        let api = self.get_client().await?;
        let original = api.get_message(message_id).await?;
        let to = match address {
            Some(address) => address.to_string(),
            None => super::api_methods::reply_recipient(&original),
        };
        let target = ReplyTarget { original, to };
        if target.addresses().is_empty() {
            anyhow::bail!("Gmail message {message_id} has no address to reply to");
        }
        Ok(target)
    }

    /// Send a reply to `target`, and to nobody else but the Cc and Bcc of
    /// `content`.
    pub async fn reply_to(
        &self,
        target: &ReplyTarget,
        content: MessageContent,
    ) -> anyhow::Result<String> {
        info!(message_id = ?target.original.id, "sending Gmail reply");
        let orig = &target.original;
        let signature =
            ComposeSignature::from_flags(content.append_signature(), content.signature_from());
        let subj = orig
            .get_header("Subject")
            .unwrap_or_else(|| "(no subject)".into());
        let subject = if has_prefix_ci(&subj, &["Re:"]) {
            subj
        } else {
            format!("Re: {subj}")
        };
        // Thread id + RFC 5322 `In-Reply-To` / `References` (the original's
        // chain followed by its Message-ID), as drafts already do.
        let reply_ctx = super::api_methods::ReplyContext::replying_to(orig);
        let in_reply_to = reply_ctx.in_reply_to.clone();
        let references = reply_ctx.references.as_deref();

        let compose = async {
            anyhow::Ok(match &content {
                MessageContent::Text { body, .. } => {
                    let body =
                        super::api_methods::maybe_append_signature(self, body, signature).await?;
                    compose_rfc2822_ex(
                        ComposeRecipients {
                            to: &target.to,
                            cc: content.cc(),
                            bcc: content.bcc(),
                        },
                        &subject,
                        &body,
                        in_reply_to.as_deref(),
                        references,
                        None,
                    )?
                }
                MessageContent::File { caption, .. } => {
                    let body = caption.clone().unwrap_or_default();
                    let body =
                        super::api_methods::maybe_append_signature(self, &body, signature).await?;
                    compose_rfc2822_with_attachments(
                        ComposeRecipients {
                            to: &target.to,
                            cc: content.cc(),
                            bcc: content.bcc(),
                        },
                        &subject,
                        &body,
                        &attachments_of(&content)?,
                        in_reply_to.as_deref(),
                        references,
                    )?
                }
            })
        };
        let raw = compose.await.map_err(not_sent)?;

        let encoded = URL_SAFE_NO_PAD.encode(raw.as_bytes());
        // After the signature, which can trigger a settings-scope re-auth.
        let api = self.get_client().await.map_err(not_sent)?;
        let resp = api
            .send_message_in_thread(&encoded, reply_ctx.thread_id.as_deref())
            .await?;
        let reply_id = sent_message_id(resp)?;
        debug!(reply_id = %reply_id, "Gmail reply sent");
        Ok(reply_id)
    }
}

impl GmailConnector {
    /// The poll loop: first sync (retried until it works), then history
    /// syncs every poll period, on every push notification, and a full INBOX
    /// refresh hourly or after the machine slept.
    async fn poll_loop(&self, db: &Database, cancel: &CancellationToken) -> anyhow::Result<()> {
        // The first sync needs the network (token, profile, INBOX listing).
        // A daemon started offline (train, captive portal) must not fail the
        // connector: the bootstrap is retried on every tick until it works.
        let mut refresh = Refresh::done();
        let started = chrono::Utc::now().timestamp();
        let mut bootstrapped = match self.initial_sync(db).await {
            Ok(due) => {
                refresh.due = due;
                if !due {
                    void_core::sync::caught_up(db, &self.config_id, started);
                }
                true
            }
            Err(e) => {
                self.note_refusal(&e);
                warn!(connection_id = %self.config_id, "Gmail initial sync failed, will retry: {e}");
                false
            }
        };

        let poll = Duration::from_secs(self.poll_interval_secs);
        // While IMAP IDLE is connected the API poll is only a safety net.
        let push_poll = self.push.as_ref().map(|p| p.fallback_poll.max(poll));
        // Length of the wait that ends at the next wake-up.
        let mut period = poll;
        let mut next = tokio::time::Instant::now();
        let mut active_until: Option<tokio::time::Instant> = None;
        // End of the previous wake-up (wall clock: survives a machine sleep).
        let mut last_wake = SystemTime::now();
        let mut last_sync = tokio::time::Instant::now();
        loop {
            let pushed = tokio::select! {
                _ = cancel.cancelled() => {
                    info!(connection_id = %self.config_id, "Gmail sync cancelled");
                    break;
                }
                _ = tokio::time::sleep_until(next) => false,
                _ = self.push_state.wake.notified() => true,
            };
            let elapsed = last_wake.elapsed().unwrap_or_default();
            if !bootstrapped {
                match self.initial_sync(db).await {
                    Ok(due) => {
                        info!(connection_id = %self.config_id, "Gmail initial sync succeeded after retry");
                        bootstrapped = true;
                        refresh = Refresh::done();
                        refresh.due = due;
                    }
                    Err(e) => {
                        self.note_refusal(&e);
                        warn!(connection_id = %self.config_id, "Gmail initial sync failed, will retry: {e}");
                        last_wake = SystemTime::now();
                        period = poll;
                        next = tokio::time::Instant::now() + poll;
                        continue;
                    }
                }
            } else if elapsed > idle_threshold(period) {
                warn!(
                    connection_id = %self.config_id,
                    idle_secs = elapsed.as_secs(),
                    "Gmail sync was idle, refreshing inbox"
                );
                void_core::status!(
                    "[gmail:{}] sync idle for {}s, refreshing inbox",
                    self.config_id,
                    elapsed.as_secs(),
                );
                refresh.due = true;
            } else if !pushed
                && !refresh.due
                && self.push_state.is_healthy()
                && push_poll.is_some_and(|p| last_sync.elapsed() < p)
            {
                // IDLE is connected and the safety-net poll is not due:
                // nothing to ask the API (this wake-up costs no request).
                last_wake = SystemTime::now();
                period = poll;
                next = tokio::time::Instant::now() + poll;
                continue;
            } else if refresh.last.elapsed().unwrap_or_default() > FULL_REFRESH_INTERVAL {
                debug!(connection_id = %self.config_id, "periodic inbox refresh");
                refresh.due = true;
            }
            if pushed {
                debug!(connection_id = %self.config_id, "Gmail push notification, syncing");
            }
            let arrived = self.sync_then_refresh(db, &mut refresh).await;
            last_wake = SystemTime::now();
            // Measured from the end of the tick: after a long refresh
            // the next poll waits a full period instead of firing at
            // once (no burst of missed ticks).
            let now = tokio::time::Instant::now();
            last_sync = now;
            if arrived > 0 {
                active_until = Some(now + ACTIVE_WINDOW);
            }
            // With push connected, new mail wakes the loop by itself: no
            // faster polling after an arrival.
            period = if self.push_state.is_healthy() {
                poll
            } else {
                poll_period(poll, active_until, now)
            };
            next = now + period;
        }
        Ok(())
    }
}

/// Whether `subject` already starts with one of `prefixes` (`Re:`, `RE:`, …).
fn has_prefix_ci(subject: &str, prefixes: &[&str]) -> bool {
    let subject = subject.trim_start();
    prefixes.iter().any(|p| {
        subject
            .get(..p.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(p))
    })
}

/// The id Gmail gave a sent message. A 2xx answer without one is not a
/// confirmed send: report it instead of printing an empty id.
pub(super) fn sent_message_id(resp: crate::api::GmailMessage) -> anyhow::Result<String> {
    resp.id.filter(|id| !id.is_empty()).ok_or_else(|| {
        anyhow::anyhow!(
            "Gmail answered the send request without a message id; \
             check the Sent folder before retrying"
        )
    })
}

/// Poll period while a conversation is active (mail arrived recently).
const ACTIVE_POLL: Duration = Duration::from_secs(15);
/// How long "recently" lasts after a message arrives.
const ACTIVE_WINDOW: Duration = Duration::from_secs(5 * 60);

/// Wait before the next poll: the configured period, shortened to
/// [`ACTIVE_POLL`] for a few minutes after mail arrived, when a reply is
/// most likely. Never longer than what the user configured.
fn poll_period(
    poll: Duration,
    active_until: Option<tokio::time::Instant>,
    now: tokio::time::Instant,
) -> Duration {
    match active_until {
        Some(until) if until > now => poll.min(ACTIVE_POLL),
        _ => poll,
    }
}

/// What an error of a send proves. Google answers with a 4xx when it refused
/// the message, and may have taken it before a 5xx.
fn failure(error: &anyhow::Error) -> SendFailure {
    let (inner, before) = unmarked(error);
    let later = SendFailure::NotSent { retry_in: None };
    match inner.chain().find_map(|e| e.downcast_ref::<GmailError>()) {
        Some(GmailError::Auth(_)) => later,
        Some(GmailError::Status { status, message }) if status.is_client_error() => {
            let message = message.to_lowercase();
            let limited = message.contains("quota") || message.contains("limit exceeded");
            match status.as_u16() {
                401 | 429 => later,
                408 if !before => SendFailure::Unknown,
                408 => later,
                403 if limited => later,
                _ => SendFailure::Refused,
            }
        }
        _ if before => later,
        _ => common_failure(inner),
    }
}

#[cfg(test)]
mod idle_tests {
    use super::*;

    #[test]
    fn idle_threshold_scales_with_the_poll_period() {
        assert_eq!(idle_threshold(Duration::from_secs(30)), MIN_IDLE_THRESHOLD);
        // A 5-minute poll is not "idle" after one ordinary 5-minute tick.
        assert_eq!(
            idle_threshold(Duration::from_secs(300)),
            Duration::from_secs(900)
        );
        assert!(idle_threshold(Duration::from_secs(300)) > Duration::from_secs(300));
    }

    #[test]
    fn poll_period_speeds_up_while_mail_arrives() {
        let now = tokio::time::Instant::now();
        let poll = Duration::from_secs(60);
        assert_eq!(poll_period(poll, None, now), poll);
        assert_eq!(
            poll_period(poll, Some(now + Duration::from_secs(10)), now),
            ACTIVE_POLL
        );
        assert_eq!(poll_period(poll, Some(now), now), poll);
        // A poll already faster than the active one is kept.
        let fast = Duration::from_secs(5);
        assert_eq!(poll_period(fast, Some(now + ACTIVE_WINDOW), now), fast);
    }
}
