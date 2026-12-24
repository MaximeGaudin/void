//! Messages to send later, held by void or by the service itself.
//!
//! These leave with nobody watching, so two rules come before all others: a
//! message never leaves twice, and a cancelled one never leaves. The store
//! says that a message is being sent before any request is made
//! ([`Database::claim_scheduled`]), and only a failure that proves that nothing
//! left ([`SendFailure::NotSent`]) lets it be tried again. After anything else
//! it is `unknown`, for the user to look at.
//!
//! The daemon's loop is in `sync::scheduled`. The commands use
//! [`send_now`] and [`Connector::scheduling`].

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::connector::Connector;
use crate::db::{
    Claim, ClaimFor, Database, HeldBy, ScheduledEnd, ScheduledMessage, ScheduledStatus,
};
use crate::models::{AttachedFile, Message, MessageContent};

/// What is stored of a message. A field this version does not know makes the
/// whole content unreadable: it is then refused, never sent in part. So every
/// new field is optional and left out when it is empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduledContent {
    /// The messages to send one after the other: several when the service
    /// takes one file per message.
    pub parts: Vec<ScheduledPart>,
    /// The people the user asked to notify, and `channel`, `here` or
    /// `everyone`: a new text is written with the same ones.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mention_everyone: Option<String>,
    /// Those of `mentions` that the text does not notify by itself: see
    /// [`Connector::send_mentioning`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notify: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduledPart {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<ScheduledFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub append_signature: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bcc: Option<String>,
}

/// A file void copied, in [`files_dir`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduledFile {
    /// `<n>/<name>` in the message's own folder.
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

impl ScheduledFile {
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

impl ScheduledContent {
    pub fn text_only(text: impl Into<String>) -> Self {
        Self {
            parts: vec![ScheduledPart {
                text: Some(text.into()),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    pub fn text(&self) -> &str {
        self.parts
            .iter()
            .find_map(|p| p.text.as_deref())
            .unwrap_or_default()
    }

    pub fn files(&self) -> impl Iterator<Item = &ScheduledFile> {
        self.parts.iter().flat_map(|p| &p.files)
    }

    /// Whom one of the messages has to notify: those named in its text.
    fn notified_by(&self, part: &ScheduledPart) -> Vec<String> {
        let text = part.text.as_deref().unwrap_or_default();
        let named = |id: &&String| text.contains(&crate::mentions::placeholder(id));
        self.notify.iter().filter(named).cloned().collect()
    }

    /// The same message with another text.
    pub fn with_text(&self, text: &str) -> Self {
        let mut new = self.clone();
        if let Some(first) = new.parts.first_mut() {
            first.text = Some(text.to_string());
        }
        new
    }
}

impl ScheduledPart {
    /// What the connector is given; `dir` is the message's folder.
    pub fn to_content(&self, dir: &Path) -> MessageContent {
        let mut files = self.files.iter().map(|f| AttachedFile {
            path: dir.join(&f.path),
            mime_type: f.mime_type.clone(),
        });
        match files.next() {
            None => MessageContent::Text {
                body: self.text.clone().unwrap_or_default(),
                subject: self.subject.clone(),
                append_signature: self.append_signature,
                signature_from: self.signature_from.clone(),
                cc: self.cc.clone(),
                bcc: self.bcc.clone(),
            },
            Some(first) => MessageContent::File {
                path: first.path,
                caption: self.text.clone(),
                mime_type: first.mime_type,
                subject: self.subject.clone(),
                append_signature: self.append_signature,
                signature_from: self.signature_from.clone(),
                cc: self.cc.clone(),
                bcc: self.bcc.clone(),
                more_files: files.collect(),
            },
        }
    }
}

/// Folder of the store with the files of the scheduled messages.
const FILES: &str = "scheduled";

/// A new id, also the name of a folder.
pub fn new_id() -> String {
    let random = uuid::Uuid::new_v4().simple().to_string();
    format!("sch_{}", &random[..16])
}

/// Where the files of message `id` are kept until it leaves.
pub fn files_dir(store: &Path, id: &str) -> PathBuf {
    store.join(FILES).join(id)
}

/// Remove the files of a message. Only of an id void made: the id of a service
/// is never a folder here.
pub fn remove_files(store: &Path, id: &str) {
    if !id.starts_with("sch_") || !id[4..].bytes().all(|b| b.is_ascii_alphanumeric()) {
        return;
    }
    let dir = files_dir(store, id);
    match std::fs::remove_dir_all(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            warn!(dir = %dir.display(), error = %e, "cannot remove the files of a scheduled message");
        }
        _ => {}
    }
}

/// Files of a message that did not leave are kept this long.
const KEEP_FILES_SECS: i64 = 7 * 86_400;
/// A folder without a row may belong to a command about to store the row.
const ORPHAN_AGE: Duration = Duration::from_secs(24 * 3600);

/// Remove the folders whose message left, was cancelled, was dropped with its
/// connection, or has waited too long for the user. A message in `waiting` or
/// `sending` keeps its files whatever happens.
pub fn sweep_files(db: &Database, store: &Path, now: i64) -> anyhow::Result<()> {
    let entries = match std::fs::read_dir(store.join(FILES)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    for entry in entries.flatten() {
        let Some(id) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let useless = match db.get_scheduled(&id)? {
            Some(row) => {
                let old = row.finished_at.is_some_and(|at| at < now - KEEP_FILES_SECS);
                row.status.is_over() || row.status.is_problem() && old
            }
            None => entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > ORPHAN_AGE)),
        };
        if useless {
            remove_files(store, &id);
        }
    }
    Ok(())
}

/// Whether a message left, after an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendFailure {
    /// It is certain that nothing left, and it may work later: not connected,
    /// a limit. `retry_in` is what the service asks for.
    NotSent { retry_in: Option<Duration> },
    /// The service refused it: nothing left, and trying again is useless.
    Refused,
    /// It may have left. Also for every error nobody classified.
    Unknown,
}

/// Marks an error raised before anything was sent.
#[derive(Debug, thiserror::Error)]
#[error("{0:#}")]
pub struct NotSentError(pub anyhow::Error);

/// `error`, raised before anything was sent.
pub fn not_sent(error: impl Into<anyhow::Error>) -> anyhow::Error {
    NotSentError(error.into()).into()
}

/// Marks an error by which the service said no: nothing was done.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct RefusedError(pub String);

/// The error under the mark of [`not_sent`], and whether it had one.
pub fn unmarked(error: &anyhow::Error) -> (&anyhow::Error, bool) {
    match error.downcast_ref::<NotSentError>() {
        Some(marked) => (unmarked(&marked.0).0, true),
        None => (error, false),
    }
}

/// What an error proves whatever the service: it is marked with [`not_sent`],
/// or no connection to the server could be made.
pub fn common_failure(error: &anyhow::Error) -> SendFailure {
    if error.chain().any(|e| e.is::<RefusedError>()) {
        return SendFailure::Refused;
    }
    let proven = error.chain().any(|e| {
        e.is::<NotSentError>()
            || e.downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_connect)
    });
    match proven {
        true => SendFailure::NotSent { retry_in: None },
        false => SendFailure::Unknown,
    }
}

/// A message whose time has come.
pub struct Outgoing<'a> {
    /// The recipient, or the id of the reply.
    pub target: &'a str,
    pub reply: Option<OutgoingReply<'a>>,
    pub content: MessageContent,
    /// The people to notify, whose place in the text is `@{<id>}`.
    pub mentions: Vec<String>,
}

pub struct OutgoingReply<'a> {
    pub in_thread: bool,
    /// See [`crate::db::NewScheduled::reply_address`].
    pub address: Option<&'a str>,
    /// The message it answers, when void still has it and it goes in thread.
    pub quoted: Option<&'a Message>,
}

/// Something to do with a text message the service itself holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ScheduleOp {
    Schedule {
        target: String,
        /// `target` is the id of a reply, in a thread or not.
        reply: Option<bool>,
        text: String,
        send_at: i64,
    },
    /// Change it in place. Answered by [`ScheduleReply::NotSupported`] when
    /// the service can only delete it and schedule another.
    Edit {
        target: String,
        service_id: String,
        text: String,
        send_at: i64,
    },
    /// Fails unless the service says that it will not send it.
    Delete { target: String, service_id: String },
    /// What the service holds: everything, or the messages of `known`
    /// (target and id) when it has no list of everything.
    List { known: Vec<(String, String)> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum ScheduleReply {
    Scheduled {
        service_id: String,
        /// The conversation the service found for the recipient, when it says.
        conversation: Option<String>,
    },
    Done,
    NotSupported,
    Held {
        messages: Vec<ServiceMessage>,
    },
}

/// A message the service holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceMessage {
    pub service_id: String,
    /// The connector's id of the conversation.
    pub conversation: String,
    pub text: String,
    pub send_at: i64,
}

/// Why a [`ScheduleOp`] failed, in a form that crosses the daemon's socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{error}")]
pub struct OpError {
    pub failure: SendFailure,
    pub error: String,
}

impl OpError {
    pub fn new(conn: &dyn Connector, error: &anyhow::Error) -> Self {
        Self {
            failure: conn.send_failure(error),
            error: format!("{error:#}"),
        }
    }
}

/// Whether a message may be handed to the service: it must be far enough for
/// the service not to send it at once.
pub const SERVICE_MIN_DELAY_SECS: i64 = 60;

/// Delay before the first new attempt of a message that did not leave; it
/// doubles, up to [`RETRY_MAX_SECS`].
const RETRY_INITIAL_SECS: i64 = 15;
const RETRY_MAX_SECS: i64 = 600;

/// Nothing takes longer than this: a sender still waiting then is stuck.
const SEND_LIMIT: Duration = Duration::from_secs(45 * 60);
const RENEW_EVERY: Duration = Duration::from_secs(60);

/// Send a message the caller has claimed, each part once, and write how it
/// went. An error is one of the store: the message then becomes `unknown` when
/// its claim ends.
pub async fn deliver(
    db: &Database,
    conn: &dyn Connector,
    store: &Path,
    message: &ScheduledMessage,
    max_late: i64,
    clock: &(dyn Fn() -> i64 + Sync),
) -> anyhow::Result<ScheduledMessage> {
    let content = match &message.content {
        Ok(content) => content,
        Err(e) => {
            let why = format!("this version of void cannot read this message, update void: {e}");
            return Ok(db.finish_scheduled(message, &ScheduledEnd::Failed(why), clock())?);
        }
    };
    let dir = files_dir(store, &message.id);
    let quoted = match (&message.reply_to, message.in_thread) {
        (Some(id), true) => db.get_message(id)?,
        _ => None,
    };
    let mut sent_ids = message.sent_ids.clone();
    for part in content.parts.iter().skip(sent_ids.len()) {
        let lost = part.files.iter().find(|f| !dir.join(&f.path).is_file());
        if let Some(file) = lost {
            let why = format!("its file {} is no longer in the store", file.name());
            return Ok(db.finish_scheduled(message, &ScheduledEnd::Failed(why), clock())?);
        }
        if !db.may_send_scheduled(message, clock())? {
            let row = db.get_scheduled(&message.id)?;
            return row.ok_or_else(|| anyhow::anyhow!("scheduled message {} is gone", message.id));
        }
        let outgoing = Outgoing {
            target: &message.target,
            reply: message.reply_to.is_some().then_some(OutgoingReply {
                in_thread: message.in_thread,
                address: message.reply_address.as_deref(),
                quoted: quoted.as_ref(),
            }),
            content: part.to_content(&dir),
            mentions: content.notified_by(part),
        };
        let sending = conn.send_scheduled(outgoing);
        tokio::pin!(sending);
        let started = tokio::time::Instant::now();
        let result = loop {
            tokio::select! {
                result = &mut sending => break result,
                () = tokio::time::sleep(RENEW_EVERY) => {
                    if started.elapsed() > SEND_LIMIT {
                        break Err(anyhow::anyhow!("no answer from the service"));
                    }
                    if let Err(e) = db.renew_scheduled_claim(message, clock()) {
                        warn!(id = %message.id, error = %e, "cannot renew the claim of a scheduled message");
                    }
                }
            }
        };
        match result {
            Ok(id) => {
                sent_ids.push(id);
                db.scheduled_part_sent(message, &sent_ids)?;
            }
            Err(e) => {
                let end = after_failure(message, conn.send_failure(&e), &e, max_late, clock());
                return Ok(db.finish_scheduled(message, &end, clock())?);
            }
        }
    }
    let sent = db.finish_scheduled(message, &ScheduledEnd::Sent, clock())?;
    remove_files(store, &message.id);
    info!(id = %message.id, connection_id = %message.connection_id, "scheduled message sent");
    Ok(sent)
}

fn after_failure(
    message: &ScheduledMessage,
    failure: SendFailure,
    error: &anyhow::Error,
    max_late: i64,
    now: i64,
) -> ScheduledEnd {
    let error = format!("{error:#}");
    match failure {
        SendFailure::Refused => ScheduledEnd::Failed(error),
        SendFailure::Unknown => {
            ScheduledEnd::Unknown(format!("it may have left, or in part: {error}"))
        }
        SendFailure::NotSent { retry_in } => {
            let backoff = RETRY_INITIAL_SECS
                .saturating_mul(1 << message.attempts.min(16))
                .min(RETRY_MAX_SECS);
            let asked = retry_in.map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
            // Not past the last moment it may leave, unless the service asks.
            let last = message.send_at.saturating_add(max_late);
            let retry_at = if now < last {
                now.saturating_add(backoff).min(last)
            } else {
                now.saturating_add(backoff)
            };
            ScheduledEnd::NotSent {
                error,
                retry_at: retry_at.max(now.saturating_add(asked)),
                max_late,
            }
        }
    }
}

/// Outcome of [`send_now`].
#[derive(Debug)]
pub enum SentNow {
    /// It was sent, or not: see its status.
    Tried(Box<ScheduledMessage>),
    /// Another process was first. The row as it is, `None` when there is none.
    Not(Option<Box<ScheduledMessage>>),
    /// The service holds it and did not let it go: nothing changed, or it is
    /// `unknown`.
    StillHeld(OpError),
}

/// Send a message now, before its time or after it was missed. One the service
/// holds is taken back first: it leaves from void only when the service said
/// that it will not send it.
pub async fn send_now(
    db: &Database,
    conn: &dyn Connector,
    store: &Path,
    id: &str,
    owner: &str,
    max_late: i64,
) -> anyhow::Result<SentNow> {
    let clock = crate::remote_changes::unix_now;
    let mut message = match db.claim_scheduled(id, owner, ClaimFor::Now, clock())? {
        Claim::Claimed(message) => *message,
        Claim::Not(row) => return Ok(SentNow::Not(row)),
        Claim::Replied(row) | Claim::Missed(row) => return Ok(SentNow::Not(Some(row))),
    };
    if message.held_by == HeldBy::Service {
        let call = |op: ScheduleOp| -> ServiceAnswer<'_> {
            Box::pin(async move { run_op(conn, &op).await })
        };
        if let Err(e) = call(delete_op(&message)).await {
            db.finish_scheduled(&message, &not_taken_back(&e), clock())?;
            return Ok(SentNow::StillHeld(e));
        }
        let end = ScheduledEnd::TakenOver { now: true };
        message = db.finish_scheduled(&message, &end, clock())?;
        // The answer took longer than the claim, and the user cancelled it.
        if message.status != ScheduledStatus::Sending {
            return Ok(SentNow::Not(Some(Box::new(message))));
        }
    }
    let sent = deliver(db, conn, store, &message, max_late, &clock).await?;
    Ok(SentNow::Tried(Box::new(sent)))
}

/// [`Connector::scheduling`], with what its error proves.
pub async fn run_op(conn: &dyn Connector, op: &ScheduleOp) -> Result<ScheduleReply, OpError> {
    conn.scheduling(op)
        .await
        .map_err(|e| OpError::new(conn, &e))
}

/// The answer to a [`ScheduleOp`], from this process or from the daemon.
pub type ServiceAnswer<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<ScheduleReply, OpError>> + Send + 'a>,
>;

fn delete_op(message: &ScheduledMessage) -> ScheduleOp {
    ScheduleOp::Delete {
        target: message.target.clone(),
        service_id: message.service_id.clone().unwrap_or_default(),
    }
}

/// How the row ends when the service did not say that it forgot the message.
fn not_taken_back(error: &OpError) -> ScheduledEnd {
    match error.failure {
        SendFailure::Unknown => ScheduledEnd::Unknown(format!(
            "the service may still send it, or not: {}",
            error.error
        )),
        _ => ScheduledEnd::Back { error: None },
    }
}

/// Outcome of a change of a message the service holds.
#[derive(Debug)]
pub enum HeldChange {
    Done(Box<ScheduledMessage>),
    /// Another process was first. The row as it is.
    Not(Option<Box<ScheduledMessage>>),
    /// See [`SentNow::StillHeld`].
    StillHeld(OpError),
    /// The service forgot it and did not take the new one: void keeps its
    /// text, and it does not leave.
    Dropped(OpError),
}

/// Cancel a message the service holds.
pub async fn cancel_held<'a>(
    db: &Database,
    id: &str,
    owner: &str,
    call: impl Fn(ScheduleOp) -> ServiceAnswer<'a>,
) -> anyhow::Result<HeldChange> {
    let clock = crate::remote_changes::unix_now;
    let message = match db.claim_scheduled(id, owner, ClaimFor::Service, clock())? {
        Claim::Claimed(message) => message,
        Claim::Not(row) => return Ok(HeldChange::Not(row)),
        Claim::Replied(row) | Claim::Missed(row) => return Ok(HeldChange::Not(Some(row))),
    };
    let (end, error) = match call(delete_op(&message)).await {
        Ok(_) => (ScheduledEnd::Cancelled(None), None),
        Err(e) => (not_taken_back(&e), Some(e)),
    };
    let row = db.finish_scheduled(&message, &end, clock())?;
    Ok(match error {
        None => HeldChange::Done(Box::new(row)),
        Some(e) => HeldChange::StillHeld(e),
    })
}

/// Give a message the service holds a new text and time. When the service
/// cannot change it, it is deleted there, then scheduled again: the second only
/// once the first is certain, so that both can never leave.
pub async fn edit_held<'a>(
    db: &Database,
    id: &str,
    text: Option<&str>,
    send_at: Option<i64>,
    owner: &str,
    call: impl Fn(ScheduleOp) -> ServiceAnswer<'a>,
) -> anyhow::Result<HeldChange> {
    let clock = crate::remote_changes::unix_now;
    let message = match db.claim_scheduled(id, owner, ClaimFor::Service, clock())? {
        Claim::Claimed(message) => message,
        Claim::Not(row) => return Ok(HeldChange::Not(row)),
        Claim::Replied(row) | Claim::Missed(row) => return Ok(HeldChange::Not(Some(row))),
    };
    let old = match &message.content {
        Ok(content) => content.clone(),
        Err(e) => {
            db.finish_scheduled(&message, &ScheduledEnd::Back { error: None }, clock())?;
            anyhow::bail!("this version of void cannot read this message, update void: {e}");
        }
    };
    let new = text.map_or_else(|| old.clone(), |text| old.with_text(text));
    let send_at = send_at.unwrap_or(message.send_at);
    let edit = ScheduleOp::Edit {
        target: message.target.clone(),
        service_id: message.service_id.clone().unwrap_or_default(),
        text: new.text().to_string(),
        send_at,
    };
    let back = ScheduledEnd::Back { error: None };
    match call(edit).await {
        Ok(ScheduleReply::NotSupported) => {}
        Ok(_) => {
            db.update_claimed_scheduled(&message, &new, send_at)?;
            let row = db.finish_scheduled(&message, &back, clock())?;
            return Ok(HeldChange::Done(Box::new(row)));
        }
        Err(e) => {
            db.finish_scheduled(&message, &not_taken_back(&e), clock())?;
            return Ok(HeldChange::StillHeld(e));
        }
    }

    // First the new content, so that a crash after the deletion loses nothing.
    db.update_claimed_scheduled(&message, &new, send_at)?;
    if let Err(e) = call(delete_op(&message)).await {
        db.update_claimed_scheduled(&message, &old, message.send_at)?;
        db.finish_scheduled(&message, &not_taken_back(&e), clock())?;
        return Ok(HeldChange::StillHeld(e));
    }
    // The answer took longer than the claim, and the user cancelled it.
    if !db.may_send_scheduled(&message, clock())? {
        return Ok(HeldChange::Not(db.get_scheduled(id)?.map(Box::new)));
    }
    let again = ScheduleOp::Schedule {
        target: message.target.clone(),
        reply: message.reply_to.is_some().then_some(message.in_thread),
        text: new.text().to_string(),
        send_at,
    };
    let error = match call(again).await {
        Ok(ScheduleReply::Scheduled { service_id, .. }) => {
            let end = ScheduledEnd::HeldByService {
                service_id: service_id.clone(),
            };
            let row = db.finish_scheduled(&message, &end, clock())?;
            if row.status == ScheduledStatus::Cancelled {
                let mut new = message;
                new.service_id = Some(service_id);
                return Ok(match call(delete_op(&new)).await {
                    Ok(_) => HeldChange::Not(Some(Box::new(row))),
                    Err(e) => HeldChange::StillHeld(e),
                });
            }
            return Ok(HeldChange::Done(Box::new(row)));
        }
        Ok(_) => OpError {
            failure: SendFailure::Unknown,
            error: "unexpected answer".into(),
        },
        Err(e) => e,
    };
    db.finish_scheduled(&message, &ScheduledEnd::TakenOver { now: false }, clock())?;
    let why = format!(
        "the service forgot the old message and did not take the new one: {}",
        error.error
    );
    let end = match error.failure {
        SendFailure::Unknown => ScheduledEnd::Unknown(why),
        _ => ScheduledEnd::Failed(why),
    };
    db.finish_scheduled(&message, &end, clock())?;
    Ok(HeldChange::Dropped(error))
}
