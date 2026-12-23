//! Beta: LinkedIn connector on LinkedIn's own web API, without Unipile.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use tracing::info;
use void_core::connector::Connector;
use void_core::db::Database;
use void_core::mentions::Member;
use void_core::models::{
    ConnectorType, Conversation, ConversationKind, HealthStatus, Identity, Message, MessageContent,
};
use void_core::poll::{fatal, run_polling, PollHealth, PollOutcome, PollSpec};
use void_core::remote_changes::{drain, unix_now, ApplyChange};
use void_core::scheduled::SendFailure;

use super::changes::FromCookies;
use super::{invitations, native_history, native_invitations, native_posts};
use crate::error::LinkedInError;
use crate::voyager::{
    self, mime_type_of, random_up_to, ApiReport, Category, Me, OutgoingFile, Quote, Recipient,
    VoyagerClient, MAX_UPLOAD_BYTES,
};
use crate::CONNECTOR_ID;

/// The inbox is never polled more often than this, whatever the config says.
pub const MIN_POLL_INTERVAL_SECS: u64 = 15 * 60;

/// `sync_state` key of the warning for the user when LinkedIn changed its API.
/// Kept in the database to reach the clients of a remote store.
pub const API_WARNING_KEY: &str = "linkedin_api_warning";

const OVERLAP_MS: i64 = 5 * 60 * 1000;
pub(super) const HOUR_MS: i64 = 3600 * 1000;
pub(super) const DAY_MS: i64 = 24 * HOUR_MS;

/// `linkedin_backfill_days` by default: the window assumed for what was synced
/// before void kept it.
const DEFAULT_BACKFILL_DAYS: i64 = 15;

/// What a poll reads. The focused inbox every time; the rest changes less and
/// is read less often, to make fewer requests.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Conversations(Category),
    Posts,
    /// Received ones.
    Invitations,
}

struct Schedule {
    part: Part,
    /// Prefix of its `sync_state` keys. The focused inbox has the ones used
    /// before there were others.
    key: &'static str,
    every_ms: i64,
}

const SCHEDULE: [Schedule; 5] = [
    Schedule {
        part: Part::Conversations(Category::Primary),
        key: "linkedin_native",
        every_ms: 0,
    },
    Schedule {
        part: Part::Conversations(Category::Secondary),
        key: "linkedin_native_other",
        every_ms: 2 * HOUR_MS,
    },
    Schedule {
        part: Part::Posts,
        key: "linkedin_native_posts",
        every_ms: 2 * HOUR_MS,
    },
    Schedule {
        part: Part::Invitations,
        key: "linkedin_native_invitations",
        every_ms: invitations::EVERY_MS,
    },
    Schedule {
        part: Part::Conversations(Category::Archived),
        key: "linkedin_native_archived",
        every_ms: DAY_MS,
    },
];

pub struct NativeLinkedInConnector {
    connection_id: String,
    cookies_file: PathBuf,
    poll_interval: Duration,
    backfill_days: u64,
    health: PollHealth,
}

impl NativeLinkedInConnector {
    pub fn new(
        connection_id: &str,
        cookies_file: &Path,
        poll_interval_secs: u64,
        backfill_days: u64,
    ) -> Self {
        Self {
            connection_id: connection_id.to_string(),
            cookies_file: cookies_file.to_path_buf(),
            poll_interval: Duration::from_secs(poll_interval_secs.max(MIN_POLL_INTERVAL_SECS)),
            backfill_days,
            health: PollHealth::new(),
        }
    }
}

#[async_trait]
impl Connector for NativeLinkedInConnector {
    fn connector_type(&self) -> ConnectorType {
        ConnectorType::from_static(CONNECTOR_ID)
    }

    fn connection_id(&self) -> &str {
        &self.connection_id
    }

    async fn authenticate(&mut self) -> anyhow::Result<()> {
        let me = VoyagerClient::from_file(&self.cookies_file)?.me().await?;
        eprintln!("  ✓ LinkedIn session of {} (beta)", me.name());
        Ok(())
    }

    async fn start_sync(&self, db: Arc<Database>, cancel: CancellationToken) -> anyhow::Result<()> {
        let client = VoyagerClient::from_file(&self.cookies_file)?;
        self.sync_with(&client, db, cancel).await
    }

    /// Makes no request: `void doctor` must not use up the budget.
    async fn health_check(&self) -> anyhow::Result<HealthStatus> {
        let checked = match VoyagerClient::from_file(&self.cookies_file) {
            Ok(client) => client.check_limits().await,
            Err(e) => Err(e),
        };
        let mut status = void_core::poll::health_status(
            &self.connection_id,
            ConnectorType::from_static(CONNECTOR_ID),
            &self.health,
            "beta; LinkedIn cookies found",
        );
        if let Err(e) = checked {
            status.ok = false;
            status.message = e.to_string();
        }
        let report = ApiReport::load(&self.cookies_file);
        if let Some(warning) = report.warning() {
            status.ok &= !report.is_breaking();
            status.message = format!("{}; {warning}", status.message);
        }
        Ok(status)
    }

    async fn send_message(&self, to: &str, content: MessageContent) -> anyhow::Result<String> {
        let prefix = format!("linkedin_{}_", self.connection_id);
        invitations::refuse_message(&self.connection_id, to)?;
        if super::send::is_post_conversation(to) {
            anyhow::bail!("reply to a comment of the post with `void reply`");
        }
        let recipient = match to.strip_prefix(&prefix) {
            Some(id) => Recipient::Conversation(id),
            None if to.starts_with("2-") => Recipient::Conversation(to),
            None if to.starts_with("ACo") => Recipient::Member(to),
            None => anyhow::bail!(
                "unknown LinkedIn recipient: use a conversation, or a member id (ACo...)"
            ),
        };
        self.send(recipient, &content, None).await
    }

    /// To a comment: a public reply under it. To a message: the text is sent
    /// in the conversation; see `reply_quoting` to show what it answers.
    async fn reply(
        &self,
        message_id: &str,
        content: MessageContent,
        _in_thread: bool,
    ) -> anyhow::Result<String> {
        let (conversation, message) = void_core::models::parse_reply_id(message_id)?;
        invitations::refuse_message(&self.connection_id, &conversation)?;
        if super::send::is_post_conversation(&conversation) {
            return self
                .reply_to_comment(&conversation, &message, &content)
                .await;
        }
        let id = super::send::chat_id_from_conv_external(&self.connection_id, &conversation)?;
        self.send(Recipient::Conversation(&id), &content, None)
            .await
    }

    /// LinkedIn wants the author, date and text of the quoted message.
    async fn reply_quoting(
        &self,
        message_id: &str,
        quoted: &Message,
        content: MessageContent,
    ) -> anyhow::Result<String> {
        let (conversation, _) = void_core::models::parse_reply_id(message_id)?;
        invitations::refuse_message(&self.connection_id, &conversation)?;
        if super::send::is_post_conversation(&conversation) {
            return self.reply(message_id, content, true).await;
        }
        let Some(id) = archivable(&self.connection_id, &conversation) else {
            anyhow::bail!(
                "this conversation was synced through Unipile: void cannot quote its messages"
            );
        };
        let quote = quote(&self.connection_id, quoted)?;
        self.send(Recipient::Conversation(id), &content, Some(quote))
            .await
    }

    fn send_failure(&self, error: &anyhow::Error) -> SendFailure {
        super::send::failure(error)
    }

    fn deferred_reactions(&self, conversation: &str) -> anyhow::Result<Box<dyn ApplyChange>> {
        if archivable(&self.connection_id, conversation).is_none() {
            anyhow::bail!(
                "{}, nor to what was synced through Unipile",
                super::NOT_A_MESSAGE
            );
        }
        Ok(self.changes())
    }

    /// LinkedIn archives whole conversations: one request for all messages.
    fn deferrable(&self, conversation: &str) -> Option<Box<dyn ApplyChange>> {
        archivable(&self.connection_id, conversation)?;
        Some(self.changes())
    }
}

/// The LinkedIn id of a conversation that can be archived there. The comments
/// of a post cannot, nor can conversations synced through Unipile, whose ids
/// are not LinkedIn's: those are archived in void only.
pub(super) fn archivable<'a>(connection_id: &str, conversation: &'a str) -> Option<&'a str> {
    conversation
        .strip_prefix(&format!("linkedin_{connection_id}_"))
        .filter(|id| id.starts_with("2-"))
}

/// `message` as LinkedIn wants it to be quoted.
fn quote(connection_id: &str, message: &Message) -> anyhow::Result<Quote> {
    let prefix = format!("linkedin_{connection_id}_");
    let id = message.external_id.strip_prefix(&prefix);
    // Pages have numbers; `linkedingo` only quotes members.
    let sender = Some(&message.sender).filter(|s| s.bytes().any(|b| !b.is_ascii_digit()));
    let (Some(id), Some(sender)) = (id, sender) else {
        anyhow::bail!("void cannot quote this message: reply without --in-thread");
    };
    // Missing from the messages stored by an older version: to the second.
    let exact = message
        .metadata
        .as_ref()
        .and_then(|m| m["delivered_at"].as_i64());
    Ok(Quote {
        message_id: id.to_string(),
        sender_id: sender.clone(),
        sent_at: exact.unwrap_or(message.timestamp * 1000),
        text: message.body.clone().unwrap_or_default(),
    })
}

impl NativeLinkedInConnector {
    pub(super) async fn sync_with(
        &self,
        client: &VoyagerClient,
        db: Arc<Database>,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        let me = tokio::sync::OnceCell::new();
        let (me, db) = (&me, &db);
        let spec = PollSpec::new(
            format!("linkedin:{}", self.connection_id),
            self.poll_interval,
        )
        .persist_in(Arc::clone(db), self.connection_id.clone());
        run_polling(spec, cancel, self.health.clone(), |ctx| async move {
            let poll = async {
                let me = me
                    .get_or_try_init(|| async {
                        let me = client.me().await?;
                        if let Some(identity) = own_identity(&me) {
                            db.learn_identity(&self.connection_id, CONNECTOR_ID, &identity)?;
                        }
                        anyhow::Ok(me)
                    })
                    .await?;
                Walk {
                    client,
                    db,
                    connection_id: &self.connection_id,
                    me,
                }
                .poll(self.backfill_days)
                .await
            };
            // Requests are spaced by seconds: stop between two of them.
            let result = tokio::select! {
                () = ctx.cancel.cancelled() => return Ok(PollOutcome::Continue),
                result = poll => result,
            };
            // Right after the inbox was read: a conversation with a new message
            // is not archived any more. Nothing is asked without a session.
            let logged_out =
                |e: &anyhow::Error| matches!(e.downcast_ref(), Some(LinkedInError::Auth(_)));
            if !result.as_ref().is_err_and(logged_out) {
                // The client spaces the requests.
                let id = &self.connection_id;
                let drained = drain(db, id, client, Duration::ZERO, &unix_now).await;
                if let Err(e) = drained {
                    tracing::warn!(connection_id = %id, error = %e, "waiting changes not made");
                }
            }
            publish_api_warning(db, &self.connection_id, &client.api_report().await)?;
            // Not at a fixed period, to spread the load.
            let next = self.poll_interval + random_up_to(self.poll_interval / 4);
            match result {
                Ok(()) => Ok(PollOutcome::NextIn(next)),
                Err(e) => match e.downcast_ref::<LinkedInError>() {
                    Some(LinkedInError::Auth(_)) => Err(fatal(e)),
                    // Nothing failed: the walk goes on where it stopped.
                    Some(LinkedInError::Paused { wait, .. }) => {
                        void_core::status!("[linkedin:{}] {e}", self.connection_id);
                        Ok(PollOutcome::NextIn(next.max(*wait)))
                    }
                    _ => Err(e),
                },
            }
        })
        .await
    }

    /// How to archive a conversation or mark it as read, answer an invitation or
    /// react.
    pub fn changes(&self) -> Box<dyn ApplyChange> {
        Box::new(FromCookies(self.cookies_file.clone()))
    }

    async fn send(
        &self,
        recipient: Recipient<'_>,
        content: &MessageContent,
        quote: Option<Quote>,
    ) -> anyhow::Result<String> {
        let file = match content {
            MessageContent::File {
                path, mime_type, ..
            } => Some(read_file(path, mime_type.as_deref())?),
            _ => None,
        };
        let text = content.text();
        if text.trim().is_empty() && file.is_none() {
            anyhow::bail!("the message is empty");
        }
        let client = VoyagerClient::from_file(&self.cookies_file)?;
        Ok(client.send_quoting(recipient, text, file, quote).await?)
    }

    async fn reply_to_comment(
        &self,
        conversation: &str,
        message: &str,
        content: &MessageContent,
    ) -> anyhow::Result<String> {
        if super::send::file_path_for_message_content(content).is_some() {
            anyhow::bail!("a reply to a LinkedIn comment cannot carry a file");
        }
        let text = content.text();
        if text.trim().is_empty() {
            anyhow::bail!("the message is empty");
        }
        let thread = super::send::post_id_from_conv_external(&self.connection_id, conversation)?;
        let comment = super::send::comment_id_from_msg_external(&self.connection_id, message)?;
        // LinkedIn has one level of replies: a reply to a reply goes under
        // the same comment.
        let comment = comment.split('.').next().unwrap_or_default();
        let is_number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let known_post = thread.split_once('-').is_some_and(|(_, id)| is_number(id));
        if !known_post || !is_number(comment) {
            anyhow::bail!("this comment was synced through Unipile: reply on linkedin.com");
        }
        let client = VoyagerClient::from_file(&self.cookies_file)?;
        let id = client.reply_to_comment(&thread, comment, text).await?;
        Ok(id.map_or_else(|| comment.to_string(), |id| format!("{comment}.{id}")))
    }

    /// The content of attachment `index` of a stored message, by its
    /// metadata. A link that expired since is asked for again.
    pub async fn download(
        &self,
        metadata: &serde_json::Value,
        index: usize,
    ) -> anyhow::Result<Vec<u8>> {
        let client = VoyagerClient::from_file(&self.cookies_file)?;
        download_with(&client, metadata, index).await
    }
}

async fn download_with(
    client: &VoyagerClient,
    metadata: &serde_json::Value,
    index: usize,
) -> anyhow::Result<Vec<u8>> {
    let field = |name: &str| metadata[name].as_str().unwrap_or_default();
    let url = metadata["attachments"][index]["url"].as_str();
    let url = url.ok_or_else(|| anyhow::anyhow!("no attachment at index {index}"))?;
    if let Some(bytes) = client.download(url).await? {
        return Ok(bytes);
    }
    let delivered_at = metadata["delivered_at"].as_i64().unwrap_or_default();
    let message = client
        .message(field("conversation_urn"), field("message_id"), delivered_at)
        .await?;
    let fresh = message.and_then(|m| m.attachments().into_iter().nth(index));
    let bytes = match fresh {
        Some(attachment) => client.download(&attachment.url).await?,
        None => None,
    };
    bytes.ok_or_else(|| anyhow::anyhow!("LinkedIn no longer has this file"))
}

fn read_file(path: &Path, mime_type: Option<&str>) -> anyhow::Result<OutgoingFile> {
    let size = std::fs::metadata(path)
        .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?
        .len();
    if size == 0 || size > MAX_UPLOAD_BYTES as u64 {
        anyhow::bail!(
            "LinkedIn takes files of up to {} MB, not empty",
            MAX_UPLOAD_BYTES / 1024 / 1024
        );
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    Ok(OutgoingFile {
        mime_type: mime_type.unwrap_or_else(|| mime_type_of(&name)).to_string(),
        name,
        bytes: std::fs::read(path)?,
    })
}

/// Store the warning when LinkedIn changed its API, or its end.
fn publish_api_warning(
    db: &Database,
    connection_id: &str,
    report: &ApiReport,
) -> anyhow::Result<()> {
    let warning = report.warning().filter(|_| report.is_breaking());
    let warning = warning.unwrap_or_default();
    let stored = db.get_sync_state(connection_id, API_WARNING_KEY)?;
    if stored.unwrap_or_default() != warning {
        db.set_sync_state(connection_id, API_WARNING_KEY, &warning)?;
    }
    Ok(())
}

/// `https://www.linkedin.com/in/<public id>`.
pub(super) fn public_id(profile_url: &str) -> Option<String> {
    let (_, id) = profile_url.split_once("/in/")?;
    let id = id.split(['/', '?', '#']).next()?;
    // A member id there says nothing more than the id.
    (!id.is_empty() && !id.starts_with("ACo")).then(|| id.to_string())
}

fn own_identity(me: &Me) -> Option<Identity> {
    let id = me.id();
    (!id.is_empty()).then(|| Identity::new([id.to_string()]).with_name(Some(me.name())))
}

/// Epoch milliseconds.
pub(super) fn days_ago(days: i64) -> i64 {
    let now = chrono::Utc::now().timestamp_millis();
    now.saturating_sub(days.saturating_mul(DAY_MS))
}

/// Whether a stored conversation is marked as an unanswered message request.
pub(super) fn is_request(conversation: &Conversation) -> bool {
    let metadata = conversation.metadata.as_ref();
    metadata.is_some_and(|m| m["message_request"] == true)
}

pub(super) enum Synced {
    /// No activity since the last time: nothing was requested.
    Unchanged,
    Read,
    /// Some messages could not be read; it is read again at the next poll.
    Partly,
}

pub(super) struct Walk<'a> {
    pub(super) client: &'a VoyagerClient,
    pub(super) db: &'a Database,
    pub(super) connection_id: &'a str,
    pub(super) me: &'a Me,
}

impl Walk<'_> {
    pub(super) async fn poll(&self, backfill_days: u64) -> anyhow::Result<()> {
        for schedule in &SCHEDULE {
            let now = chrono::Utc::now().timestamp_millis();
            let next_key = format!("{}_next_ms", schedule.key);
            if schedule.every_ms > 0 && self.number(&next_key)?.is_some_and(|next| next > now) {
                continue;
            }
            let result = self.poll_part(schedule, backfill_days).await;
            let wait = match &result {
                Ok(()) => schedule.every_ms,
                // The focused inbox is what matters: without the rest, say so
                // (the client did) and go on.
                Err(e)
                    if schedule.every_ms > 0
                        && matches!(e.downcast_ref(), Some(LinkedInError::ApiChanged(_))) =>
                {
                    DAY_MS
                }
                // Known from other clients only: whatever happens to them, the
                // messages go on.
                Err(e)
                    if schedule.part == Part::Invitations
                        && matches!(e.downcast_ref(), Some(LinkedInError::Connection(_))) =>
                {
                    tracing::warn!(error = %e, "cannot read the LinkedIn invitations");
                    schedule.every_ms
                }
                Err(_) => {
                    void_core::sync::missed_something(self.db, self.connection_id);
                    return result;
                }
            };
            if schedule.every_ms > 0 {
                self.set_number(&next_key, now + wait)?;
            }
        }
        void_core::sync::caught_up(self.db, self.connection_id);
        // History, not news.
        void_core::hooks::without_hooks(native_history::run(self, backfill_days)).await
    }

    async fn poll_part(&self, schedule: &Schedule, backfill_days: u64) -> anyhow::Result<()> {
        let oldest = days_ago(i64::try_from(backfill_days).unwrap_or(i64::MAX));
        let read = async {
            match schedule.part {
                Part::Conversations(category) => self.walk(category, schedule.key, oldest).await,
                Part::Posts => native_posts::walk(self, oldest).await,
                Part::Invitations => native_invitations::walk(self).await,
            }
        };
        let done_key = format!("{}_backfill_done", schedule.key);
        let done = self.number(&done_key)?.is_some();
        // Older posts are read as soon as the window is larger, while
        // `native_history` takes care of the conversations.
        let posts_from = "linkedin_native_posts_from_ms";
        let more_posts =
            schedule.part == Part::Posts && (!done || self.is_larger_window(posts_from, oldest)?);
        if done && !more_posts {
            return read.await;
        }
        // History, not news: no `new_message` hook fires for it.
        void_core::hooks::without_hooks(read).await?;
        if more_posts {
            self.set_number(posts_from, oldest)?;
        }
        self.set_number(&done_key, 1)?;
        if schedule.part == Part::Conversations(Category::Primary) {
            void_core::status!(
                "[linkedin:{}] backfill complete, listening for new messages",
                self.connection_id
            );
        }
        Ok(())
    }

    pub(super) fn number(&self, key: &str) -> anyhow::Result<Option<i64>> {
        let value = self.db.get_sync_state(self.connection_id, key)?;
        Ok(value.and_then(|v| v.parse().ok()))
    }

    /// Whether `oldest` is before the start of what was read, kept in `key`.
    pub(super) fn is_larger_window(&self, key: &str, oldest: i64) -> anyhow::Result<bool> {
        let from = self.number(key)?;
        let from = from.unwrap_or_else(|| days_ago(DEFAULT_BACKFILL_DAYS));
        Ok(from > oldest.saturating_add(HOUR_MS))
    }

    pub(super) fn set_number(&self, key: &str, value: i64) -> anyhow::Result<()> {
        self.db
            .set_sync_state(self.connection_id, key, &value.to_string())?;
        Ok(())
    }

    /// Read the conversations active since the last complete walk, whose
    /// start (minus [`OVERLAP_MS`]) is kept in `<key>_after_ms`.
    ///
    /// Each one is marked as read up to its last activity, so a walk cut by
    /// the request budget resumes instead of starting over, and a poll with
    /// nothing new makes a single request.
    async fn walk(&self, category: Category, key: &str, oldest: i64) -> anyhow::Result<()> {
        let started = chrono::Utc::now().timestamp_millis();
        let watermark_key = format!("{key}_after_ms");
        let since = self
            .number(&watermark_key)?
            .map_or(oldest, |mark| mark.max(oldest));

        let mut cursor: Option<String> = None;
        let mut read = 0u32;
        // Something could not be read: walk the same period again next time,
        // by then void may have been updated.
        let mut complete = true;
        loop {
            let read_at = unix_now();
            let page = self
                .client
                .conversations(self.me.id(), category, cursor.as_deref())
                .await?;
            let recent: Vec<_> = page
                .elements
                .iter()
                .filter(|c| c.last_activity_at >= since && !c.id().is_empty())
                .collect();
            for conversation in page.elements.iter().filter(|c| !c.id().is_empty()) {
                self.remember_members(conversation)?;
            }
            // The only news of a reaction in a conversation that is not read
            // again. It comes with the list: no request is made for it.
            for message in page.elements.iter().flat_map(|c| &c.messages.elements) {
                self.refresh_reactions(message.id(), message.reactions(), read_at)?;
            }
            for conversation in &recent {
                match self
                    .sync_conversation(conversation, category, oldest, false)
                    .await?
                {
                    Synced::Unchanged => {}
                    Synced::Read => read += 1,
                    Synced::Partly => complete = false,
                }
            }
            // A message request answered on LinkedIn gets no new activity.
            for older in page.elements.iter().filter(|c| c.last_activity_at < since) {
                self.refresh_request(older)?;
            }
            complete &= page.skipped == 0;
            // Most recently active first: a page that ends with an older one
            // is the last.
            let past = page
                .elements
                .last()
                .is_none_or(|c| c.last_activity_at < since);
            let next = page.metadata.next_cursor.filter(|c| !c.is_empty());
            if past || next.is_none() || next == cursor {
                break;
            }
            cursor = next;
        }
        if complete {
            self.set_number(&watermark_key, started - OVERLAP_MS)?;
        }
        info!(
            connection_id = self.connection_id,
            conversations = read,
            "LinkedIn walk finished"
        );
        Ok(())
    }

    /// Whether the member wrote what `sender_id` did, from any device.
    pub(super) fn is_me(&self, sender_id: &str) -> Option<bool> {
        own_identity(self.me)?.is_sender(sender_id)
    }

    fn conversation_id(&self, conversation: &voyager::Conversation) -> String {
        format!("{}-{}", self.connection_id, conversation.id())
    }

    /// Keep who is in a conversation: its list gives them, and LinkedIn is not
    /// asked again for `void members`.
    pub(super) fn remember_members(
        &self,
        conversation: &voyager::Conversation,
    ) -> anyhow::Result<()> {
        let members: Vec<Member> = conversation
            .conversation_participants
            .iter()
            .filter(|p| !p.id().is_empty())
            .map(|p| Member {
                id: p.id().to_string(),
                name: p.name(),
                handle: p.profile_url().and_then(public_id),
                avatar_url: p.avatar_url(),
                is_me: self.is_me(p.id()),
            })
            .collect();
        if !members.is_empty() {
            self.db.remember_members(
                self.connection_id,
                &self.conversation_id(conversation),
                &members,
            )?;
        }
        Ok(())
    }

    fn store_conversation(
        &self,
        conversation: &voyager::Conversation,
    ) -> anyhow::Result<Conversation> {
        let external_id = format!("linkedin_{}_{}", self.connection_id, conversation.id());
        let conv = Conversation {
            id: self.conversation_id(conversation),
            connection_id: self.connection_id.to_string(),
            connector: CONNECTOR_ID.to_string(),
            external_id,
            name: conversation.display_name(self.me.id()),
            kind: if conversation.group_chat {
                ConversationKind::Group
            } else {
                ConversationKind::Dm
            },
            last_message_at: Some(conversation.last_activity_at / 1000),
            // Set once its messages are stored.
            unread_count: None,
            is_muted: false,
            metadata: conversation
                .is_request()
                .then(|| serde_json::json!({"message_request": true, "pending": true})),
        };
        self.replace_conversation(&conv)?;
        Ok(conv)
    }

    /// Update the reactions of a message that is stored already. `read_at`:
    /// unix seconds, before the request that gave them.
    fn refresh_reactions(
        &self,
        id: &str,
        reactions: Option<Vec<serde_json::Value>>,
        read_at: i64,
    ) -> anyhow::Result<()> {
        if let Some(reactions) = reactions {
            let id = format!("{}-{id}", self.connection_id);
            self.db.store_reactions(&id, &reactions, read_at)?;
        }
        Ok(())
    }

    /// Update a stored conversation that became, or no longer is, a message
    /// request.
    pub(super) fn refresh_request(
        &self,
        conversation: &voyager::Conversation,
    ) -> anyhow::Result<()> {
        let stored = self
            .db
            .get_conversation(&self.conversation_id(conversation))?;
        if stored.is_some_and(|s| is_request(&s) != conversation.is_request()) {
            self.store_conversation(conversation)?;
        }
        Ok(())
    }

    /// Store `conv`, and keep the marker of its messages in step: they are
    /// what `void inbox` shows.
    pub(super) fn replace_conversation(&self, conv: &Conversation) -> anyhow::Result<()> {
        let before = self.db.get_conversation(&conv.id)?;
        self.db.upsert_conversation(conv)?;
        let request = is_request(conv);
        if before.is_none_or(|b| is_request(&b) == request) {
            return Ok(());
        }
        for message in self.db.list_messages(&conv.id, i64::MAX, None, None)? {
            let Some(serde_json::Value::Object(mut metadata)) = message.metadata else {
                continue;
            };
            if request {
                metadata.insert("message_request".into(), true.into());
            } else {
                metadata.remove("message_request");
            }
            self.db
                .update_message_metadata(&message.id, &metadata.into())?;
        }
        Ok(())
    }

    /// Store a conversation and its messages since `oldest` that were not
    /// read yet, and all those of a message request.
    ///
    /// With `history`, new messages are left to the next poll, which says they
    /// are new, and the messages between `oldest` and the start of what was
    /// read before are read.
    pub(super) async fn sync_conversation(
        &self,
        conversation: &voyager::Conversation,
        category: Category,
        oldest: i64,
        history: bool,
    ) -> anyhow::Result<Synced> {
        let id = conversation.id();
        let seen_key = format!("linkedin_native_seen_{id}");
        let from_key = format!("linkedin_native_from_{id}");
        let seen = self.number(&seen_key)?.unwrap_or(0);
        let first = seen == 0;
        let rewind = history && !first && self.is_larger_window(&from_key, oldest)?;
        let is_news = first && conversation.last_activity_at > days_ago(1);
        if history && (is_news || !first && !rewind) {
            return Ok(Synced::Unchanged);
        }
        let conv = self.store_conversation(conversation)?;
        if seen >= conversation.last_activity_at && !rewind {
            self.db.set_unread_count(&conv.id, conversation.unread())?;
            return Ok(Synced::Unchanged);
        }

        let since = if rewind {
            oldest
        } else {
            oldest.max(seen.saturating_sub(OVERLAP_MS))
        };
        let until = if rewind { seen } else { i64::MAX };
        let wanted = |at: i64| (at >= since || conversation.is_request()) && at <= until;
        let mut messages = Vec::new();
        let read_at = unix_now();
        let mut page = self
            .client
            .messages_before(
                &conversation.entity_urn,
                chrono::Utc::now().timestamp_millis(),
            )
            .await?;
        let mut cursor: Option<String> = None;
        let mut skipped = 0;
        loop {
            skipped += page.skipped;
            let reached = page.elements.iter().any(|m| m.delivered_at < since);
            let empty = page.elements.is_empty();
            messages.extend(page.elements);
            let previous = page.metadata.prev_cursor.filter(|c| !c.is_empty());
            let Some(previous) =
                previous.filter(|p| !reached && !empty && cursor.as_ref() != Some(p))
            else {
                break;
            };
            page = self
                .client
                .messages_previous(&conversation.entity_urn, &previous)
                .await?;
            cursor = Some(previous);
        }

        // Message senders may come without their name.
        let participants: HashMap<_, _> = conversation
            .conversation_participants
            .iter()
            .map(|p| (p.id(), p))
            .collect();
        messages.sort_by_key(|m| m.delivered_at);
        // Older messages must not bring an archived conversation back.
        let last = self.db.last_message_in_conversation(&conv.id)?;
        let archived =
            category == Category::Archived || rewind && last.is_some_and(|m| m.is_archived);
        for message in &messages {
            self.refresh_reactions(message.id(), message.reactions(), read_at)?;
            if wanted(message.delivered_at) && !message.is_recalled() && !message.id().is_empty() {
                self.store(message, &conv, conversation, archived, &participants)?;
            }
        }
        self.db.set_unread_count(&conv.id, conversation.unread())?;
        if skipped > 0 {
            return Ok(Synced::Partly);
        }
        // Only once all is stored: a walk cut before reads it again.
        if first || rewind {
            self.set_number(&from_key, oldest)?;
        }
        if !rewind {
            self.set_number(&seen_key, conversation.last_activity_at)?;
        }
        Ok(Synced::Read)
    }

    fn store(
        &self,
        message: &voyager::Message,
        conv: &Conversation,
        conversation: &voyager::Conversation,
        archived: bool,
        participants: &HashMap<&str, &voyager::Participant>,
    ) -> anyhow::Result<()> {
        let id = message.id();
        let external_id = format!("linkedin_{}_{id}", self.connection_id);
        let body = message.text();
        // Stored before and not edited since.
        let known = self
            .db
            .find_message_by_external_id(self.connection_id, &external_id)?;
        if known.as_ref().is_some_and(|m| m.body == body) {
            return Ok(());
        }
        let sender_id = message.sender.id();
        let sender = match message.sender.name() {
            Some(_) => &message.sender,
            None => participants
                .get(sender_id)
                .copied()
                .unwrap_or(&message.sender),
        };
        let name = sender.name();
        let mut metadata = serde_json::Map::new();
        metadata.insert("provider_id".into(), sender_id.into());
        if let Some(name) = &name {
            metadata.insert("author_name".into(), name.clone().into());
        }
        if let Some(url) = sender.profile_url() {
            metadata.insert("author_profile_url".into(), url.into());
        }
        if conversation.is_request() {
            metadata.insert("message_request".into(), true.into());
        }
        metadata.insert("delivered_at".into(), message.delivered_at.into());
        // Those of a stored message are up to date.
        if let Some(reactions) = message.reactions().filter(|_| known.is_none()) {
            metadata.insert("reactions".into(), reactions.into());
        }
        let attachments = message.attachments();
        if !attachments.is_empty() {
            // What `void download` needs, even once the links have expired.
            metadata.insert("message_id".into(), id.into());
            metadata.insert(
                "conversation_urn".into(),
                conversation.entity_urn.clone().into(),
            );
            let attachments = attachments.iter().map(|a| {
                serde_json::json!({
                    "type": a.kind, "filename": a.name, "mimetype": a.mime_type, "url": a.url,
                })
            });
            metadata.insert("attachments".into(), attachments.collect());
        }
        let stored = Message {
            is_archived: archived,
            sender: sender_id.to_string(),
            sender_name: name.clone(),
            sender_avatar_url: sender.avatar_url(),
            body: body.clone(),
            timestamp: message.delivered_at / 1000,
            media_type: message.media_type().map(str::to_string),
            reply_to_id: message
                .quoted_id()
                .map(|quoted| format!("linkedin_{}_{quoted}", self.connection_id)),
            metadata: Some(metadata.into()),
            context_id: Some(conv.external_id.clone()),
            is_from_me: self.is_me(sender_id),
            ..Message::new(
                CONNECTOR_ID,
                self.connection_id,
                &conv.id,
                format!("{}-{id}", self.connection_id),
                external_id,
            )
        };
        if self.db.upsert_message(&stored)? {
            let direction = if sender_id == self.me.id() {
                "sent"
            } else {
                "new"
            };
            let preview: String = body
                .as_deref()
                .unwrap_or("[attachment]")
                .chars()
                .take(80)
                .collect();
            void_core::status!(
                "[linkedin:{}] ({direction}) {} — {}: {preview}",
                self.connection_id,
                conv.name.as_deref().unwrap_or("LinkedIn"),
                name.as_deref().unwrap_or(sender_id),
            );
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::voyager::{Limits, Session};
    use serde_json::json;
    use wiremock::matchers::{method, query_param_contains};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn only_linkedin_conversations_are_archived_there() {
        assert_eq!(archivable("li", "linkedin_li_2-abc=="), Some("2-abc=="));
        for other in [
            "linkedin_li_post_ugcPost-12",
            "linkedin_li_UnipileChat",
            "linkedin_other_2-abc",
        ] {
            assert_eq!(archivable("li", other), None, "{other}");
        }
    }

    pub(in crate::connector) fn client(server: &MockServer, per_hour: usize) -> VoyagerClient {
        let limits = Limits {
            min_gap: Duration::ZERO,
            jitter: Duration::ZERO,
            per_hour,
            ..Limits::default()
        };
        let session = Session::parse("li_at=a; JSESSIONID=b").ok().unwrap();
        VoyagerClient::new(&server.uri(), session, limits, None).unwrap()
    }

    pub(in crate::connector) fn walk<'a>(client: &'a VoyagerClient, db: &'a Database) -> Walk<'a> {
        static ME: std::sync::LazyLock<Me> = std::sync::LazyLock::new(|| {
            serde_json::from_value(json!({"miniProfile": {
                "entityUrn": "urn:li:fs_miniProfile:ME", "objectUrn": "urn:li:member:1"}}))
            .unwrap()
        });
        Walk {
            client,
            db,
            connection_id: "li",
            me: &ME,
        }
    }

    /// Only the focused inbox is due: the rest was just read.
    fn focused_only(db: &Database) {
        let later = (chrono::Utc::now().timestamp_millis() + DAY_MS).to_string();
        for schedule in SCHEDULE.iter().filter(|s| s.every_ms > 0) {
            let key = format!("{}_next_ms", schedule.key);
            db.set_sync_state("li", &key, &later).unwrap();
        }
    }

    fn member(id: &str, first: &str) -> serde_json::Value {
        json!({"entityUrn": format!("urn:li:msg_messagingParticipant:urn:li:fsd_profile:{id}"),
               "participantType": {"member": {"firstName": {"text": first}, "lastName": null}}})
    }

    async fn mount_inbox(server: &MockServer, ids: &[&str], at: i64) {
        let elements: Vec<_> = ids
            .iter()
            .map(|id| {
                json!({"entityUrn": format!("urn:li:msg_conversation:(urn:li:fsd_profile:ME,{id})"),
                       "lastActivityAt": at, "read": false,
                       "conversationParticipants": [member("ME", "Me"), member("BOB", "Bob")]})
            })
            .collect();
        Mock::given(method("GET"))
            .and(query_param_contains("queryId", "messengerConversations"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                "messengerConversationsByCategoryQuery": {"metadata": null, "elements": elements}}})))
            .mount(server)
            .await;
    }

    /// One message in conversation `id`, which must be asked for only once.
    async fn mount_message(server: &MockServer, id: &str, at: i64) {
        Mock::given(method("GET"))
            .and(query_param_contains("queryId", "messengerMessages"))
            .and(query_param_contains("variables", format!(",{id})")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                "messengerMessagesByAnchorTimestamp": {"metadata": {"prevCursor": null}, "elements": [
                    {"entityUrn": format!("urn:li:msg_message:(urn:li:fsd_profile:ME,m-{id})"),
                     "body": {"text": "hello"}, "deliveredAt": at,
                     "sender": {"entityUrn": "urn:li:msg_messagingParticipant:urn:li:fsd_profile:BOB"}},
                    {"entityUrn": format!("urn:li:msg_message:(urn:li:fsd_profile:ME,r-{id})"),
                     "messageBodyRenderFormat": "RECALLED", "deliveredAt": at}]}}})))
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn stores_messages_then_polls_with_one_request() {
        let server = MockServer::start().await;
        let at = chrono::Utc::now().timestamp_millis() - 60_000;
        mount_inbox(&server, &["2-c"], at).await;
        mount_message(&server, "2-c", at).await;
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);
        let client = client(&server, 100);
        walk(&client, &db).poll(15).await.unwrap();

        let m = db
            .find_message_by_external_id("li", "linkedin_li_m-2-c")
            .unwrap()
            .unwrap();
        assert_eq!(m.body.as_deref(), Some("hello"));
        assert_eq!(m.sender, "BOB");
        assert_eq!(m.sender_name.as_deref(), Some("Bob"));
        assert_eq!(m.timestamp, at / 1000);
        let recalled = db.find_message_by_external_id("li", "linkedin_li_r-2-c");
        assert!(recalled.unwrap().is_none());

        // GH-236: who is in the conversation came with it.
        let members = db.known_members("li", "li-2-c").unwrap().unwrap();
        let of = |i: usize| (members[i].id.as_str(), members[i].name.as_deref());
        assert_eq!([of(0), of(1)], [("ME", Some("Me")), ("BOB", Some("Bob"))]);
        assert_eq!(members[0].is_me, Some(true));
        assert_eq!(members[1].is_me, Some(false));

        let before = server.received_requests().await.unwrap().len();
        walk(&client, &db).poll(15).await.unwrap();
        let after = server.received_requests().await.unwrap().len();
        assert_eq!(after - before, 1);
    }

    /// Reading on LinkedIn gives a conversation no new activity: its count
    /// comes with the list.
    #[tokio::test]
    async fn what_is_read_on_linkedin_is_followed() {
        let server = MockServer::start().await;
        let at = chrono::Utc::now().timestamp_millis() - 60_000;
        for (i, unread) in [1, 0].into_iter().enumerate() {
            let element = json!({"lastActivityAt": at, "unreadCount": unread,
                "entityUrn": "urn:li:msg_conversation:(urn:li:fsd_profile:ME,2-c)",
                "conversationParticipants": [member("BOB", "Bob")]});
            Mock::given(query_param_contains("queryId", "messengerConversations"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                    "messengerConversationsByCategoryQuery": {"elements": [element]}}})))
                .up_to_n_times(1)
                .with_priority(i as u8 + 1)
                .mount(&server)
                .await;
        }
        mount_message(&server, "2-c", at).await;
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);
        let client = client(&server, 100);
        for (count, read) in [(1, false), (0, true)] {
            walk(&client, &db).poll(15).await.unwrap();
            let conversation = db.get_conversation("li-2-c").unwrap().unwrap();
            assert_eq!(conversation.unread_count, Some(count));
            let message = db.get_message("li-m-2-c").unwrap().unwrap();
            assert_eq!(message.is_read, Some(read));
        }
        // void itself never says that something was read.
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
    }

    /// GH-226: LinkedIn names the sender only; the member's id tells which
    /// messages are theirs, whatever the device they wrote from.
    #[tokio::test]
    async fn own_messages_are_told_apart() {
        let server = MockServer::start().await;
        let at = chrono::Utc::now().timestamp_millis() - 60_000;
        mount_inbox(&server, &["2-c"], at).await;
        let message = |id: &str, sender: &str| {
            json!({"entityUrn": format!("urn:li:msg_message:(urn:li:fsd_profile:ME,{id})"),
                   "body": {"text": "hello"}, "deliveredAt": at,
                   "sender": {"entityUrn":
                       format!("urn:li:msg_messagingParticipant:urn:li:fsd_profile:{sender}")}})
        };
        Mock::given(method("GET"))
            .and(query_param_contains("queryId", "messengerMessages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                "messengerMessagesByAnchorTimestamp": {"metadata": {"prevCursor": null},
                    "elements": [message("phone", "ME"), message("bob", "BOB")]}}})))
            .mount(&server)
            .await;
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);
        let client = client(&server, 100);
        walk(&client, &db).poll(15).await.unwrap();

        for (id, mine) in [("phone", true), ("bob", false)] {
            let stored = db
                .find_message_by_external_id("li", &format!("linkedin_li_{id}"))
                .unwrap()
                .unwrap();
            assert_eq!(stored.is_from_me, Some(mine), "{id}");
        }
    }

    /// Reactions and quotes come with what is read anyway: the messages, then
    /// the list of conversations.
    #[tokio::test]
    async fn received_reactions_and_quotes_make_no_request() {
        let server = MockServer::start().await;
        let at = chrono::Utc::now().timestamp_millis() - 60_000;
        let urn = |id: &str| format!("urn:li:msg_message:(urn:li:fsd_profile:ME,{id})");
        let summary = |emoji: &str, mine: bool| json!({"emoji": emoji, "count": 1, "firstReactedAt": at, "viewerReacted": mine});
        // The list, before and after 🎉 is taken back, then in another shape.
        let lists = [
            json!([summary("👍", true), summary("🎉", false)]),
            json!([summary("👍", true)]),
            json!([{"reaction": "👍"}]),
        ];
        for (i, list) in lists.iter().enumerate() {
            let last = json!({"entityUrn": urn("m1"), "reactionSummaries": list});
            let element = json!({
                "entityUrn": "urn:li:msg_conversation:(urn:li:fsd_profile:ME,2-c)",
                "lastActivityAt": at, "messages": {"elements": [last]},
                "conversationParticipants": [member("BOB", "Bob")]});
            Mock::given(method("GET"))
                .and(query_param_contains("queryId", "messengerConversations"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                    "messengerConversationsByCategoryQuery": {"elements": [element]}}})))
                .up_to_n_times(1)
                .with_priority(i as u8 + 1)
                .mount(&server)
                .await;
        }
        let sender = json!({
            "entityUrn": "urn:li:msg_messagingParticipant:urn:li:fsd_profile:BOB"});
        let messages = json!([
            {"entityUrn": urn("m1"), "body": {"text": "hello"}, "deliveredAt": at + 7,
             "sender": sender, "reactionSummaries": lists[0]},
            {"entityUrn": urn("m2"), "body": {"text": "yes"}, "deliveredAt": at + 8,
             "sender": sender, "reactionSummaries": [],
             "renderContent": [{"repliedMessageContent":
                {"originalMessage": {"entityUrn": urn("m1")}}}]}]);
        Mock::given(method("GET"))
            .and(query_param_contains("queryId", "messengerMessages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                "messengerMessagesByAnchorTimestamp": {"elements": messages}}})))
            .expect(1)
            .mount(&server)
            .await;
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);
        let client = client(&server, 100);
        let get = |id: &str| db.get_message(id).unwrap().unwrap();
        let shown = || get("li-m1").metadata.unwrap()["reactions"].clone();
        let entry =
            |emoji: &str, mine: bool| json!({"emoji": emoji, "count": 1, "is_from_me": mine});

        walk(&client, &db).poll(15).await.unwrap();
        assert_eq!(shown(), json!([entry("👍", true), entry("🎉", false)]));
        let answer = get("li-m2");
        assert_eq!(answer.reply_to_id.as_deref(), Some("linkedin_li_m1"));
        assert!(get("li-m1").reply_to_id.is_none());

        let requests = || async { server.received_requests().await.unwrap().len() };
        let before = requests().await;
        walk(&client, &db).poll(15).await.unwrap();
        assert_eq!(requests().await - before, 1);
        assert_eq!(shown(), json!([entry("👍", true)]));
        assert!(client.api_report().await.warning().is_none());

        // Not understood: kept as they are, and the rest goes on.
        walk(&client, &db).poll(15).await.unwrap();
        assert_eq!(shown(), json!([entry("👍", true)]));
        assert!(!client.api_report().await.is_breaking());

        // What `void reply --in-thread` sends about it.
        let quoted = quote("li", &get("li-m1")).unwrap();
        assert_eq!(quoted.sent_at, at + 7, "to the millisecond");
        assert_eq!((&*quoted.message_id, &*quoted.sender_id), ("m1", "BOB"));
        assert_eq!(quoted.text, "hello");
        let mut page = get("li-m1");
        page.sender = "1234".into();
        assert!(quote("li", &page).is_err());
    }

    #[test]
    fn only_messages_take_reactions() {
        let c = NativeLinkedInConnector::new("li", Path::new("/nonexistent"), 60, 15);
        assert!(c.deferred_reactions("linkedin_li_2-c").is_ok());
        for other in [
            "linkedin_li_post_ugcPost-1",
            "linkedin_li_invitation_1",
            "linkedin_li_UnipileChat",
        ] {
            assert!(c.deferred_reactions(other).is_err(), "{other}");
        }
    }

    /// A backfill larger than the budget goes on where it stopped.
    #[tokio::test]
    async fn a_walk_cut_by_the_budget_resumes() {
        let server = MockServer::start().await;
        let at = chrono::Utc::now().timestamp_millis() - 60_000;
        mount_inbox(&server, &["2-a", "2-b"], at).await;
        mount_message(&server, "2-a", at).await;
        mount_message(&server, "2-b", at).await;
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);

        let err = walk(&client(&server, 2), &db).poll(15).await.unwrap_err();
        assert!(matches!(
            err.downcast_ref(),
            Some(LinkedInError::Paused { .. })
        ));
        assert!(db
            .get_sync_state("li", "linkedin_native_backfill_done")
            .unwrap()
            .is_none());
        assert!(db
            .get_sync_state("li", "linkedin_native_after_ms")
            .unwrap()
            .is_none());

        walk(&client(&server, 100), &db).poll(15).await.unwrap();
        assert!(db
            .get_sync_state("li", "linkedin_native_backfill_done")
            .unwrap()
            .is_some());
        let b = db.find_message_by_external_id("li", "linkedin_li_m-2-b");
        assert!(b.unwrap().is_some());
    }

    /// Nothing is marked as read past an element void does not understand.
    #[tokio::test]
    async fn an_unreadable_message_is_read_again_later() {
        let server = MockServer::start().await;
        let at = chrono::Utc::now().timestamp_millis() - 60_000;
        mount_inbox(&server, &["2-c"], at).await;
        let message = |id: &str, time_field: &str| {
            json!({"entityUrn": format!("urn:li:msg_message:(urn:li:fsd_profile:ME,{id})"),
                   "body": {"text": "hello"}, time_field: at})
        };
        Mock::given(method("GET"))
            .and(query_param_contains("queryId", "messengerMessages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                "messengerMessagesByAnchorTimestamp": {"elements": [
                    message("m-ok", "deliveredAt"), message("m-new", "sentAt")]}}})))
            .expect(2)
            .mount(&server)
            .await;
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);
        let client = client(&server, 100);
        for _ in 0..2 {
            walk(&client, &db).poll(15).await.unwrap();
        }
        assert!(db
            .find_message_by_external_id("li", "linkedin_li_m-ok")
            .unwrap()
            .is_some());
        assert!(db
            .get_sync_state("li", "linkedin_native_after_ms")
            .unwrap()
            .is_none());
        assert!(client.api_report().await.is_breaking());
    }

    /// Refused before any request: there are no cookies to make one with.
    #[tokio::test]
    async fn what_cannot_be_sent_is_refused_first() {
        let c = NativeLinkedInConnector::new("li", Path::new("/nonexistent"), 60, 15);
        assert_eq!(c.poll_interval.as_secs(), MIN_POLL_INTERVAL_SECS);
        assert!(!c.health_check().await.unwrap().ok);
        let file = MessageContent::File {
            more_files: Vec::new(),
            path: "/nonexistent/cv.pdf".into(),
            caption: None,
            mime_type: None,
            subject: None,
            append_signature: false,
            signature_from: None,
            cc: None,
            bcc: None,
        };
        let text = MessageContent::from_text;
        for (to, content, expected) in [
            ("2-c", file, "cannot read /nonexistent/cv.pdf"),
            ("linkedin_li_post_ugcPost-1", text("hi"), "void reply"),
            ("2-c", text("  "), "empty"),
            ("Bob", text("hi"), "unknown LinkedIn recipient"),
            // Valid ones get as far as the cookies.
            ("2-c", text("hi"), "cookies file"),
            ("ACoBOB", text("hi"), "cookies file"),
            ("linkedin_li_2-c", text("hi"), "cookies file"),
        ] {
            let err = c.send_message(to, content).await.unwrap_err().to_string();
            assert!(err.contains(expected), "{to}: {err}");
        }
        let reply = |id| c.reply(id, text("hi"), false);
        let err = reply("linkedin_li_2-c:linkedin_li_2-m").await.unwrap_err();
        assert!(err.to_string().contains("cookies file"));
        assert!(reply("linkedin_other_2-c:m").await.is_err());
        for (id, expected) in [
            (
                "linkedin_li_post_ugcPost-1:linkedin_li_comment_7",
                "cookies file",
            ),
            (
                "linkedin_li_post_ugcPost-1:linkedin_li_comment_7.8",
                "cookies file",
            ),
            ("linkedin_li_post_123:linkedin_li_comment_abc", "Unipile"),
        ] {
            let err = reply(id).await.unwrap_err().to_string();
            assert!(err.contains(expected), "{id}: {err}");
        }
    }

    fn category_is(category: &str) -> impl wiremock::Match {
        query_param_contains("variables", format!("category:{category})"))
    }

    /// "Other" and archived conversations are read too, but not at each poll,
    /// and archived ones stay out of the inbox.
    #[tokio::test]
    async fn the_other_lists_are_read_less_often() {
        let server = MockServer::start().await;
        let at = chrono::Utc::now().timestamp_millis() - 60_000;
        for (category, id) in [
            ("PRIMARY_INBOX", "2-p"),
            ("SECONDARY_INBOX", "2-s"),
            ("ARCHIVE", "2-a"),
        ] {
            let element = json!({"lastActivityAt": at, "conversationParticipants": [],
                "entityUrn": format!("urn:li:msg_conversation:(urn:li:fsd_profile:ME,{id})")});
            Mock::given(method("GET"))
                .and(category_is(category))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                    "messengerConversationsByCategoryQuery": {"elements": [element]}}})))
                .expect(if category == "PRIMARY_INBOX" { 2 } else { 1 })
                .mount(&server)
                .await;
            mount_message(&server, id, at).await;
        }
        Mock::given(method("GET"))
            .and(wiremock::matchers::path(
                "/voyager/api/identity/profileUpdatesV2",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"elements": []})))
            .expect(1)
            .mount(&server)
            .await;
        let db = Database::open_in_memory().unwrap();
        let client = client(&server, 100);
        // `native_history` reads the lists too.
        let later = (chrono::Utc::now().timestamp_millis() + DAY_MS).to_string();
        db.set_sync_state("li", "linkedin_native_history_retry_ms", &later)
            .unwrap();
        for _ in 0..2 {
            walk(&client, &db).poll(15).await.unwrap();
        }
        for (id, archived) in [("2-p", false), ("2-s", false), ("2-a", true)] {
            let m = db.find_message_by_external_id("li", &format!("linkedin_li_m-{id}"));
            assert_eq!(m.unwrap().unwrap().is_archived, archived, "{id}");
        }
    }

    /// The rest can break without the focused inbox, and is left alone a day.
    #[tokio::test]
    async fn a_change_of_the_rest_does_not_stop_the_inbox() {
        let server = MockServer::start().await;
        let empty = json!({"data": {"messengerConversationsByCategoryQuery": {"elements": []}}});
        Mock::given(method("GET"))
            .and(category_is("PRIMARY_INBOX"))
            .respond_with(ResponseTemplate::new(200).set_body_json(empty))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(400))
            .expect(4)
            .mount(&server)
            .await;
        let db = Database::open_in_memory().unwrap();
        let client = client(&server, 100);
        for _ in 0..2 {
            walk(&client, &db).poll(15).await.unwrap();
        }
        let report = client.api_report().await;
        publish_api_warning(&db, "li", &report).unwrap();
        let warning = db.get_sync_state("li", API_WARNING_KEY).unwrap().unwrap();
        assert!(warning.contains("LinkedIn changed its API"), "{warning}");
        publish_api_warning(&db, "li", &ApiReport::default()).unwrap();
        let warning = db.get_sync_state("li", API_WARNING_KEY).unwrap();
        assert_eq!(warning.as_deref(), Some(""));
    }

    #[test]
    fn files_to_send_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cv.pdf");
        std::fs::write(&path, b"").unwrap();
        assert!(read_file(&path, None).is_err());
        std::fs::write(&path, b"%PDF").unwrap();
        let file = read_file(&path, None).unwrap();
        assert_eq!(
            (file.name.as_str(), file.mime_type.as_str()),
            ("cv.pdf", "application/pdf")
        );
        assert_eq!(read_file(&path, Some("x/y")).unwrap().mime_type, "x/y");
        let big = std::fs::File::create(&path).unwrap();
        big.set_len(MAX_UPLOAD_BYTES as u64 + 1).unwrap();
        assert!(read_file(&path, None).is_err());
    }

    /// The link of a stored message expired: the message is read again, even
    /// when the sync used up its requests.
    #[tokio::test]
    async fn an_expired_link_is_replaced() {
        let server = MockServer::start().await;
        let message = json!({
            "entityUrn": "urn:li:msg_message:(urn:li:fsd_profile:ME,m1)", "deliveredAt": 1_750_000_000_000_i64,
            "renderContent": [{"file": {"name": "cv.pdf", "url": format!("{}/fresh", server.uri())}}]});
        Mock::given(method("GET"))
            .and(query_param_contains(
                "variables",
                "deliveredAt:1750000000001,",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                "messengerMessagesByAnchorTimestamp": {"elements": [message]}}})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(wiremock::matchers::path("/fresh"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"%PDF"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(wiremock::matchers::path("/old"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        let metadata = json!({
            "message_id": "m1", "conversation_urn": "urn:c", "delivered_at": 1_750_000_000_000_i64,
            "attachments": [{"url": format!("{}/old", server.uri())}]});
        let client = client(&server, 0);
        let bytes = download_with(&client, &metadata, 0).await.unwrap();
        assert_eq!(bytes, b"%PDF");
        assert!(download_with(&client, &metadata, 1).await.is_err());
    }
}
