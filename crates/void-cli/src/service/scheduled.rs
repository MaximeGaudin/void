//! `send --at`, `reply --at` and `void scheduled`. See `void_core::scheduled`
//! for what keeps a message from leaving twice.
//!
//! Slack and Telegram keep the plain texts themselves; void keeps the rest and
//! `void sync` sends it. Every change is guarded like a send, on the recipient
//! stored with the message: the one that was checked is the one it goes to.

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};
use void_core::config::{ConnectionConfig, VoidConfig};
use void_core::db::{
    Database, HeldBy, NewScheduled, ScheduledMessage, ScheduledStatus, Transition,
};
use void_core::models::{Conversation, MessageContent};
use void_core::remote_changes::unix_now;
use void_core::scheduled::{
    self as core, cancel_held, edit_held, run_op, HeldChange, OpError, ScheduleOp, ScheduleReply,
    ScheduledContent, ScheduledPart, SendFailure, SentNow, ServiceAnswer, ServiceMessage,
};
use void_core::sync::is_daemon_running;

use crate::commands::connector_factory::build_outbound_connector;
use crate::connectors::{self, ConnectorPlugin, Scheduling};
use crate::service::attach::{Attachments, FileArgs};
use crate::service::guard::{self, AgentContext, Recipient};
use crate::service::journal;
use crate::service::mentions::{self, MentionArgs};
use crate::service::writes::{
    is_unreachable, local_time, via_daemon_or_direct, Daemon, OutboundResult,
};

/// A checked message to keep until `send_at`.
pub(crate) struct Planned<'a> {
    pub connection: &'a ConnectionConfig,
    pub plugin: &'static ConnectorPlugin,
    pub conversation: Option<Conversation>,
    pub target: String,
    /// For a reply: the void id of the message it answers, and whether it goes
    /// in its thread.
    pub reply: Option<(String, bool)>,
    pub reply_address: Option<String>,
    pub names: Vec<String>,
    /// The text is already written with them.
    pub mentions: &'a MentionArgs,
    pub notify: Vec<String>,
    pub unless_reply: bool,
    pub send_at: i64,
}

/// How late a message may leave, in seconds.
pub(crate) fn max_late(cfg: &VoidConfig) -> i64 {
    let minutes = cfg.sync.scheduled_max_late_minutes();
    i64::try_from(minutes.saturating_mul(60)).unwrap_or(i64::MAX)
}

fn owner() -> String {
    format!("cli-{}", uuid::Uuid::new_v4())
}

/// Keep a message until its time, on the service or here.
pub(crate) async fn schedule(
    db: &Database,
    cfg: &VoidConfig,
    store: &Path,
    agent: &AgentContext,
    planned: Planned<'_>,
    content: MessageContent,
    files: &FileArgs,
) -> anyhow::Result<OutboundResult> {
    let now = unix_now();
    if planned.send_at <= now {
        anyhow::bail!("Scheduled time must be in the future.");
    }
    if planned.unless_reply && planned.conversation.is_none() {
        anyhow::bail!(
            "--unless-reply needs a conversation void knows: give it with --conversation \
             (see `void conversations`)"
        );
    }
    let ahead = planned.send_at - now;
    let by_service = match planned.plugin.scheduling {
        Scheduling::No => {
            anyhow::bail!("{} messages cannot be scheduled", planned.plugin.menu_label)
        }
        Scheduling::Void => false,
        Scheduling::Service { min_secs, max_secs } => {
            refuse_email_options(planned.plugin, &content)?;
            files.is_empty()
                && planned.notify.is_empty()
                && !planned.unless_reply
                && (min_secs..=max_secs).contains(&ahead)
        }
    };
    if by_service {
        return schedule_on_service(db, cfg, store, &planned, content.text()).await;
    }

    let id = core::new_id();
    let dir = core::files_dir(store, &id);
    let attachments = Attachments::prepare(files, store, planned.plugin, agent).await?;
    let content = attachments.attach_to(content);
    let kept = async {
        let content = attachments.keep(content, &dir).await?;
        let content = planned.mentioning(content);
        for part in &content.parts {
            planned.check_mentions(part)?;
        }
        Ok(db.insert_scheduled(&planned.row(id.clone(), content), unix_now())?)
    };
    let kept: anyhow::Result<ScheduledMessage> = kept.await;
    if let Err(e) = kept {
        core::remove_files(store, &id);
        return Err(e);
    }
    let warning = (!is_daemon_running(store)).then(|| {
        format!(
            "void keeps this message, and only `void sync` sends it: it is not running. Start it \
             with `void sync start --daemon`, otherwise the message does not leave (it can be up to {} \
             min late)",
            max_late(cfg) / 60
        )
    });
    if let Some(warning) = &warning {
        eprintln!("Warning: {warning}.");
    }
    let mut result = OutboundResult::scheduled(id, planned.send_at);
    result.held_by = Some(HeldBy::Void);
    result.warnings.extend(warning);
    Ok(result)
}

/// What a chat would drop without a word.
fn refuse_email_options(plugin: &ConnectorPlugin, content: &MessageContent) -> anyhow::Result<()> {
    if let MessageContent::Text {
        subject, cc, bcc, ..
    } = content
    {
        for (flag, value) in [("--subject", subject), ("--cc", cc), ("--bcc", bcc)] {
            if value.is_some() {
                anyhow::bail!(
                    "{flag} cannot be combined with --at on {}: only email has it",
                    plugin.menu_label
                );
            }
        }
    }
    Ok(())
}

impl Planned<'_> {
    fn mentioning(&self, content: ScheduledContent) -> ScheduledContent {
        ScheduledContent {
            mentions: self.mentions.mention.clone(),
            mention_everyone: self.mentions.mention_everyone.clone(),
            notify: self.notify.clone(),
            ..content
        }
    }

    /// Better said now than when it has to leave.
    fn check_mentions(&self, part: &ScheduledPart) -> anyhow::Result<()> {
        let whatsapp = self.connection.connector_type.as_str() == void_whatsapp::CONNECTOR_ID;
        if self.notify.is_empty() || part.text.is_none() || !whatsapp {
            return Ok(());
        }
        void_whatsapp::connector::check_mentions(&part.to_content(Path::new("")), &self.notify)
    }

    fn row(&self, id: String, content: ScheduledContent) -> NewScheduled {
        NewScheduled {
            id,
            connection_id: self.connection.id.clone(),
            connector: self.connection.connector_type.to_string(),
            conversation_id: self.conversation.as_ref().map(|c| c.id.clone()),
            target: self.target.clone(),
            reply_to: self.reply.as_ref().map(|(id, _)| id.clone()),
            in_thread: self.reply.as_ref().is_some_and(|(_, in_thread)| *in_thread),
            reply_address: self.reply_address.clone(),
            names: self.names.clone(),
            content,
            held_by: HeldBy::Void,
            service_id: None,
            unless_reply: self.unless_reply,
            send_at: self.send_at,
        }
    }
}

pub(crate) async fn schedule_on_service(
    db: &Database,
    cfg: &VoidConfig,
    store: &Path,
    planned: &Planned<'_>,
    text: &str,
) -> anyhow::Result<OutboundResult> {
    let op = ScheduleOp::Schedule {
        target: planned.target.clone(),
        reply: planned.reply.as_ref().map(|(_, in_thread)| *in_thread),
        text: text.to_string(),
        send_at: planned.send_at,
    };
    let (service_id, found) = match ask(cfg, planned.connection, store, op).await {
        Ok(ScheduleReply::Scheduled {
            service_id,
            conversation,
        }) => (service_id, conversation),
        Ok(_) => anyhow::bail!("unexpected answer of the service: the message may be scheduled"),
        Err(e) if e.failure == SendFailure::Unknown => anyhow::bail!(
            "{e}. The service may have scheduled the message all the same: check there before you \
             schedule it again"
        ),
        Err(e) => return Err(e.into()),
    };
    let slack = is_slack(&planned.connection.connector_type.to_string());
    let id = if slack {
        service_id.clone()
    } else {
        // Telegram counts per chat.
        core::new_id()
    };
    let mut row = planned.row(
        id.clone(),
        planned.mentioning(ScheduledContent::text_only(text)),
    );
    row.held_by = HeldBy::Service;
    row.service_id = Some(service_id);
    if planned.reply.is_none() {
        // The conversation of a person, which Slack wants to delete it.
        if let Some(found) = found {
            if row.conversation_id.is_none() {
                row.conversation_id =
                    conversation_of(db, &row.connector, &row.connection_id, &found)?.map(|c| c.id);
            }
            row.names.push(found.clone());
            row.target = found;
        }
    }
    if let Err(e) = db.insert_scheduled(&row, unix_now()) {
        // Failing would make the caller schedule it again.
        tracing::warn!(error = %e, "scheduled message not stored");
        eprintln!(
            "Warning: the service has the message, but void could not note it, so `void scheduled` \
             may not find it: {e}"
        );
    }
    let mut result = OutboundResult::scheduled(id, planned.send_at);
    result.held_by = Some(HeldBy::Service);
    Ok(result)
}

fn is_slack(connector: &str) -> bool {
    connector == void_slack::CONNECTOR_ID
}

/// The stored conversation a recipient stands for.
pub(crate) fn conversation_of(
    db: &Database,
    connector: &str,
    connection_id: &str,
    to: &str,
) -> anyhow::Result<Option<Conversation>> {
    let mut names = vec![to.to_string()];
    let digits: String = to.chars().filter(char::is_ascii_digit).collect();
    if connector == void_whatsapp::CONNECTOR_ID && !to.contains('@') && !digits.is_empty() {
        names.push(format!("{digits}@s.whatsapp.net"));
    }
    if connector == void_telegram::CONNECTOR_ID {
        names.push(format!("telegram_{connection_id}_{to}"));
    }
    for name in names {
        let found = db.find_connection_conversation(connection_id, &name)?;
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

/// Longest a service may take to answer about its scheduled messages.
const ANSWER_LIMIT: Duration = Duration::from_secs(150);

/// Ask the service of `connection`. The daemon does it for Telegram, whose
/// session cannot be open twice.
async fn ask(
    cfg: &VoidConfig,
    connection: &ConnectionConfig,
    store: &Path,
    op: ScheduleOp,
) -> Result<ScheduleReply, OpError> {
    if is_slack(connection.connector_type.as_str()) {
        return match connectors::build_slack(connection, store, &cfg.sync) {
            Ok(slack) => run_op(&slack, &op).await,
            Err(e) => Err(OpError {
                failure: SendFailure::NotSent { retry_in: None },
                error: format!("{e:#}"),
            }),
        };
    }
    let answer = via_daemon_or_direct(
        Daemon::for_connection(store, connection),
        || void_whatsapp::rpc::scheduling(store, &connection.id, op.clone()),
        || async {
            let conn = build_outbound_connector(connection, store)?;
            Ok(run_op(conn.as_ref(), &op).await)
        },
    );
    let unclear = |error: String| OpError {
        failure: SendFailure::Unknown,
        error,
    };
    match tokio::time::timeout(ANSWER_LIMIT, answer).await {
        Ok(Ok(answer)) => answer,
        // The daemon was never reached, so the service was not either.
        Ok(Err(e)) if is_unreachable(&e) => Err(OpError {
            failure: SendFailure::NotSent { retry_in: None },
            error: format!("{e:#}"),
        }),
        Ok(Err(e)) => Err(unclear(format!("{e:#}"))),
        Err(_) => Err(unclear("no answer from the service".into())),
    }
}

/// Everybody a stored message goes to, for the guardrails.
fn recipients(db: &Database, row: &ScheduledMessage) -> anyhow::Result<Vec<Recipient>> {
    let mut all = match &row.reply_address {
        Some(address) => guard::recipients_from_header(address),
        None if row.reply_to.is_none() && row.target.contains(',') => {
            guard::recipients_from_list(Some(&row.target))
        }
        None => vec![Recipient::new(&row.names)],
    };
    if let Ok(content) = &row.content {
        for part in &content.parts {
            all.extend(guard::recipients_from_list(part.cc.as_deref()));
            all.extend(guard::recipients_from_list(part.bcc.as_deref()));
        }
        all.extend(asked(content).recipients(db, &row.connector, &row.connection_id)?);
    }
    Ok(all)
}

/// The mentions the message was scheduled with.
fn asked(content: &ScheduledContent) -> MentionArgs {
    MentionArgs {
        mention: content.mentions.clone(),
        mention_everyone: content.mention_everyone.clone(),
    }
}

/// What a send of this message would check.
fn check_as_send(
    db: &Database,
    cfg: &VoidConfig,
    agent: &AgentContext,
    action: &str,
    row: &ScheduledMessage,
) -> anyhow::Result<()> {
    if let Ok(content) = &row.content {
        asked(content).check(agent, &row.connector)?;
    }
    guard::check_recipients(cfg, agent, action, &recipients(db, row)?)
}

/// Its copies cannot be checked, nor its text sent whole.
fn ensure_readable(row: &ScheduledMessage) -> anyhow::Result<()> {
    match &row.content {
        Ok(_) => Ok(()),
        Err(e) => anyhow::bail!("this version of void cannot read this message, update void: {e}"),
    }
}

fn note(row: &ScheduledMessage) {
    journal::connection(&row.connection_id);
    if let Some(name) = row.names.first() {
        journal::recipient(name);
    }
}

fn connection_of<'c>(
    cfg: &'c VoidConfig,
    row: &ScheduledMessage,
) -> anyhow::Result<&'c ConnectionConfig> {
    cfg.find_connection(&row.connection_id).ok_or_else(|| {
        anyhow::anyhow!(
            "Connection '{}' of scheduled message {} is not in config.toml",
            row.connection_id,
            row.id
        )
    })
}

/// How a message is shown: only what void knows of it.
pub(crate) fn describe(row: &ScheduledMessage) -> Value {
    let mut out = json!({
        "id": row.id,
        "connector": row.connector,
        "connection_id": row.connection_id,
        "conversation_id": row.conversation_id,
        "to": row.names.first(),
        "body": null,
        "files": [],
        "send_at": local_time(row.send_at),
        "held_by": row.held_by.as_str(),
        "status": row.status.as_str(),
        "reply_to": row.reply_to,
        "unless_reply": row.unless_reply,
        "error": row.error,
    });
    match &row.content {
        Ok(content) => {
            out["body"] = json!(content.text());
            let files: Vec<&str> = content.files().map(|f| f.name()).collect();
            out["files"] = json!(files);
            let who = content.mentions.iter().chain(&content.mention_everyone);
            let who: Vec<&String> = who.collect();
            if !who.is_empty() {
                out["mentions"] = json!(who);
            }
            if let Some(first) = content.parts.first() {
                for (key, value) in [
                    ("subject", &first.subject),
                    ("cc", &first.cc),
                    ("bcc", &first.bcc),
                ] {
                    if value.is_some() {
                        out[key] = json!(value);
                    }
                }
            }
        }
        Err(e) => {
            let e = format!("this version of void cannot read this message, update void: {e}");
            out["error"] = json!(e);
        }
    }
    if let Some(at) = row.retry_at {
        out["retry_at"] = local_time(at);
    }
    if !row.sent_ids.is_empty() {
        out["message_ids"] = json!(row.sent_ids);
    }
    if let Some(at) = row.finished_at {
        out["finished_at"] = local_time(at);
    }
    out
}

/// A message Slack holds that void did not note: scheduled with the same
/// token by another program, or by an earlier version of void.
fn describe_foreign(
    db: &Database,
    connection: &ConnectionConfig,
    message: &ServiceMessage,
) -> anyhow::Result<Value> {
    let connector = connection.connector_type.to_string();
    let conversation = conversation_of(db, &connector, &connection.id, &message.conversation)?;
    Ok(json!({
        "id": message.service_id,
        "connector": connector,
        "connection_id": connection.id,
        "conversation_id": conversation.map(|c| c.id),
        "to": message.conversation,
        "body": message.text,
        "files": [],
        "send_at": local_time(message.send_at),
        "held_by": HeldBy::Service.as_str(),
        "status": ScheduledStatus::Waiting.as_str(),
        // Slack does not say it.
        "reply_to": null,
        "unless_reply": false,
        "error": null,
    }))
}

/// What Slack makes of a text, undone enough to compare it.
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<http") {
        let Some(len) = rest[start..].find('>') else {
            break;
        };
        let link = &rest[start + 1..start + len];
        out.push_str(&rest[..start]);
        out.push_str(link.split('|').next().unwrap_or(link));
        rest = &rest[start + len + 1..];
    }
    out.push_str(rest);
    out.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Bring the messages a service holds up to date in the store. Returns those
/// void did not know.
async fn refresh(
    db: &Database,
    cfg: &VoidConfig,
    store: &Path,
    connection: &ConnectionConfig,
) -> anyhow::Result<Vec<ServiceMessage>> {
    let slack = is_slack(connection.connector_type.as_str());
    let rows: Vec<ScheduledMessage> = db
        .list_scheduled(true)?
        .into_iter()
        .filter(|r| r.held_by == HeldBy::Service && r.connection_id == connection.id)
        .collect();
    let active: Vec<&ScheduledMessage> = rows
        .iter()
        .filter(|r| {
            matches!(
                r.status,
                ScheduledStatus::Waiting | ScheduledStatus::Unknown
            )
        })
        .collect();
    if active.is_empty() && !slack {
        return Ok(Vec::new());
    }
    let known = active
        .iter()
        .filter_map(|r| Some((r.target.clone(), r.service_id.clone()?)));
    let op = ScheduleOp::List {
        known: known.collect(),
    };
    let ScheduleReply::Held { messages } = ask(cfg, connection, store, op).await? else {
        anyhow::bail!("unexpected answer of the service");
    };
    let same = |row: &ScheduledMessage, m: &ServiceMessage| {
        row.service_id.as_deref() == Some(&m.service_id) && (slack || row.target == m.conversation)
    };
    let now = unix_now();
    for row in active {
        match messages.iter().find(|m| same(row, m)) {
            Some(m) => {
                let Ok(content) = &row.content else { continue };
                let (old, new) = (plain(content.text()), plain(&m.text));
                let changed = old.trim() != new.trim();
                if !changed && m.send_at == row.send_at && row.status == ScheduledStatus::Waiting {
                    continue;
                }
                let content = match changed {
                    true => content.with_text(&m.text),
                    false => content.clone(),
                };
                db.refresh_service_scheduled(row, &content, m.send_at)?;
            }
            // Around its time, it has just left.
            None if row.send_at > now + 60 => db.service_lost_scheduled(row, now)?,
            None => {}
        }
    }
    let foreign = messages
        .into_iter()
        .filter(|m| slack && !rows.iter().any(|row| same(row, m)));
    Ok(foreign.collect())
}

fn held_by_services(cfg: &VoidConfig) -> impl Iterator<Item = &ConnectionConfig> {
    cfg.connections.iter().filter(|c| {
        connectors::by_id(c.connector_type.as_str())
            .is_some_and(|p| matches!(p.scheduling, Scheduling::Service { .. }))
    })
}

/// `void scheduled list`.
pub async fn list(
    db: &Database,
    cfg: &VoidConfig,
    store: &Path,
    all: bool,
) -> anyhow::Result<Value> {
    // Without `void sync`, nobody noticed what is too late.
    db.sweep_scheduled(None, max_late(cfg), unix_now())?;
    let (mut foreign, mut warnings) = (Vec::new(), Vec::new());
    for connection in held_by_services(cfg) {
        match refresh(db, cfg, store, connection).await {
            Ok(messages) => {
                for message in &messages {
                    let shown = describe_foreign(db, connection, message)?;
                    foreign.push((message.send_at, shown));
                }
            }
            Err(e) => {
                let warning = format!(
                    "{}: cannot ask the service what it holds, the list may be out of date: {e:#}",
                    connection.id
                );
                eprintln!("Warning: {warning}");
                warnings.push(warning);
            }
        }
    }
    let rows = db.list_scheduled(all)?;
    let mut shown: Vec<(i64, Value)> = rows.iter().map(|r| (r.send_at, describe(r))).collect();
    shown.extend(foreign);
    shown.sort_by_key(|(at, _)| *at);
    let shown: Vec<Value> = shown.into_iter().map(|(_, row)| row).collect();
    let mut out = json!({ "data": shown, "error": null });
    if !warnings.is_empty() {
        out["warnings"] = json!(warnings);
    }
    Ok(out)
}

/// A message named on the command line.
enum Found {
    Stored(Box<ScheduledMessage>),
    Foreign(String, ServiceMessage),
}

/// Look `id` up: in the store, by its id or Slack's, then on Slack.
async fn find(db: &Database, cfg: &VoidConfig, store: &Path, id: &str) -> anyhow::Result<Found> {
    db.sweep_scheduled(None, max_late(cfg), unix_now())?;
    let stored = || -> anyhow::Result<Option<ScheduledMessage>> {
        if let Some(row) = db.get_scheduled(id)? {
            return Ok(Some(row));
        }
        let rows = db.list_scheduled(true)?;
        // Telegram's ids are not unique.
        let by_service =
            |r: &ScheduledMessage| is_slack(&r.connector) && r.service_id.as_deref() == Some(id);
        Ok(rows.into_iter().find(by_service))
    };
    if let Some(row) = stored()? {
        let unclear = row.status == ScheduledStatus::Unknown && row.held_by == HeldBy::Service;
        if unclear {
            // The service may still have it: nothing is done before it answers.
            let connection = connection_of(cfg, &row)?;
            refresh(db, cfg, store, connection).await.map_err(|e| {
                e.context(format!(
                    "scheduled message {} may still be on the service, which does not answer",
                    row.id
                ))
            })?;
        }
        let row = db.get_scheduled(&row.id)?.unwrap_or(row);
        return Ok(Found::Stored(Box::new(row)));
    }
    let mut unread = Vec::new();
    for connection in held_by_services(cfg).filter(|c| is_slack(c.connector_type.as_str())) {
        match refresh(db, cfg, store, connection).await {
            Ok(messages) => {
                if let Some(m) = messages.into_iter().find(|m| m.service_id == id) {
                    return Ok(Found::Foreign(connection.id.clone(), m));
                }
            }
            Err(e) => unread.push(format!("{}: {e:#}", connection.id)),
        }
    }
    let why = match unread.is_empty() {
        true => String::new(),
        false => format!(" (Slack could not be asked: {})", unread.join("; ")),
    };
    Err(guard::not_found(format!(
        "No scheduled message {id}: see `void scheduled list --all`{why}"
    )))
}

/// Why a message in its present state cannot be changed that way.
fn too_late(row: Option<&ScheduledMessage>, id: &str, verb: &str) -> anyhow::Error {
    let Some(row) = row else {
        return guard::not_found(format!("No scheduled message {id}"));
    };
    let why = match row.status {
        ScheduledStatus::Waiting if !row.sent_ids.is_empty() => {
            "a part of it was already sent".to_string()
        }
        ScheduledStatus::Waiting => "it changed meanwhile, try again".into(),
        ScheduledStatus::Sending => "it is being sent, or changed, right now".into(),
        ScheduledStatus::Sent => "it was already sent".into(),
        ScheduledStatus::HandedOver => "its time has passed: the service has sent it".into(),
        ScheduledStatus::Cancelled => match &row.error {
            Some(why) => format!("it is cancelled: {why}"),
            None => "it was cancelled".into(),
        },
        ScheduledStatus::Unknown => format!(
            "it may have been sent already ({}). Check in the conversation first: void does not \
             send it again. `void scheduled cancel` takes it off the list",
            row.error.as_deref().unwrap_or("no reason given")
        ),
        ScheduledStatus::Failed | ScheduledStatus::Missed => {
            "it did not leave: give it a new time (--at), or send it with `void scheduled send`"
                .into()
        }
    };
    anyhow::anyhow!("Cannot {verb} scheduled message {}: {why}", row.id)
}

const FOREIGN: &str = "void did not schedule this message and Slack does not say whether it is in \
     a thread: cancel it, then schedule it again";

/// `void scheduled edit`.
pub async fn edit(
    db: &Database,
    cfg: &VoidConfig,
    store: &Path,
    id: &str,
    text: Option<&str>,
    send_at: Option<i64>,
) -> anyhow::Result<Value> {
    const ACTION: &str = "scheduled edit";
    let agent = AgentContext::detect();
    guard::ensure_agent_may_send(cfg, &agent, ACTION)?;
    let row = match find(db, cfg, store, id).await? {
        Found::Stored(row) => row,
        Found::Foreign(..) => anyhow::bail!("Cannot edit scheduled message {id}: {FOREIGN}"),
    };
    note(&row);
    ensure_readable(&row)?;
    check_as_send(db, cfg, &agent, ACTION, &row)?;
    if text.is_some_and(|t| t.trim().is_empty()) {
        anyhow::bail!("the new text is empty: use `void scheduled cancel` to drop the message");
    }
    // Written as the first text was: with the mentions asked for then, and no
    // other.
    let written = match (text, &row.content) {
        (Some(text), Ok(content)) => Some(asked(content).render(&row.connector, text)?),
        _ => None,
    };
    let warnings = written.as_ref().map(|w| w.warnings.clone());
    let warnings = warnings.unwrap_or_default();
    mentions::warn(&warnings);
    let text = written.as_ref().map(|w| w.text.as_str());
    let mut edited = edit_checked(db, cfg, store, &row, text, send_at).await?;
    if !warnings.is_empty() {
        edited["data"]["warnings"] = json!(warnings);
    }
    Ok(edited)
}

async fn edit_checked(
    db: &Database,
    cfg: &VoidConfig,
    store: &Path,
    row: &ScheduledMessage,
    text: Option<&str>,
    send_at: Option<i64>,
) -> anyhow::Result<Value> {
    if row.held_by == HeldBy::Service {
        return edit_on_service(db, cfg, store, row, text, send_at).await;
    }
    let content = text.and_then(|text| Some(row.content.as_ref().ok()?.with_text(text)));
    let row_id = row.id.clone();
    match db.edit_scheduled(&row_id, content.as_ref(), send_at)? {
        Transition::Done(row) => {
            if !is_daemon_running(store) {
                eprintln!(
                    "Warning: `void sync` is not running, and only it sends this message. Start \
                     it with `void sync start --daemon`."
                );
            }
            Ok(json!({ "data": describe(&row), "error": null }))
        }
        Transition::Not(row) => Err(too_late(row.as_deref(), &row_id, "edit")),
    }
}

async fn edit_on_service(
    db: &Database,
    cfg: &VoidConfig,
    store: &Path,
    row: &ScheduledMessage,
    text: Option<&str>,
    send_at: Option<i64>,
) -> anyhow::Result<Value> {
    let connection = connection_of(cfg, row)?;
    let scheduling = connectors::by_id(&row.connector).map(|p| p.scheduling);
    if let (Some(Scheduling::Service { min_secs, max_secs }), Some(at)) = (scheduling, send_at) {
        // Before the service is asked to drop the old one.
        if !(min_secs..=max_secs).contains(&(at - unix_now())) {
            anyhow::bail!(
                "the service holds this message and does not take this time: cancel it and \
                 schedule it again, void then keeps it"
            );
        }
    }
    let call = |op: ScheduleOp| -> ServiceAnswer<'_> { Box::pin(ask(cfg, connection, store, op)) };
    match edit_held(db, &row.id, text, send_at, &owner(), call).await? {
        HeldChange::Done(row) => Ok(json!({ "data": describe(&row), "error": null })),
        HeldChange::Not(now) => Err(too_late(now.as_deref(), &row.id, "edit")),
        HeldChange::StillHeld(e) => Err(still_held(db, &row.id, "changed", &e)?),
        HeldChange::Dropped(e) => {
            let row = db.get_scheduled(&row.id)?;
            let why = match e.failure {
                SendFailure::Unknown => format!(
                    "the service dropped the old message, and may or may not have taken the new \
                     one: {e}. Check there"
                ),
                _ => format!(
                    "the service dropped the old message but refused the new one, so nothing \
                     leaves: {e}. void keeps its text: give it a new time with `void scheduled \
                     edit --at`, and void sends it itself"
                ),
            };
            Ok(json!({ "data": row.as_ref().map(describe), "error": why }))
        }
    }
}

/// The error for a service that did not let go of a message.
fn still_held(db: &Database, id: &str, done: &str, e: &OpError) -> anyhow::Result<anyhow::Error> {
    let unknown = db
        .get_scheduled(id)?
        .is_some_and(|r| r.status == ScheduledStatus::Unknown);
    Ok(if unknown {
        anyhow::anyhow!(
            "it is not certain that scheduled message {id} was {done}: {e}. The service may \
             still send it. See `void scheduled list`"
        )
    } else {
        anyhow::anyhow!("scheduled message {id} was not {done}, the service still sends it: {e}")
    })
}

/// `void scheduled cancel`.
pub async fn cancel(
    db: &Database,
    cfg: &VoidConfig,
    store: &Path,
    id: &str,
) -> anyhow::Result<Value> {
    let agent = AgentContext::detect();
    guard::ensure_agent_may_cancel(cfg, &agent)?;
    let row = match find(db, cfg, store, id).await? {
        Found::Stored(row) => row,
        Found::Foreign(connection, message) => {
            return cancel_foreign(db, cfg, store, &agent, &connection, &message).await
        }
    };
    note(&row);
    guard::check_cancel(cfg, &agent, &recipients(db, &row)?)?;
    let held = row.held_by == HeldBy::Service && row.status == ScheduledStatus::Waiting;
    let cancelled = if held {
        let connection = connection_of(cfg, &row)?;
        let call =
            |op: ScheduleOp| -> ServiceAnswer<'_> { Box::pin(ask(cfg, connection, store, op)) };
        match cancel_held(db, &row.id, &owner(), call).await? {
            HeldChange::Done(row) => row,
            HeldChange::Not(now) => return Err(too_late(now.as_deref(), id, "cancel")),
            HeldChange::StillHeld(e) | HeldChange::Dropped(e) => {
                return Err(still_held(db, &row.id, "cancelled", &e)?)
            }
        }
    } else {
        match db.cancel_scheduled(&row.id, unix_now())? {
            Transition::Done(row) => row,
            Transition::Not(now) => return Err(too_late(now.as_deref(), id, "cancel")),
        }
    };
    core::remove_files(store, &cancelled.id);
    let mut data = describe(&cancelled);
    let left = !cancelled.sent_ids.is_empty();
    if row.status == ScheduledStatus::Unknown || left {
        data["note"] = json!(match left {
            true => "a part of it had already been sent",
            false =>
                "void no longer shows it, but it may have been sent: check in the conversation",
        });
    }
    Ok(json!({ "data": data, "error": null }))
}

async fn cancel_foreign(
    db: &Database,
    cfg: &VoidConfig,
    store: &Path,
    agent: &AgentContext,
    connection: &str,
    message: &ServiceMessage,
) -> anyhow::Result<Value> {
    let connection = cfg
        .find_connection(connection)
        .ok_or_else(|| anyhow::anyhow!("no connection {connection}"))?;
    let mut shown = describe_foreign(db, connection, message)?;
    journal::connection(&connection.id);
    journal::recipient(&message.conversation);
    let conversation = shown["conversation_id"].as_str();
    let names = std::iter::once(message.conversation.as_str()).chain(conversation);
    guard::check_cancel(cfg, agent, &[Recipient::new(names)])?;
    let op = ScheduleOp::Delete {
        target: message.conversation.clone(),
        service_id: message.service_id.clone(),
    };
    if let Err(e) = ask(cfg, connection, store, op).await {
        let id = &message.service_id;
        return Err(match e.failure {
            SendFailure::Unknown => anyhow::anyhow!(
                "it is not certain that scheduled message {id} was cancelled: {e}. See `void \
                 scheduled list`"
            ),
            _ => anyhow::anyhow!("scheduled message {id} was not cancelled: {e}"),
        });
    }
    shown["status"] = json!(ScheduledStatus::Cancelled.as_str());
    Ok(json!({ "data": shown, "error": null }))
}

/// `void scheduled send`: now, whatever its time or `--unless-reply`.
pub async fn send(
    db: &Database,
    cfg: &VoidConfig,
    store: &Path,
    id: &str,
) -> anyhow::Result<Value> {
    const ACTION: &str = "scheduled send";
    let agent = AgentContext::detect();
    guard::ensure_agent_may_send(cfg, &agent, ACTION)?;
    let row = match find(db, cfg, store, id).await? {
        Found::Stored(row) => row,
        Found::Foreign(..) => anyhow::bail!("Cannot send scheduled message {id}: {FOREIGN}"),
    };
    note(&row);
    ensure_readable(&row)?;
    check_as_send(db, cfg, &agent, ACTION, &row)?;
    let sendable = matches!(
        row.status,
        ScheduledStatus::Waiting | ScheduledStatus::Failed | ScheduledStatus::Missed
    );
    if !sendable {
        return Err(too_late(Some(&row), id, "send"));
    }

    let connection = connection_of(cfg, &row)?;
    let id = row.id.as_str();
    let still = via_daemon_or_direct(
        Daemon::for_connection(store, connection),
        || void_whatsapp::rpc::send_scheduled(store, &connection.id, id),
        || async {
            let conn = build_outbound_connector(connection, store)?;
            match core::send_now(db, conn.as_ref(), store, id, &owner(), max_late(cfg)).await? {
                SentNow::StillHeld(e) => Ok(Some(e)),
                SentNow::Tried(_) | SentNow::Not(_) => Ok(None),
            }
        },
    )
    .await
    .map_err(|e| {
        e.context(format!(
            "see `void scheduled list` for what became of scheduled message {id}"
        ))
    })?;
    if let Some(e) = still {
        return Err(still_held(db, id, "taken back from the service", &e)?);
    }
    let Some(row) = db.get_scheduled(id)? else {
        return Err(too_late(None, id, "send"));
    };
    for sent in row.sent_ids.iter().take(1) {
        journal::object(sent);
    }
    let reason = row.error.as_deref().unwrap_or("no reason given");
    let error = match row.status {
        ScheduledStatus::Sent => None,
        ScheduledStatus::Waiting if row.retry_at.is_some() => Some(format!(
            "not sent yet: {reason}. `void sync` tries again until {}",
            local_time(row.send_at.saturating_add(max_late(cfg)))
                .as_str()
                .unwrap_or_default()
        )),
        ScheduledStatus::Unknown => Some(format!(
            "it may have been sent: {reason}. Check in the conversation, void does not send it \
             again"
        )),
        ScheduledStatus::Failed | ScheduledStatus::Missed => Some(format!("not sent: {reason}")),
        _ => return Err(too_late(Some(&row), id, "send")),
    };
    Ok(json!({ "data": describe(&row), "error": error }))
}

/// The scheduled messages of a connection, for `sync status` and `doctor`.
/// `None` when there are none to wait for or to look at.
pub fn summary(rows: &[ScheduledMessage], connection_id: &str) -> Option<ScheduledSummary> {
    let of_it = || rows.iter().filter(|r| r.connection_id == connection_id);
    let waiting = of_it().filter(|r| !r.status.is_problem()).count();
    let not_sent: Vec<Value> = of_it()
        .filter(|r| r.status.is_problem())
        .map(|r| {
            json!({
                "id": r.id,
                "to": r.names.first(),
                "send_at": local_time(r.send_at),
                "status": r.status.as_str(),
                "error": r.error,
            })
        })
        .collect();
    let next = of_it()
        .filter(|r| !r.status.is_problem())
        .map(|r| r.send_at.max(r.retry_at.unwrap_or(0)))
        .min();
    (waiting > 0 || !not_sent.is_empty()).then(|| ScheduledSummary {
        waiting,
        next_send_at: next.map(local_time),
        not_sent,
    })
}

#[derive(Debug, serde::Serialize)]
pub struct ScheduledSummary {
    pub waiting: usize,
    pub next_send_at: Option<Value>,
    /// Those that did not leave, or may not have.
    pub not_sent: Vec<Value>,
}

impl ScheduledSummary {
    /// Lines for `void doctor`.
    pub fn lines(&self, connection_id: &str, daemon_running: bool) -> Vec<String> {
        let mut lines = Vec::new();
        if self.waiting > 0 {
            let next = self.next_send_at.as_ref().and_then(|at| at.as_str());
            let stopped = match daemon_running {
                true => "",
                false => ". `void sync` is not running: those void keeps do not leave",
            };
            lines.push(format!(
                "[--] {connection_id}: {} scheduled message(s), next at {}{stopped}",
                self.waiting,
                next.unwrap_or("an unknown time"),
            ));
        }
        for row in &self.not_sent {
            let text = |key: &str| row[key].as_str().unwrap_or("?").to_string();
            lines.push(format!(
                "[WARN] {connection_id}: scheduled message {} to {} {}: {}",
                text("id"),
                text("to"),
                match row["status"].as_str() {
                    Some("unknown") => "may not have been sent",
                    _ => "was not sent",
                },
                text("error"),
            ));
        }
        lines
    }
}

/// Read the messages after marking those that are too late: `void sync` does
/// not when it is stopped. A snapshot cannot be written: it is read as it is.
pub fn current(db: &Database, cfg: &VoidConfig) -> Vec<ScheduledMessage> {
    if let Err(e) = db.sweep_scheduled(None, max_late(cfg), unix_now()) {
        tracing::debug!(error = %e, "scheduled messages not checked");
    }
    db.list_scheduled(false).unwrap_or_default()
}

/// Say on stderr which messages did not leave. Nobody was watching when it
/// happened.
pub fn warn_not_sent(db: &Database, cfg: &VoidConfig) {
    let problems: Vec<_> = current(db, cfg)
        .into_iter()
        .filter(|row| row.status.is_problem())
        .collect();
    let unknown = problems
        .iter()
        .filter(|row| row.status == ScheduledStatus::Unknown)
        .count();
    let not_sent = problems.len() - unknown;
    if not_sent > 0 {
        eprintln!(
            "Warning: {not_sent} scheduled message(s) did not leave. See `void scheduled list`."
        );
    }
    if unknown > 0 {
        eprintln!(
            "Warning: {unknown} scheduled message(s) may not have left. See `void scheduled list`."
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The daemon holds its lock but has no endpoint, as while it starts.
    #[tokio::test(start_paused = true)]
    async fn a_daemon_that_does_not_answer_leaves_a_telegram_message_scheduled() {
        let store = tempfile::tempdir().unwrap();
        let _lock = void_core::sync::FileLock::acquire(&store.path().join("LOCK")).unwrap();
        let cfg: VoidConfig =
            toml::from_str("[[connections]]\nid = \"tg\"\ntype = \"telegram\"\n").unwrap();
        let db = Database::open_in_memory().unwrap();
        let row = NewScheduled {
            id: "S1".into(),
            connection_id: "tg".into(),
            connector: "telegram".into(),
            conversation_id: None,
            target: "42".into(),
            reply_to: None,
            in_thread: false,
            reply_address: None,
            names: vec!["42".into()],
            content: ScheduledContent::default(),
            send_at: unix_now() + 3600,
            unless_reply: false,
            held_by: HeldBy::Service,
            service_id: Some("7".into()),
        };
        db.insert_scheduled(&row, unix_now()).unwrap();

        let error = cancel(&db, &cfg, store.path(), "S1").await.unwrap_err();
        assert!(error.to_string().contains("still sends it"), "{error}");
        let status = db.get_scheduled("S1").unwrap().unwrap().status;
        assert_eq!(status, ScheduledStatus::Waiting);
    }
}
