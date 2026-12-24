//! Beta: LinkedIn connector on LinkedIn's own web API, without Unipile.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::info;
use void_core::connector::Connector;
use void_core::db::{ChangeKind, Database};
use void_core::mentions::Member;
use void_core::models::{
    ConnectorType, Conversation, ConversationKind, HealthStatus, Identity, Message, MessageContent,
};
use void_core::poll::{fatal, run_polling, PollHealth, PollOutcome, PollSpec};
use void_core::remote_changes::{drain, ApplyChange};
use void_core::scheduled::SendFailure;

use super::changes::FromCookies;
use super::{invitations, native_history, native_invitations, native_posts};
use crate::clock::{now_ms, unix_now};
use crate::error::LinkedInError;
use crate::voyager::{
    self, mime_type_of, random_up_to, ApiReport, Category, Me, OutgoingFile, Quote, Recipient,
    VoyagerClient, LIMITED, MAX_UPLOAD_BYTES,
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

/// What could not be read is asked for again after this long, not at each poll.
const UNREADABLE_RETRY_MS: i64 = 6 * HOUR_MS;
/// How many times that wait doubles for the same messages: up to two days.
const MAX_DOUBLINGS: u32 = 3;
/// Failures in a row, of the same conversation or of different ones, that are
/// no longer put down to chance.
const TOO_MANY_FAILURES: u32 = 3;

/// `sync_state` prefixes of what is kept of each conversation: the date of its
/// last activity when it was read, the start of the period that was read, the
/// [`Rest`]s, and its last activity when [`Walk::must_show`] kept it in the
/// inbox.
const SEEN_KEY: &str = "linkedin_native_seen_";
const FROM_KEY: &str = "linkedin_native_from_";
const REST_KEY: &str = "linkedin_native_rest_";
const SHOWN_KEY: &str = "linkedin_native_shown_";

/// See [`Walk::listening_since`].
const LISTENING_KEY: &str = "linkedin_native_listening_since_ms";

/// Pages of older conversations looked at each day in each list, to find those
/// that LinkedIn moved there without a new message.
const OLDER_PAGES: u32 = 5;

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
    /// For the user.
    what: &'static str,
}

const SCHEDULE: [Schedule; 5] = [
    Schedule {
        part: Part::Conversations(Category::Primary),
        key: "linkedin_native",
        every_ms: 0,
        what: "the inbox",
    },
    Schedule {
        part: Part::Conversations(Category::Secondary),
        key: "linkedin_native_other",
        every_ms: 2 * HOUR_MS,
        what: r#"the "Other" conversations"#,
    },
    Schedule {
        part: Part::Posts,
        key: "linkedin_native_posts",
        every_ms: 2 * HOUR_MS,
        what: "the comments",
    },
    Schedule {
        part: Part::Invitations,
        key: "linkedin_native_invitations",
        every_ms: invitations::EVERY_MS,
        what: "the invitations",
    },
    Schedule {
        part: Part::Conversations(Category::Archived),
        key: "linkedin_native_archived",
        every_ms: DAY_MS,
        what: "the archived conversations",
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
        match checked {
            Ok(()) => {}
            // void's own limits: a long sync goes on later.
            Err(e @ LinkedInError::Paused { reason, .. }) if reason != LIMITED => {
                status.message = format!("{}; {e}", status.message);
            }
            Err(e) => {
                status.ok = false;
                status.message = e.to_string();
            }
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
        let memory = Memory::default();
        let (me, db, memory) = (&me, &db, &memory);
        self.start(db)?;
        let spec = PollSpec::new(
            format!("linkedin:{}", self.connection_id),
            self.poll_interval,
        )
        .persist_in(Arc::clone(db), self.connection_id.clone());
        run_polling(spec, cancel, self.health.clone(), |_| async move {
            let result = self.poll_once(client, db, me, memory).await;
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

    /// Before the first poll: void may have been updated since the last one.
    pub(super) fn start(&self, db: &Database) -> anyhow::Result<()> {
        for schedule in &SCHEDULE {
            let key = unreadable_key(schedule.key);
            if db.get_sync_state(&self.connection_id, &key)?.is_some() {
                db.set_sync_state(&self.connection_id, &key, "0")?;
            }
        }
        Ok(())
    }

    /// Read what is new, then make the changes that wait. Requests are spaced
    /// by seconds: the daemon stops between two of them.
    pub(super) async fn poll_once(
        &self,
        client: &VoyagerClient,
        db: &Database,
        me: &tokio::sync::OnceCell<Me>,
        memory: &Memory,
    ) -> anyhow::Result<()> {
        memory.inbox_read.store(false, Ordering::Relaxed);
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
                memory,
            }
            .poll(self.backfill_days)
            .await
        };
        let result = poll.await;
        // Archives only right after the inbox was read: a conversation with
        // a new message is not archived any more. Nothing is asked without
        // a session.
        let logged_out =
            |e: &anyhow::Error| matches!(e.downcast_ref(), Some(LinkedInError::Auth(_)));
        if !result.as_ref().is_err_and(logged_out) {
            // The client spaces the requests.
            let id = &self.connection_id;
            let archives = memory.inbox_read.load(Ordering::Relaxed);
            let drained = drain(db, id, client, archives, Duration::ZERO, &unix_now).await;
            if let Err(e) = drained {
                tracing::warn!(connection_id = %id, error = %e, "waiting changes not made");
            }
        }
        publish_api_warning(db, &self.connection_id, &client.api_report().await)?;
        result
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
    let (conversation, id) = (field("conversation_urn"), field("message_id"));
    let message = client
        .message(conversation, id, delivered_at, client.asks_linkedin(url))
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
    let now = now_ms();
    now.saturating_sub(days.saturating_mul(DAY_MS))
}

fn window_start(backfill_days: u64) -> i64 {
    days_ago(i64::try_from(backfill_days).unwrap_or(i64::MAX))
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
    /// Void does not understand some messages; they are read again later.
    Partly,
    /// It could not be read several times, or it is not for this walk.
    LeftAlone,
    /// The request failed; it is made again at the next poll.
    Failed,
    /// The history has no request left to spare; it goes on later.
    Cut,
}

/// Messages of a conversation still to read, after a walk that was cut.
/// Times in epoch milliseconds.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Rest {
    before: i64,
    since: i64,
    /// Left by the reading of the history, which only uses spare requests.
    #[serde(default)]
    history: bool,
    /// The messages from then on are news. Without it, all are history.
    #[serde(default)]
    news_from: Option<i64>,
    /// How many times it was read in vain: it has messages that void does not
    /// understand.
    #[serde(default)]
    tries: u32,
    /// When it was, the last time.
    #[serde(default)]
    tried_at: i64,
}

/// How long to leave alone what was read in vain that many times.
pub(super) fn unreadable_wait(times: u32) -> i64 {
    UNREADABLE_RETRY_MS << times.saturating_sub(1).min(MAX_DOUBLINGS)
}

impl Rest {
    fn is_unreadable(&self) -> bool {
        self.tries > 0
    }

    /// Whether to read it again: after longer each time, or if void was updated
    /// since. That is when it starts.
    fn is_due(&self, memory: &Memory) -> bool {
        // The period is walked again at about the same time.
        !self.is_unreadable()
            || self.tried_at <= memory.started
            || self.tried_at + unreadable_wait(self.tries) - HOUR_MS <= now_ms()
    }
}

/// What the daemon remembers from a poll to the next, until it stops.
pub(super) struct Memory {
    /// When it started.
    started: i64,
    /// Whether this poll read the focused inbox to its end.
    inbox_read: AtomicBool,
    /// Conversations that could not be read: failures in a row, and when to
    /// try again. One of them must not stop the others.
    trouble: Mutex<HashMap<String, (u32, i64)>>,
}

impl Default for Memory {
    fn default() -> Self {
        Self {
            started: now_ms(),
            inbox_read: AtomicBool::new(false),
            trouble: Mutex::default(),
        }
    }
}

impl Memory {
    fn trouble(&self) -> std::sync::MutexGuard<'_, HashMap<String, (u32, i64)>> {
        self.trouble.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether a conversation left alone for now may have new messages. One
    /// that was not tried since it could be is not in the lists any more.
    fn has_failing(&self) -> bool {
        let now = now_ms();
        self.trouble()
            .values()
            .any(|(times, until)| *times >= TOO_MANY_FAILURES && until + DAY_MS > now)
    }

    /// Count the failures of a walk. Returns whether there is one to make up
    /// for at the next poll.
    pub(super) fn count(&self, failures: &Failures) -> bool {
        let now = now_ms();
        let mut again = false;
        for id in &failures.ids {
            let mut trouble = self.trouble();
            let (times, until) = trouble.entry(id.clone()).or_default();
            *times += 1;
            if *times >= TOO_MANY_FAILURES {
                // Over when the period is walked again.
                *until = now + UNREADABLE_RETRY_MS - HOUR_MS;
            } else {
                again = true;
            }
        }
        again
    }
}

/// Whether the user opened it on LinkedIn since its last message.
fn was_opened(conversation: &voyager::Conversation) -> bool {
    conversation.read == Some(true) && conversation.unread_count.unwrap_or(0) <= 0
}

/// A conversation being read.
struct Reading<'a> {
    conversation: &'a voyager::Conversation,
    conv: &'a Conversation,
    category: Category,
    history: bool,
    /// Whether nothing of it was read before.
    first: bool,
}

/// Conversations whose request failed during a walk.
#[derive(Default)]
pub(super) struct Failures {
    pub(super) ids: Vec<String>,
    in_a_row: u32,
}

/// Before that time, a walk leaves aside what could not be read.
fn unreadable_key(key: &str) -> String {
    format!("{key}_unreadable_until_ms")
}

pub(super) struct Walk<'a> {
    pub(super) client: &'a VoyagerClient,
    pub(super) db: &'a Database,
    pub(super) connection_id: &'a str,
    pub(super) me: &'a Me,
    pub(super) memory: &'a Memory,
}

impl Walk<'_> {
    pub(super) async fn poll(&self, backfill_days: u64) -> anyhow::Result<()> {
        let started = unix_now();
        let mut all_read = true;
        for schedule in &SCHEDULE {
            let now = now_ms();
            let next_key = format!("{}_next_ms", schedule.key);
            let is_list = matches!(schedule.part, Part::Conversations(_));
            // Kept until the list is read: it is not at each poll.
            let failed_key = format!("{}_failed", schedule.key);
            let had_failed = is_list && self.number(&failed_key)? == Some(1);
            if schedule.every_ms > 0 && self.number(&next_key)?.is_some_and(|next| next > now) {
                all_read &= !had_failed;
                continue;
            }
            let result = self.poll_part(schedule, backfill_days).await;
            if schedule.part == Part::Conversations(Category::Primary) {
                let read = matches!(result, Ok(true));
                self.memory.inbox_read.store(read, Ordering::Relaxed);
            }
            if is_list {
                all_read &= matches!(result, Ok(true));
                if had_failed != result.is_err() {
                    self.set_number(&failed_key, i64::from(result.is_err()))?;
                }
            }
            let wait = match &result {
                Ok(true) => schedule.every_ms,
                // The comments left are not worth more than their share.
                Ok(false) if schedule.part == Part::Posts => schedule.every_ms,
                Ok(false) => 0,
                // The focused inbox is what matters: without the rest, say so
                // (the client did) and go on.
                Err(e)
                    if schedule.every_ms > 0
                        && matches!(e.downcast_ref(), Some(LinkedInError::ApiChanged(_))) =>
                {
                    DAY_MS
                }
                Err(e)
                    if schedule.every_ms > 0
                        && matches!(e.downcast_ref(), Some(LinkedInError::Connection(_))) =>
                {
                    void_core::status!(
                        "[linkedin:{}] cannot read {}, trying again later: {e}",
                        self.connection_id,
                        schedule.what
                    );
                    match is_list && !had_failed {
                        // `--unless-reply` messages wait for it.
                        true => 0,
                        false => schedule.every_ms.min(2 * HOUR_MS),
                    }
                }
                Err(_) => {
                    void_core::sync::missed_something(self.db, self.connection_id);
                    return result.map(|_| ());
                }
            };
            if schedule.every_ms > 0 {
                self.set_number(&next_key, now + wait)?;
            }
            // Once a day.
            if schedule.part == Part::Conversations(Category::Archived) {
                self.forget_deleted(window_start(backfill_days))?;
            }
        }
        self.listening_since()?;
        if all_read && !self.memory.has_failing() {
            void_core::sync::caught_up(self.db, self.connection_id, started);
        } else {
            void_core::sync::missed_something(self.db, self.connection_id);
        }
        // History, not news.
        void_core::hooks::without_hooks(native_history::run(self, backfill_days)).await
    }

    /// Returns whether there is nothing left to read for now.
    async fn poll_part(&self, schedule: &Schedule, backfill_days: u64) -> anyhow::Result<bool> {
        let started = now_ms();
        let oldest = window_start(backfill_days);
        let read = async {
            match schedule.part {
                Part::Conversations(category) => self.walk(category, schedule.key, oldest).await,
                Part::Posts => native_posts::walk(self, oldest).await,
                Part::Invitations => native_invitations::walk(self).await.map(|()| true),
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
        if !void_core::hooks::without_hooks(read).await? {
            return Ok(false);
        }
        if more_posts {
            self.set_number(posts_from, oldest)?;
        }
        let is_inbox = schedule.part == Part::Conversations(Category::Primary);
        if is_inbox && !done {
            self.set_number(LISTENING_KEY, started - OVERLAP_MS)?;
        }
        self.set_number(&done_key, 1)?;
        if is_inbox {
            void_core::status!(
                "[linkedin:{}] backfill complete, listening for new messages",
                self.connection_id
            );
        }
        Ok(true)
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
    /// start (minus [`OVERLAP_MS`]) is kept in `<key>_after_ms`. Returns
    /// whether it is over; otherwise the next poll makes it again.
    ///
    /// Each one is marked as read up to its last activity, so a walk cut by
    /// the request budget resumes instead of starting over, and a poll with
    /// nothing new makes a single request.
    ///
    /// When void does not understand something, that start stays, and the
    /// period since is walked again every [`UNREADABLE_RETRY_MS`]: by then
    /// void may have been updated. In between, only what is active since the
    /// last walk (`<key>_recent_ms`) is read.
    async fn walk(&self, category: Category, key: &str, oldest: i64) -> anyhow::Result<bool> {
        let started = now_ms();
        let watermark_key = format!("{key}_after_ms");
        let (recent_key, unreadable_key) = (format!("{key}_recent_ms"), unreadable_key(key));
        let mark = self.number(&watermark_key)?;
        // The first time, the rest of a larger window is left to
        // `native_history`, which goes on page by page: each poll of this walk
        // starts with the first one, and would have too many to get through.
        let oldest = match mark {
            Some(_) => oldest,
            None => oldest.max(days_ago(DEFAULT_BACKFILL_DAYS)),
        };
        let since = mark.map_or(oldest, |mark| mark.max(oldest));
        let recent = match self.number(&unreadable_key)? {
            Some(until) if until > started => self.number(&recent_key)?,
            _ => None,
        };
        let since = recent.map_or(since, |recent| recent.max(since));

        let mut cursor: Option<String> = None;
        let mut read = 0u32;
        let mut failures = Failures::default();
        let mut complete = true;
        let is_archive = category == Category::Archived;
        let look_back_key = format!("{key}_look_back_ms");
        // Archived ones are only listed once a day.
        let looks_back = is_archive
            || mark.is_some() && self.number(&look_back_key)?.is_none_or(|at| at <= started);
        let mut older_pages = 0;
        loop {
            let read_at = unix_now();
            let page = self
                .client
                .conversations(self.me.id(), category, cursor.as_deref())
                .await?;
            let mut due = Vec::new();
            for conversation in page.elements.iter().filter(|c| !c.id().is_empty()) {
                if conversation.last_activity_at >= since || self.is_behind(conversation, oldest)? {
                    due.push(conversation);
                }
            }
            // Before the requests for messages: the list is of now.
            let mut in_inbox = HashSet::new();
            if is_archive {
                for conversation in &page.elements {
                    self.follow_archive(conversation)?;
                    if !self.is_out_of_inbox(conversation)? {
                        in_inbox.insert(conversation.id());
                    }
                }
            }
            for conversation in page.elements.iter().filter(|c| !c.id().is_empty()) {
                self.remember_members(conversation)?;
            }
            // The only news of a reaction in a conversation that is not read
            // again. It comes with the list: no request is made for it.
            for message in page.elements.iter().flat_map(|c| &c.messages.elements) {
                self.refresh_reactions(message.id(), message.reactions(), read_at)?;
            }
            for conversation in due {
                match self
                    .try_conversation(conversation, category, oldest, false, &mut failures)
                    .await?
                {
                    Synced::Unchanged | Synced::Failed | Synced::Cut => {}
                    Synced::Read => {
                        read += 1;
                        // Otherwise the user may be bringing it back.
                        if in_inbox.contains(conversation.id()) {
                            self.follow_archive(conversation)?;
                        }
                    }
                    Synced::Partly | Synced::LeftAlone => complete = false,
                }
            }
            // A message request answered on LinkedIn gets no new activity, nor
            // does a conversation read there.
            for older in page.elements.iter().filter(|c| c.last_activity_at < since) {
                self.refresh_request(older)?;
                let id = self.conversation_id(older);
                let stored = self.db.get_conversation(&id)?;
                let is_known = |c: Conversation| c.unread_count == Some(older.unread());
                // Otherwise the count is of messages void has yet to read.
                if !stored.is_none_or(is_known) && !self.is_behind(older, oldest)? {
                    self.db.set_unread_count(&id, older.unread())?;
                }
            }
            complete &= page.skipped == 0;
            // Most recently active first: a page that ends with an older one
            // is the last.
            let last = page.elements.last().map(|c| c.last_activity_at);
            let past = last.is_none_or(|last| last < since);
            let next = page.metadata.next_cursor.filter(|c| !c.is_empty());
            // One that LinkedIn moved keeps its place among older ones.
            let mut go_on = looks_back
                && past
                && next.is_some()
                && older_pages < OLDER_PAGES
                && last.is_some_and(|last| last >= oldest);
            go_on = go_on && self.client.has_spare_reads().await;
            older_pages += u32::from(go_on);
            if past && !go_on || next.is_none() || next == cursor {
                break;
            }
            cursor = next;
        }
        info!(
            connection_id = self.connection_id,
            conversations = read,
            "LinkedIn walk finished"
        );
        if looks_back && !is_archive {
            self.set_number(&look_back_key, started + DAY_MS)?;
        }
        if self.memory.count(&failures) {
            return Ok(false);
        }
        complete &= failures.ids.is_empty();
        let mark = started - OVERLAP_MS;
        if recent.is_some() {
            self.set_number(&recent_key, mark)?;
        } else if complete {
            self.set_number(&watermark_key, mark)?;
        } else {
            self.set_number(&recent_key, mark)?;
            self.set_number(&unreadable_key, started + UNREADABLE_RETRY_MS)?;
        }
        Ok(true)
    }

    /// Forget what is kept of the conversations that `retention_days` deleted
    /// and that are not read any more. A new message makes them new again.
    fn forget_deleted(&self, oldest: i64) -> anyhow::Result<()> {
        let mut deleted = std::collections::HashSet::new();
        for (connection, key, value) in self.db.list_sync_states()? {
            let Some(id) = key.strip_prefix(SEEN_KEY) else {
                continue;
            };
            let is_old = value.parse::<i64>().is_ok_and(|seen| seen < oldest);
            let conversation = format!("{}-{id}", self.connection_id);
            if connection == self.connection_id
                && is_old
                && self.db.get_conversation(&conversation)?.is_none()
            {
                deleted.insert(id.to_string());
            }
        }
        if !deleted.is_empty() {
            self.db.retain_sync_state(self.connection_id, |key| {
                let mut prefixes = [SEEN_KEY, FROM_KEY, REST_KEY, SHOWN_KEY].into_iter();
                let id = prefixes.find_map(|prefix| key.strip_prefix(prefix));
                id.is_none_or(|id| !deleted.contains(id))
            })?;
        }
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

    /// [`Self::sync_conversation`], but one conversation whose request fails
    /// does not stop the others.
    pub(super) async fn try_conversation(
        &self,
        conversation: &voyager::Conversation,
        category: Category,
        oldest: i64,
        history: bool,
        failures: &mut Failures,
    ) -> anyhow::Result<Synced> {
        let id = conversation.id();
        let now = now_ms();
        let waits = |(_, until): &(u32, i64)| *until > now;
        if self.memory.trouble().get(id).is_some_and(waits) {
            return Ok(Synced::LeftAlone);
        }
        let result = self
            .sync_conversation(conversation, category, oldest, history)
            .await;
        let Err(e) = &result else {
            failures.in_a_row = 0;
            self.memory.trouble().remove(id);
            return result;
        };
        match e.downcast_ref() {
            Some(LinkedInError::Connection(_)) => {
                failures.in_a_row += 1;
                if failures.in_a_row >= TOO_MANY_FAILURES {
                    // Not about these conversations.
                    return result;
                }
                tracing::warn!(error = %e, "cannot read a LinkedIn conversation, going on");
                failures.ids.push(id.to_string());
                Ok(Synced::Failed)
            }
            // The client pauses. If only this conversation is refused, the
            // others are read after the pause.
            Some(LinkedInError::ApiChanged(_)) => {
                let trouble = (TOO_MANY_FAILURES, now + DAY_MS);
                self.memory.trouble().insert(id.to_string(), trouble);
                result
            }
            _ => result,
        }
    }

    /// Store a conversation and its messages since `oldest` that were not
    /// read yet, and all those of a message request.
    ///
    /// With `history`, new messages are left to the next poll, which says they
    /// are new, and the messages between `oldest` and the start of what was
    /// read before are read.
    ///
    /// What was read is kept when the requests run out: the rest is read from
    /// there on.
    async fn sync_conversation(
        &self,
        conversation: &voyager::Conversation,
        category: Category,
        oldest: i64,
        history: bool,
    ) -> anyhow::Result<Synced> {
        let id = conversation.id();
        let seen_key = format!("{SEEN_KEY}{id}");
        let from_key = format!("{FROM_KEY}{id}");
        let seen = self.number(&seen_key)?.unwrap_or(0);
        let first = seen == 0;
        let rewind = history && !first && self.is_larger_window(&from_key, oldest)?;
        let is_news = history && first && self.is_missed(conversation)?;
        let mut rests = self.rests(id)?;
        // The walks read again what void did not understand in the history.
        let is_mine = |rest: &Rest| history == (rest.history && !rest.is_unreadable());
        let is_due = |rest: &Rest| is_mine(rest) && rest.is_due(self.memory);
        let has_rest = rests.iter().any(is_due);
        let is_partial = |rests: &[Rest]| rests.iter().any(|r| is_mine(r) && r.is_unreadable());
        if is_news {
            // Maybe not as far back: the next pass will tell.
            return Ok(Synced::LeftAlone);
        }
        if history && !first && !rewind && !has_rest {
            return Ok(Synced::Unchanged);
        }
        let conv = self.store_conversation(conversation)?;
        let reading = Reading {
            conversation,
            conv: &conv,
            category,
            history,
            first,
        };
        let newer = !(history && !first) && seen < conversation.last_activity_at;
        if !newer && !rewind && !has_rest {
            self.db.set_unread_count(&conv.id, conversation.unread())?;
            return Ok(match is_partial(&rests) {
                true => Synced::Partly,
                false => Synced::Unchanged,
            });
        }

        if newer || rewind {
            let span = if rewind {
                // Not the new messages that the walk has yet to read.
                let news = rests
                    .iter()
                    .filter_map(|rest| Some(rest.news_from?.max(rest.since)));
                Rest {
                    before: news.min().unwrap_or(seen + 1),
                    since: oldest,
                    history,
                    ..Rest::default()
                }
            } else {
                Rest {
                    // The clock of this computer may be late.
                    before: now_ms().max(conversation.last_activity_at + 1000),
                    since: oldest.max(seen.saturating_sub(OVERLAP_MS)),
                    history,
                    news_from: match (history, first) {
                        (true, _) => None,
                        (_, true) => Some(self.listening_since()?),
                        // All of it: what was read before is stored.
                        (_, false) => Some(0),
                    },
                    ..Rest::default()
                }
            };
            let (left, stopped) = self.read(&reading, span, rewind).await?;
            // Only once all is stored: a walk stopped before reads it again.
            rests.extend(&left);
            self.set_rests(id, &rests)?;
            if first || rewind {
                self.set_number(&from_key, oldest)?;
            }
            if !rewind {
                self.set_number(&seen_key, conversation.last_activity_at)?;
            }
            if let Some(e) = stopped {
                return Err(e);
            }
            if left.iter().any(|rest| !rest.is_unreadable()) {
                return Ok(Synced::Cut);
            }
        }

        // What was read in vain comes last: only if nothing else was read, once
        // the history is, and without delaying new messages.
        let mut has_read = newer || rewind;
        for again in [false, true] {
            if again
                && (has_read
                    || self.is_history_under_way()?
                    || !self.client.has_spare_reads().await)
            {
                break;
            }
            // Most recent first.
            for i in (0..rests.len()).rev() {
                let rest = rests[i];
                if rest.is_unreadable() != again || !is_due(&rest) {
                    continue;
                }
                if history && !self.client.has_spare_reads().await {
                    return Ok(Synced::Cut);
                }
                let (left, stopped) = self.read(&reading, rest, true).await?;
                has_read = true;
                rests.splice(i..=i, left.iter().copied());
                self.set_rests(id, &rests)?;
                if let Some(e) = stopped {
                    return Err(e);
                }
                if left.iter().any(|rest| !rest.is_unreadable()) {
                    return Ok(Synced::Cut);
                }
            }
        }
        Ok(match is_partial(&rests) {
            true => Synced::Partly,
            false => Synced::Read,
        })
    }

    /// Since when messages are new, and not history: the end of the first walk.
    /// In a conversation void does not know, which it may have missed for a
    /// while, nothing since then was seen.
    fn listening_since(&self) -> anyhow::Result<i64> {
        if let Some(since) = self.number(LISTENING_KEY)? {
            return Ok(since);
        }
        // Synced by a version that did not keep it.
        let mut marks = Vec::new();
        for schedule in &SCHEDULE {
            if matches!(schedule.part, Part::Conversations(_)) {
                marks.extend(self.number(&format!("{}_after_ms", schedule.key))?);
            }
        }
        let since = marks.into_iter().min().unwrap_or_else(|| days_ago(1));
        if self
            .number(&format!("{}_backfill_done", SCHEDULE[0].key))?
            .is_some()
        {
            self.set_number(LISTENING_KEY, since)?;
        }
        Ok(since)
    }

    /// Whether the walks read a conversation void does not know when they see
    /// it. The others are left to `native_history`.
    fn is_missed(&self, conversation: &voyager::Conversation) -> anyhow::Result<bool> {
        let since = self.listening_since()?.max(days_ago(DEFAULT_BACKFILL_DAYS));
        Ok(conversation.last_activity_at >= since)
    }

    fn rests(&self, id: &str) -> anyhow::Result<Vec<Rest>> {
        let key = format!("{REST_KEY}{id}");
        let stored = self.db.get_sync_state(self.connection_id, &key)?;
        let rests = stored.and_then(|json| serde_json::from_str(&json).ok());
        Ok(rests.unwrap_or_default())
    }

    fn is_history_under_way(&self) -> anyhow::Result<bool> {
        let pass = self
            .db
            .get_sync_state(self.connection_id, native_history::PASS_KEY)?;
        Ok(pass.is_some())
    }

    /// Whether a conversation was not read back to `oldest`.
    pub(super) fn has_history_left(&self, oldest: i64) -> anyhow::Result<bool> {
        let is_left = |rest: &Rest| rest.history && !rest.is_unreadable();
        for (connection, key, value) in self.db.list_sync_states()? {
            if connection != self.connection_id {
                continue;
            }
            let left = if key.starts_with(REST_KEY) {
                serde_json::from_str::<Vec<Rest>>(&value).is_ok_and(|r| r.iter().any(is_left))
            } else {
                key.starts_with(FROM_KEY)
                    && value
                        .parse::<i64>()
                        .is_ok_and(|from| from > oldest + HOUR_MS)
            };
            if left {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn set_rests(&self, id: &str, rests: &[Rest]) -> anyhow::Result<()> {
        let key = format!("{REST_KEY}{id}");
        if rests.is_empty() {
            self.db
                .retain_sync_state(self.connection_id, |k| k != key)?;
        } else {
            let json = serde_json::to_string(rests)?;
            self.db.set_sync_state(self.connection_id, &key, &json)?;
        }
        Ok(())
    }

    /// Read and store the messages of `span`, most recent page first. Returns
    /// what is left of it, the oldest last: what void does not understand, and
    /// what it did not read when it had to stop after the first page. The error
    /// that stopped it, if there is one, comes with it.
    ///
    /// `old`: they are read after more recent ones, and change nothing of
    /// where the conversation is.
    async fn read(
        &self,
        reading: &Reading<'_>,
        span: Rest,
        old: bool,
    ) -> anyhow::Result<(Vec<Rest>, Option<anyhow::Error>)> {
        let urn = &reading.conversation.entity_urn;
        let mut messages = Vec::new();
        let read_at = unix_now();
        let mut page = self.client.messages_before(urn, span.before).await?;
        let mut cursor: Option<String> = None;
        let mut skipped = 0;
        let mut is_cut = false;
        let mut stopped = None;
        loop {
            skipped += page.skipped;
            let reached = page.elements.iter().any(|m| m.delivered_at < span.since);
            let empty = page.elements.is_empty() && page.skipped == 0;
            messages.extend(page.elements);
            let previous = page.metadata.prev_cursor.filter(|c| !c.is_empty());
            let Some(previous) =
                previous.filter(|p| !reached && !empty && cursor.as_ref() != Some(p))
            else {
                break;
            };
            if reading.history && !self.client.has_spare_reads().await {
                is_cut = true;
                break;
            }
            match self.client.messages_previous(urn, &previous).await {
                Ok(next) => {
                    page = next;
                }
                Err(e) => {
                    is_cut = true;
                    stopped = Some(e.into());
                    break;
                }
            }
            cursor = Some(previous);
        }
        messages.sort_by_key(|m| m.delivered_at);
        let first = messages.first().map(|m| m.delivered_at);
        self.store_messages(reading, &messages, span, old, read_at)?;
        let read_from = if is_cut {
            // Again those of that millisecond, but always further.
            first.map_or(span.before, |at| at + 1).min(span.before - 1)
        } else {
            span.since
        };
        let mut left = Vec::new();
        if skipped > 0 {
            left.push(Rest {
                since: read_from.max(span.since),
                tries: span.tries + 1,
                tried_at: now_ms(),
                ..span
            });
        }
        if is_cut {
            left.push(Rest {
                before: read_from,
                tries: 0,
                ..span
            });
        }
        Ok((left, stopped))
    }

    fn store_messages(
        &self,
        reading: &Reading<'_>,
        messages: &[voyager::Message],
        span: Rest,
        old: bool,
        read_at: i64,
    ) -> anyhow::Result<()> {
        let conversation = reading.conversation;
        let wanted =
            |at: i64| (at >= span.since || conversation.is_request()) && (!old || at < span.before);
        // Message senders may come without their name.
        let participants: HashMap<_, _> = conversation
            .conversation_participants
            .iter()
            .map(|p| (p.id(), p))
            .collect();
        // Older messages must not bring an archived conversation back, nor
        // must a message of the user, who archives what is dealt with.
        let last = self.db.last_message_in_conversation(&reading.conv.id)?;
        let mut out_of_inbox = last.map_or(!reading.first, |m| m.is_archived);
        let archived_there = reading.category == Category::Archived;
        let hidden =
            archived_there && (old || reading.history || !self.must_show(reading, out_of_inbox)?);
        let mut shown = false;
        for message in messages {
            self.refresh_reactions(message.id(), message.reactions(), read_at)?;
            if !wanted(message.delivered_at) || message.is_recalled() || message.id().is_empty() {
                continue;
            }
            let own = message.sender.id() == self.me.id();
            // It came once the list was read, which says nothing about it.
            let since_list = message.delivered_at > conversation.last_activity_at + 1000;
            let is_news = span
                .news_from
                .is_some_and(|from| message.delivered_at >= from);
            let archived = if old && is_news && !own {
                // As the more recent ones, unless the user archived them since.
                out_of_inbox
            } else if old || own {
                archived_there || out_of_inbox
            } else {
                hidden && !since_list
            };
            let store = || self.store(message, reading.conv, conversation, archived, &participants);
            let new = if is_news {
                store()?
            } else {
                void_core::hooks::without_hooks_sync(store)?
            };
            if new && !archived {
                out_of_inbox = false;
                shown = archived_there;
            }
        }
        if shown {
            let key = format!("{SHOWN_KEY}{}", conversation.id());
            self.set_number(&key, conversation.last_activity_at)?;
        }
        if !old {
            self.db
                .set_unread_count(&reading.conv.id, conversation.unread())?;
        }
        Ok(())
    }

    /// Whether the new messages of a conversation that is archived on LinkedIn
    /// go to the inbox: it may have been archived before anyone saw them. Void
    /// does so when a message comes after its last poll. When in doubt, they
    /// are shown.
    fn must_show(&self, reading: &Reading<'_>, out_of_inbox: bool) -> anyhow::Result<bool> {
        if reading.first {
            // The first import is history.
            let imported = self.number("linkedin_native_archived_backfill_done")?;
            return Ok(imported.is_some() && !was_opened(reading.conversation));
        }
        Ok(out_of_inbox || !was_opened(reading.conversation))
    }

    /// Whether void has the conversation, but not in the inbox.
    fn is_out_of_inbox(&self, conversation: &voyager::Conversation) -> anyhow::Result<bool> {
        let id = self.conversation_id(conversation);
        let last = self.db.last_message_in_conversation(&id)?;
        Ok(last.is_some_and(|message| message.is_archived))
    }

    /// Archive a conversation that was archived on LinkedIn, once void has all
    /// its messages. Not one that may have been without being opened, nor one
    /// that the user is putting back in the inbox.
    fn follow_archive(&self, conversation: &voyager::Conversation) -> anyhow::Result<()> {
        let last = conversation.last_activity_at;
        let number = |prefix: &str| self.number(&format!("{prefix}{}", conversation.id()));
        if !was_opened(conversation)
            || number(SEEN_KEY)?.is_none_or(|seen| seen < last)
            || number(SHOWN_KEY)?.is_some_and(|shown| shown >= last)
        {
            return Ok(());
        }
        let id = self.conversation_id(conversation);
        let change = self.db.remote_change(&id)?;
        if change.is_some_and(|c| c.kind == ChangeKind::Unarchive) {
            return Ok(());
        }
        if self.db.set_conversation_archived(&id, true)? > 0 {
            info!(conversation_id = %id, "archived on LinkedIn");
        }
        Ok(())
    }

    /// Whether void misses the last messages of a conversation though it has read
    /// its list since: it was in another one then.
    fn is_behind(&self, conversation: &voyager::Conversation, oldest: i64) -> anyhow::Result<bool> {
        let last = conversation.last_activity_at;
        if last < oldest {
            return Ok(false);
        }
        let id = conversation.id();
        if self
            .rests(id)?
            .iter()
            .any(|rest| !rest.history || rest.is_unreadable())
        {
            return Ok(true);
        }
        let seen = self.number(&format!("{SEEN_KEY}{id}"))?;
        match seen {
            Some(seen) => Ok(seen < last),
            None => self.is_missed(conversation),
        }
    }

    /// Returns whether the message is new.
    fn store(
        &self,
        message: &voyager::Message,
        conv: &Conversation,
        conversation: &voyager::Conversation,
        archived: bool,
        participants: &HashMap<&str, &voyager::Participant>,
    ) -> anyhow::Result<bool> {
        let id = message.id();
        let external_id = format!("linkedin_{}_{id}", self.connection_id);
        let body = message.text();
        // Stored before and not edited since.
        let known = self
            .db
            .find_message_by_external_id(self.connection_id, &external_id)?;
        if known.as_ref().is_some_and(|m| m.body == body) {
            return Ok(false);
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
        let own = sender_id == self.me.id();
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
        let new = self.db.upsert_message(&stored)?;
        if new {
            let direction = if own { "sent" } else { "new" };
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
        Ok(new)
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
            memory: Box::leak(Box::default()),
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

    /// The list of conversations, and the messages of `2-c`: `(id, sender, at)`.
    async fn mount_conversation(server: &MockServer, messages: &[(&str, &str, i64)]) {
        server.reset().await;
        let last = messages.iter().map(|m| m.2).max().unwrap();
        mount_inbox(server, &["2-c"], last).await;
        let elements: Vec<_> = messages
            .iter()
            .map(|(id, sender, at)| {
                json!({"entityUrn": format!("urn:li:msg_message:(urn:li:fsd_profile:ME,{id})"),
                       "body": {"text": "hello"}, "deliveredAt": at, "sender": {"entityUrn":
                        format!("urn:li:msg_messagingParticipant:urn:li:fsd_profile:{sender}")}})
            })
            .collect();
        Mock::given(method("GET"))
            .and(query_param_contains("queryId", "messengerMessages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                "messengerMessagesByAnchorTimestamp": {"elements": elements}}})))
            .mount(server)
            .await;
    }

    fn is_archived(db: &Database, id: &str) -> bool {
        let message = db.find_message_by_external_id("li", &format!("linkedin_li_{id}"));
        message.unwrap().unwrap().is_archived
    }

    /// The user replies, then archives, but LinkedIn takes the archive later:
    /// their own reply is read in between. An answer brings it back.
    #[tokio::test]
    async fn a_reply_of_the_user_does_not_cancel_an_archive_that_waits() {
        use void_core::db::{ChangeKind, NewChange};
        let server = MockServer::start().await;
        let at = chrono::Utc::now().timestamp_millis() - 120_000;
        let messages = [
            ("bob-1", "BOB", at),
            ("me-1", "ME", at + 10_000),
            ("bob-2", "BOB", at + 20_000),
            ("me-2", "ME", at + 30_000),
        ];
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);
        let client = client(&server, 100);
        mount_conversation(&server, &messages[..1]).await;
        walk(&client, &db).poll(15).await.unwrap();

        let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
        db.set_hook_runner(runner);
        db.set_conversation_archived("li-2-c", true).unwrap();
        let archive = NewChange {
            reaction: None,
            conversation_id: "li-2-c".into(),
            connection_id: "li".into(),
            external_id: "linkedin_li_2-c".into(),
            kind: ChangeKind::Archive,
            data: None,
            archived_up_to: at / 1000,
            from_inbox: true,
        };
        db.request_change(&archive, Some(i64::MAX), 0).unwrap();
        mount_conversation(&server, &messages[..2]).await;
        walk(&client, &db).poll(15).await.unwrap();
        assert!(is_archived(&db, "me-1"));
        assert!(db.remote_change("li-2-c").unwrap().is_some());

        mount_conversation(&server, &messages).await;
        walk(&client, &db).poll(15).await.unwrap();
        assert!(!is_archived(&db, "bob-2") && !is_archived(&db, "me-2"));
        assert!(db.remote_change("li-2-c").unwrap().is_none());
        // Nor does it run the hooks, which may have sent it.
        assert_eq!(runs.settled_runs().await, ["li-bob-2"]);
    }

    /// The pages of the archived list, of conversations `(id, at, read)`, each
    /// with one message of Bob at that time.
    async fn mount_archive(server: &MockServer, pages: &[&[(&str, i64, bool)]]) {
        server.reset().await;
        for (i, conversations) in pages.iter().enumerate().rev() {
            let elements: Vec<_> = conversations
                .iter()
                .map(|(id, at, read)| {
                    json!({"entityUrn":
                               format!("urn:li:msg_conversation:(urn:li:fsd_profile:ME,{id})"),
                           "lastActivityAt": at, "read": read})
                })
                .collect();
            let next = (i + 1 < pages.len()).then(|| format!("c{}", i + 1));
            let mut list = Mock::given(category_is("ARCHIVE"));
            if i > 0 {
                list = list.and(query_param_contains(
                    "variables",
                    format!("nextCursor:c{i})"),
                ));
            }
            list.respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                "messengerConversationsByCategoryQuery": {
                    "metadata": {"nextCursor": next}, "elements": elements}}})))
                .with_priority(if i > 0 { 1 } else { 2 })
                .mount(server)
                .await;
            for (id, at, _) in *conversations {
                let message = json!({
                    "entityUrn": format!("urn:li:msg_message:(urn:li:fsd_profile:ME,{id}-{at})"),
                    "body": {"text": "hello"}, "deliveredAt": at, "sender":
                        {"entityUrn": "urn:li:msg_messagingParticipant:urn:li:fsd_profile:BOB"}});
                Mock::given(query_param_contains("queryId", "messengerMessages"))
                    .and(query_param_contains("variables", format!(",{id})")))
                    .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                        "messengerMessagesByAnchorTimestamp": {"elements": [message]}}})))
                    .mount(server)
                    .await;
            }
        }
    }

    /// Conversations in the inbox of void, read up to `at`.
    fn known(db: &Database, ids: &[&str], at: i64) {
        for id in ids {
            let conv = format!("li-{id}");
            let external = format!("linkedin_li_{id}");
            let mut stored = void_core::test_fixtures::make_conversation(&conv, "li", &external);
            stored.connector = CONNECTOR_ID.into();
            stored.last_message_at = Some(at / 1000);
            db.upsert_conversation(&stored).unwrap();
            db.upsert_message(&Message {
                timestamp: at / 1000,
                ..Message::new(
                    CONNECTOR_ID,
                    "li",
                    &conv,
                    format!("li-{id}-{at}"),
                    format!("linkedin_li_{id}-{at}"),
                )
            })
            .unwrap();
            db.set_sync_state("li", &format!("{SEEN_KEY}{id}"), &at.to_string())
                .unwrap();
        }
    }

    async fn walk_archive(server: &MockServer, db: &Database) {
        let client = client(server, 100);
        let walk = walk(&client, db);
        let done = "linkedin_native_archived_backfill_done";
        db.set_sync_state("li", done, "1").unwrap();
        let key = "linkedin_native_archived";
        let oldest = days_ago(15);
        assert!(walk.walk(Category::Archived, key, oldest).await.unwrap());
    }

    /// Bob wrote after the last poll, then void archived the conversation.
    #[tokio::test]
    async fn an_archive_does_not_hide_a_message_nobody_saw() {
        let server = MockServer::start().await;
        let db = Database::open_in_memory().unwrap();
        let before = days_ago(0) - 100_000;
        known(&db, &["2-void", "2-swiped", "2-opened"], before);
        db.set_conversation_archived("li-2-void", true).unwrap();
        let at = before + 50_000;
        let list = [
            ("2-void", at, true),
            // Archived by the user on LinkedIn, without and after opening it.
            ("2-swiped", at, false),
            ("2-opened", at, true),
            // New since the last walk.
            ("2-new", at, false),
        ];
        // Nor does the walk of the next day.
        for _ in 0..2 {
            mount_archive(&server, &[&list]).await;
            walk_archive(&server, &db).await;
            for (id, archived) in [
                ("2-void", false),
                ("2-swiped", false),
                ("2-opened", true),
                ("2-new", false),
            ] {
                assert_eq!(is_archived(&db, &format!("{id}-{at}")), archived, "{id}");
            }
        }
        assert!(is_archived(&db, &format!("2-opened-{before}")));

        // The user archives it: it does not come back.
        db.set_conversation_archived("li-2-void", true).unwrap();
        walk_archive(&server, &db).await;
        assert!(is_archived(&db, &format!("2-void-{at}")));
    }

    /// The list is read, then the messages of its conversations, some minutes
    /// later: Bob may write in between.
    #[tokio::test]
    async fn a_message_that_comes_during_the_walk_is_not_archived() {
        let server = MockServer::start().await;
        let db = Database::open_in_memory().unwrap();
        let before = days_ago(0) - 200_000;
        known(&db, &["2-c"], before);
        let at = before + 50_000;
        mount_archive(&server, &[&[("2-c", at, true)]]).await;
        let message = |at: i64| {
            json!({"entityUrn": format!("urn:li:msg_message:(urn:li:fsd_profile:ME,m-{at})"),
                   "body": {"text": "hello"}, "deliveredAt": at, "sender":
                       {"entityUrn": "urn:li:msg_messagingParticipant:urn:li:fsd_profile:BOB"}})
        };
        Mock::given(query_param_contains("queryId", "messengerMessages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                "messengerMessagesByAnchorTimestamp": {
                    "elements": [message(at), message(at + 60_000)]}}})))
            .with_priority(1)
            .mount(&server)
            .await;
        // The next walk still finds the former list.
        for _ in 0..2 {
            walk_archive(&server, &db).await;
            assert!(is_archived(&db, &format!("m-{at}")));
            assert!(!is_archived(&db, &format!("m-{}", at + 60_000)));
        }
    }

    /// `void unarchive` while the messages of the list are read: what LinkedIn
    /// said of it before is no longer true.
    #[tokio::test]
    async fn a_conversation_brought_back_during_the_walk_stays() {
        let server = MockServer::start().await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        let before = days_ago(0) - 200_000;
        known(&db, &["2-c"], before);
        db.set_conversation_archived("li-2-c", true).unwrap();
        // The user had answered on LinkedIn.
        let at = before + 50_000;
        mount_archive(&server, &[&[("2-c", at, true)]]).await;
        let user = db.clone();
        Mock::given(query_param_contains("queryId", "messengerMessages"))
            .respond_with(move |_: &wiremock::Request| {
                user.set_conversation_archived("li-2-c", false).unwrap();
                let message = json!({
                    "entityUrn": "urn:li:msg_message:(urn:li:fsd_profile:ME,answer)",
                    "body": {"text": "hello"}, "deliveredAt": at, "sender":
                        {"entityUrn": "urn:li:msg_messagingParticipant:urn:li:fsd_profile:ME"}});
                ResponseTemplate::new(200).set_body_json(json!({"data": {
                    "messengerMessagesByAnchorTimestamp": {"elements": [message]}}}))
            })
            .with_priority(1)
            .mount(&server)
            .await;
        walk_archive(&server, &db).await;
        assert!(!is_archived(&db, &format!("2-c-{before}")));
    }

    /// Archived on LinkedIn once void had read them, whatever their place.
    #[tokio::test]
    async fn an_archive_made_on_linkedin_is_followed() {
        use void_core::db::NewChange;
        let server = MockServer::start().await;
        let db = Database::open_in_memory().unwrap();
        let (recent, old) = (days_ago(0) - 100_000, days_ago(5));
        known(&db, &["2-recent", "2-back", "2-unread"], recent);
        known(&db, &["2-old", "2-kept"], old);
        db.set_sync_state(
            "li",
            "linkedin_native_archived_after_ms",
            &days_ago(1).to_string(),
        )
        .unwrap();
        // LinkedIn does not have it yet.
        let unarchive = NewChange {
            reaction: None,
            conversation_id: "li-2-back".into(),
            connection_id: "li".into(),
            external_id: "linkedin_li_2-back".into(),
            kind: ChangeKind::Unarchive,
            data: None,
            archived_up_to: 0,
            from_inbox: false,
        };
        db.request_change(&unarchive, Some(i64::MAX), 0).unwrap();
        let filler = [("2-x", days_ago(3), true)];
        mount_archive(
            &server,
            &[
                &[
                    ("2-recent", recent, true),
                    ("2-back", recent, true),
                    ("2-unread", recent, false),
                    ("2-x", days_ago(2), true),
                ],
                &filler,
                &[("2-old", old, true)],
                &[("2-y", days_ago(20), true)],
                &filler,
            ],
        )
        .await;
        walk_archive(&server, &db).await;
        for (id, at, archived) in [
            ("2-recent", recent, true),
            ("2-back", recent, false),
            ("2-unread", recent, false),
            ("2-old", old, true),
            ("2-kept", old, false),
        ] {
            assert_eq!(is_archived(&db, &format!("{id}-{at}")), archived, "{id}");
        }
        // Not further than the window.
        assert_eq!(server.received_requests().await.unwrap().len(), 4);
    }

    #[test]
    fn what_is_kept_of_deleted_conversations_is_forgotten() {
        let server = "http://127.0.0.1:1";
        let session = Session::parse("li_at=a; JSESSIONID=b").ok().unwrap();
        let client = VoyagerClient::new(server, session, Limits::default(), None).unwrap();
        let db = Database::open_in_memory().unwrap();
        let old = days_ago(60);
        known(&db, &["2-old"], old);
        known(&db, &["2-recent"], days_ago(5));
        db.prune_messages_before(days_ago(1) / 1000).unwrap();
        known(&db, &["2-kept"], old);
        for id in ["2-old", "2-kept", "2-recent"] {
            db.set_sync_state("li", &format!("{FROM_KEY}{id}"), "1")
                .unwrap();
        }
        db.set_sync_state("other", &format!("{SEEN_KEY}2-old"), "1")
            .unwrap();
        walk(&client, &db).forget_deleted(days_ago(15)).unwrap();
        let mut keys: Vec<_> = db.list_sync_states().unwrap();
        keys.sort();
        let keys: Vec<_> = keys
            .iter()
            .map(|(connection, key, _)| {
                format!(
                    "{connection} {}",
                    key.trim_start_matches("linkedin_native_")
                )
            })
            .collect();
        assert_eq!(
            keys,
            [
                "li from_2-kept",
                "li from_2-recent",
                "li seen_2-kept",
                "li seen_2-recent",
                "other seen_2-old"
            ]
        );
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

    /// The same long after its last message, as long as it is in the page of
    /// the list that each poll reads.
    #[tokio::test]
    async fn an_older_conversation_read_on_linkedin_is_followed() {
        let server = MockServer::start().await;
        let at = days_ago(2);
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);
        known(&db, &["2-c"], at);
        db.set_unread_count("li-2-c", 1).unwrap();
        for (key, value) in [("backfill_done", 1), ("after_ms", days_ago(1))] {
            let key = format!("linkedin_native_{key}");
            db.set_sync_state("li", &key, &value.to_string()).unwrap();
        }
        let element = json!({"lastActivityAt": at, "unreadCount": 0,
            "entityUrn": "urn:li:msg_conversation:(urn:li:fsd_profile:ME,2-c)"});
        Mock::given(query_param_contains("queryId", "messengerConversations"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                "messengerConversationsByCategoryQuery": {"elements": [element]}}})))
            .mount(&server)
            .await;
        walk(&client(&server, 100), &db).poll(15).await.unwrap();
        let conversation = db.get_conversation("li-2-c").unwrap().unwrap();
        assert_eq!(conversation.unread_count, Some(0));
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

    /// `count` messages of `2-c`, one a minute, the last one at `last`, by pages of 20.
    async fn mount_long_conversation(server: &MockServer, count: i64, last: i64) {
        mount_odd_conversation(server, count, last, 0).await;
    }

    /// The same, where void does not understand the message of `odd`.
    async fn mount_odd_conversation(server: &MockServer, count: i64, last: i64, odd: i64) {
        mount_inbox(server, &["2-c"], last).await;
        Mock::given(method("GET"))
            .and(query_param_contains("queryId", "messengerMessages"))
            .respond_with(move |r: &wiremock::Request| {
                let query = r.url.query_pairs().find(|(k, _)| k == "variables");
                let variables = query.unwrap().1.into_owned();
                let field = |name: &str| {
                    let value = variables.split(&format!("{name}:")).nth(1)?;
                    value.split([',', ')']).next()?.parse::<i64>().ok()
                };
                let before = field("prevCursor").or(field("deliveredAt")).unwrap();
                let times = (0..count).map(|i| last - i * 60_000);
                let page: Vec<_> = times.filter(|at| *at < before).take(20).collect();
                let elements: Vec<_> = page
                    .iter()
                    .map(|at| {
                        let time = if *at == odd { "sentAt" } else { "deliveredAt" };
                        json!({"entityUrn":
                                   format!("urn:li:msg_message:(urn:li:fsd_profile:ME,m{at})"),
                               "body": {"text": "hello"}, time: at})
                    })
                    .collect();
                let cursor = page.last().map(i64::to_string);
                let page = json!({"metadata": {"prevCursor": cursor}, "elements": elements});
                let name = match field("prevCursor") {
                    Some(_) => "messengerMessagesByConversation",
                    None => "messengerMessagesByAnchorTimestamp",
                };
                ResponseTemplate::new(200).set_body_json(json!({"data": {name: page}}))
            })
            .mount(server)
            .await;
    }

    /// More pages than the requests of an hour: each hour reads some more, and
    /// what is archived meanwhile stays archived.
    #[tokio::test]
    async fn a_long_conversation_is_read_over_several_hours() {
        let server = MockServer::start().await;
        let last = chrono::Utc::now().timestamp_millis() - 1_000;
        mount_long_conversation(&server, 200, last).await;
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);
        let stored = || db.list_messages("li-2-c", i64::MAX, None, None).unwrap();
        let mut hours = 0;
        loop {
            hours += 1;
            let before = stored().len();
            // The list of conversations, then three pages.
            let client = client(&server, 4);
            match walk(&client, &db).poll(15).await {
                Ok(()) => break,
                Err(e) => assert!(matches!(
                    e.downcast_ref(),
                    Some(LinkedInError::Paused { .. })
                )),
            }
            assert!(stored().len() >= before + 50, "no progress in hour {hours}");
            assert!(hours < 5);
            db.set_conversation_archived("li-2-c", true).unwrap();
        }
        assert_eq!((stored().len(), hours), (200, 4));
        assert!(stored().iter().all(|m| m.is_archived));
        assert!(db
            .get_sync_state("li", "linkedin_native_rest_2-c")
            .unwrap()
            .is_none());

        // Over: nothing but the list.
        let before = server.received_requests().await.unwrap().len();
        walk(&client(&server, 4), &db).poll(15).await.unwrap();
        let after = server.received_requests().await.unwrap().len();
        assert_eq!(after - before, 1);
    }

    /// The clock of the computer is a little late on LinkedIn's: the message is
    /// listed, and must be asked for, not only marked as read.
    #[tokio::test]
    async fn a_message_from_the_future_is_read() {
        let server = MockServer::start().await;
        let last = days_ago(0) + 30_000;
        mount_long_conversation(&server, 1, last).await;
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);
        walk(&client(&server, 100), &db).poll(15).await.unwrap();
        let stored = db.list_messages("li-2-c", i64::MAX, None, None).unwrap();
        assert_eq!(stored.len(), 1);
    }

    /// The window was made larger, and Bob writes in an old conversation before
    /// the history was read up to there.
    #[tokio::test]
    async fn the_history_of_a_new_conversation_runs_no_hook() {
        let server = MockServer::start().await;
        let last = chrono::Utc::now().timestamp_millis() - 1_000;
        mount_conversation(
            &server,
            &[
                ("old-1", "BOB", days_ago(40)),
                ("old-2", "BOB", days_ago(39)),
                ("new", "BOB", last),
            ],
        )
        .await;
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);
        for (key, value) in [("backfill_done", 1), ("after_ms", last - HOUR_MS)] {
            let key = format!("linkedin_native_{key}");
            db.set_sync_state("li", &key, &value.to_string()).unwrap();
        }
        let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
        db.set_hook_runner(runner);
        walk(&client(&server, 100), &db).poll(90).await.unwrap();
        let stored = db.list_messages("li-2-c", i64::MAX, None, None).unwrap();
        assert_eq!(stored.len(), 3);
        assert_eq!(runs.settled_runs().await, ["li-new"]);
    }

    /// A window with more pages of conversations than the requests of an hour.
    #[tokio::test]
    async fn a_first_sync_of_a_large_window_ends() {
        let server = MockServer::start().await;
        let last = days_ago(0) - HOUR_MS;
        // One conversation a day.
        Mock::given(query_param_contains("queryId", "messengerConversations"))
            .respond_with(move |r: &wiremock::Request| {
                let query = r.url.query_pairs().find(|(k, _)| k == "variables");
                let variables = query.unwrap().1.into_owned();
                let cursor = variables.split("nextCursor:c").nth(1);
                let page = cursor.map_or(0, |c| c.trim_end_matches(')').parse::<i64>().unwrap());
                let elements: Vec<_> = (page * 5..page * 5 + 5)
                    .map(|i| {
                        json!({"entityUrn":
                                   format!("urn:li:msg_conversation:(urn:li:fsd_profile:ME,2-{i})"),
                               "lastActivityAt": last - i * DAY_MS})
                    })
                    .collect();
                let next = (page < 11).then(|| format!("c{}", page + 1));
                ResponseTemplate::new(200).set_body_json(json!({"data": {
                    "messengerConversationsByCategoryQuery": {
                        "metadata": {"nextCursor": next}, "elements": elements}}}))
            })
            .mount(&server)
            .await;
        Mock::given(query_param_contains("queryId", "messengerMessages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                "messengerMessagesByAnchorTimestamp": {"elements": []}}})))
            .mount(&server)
            .await;
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);
        for schedule in &SCHEDULE[1..] {
            let key = format!("{}_backfill_done", schedule.key);
            db.set_sync_state("li", &key, "1").unwrap();
        }
        let number = |key: &str| db.get_sync_state("li", key).unwrap();
        let mut hours = 0;
        while number("linkedin_native_history_from_ms").is_none() {
            hours += 1;
            assert!(hours < 60, "the first sync does not end");
            let polled = walk(&client(&server, 10), &db).poll(60).await;
            if hours == 3 {
                assert!(polled.is_ok(), "new messages are waited for");
            }
        }
        let all = db.list_conversations(Some("li"), None, i64::MAX, true);
        assert_eq!(all.unwrap().len(), 60);
    }

    /// A message void does not understand must not have hundreds of others read
    /// again each hour.
    #[tokio::test]
    async fn a_long_conversation_with_an_unreadable_message_ends() {
        let server = MockServer::start().await;
        let last = chrono::Utc::now().timestamp_millis() - 1_000;
        mount_odd_conversation(&server, 500, last, last - 60_000).await;
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);
        let mut hours = 1;
        // The list of conversations, then 14 of the 25 pages.
        while walk(&client(&server, 15), &db).poll(15).await.is_err() {
            hours += 1;
            assert!(hours < 5);
        }
        let stored = db.list_messages("li-2-c", i64::MAX, None, None).unwrap();
        assert_eq!((stored.len(), hours), (499, 2));
    }

    /// More new messages than the requests left: the others are new too when
    /// they are read, for the hooks and in the inbox.
    #[tokio::test]
    async fn new_messages_read_in_two_goes_are_all_new() {
        for category in [Category::Primary, Category::Archived] {
            let server = MockServer::start().await;
            let last = chrono::Utc::now().timestamp_millis() - 1_000;
            let before = last - 50 * 60_000;
            let db = Database::open_in_memory().unwrap();
            known(&db, &["2-c"], before);
            let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
            db.set_hook_runner(runner);
            // 50 since then, of someone else.
            mount_long_conversation(&server, 50, last).await;
            for (hour, stored) in [(1, 40), (2, 50)] {
                let client = client(&server, 3);
                let walk = walk(&client, &db);
                let read = walk.walk(category, "key", days_ago(15)).await;
                assert_eq!(read.is_ok(), hour == 2);
                let all = db.list_messages("li-2-c", i64::MAX, None, None).unwrap();
                assert_eq!(all.len(), 1 + stored);
                assert!(all.iter().all(|m| !m.is_archived), "{category:?}");
            }
            assert_eq!(runs.settled_runs().await.len(), 50, "{category:?}");
        }
    }

    /// Messages void does not understand fill a page: it goes on past them.
    #[tokio::test]
    async fn an_unreadable_page_does_not_hide_the_older_ones() {
        let server = MockServer::start().await;
        let last = days_ago(0) - 60_000;
        mount_inbox(&server, &["2-c"], last).await;
        let urn = |id: &str| format!("urn:li:msg_message:(urn:li:fsd_profile:ME,{id})");
        for (name, message, cursor) in [
            (
                "messengerMessagesByAnchorTimestamp",
                json!({"entityUrn": urn("odd"), "sentAt": last}),
                Some("older"),
            ),
            (
                "messengerMessagesByConversation",
                json!({"entityUrn": urn("fine"), "deliveredAt": last - 60_000}),
                None,
            ),
        ] {
            let page = json!({"metadata": {"prevCursor": cursor}, "elements": [message]});
            let mut mock = Mock::given(query_param_contains("queryId", "messengerMessages"));
            if cursor.is_none() {
                mock = mock.and(query_param_contains("variables", "prevCursor:older"));
            }
            mock.respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data": {name: page}})),
            )
            .with_priority(if cursor.is_none() { 1 } else { 2 })
            .mount(&server)
            .await;
        }
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);
        walk(&client(&server, 100), &db).poll(15).await.unwrap();
        assert!(!is_archived(&db, "fine"));
    }

    /// The same for a conversation void does not know yet, but for what was
    /// there before void.
    #[tokio::test]
    async fn a_new_conversation_read_in_two_goes_is_news() {
        let server = MockServer::start().await;
        let last = days_ago(0) - 1_000;
        mount_long_conversation(&server, 50, last).await;
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);
        let since = last - 44 * 60_000 - 1;
        for (key, value) in [("backfill_done", 1), ("after_ms", since)] {
            let key = format!("linkedin_native_{key}");
            db.set_sync_state("li", &key, &value.to_string()).unwrap();
        }
        let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
        db.set_hook_runner(runner);
        for is_over in [false, true] {
            let polled = walk(&client(&server, 3), &db).poll(15).await;
            assert_eq!(polled.is_ok(), is_over);
        }
        let stored = db.list_messages("li-2-c", i64::MAX, None, None).unwrap();
        assert_eq!(stored.len(), 50);
        assert_eq!(runs.settled_runs().await.len(), 45);
    }

    /// Archived on LinkedIn, then brought back there, a conversation takes its
    /// former place in a list that void has read since.
    #[tokio::test]
    async fn a_conversation_that_changed_lists_is_read() {
        let server = MockServer::start().await;
        let at = days_ago(0) - 2 * HOUR_MS;
        mount_conversation(&server, &[("bob", "BOB", at)]).await;
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);
        for (key, value) in [
            ("backfill_done", 1),
            ("after_ms", at + HOUR_MS),
            ("listening_since_ms", at - HOUR_MS),
        ] {
            let key = format!("linkedin_native_{key}");
            db.set_sync_state("li", &key, &value.to_string()).unwrap();
        }
        walk(&client(&server, 100), &db).poll(15).await.unwrap();
        assert!(!is_archived(&db, "bob"));
    }

    /// The history leaves half of the requests, also within a conversation.
    #[tokio::test]
    async fn a_long_history_only_uses_spare_requests() {
        let server = MockServer::start().await;
        let last = days_ago(20);
        mount_long_conversation(&server, 200, last).await;
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);
        for schedule in &SCHEDULE {
            let key = format!("{}_backfill_done", schedule.key);
            db.set_sync_state("li", &key, "1").unwrap();
        }
        let now = days_ago(0).to_string();
        db.set_sync_state("li", "linkedin_native_after_ms", &now)
            .unwrap();
        let stored = || {
            db.list_messages("li-2-c", i64::MAX, None, None)
                .unwrap()
                .len()
        };
        let mut polls = 0;
        while stored() < 200 {
            polls += 1;
            assert!(polls < 10, "{} messages", stored());
            let before = server.received_requests().await.unwrap().len();
            // The inbox, the list again, then the messages.
            walk(&client(&server, 10), &db).poll(90).await.unwrap();
            let made = server.received_requests().await.unwrap().len() - before;
            assert!(made <= 5, "{made}");
        }
        assert!(polls > 1);
    }

    /// One conversation LinkedIn fails to give, and one it refuses: the
    /// others are read, as are the other lists.
    #[tokio::test]
    async fn a_failing_conversation_does_not_stop_the_others() {
        let server = MockServer::start().await;
        let at = chrono::Utc::now().timestamp_millis() - 60_000;
        mount_inbox(&server, &["2-bad", "2-ok"], at).await;
        let empty = json!({"data": {"messengerConversationsByCategoryQuery": {"elements": []}}});
        for other in ["SECONDARY_INBOX", "ARCHIVE"] {
            Mock::given(category_is(other))
                .respond_with(ResponseTemplate::new(200).set_body_json(&empty))
                .with_priority(1)
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(query_param_contains("variables", ",2-bad)"))
            .respond_with(ResponseTemplate::new(500))
            // Then it is left alone for some hours.
            .expect(3)
            .mount(&server)
            .await;
        mount_message(&server, "2-ok", at).await;
        // Neither do the posts.
        Mock::given(method("GET"))
            .and(wiremock::matchers::path(
                "/voyager/api/identity/profileUpdatesV2",
            ))
            .respond_with(ResponseTemplate::new(503))
            .expect(1)
            .mount(&server)
            .await;
        let invitations = "/voyager/api/relationships/invitationViews";
        Mock::given(method("GET"))
            .and(wiremock::matchers::path(invitations))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"elements": []})))
            .expect(1)
            .mount(&server)
            .await;
        let db = Database::open_in_memory().unwrap();
        let client = client(&server, 100);
        let walk = walk(&client, &db);
        let watermark = || db.get_sync_state("li", "linkedin_native_after_ms").unwrap();
        for failures in 1..=5 {
            walk.poll(15).await.unwrap();
            let read = walk.memory.inbox_read.load(Ordering::Relaxed);
            assert_eq!(read, failures >= 3, "{failures}");
            assert!(watermark().is_none(), "it is still to be read");
        }
        let ok = db.find_message_by_external_id("li", "linkedin_li_m-2-ok");
        assert!(ok.unwrap().is_some());
        assert!(!knows_everything(&db), "2-bad may have a reply");
    }

    fn knows_everything(db: &Database) -> bool {
        let at = db.get_sync_state("li", "caught_up_at").unwrap();
        at.is_some_and(|at| !at.is_empty())
    }

    /// R5-1: what came during the poll may not be in it, all the more so when
    /// the machine slept meanwhile.
    #[tokio::test]
    async fn a_poll_knows_the_messages_until_it_started() {
        let server = MockServer::start().await;
        let empty = json!({"data": {"messengerConversationsByCategoryQuery": {"elements": []}}});
        let slow = ResponseTemplate::new(200).set_body_json(empty);
        Mock::given(query_param_contains("queryId", "messengerConversations"))
            .respond_with(slow.set_delay(std::time::Duration::from_millis(2_100)))
            .mount(&server)
            .await;
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);
        let client = client(&server, 100);
        let started = unix_now();
        walk(&client, &db).poll(15).await.unwrap();
        let at = db.get_sync_state("li", "caught_up_at").unwrap().unwrap();
        assert!(at.parse::<i64>().unwrap() <= started + 1, "{at} {started}");
    }

    /// R4-CH-11: a reply can be in a list that could not be read, also during
    /// the polls that do not ask for it.
    #[tokio::test]
    async fn a_list_that_failed_may_hide_a_reply() {
        let server = MockServer::start().await;
        let empty = json!({"data": {"messengerConversationsByCategoryQuery": {"elements": []}}});
        Mock::given(category_is("SECONDARY_INBOX"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(2)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(query_param_contains("queryId", "messengerConversations"))
            .respond_with(ResponseTemplate::new(200).set_body_json(empty))
            .mount(&server)
            .await;
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);
        let next = "linkedin_native_other_next_ms";
        db.set_sync_state("li", next, "0").unwrap();
        let client = client(&server, 100);
        let walk = walk(&client, &db);
        // It is asked for again at once, then left alone for two hours.
        for _ in 0..3 {
            walk.poll(15).await.unwrap();
            assert!(!knows_everything(&db));
        }
        db.set_sync_state("li", next, "0").unwrap();
        walk.poll(15).await.unwrap();
        assert!(knows_everything(&db));
    }

    #[tokio::test]
    async fn a_refused_conversation_pauses_once_then_is_left_alone() {
        let server = MockServer::start().await;
        let at = chrono::Utc::now().timestamp_millis() - 60_000;
        mount_inbox(&server, &["2-bad", "2-ok"], at).await;
        Mock::given(method("GET"))
            .and(query_param_contains("variables", ",2-bad)"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        mount_message(&server, "2-ok", at).await;
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);
        let memory = Memory::default();
        let mut results = Vec::new();
        // Another client: the pause is over.
        for _ in 0..2 {
            let client = client(&server, 100);
            let walk = Walk {
                memory: &memory,
                ..walk(&client, &db)
            };
            results.push(walk.poll(15).await.is_ok());
        }
        assert_eq!(results, [false, true]);
    }

    /// What void does not understand is not a reason to read all the lists
    /// again at every poll.
    #[tokio::test]
    async fn an_unreadable_conversation_is_not_walked_to_at_every_poll() {
        let server = MockServer::start().await;
        let conversation = |id: &str, days| {
            json!({"entityUrn": format!("urn:li:msg_conversation:(urn:li:fsd_profile:ME,{id})"),
                   "lastActivityAt": days_ago(days)})
        };
        let page = |next: Option<&str>, element| {
            ResponseTemplate::new(200).set_body_json(json!({"data": {
                "messengerConversationsByCategoryQuery": {
                    "metadata": {"nextCursor": next}, "elements": [element]}}}))
        };
        Mock::given(method("GET"))
            .and(query_param_contains("variables", "nextCursor:c1"))
            .respond_with(page(None, conversation("2-odd", 3)))
            .with_priority(1)
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(query_param_contains("queryId", "messengerConversations"))
            .respond_with(page(Some("c1"), conversation("2-c", 2)))
            .expect(4)
            .mount(&server)
            .await;
        mount_message(&server, "2-c", days_ago(2)).await;
        let odd = json!({"entityUrn": "urn:li:msg_message:(urn:li:fsd_profile:ME,m)", "sentAt": 1});
        let fine = json!({"entityUrn": "urn:li:msg_message:(urn:li:fsd_profile:ME,n)",
                          "deliveredAt": days_ago(3)});
        Mock::given(method("GET"))
            .and(query_param_contains("variables", ",2-odd)"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                "messengerMessagesByAnchorTimestamp": {"elements": [odd, fine]}}})))
            .expect(2)
            .mount(&server)
            .await;
        let db = Database::open_in_memory().unwrap();
        focused_only(&db);
        let client = client(&server, 100);
        for _ in 0..3 {
            walk(&client, &db).poll(15).await.unwrap();
        }
        let key = unreadable_key("linkedin_native");
        db.set_sync_state("li", &key, "0").unwrap();
        walk(&client, &db).poll(15).await.unwrap();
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

    /// A first sync reaches the hourly limit: nothing is wrong. A pause that
    /// LinkedIn caused is.
    #[tokio::test]
    async fn only_a_pause_of_linkedin_is_unhealthy() {
        let dir = tempfile::tempdir().unwrap();
        let cookies = dir.path().join("cookies");
        std::fs::write(&cookies, "li_at=a; JSESSIONID=b").unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let c = NativeLinkedInConnector::new("li", &cookies, 60, 15);
        for (state, ok, message) in [
            (
                json!({"requests": vec![now; 40]}),
                true,
                "hourly request limit",
            ),
            (
                json!({"paused_until": now + HOUR_MS}),
                false,
                "LinkedIn limited",
            ),
        ] {
            let file = dir.path().join("cookies.limits.json");
            std::fs::write(file, state.to_string()).unwrap();
            let status = c.health_check().await.unwrap();
            assert_eq!(status.ok, ok, "{}", status.message);
            assert!(status.message.contains(message), "{}", status.message);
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
