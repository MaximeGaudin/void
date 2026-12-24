//! Write-path service functions returning data values for CLI/MCP formatting.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::{json, Value};
use void_core::config::VoidConfig;
use void_core::connector::Connector;
use void_core::db::{ChangeOutcome, Database, HeldBy, MessageChange};
use void_core::error::DbError;
use void_core::mentions::MentionTarget;
use void_core::models::{Conversation, Message, MessageContent};
use void_core::own_messages::{DeleteRequest, EditRequest};
use void_core::reactions::{ReactionChange, ReactionRequest};
use void_core::remote_changes::{self, unix_now, Applied, ChangeKind, NewChange, OwnReaction};
use void_core::sync::is_daemon_running;

use tracing::{debug, warn};

use crate::commands::connector_factory;
use crate::commands::resolve::resolve_message;
use crate::connectors::{self, Scheduling};
use crate::output::{parse_connector_type, resolve_connector_filter};
use crate::service::attach::{Attachments, FileArgs};
use crate::service::guard::{self, AgentContext, Recipient};
use crate::service::journal;
use crate::service::mentions::{self, MentionArgs};
use crate::service::scheduled::{conversation_of, schedule, schedule_on_service, Planned};

pub struct SendParams<'a> {
    pub to: Option<&'a str>,
    pub conversation: Option<&'a str>,
    pub via: &'a str,
    pub connection: Option<&'a str>,
    pub message: &'a str,
    pub subject: Option<&'a str>,
    pub signature: bool,
    pub signature_from: Option<&'a str>,
    pub cc: Option<&'a str>,
    pub bcc: Option<&'a str>,
    pub files: &'a FileArgs,
    pub mentions: &'a MentionArgs,
    pub at: Option<&'a str>,
    pub unless_reply: bool,
    pub priority: Option<&'a str>,
    pub click: Option<&'a str>,
    pub tags: &'a [String],
}

pub struct ReplyParams<'a> {
    pub message_id: &'a str,
    pub message: &'a str,
    pub files: &'a FileArgs,
    pub mentions: &'a MentionArgs,
    pub in_thread: bool,
    pub signature: bool,
    pub signature_from: Option<&'a str>,
    pub cc: Option<&'a str>,
    pub bcc: Option<&'a str>,
    pub at: Option<&'a str>,
    pub unless_reply: bool,
}

pub struct ReactParams<'a> {
    pub message_id: &'a str,
    pub emoji: Option<&'a str>,
    pub remove: bool,
    /// Connection to react from, when not the message's own.
    pub connection: Option<&'a str>,
}

pub struct ForwardParams<'a> {
    pub message_id: &'a str,
    pub to: &'a str,
    pub comment: Option<&'a str>,
    pub signature: bool,
    pub signature_from: Option<&'a str>,
    pub cc: Option<&'a str>,
    pub bcc: Option<&'a str>,
}

pub struct EditParams<'a> {
    pub message_id: &'a str,
    pub message: &'a str,
    /// Connection to edit from, when not the message's own.
    pub connection: Option<&'a str>,
    /// The command, for the guardrails: `edit` or its former spelling.
    pub action: &'static str,
}

pub struct DeleteParams<'a> {
    pub message_id: &'a str,
    pub for_me: bool,
}

pub struct ArchiveParams<'a> {
    pub message_ids: &'a [String],
    pub before: Option<&'a str>,
    pub connector: Option<&'a str>,
}

pub struct MuteParams<'a> {
    pub targets: &'a [String],
    pub unmute: bool,
    pub connection: Option<&'a str>,
    pub connector: Option<&'a str>,
}

/// Result of `send` / `reply`, including the time of a scheduled one.
pub struct OutboundResult {
    pub id: String,
    pub scheduled_at: Option<i64>,
    /// With several files: the id of each message sent, `id` first.
    pub ids: Option<Vec<String>>,
    /// With several files: what became of each message.
    pub messages: Option<Vec<Value>>,
    /// Some messages were sent (`ids`), not all.
    pub failure: Option<String>,
    /// Who sends a scheduled message.
    pub held_by: Option<HeldBy>,
    /// What was not sent as it was written, or will not leave as things are.
    pub warnings: Vec<String>,
}

impl OutboundResult {
    pub fn immediate(id: String) -> Self {
        Self {
            id,
            scheduled_at: None,
            ids: None,
            messages: None,
            failure: None,
            held_by: None,
            warnings: Vec::new(),
        }
    }

    fn with_warnings(mut self, warnings: Vec<String>) -> Self {
        self.warnings.extend(warnings);
        self
    }

    pub(super) fn scheduled(id: String, at: i64) -> Self {
        Self {
            scheduled_at: Some(at),
            ..Self::immediate(id)
        }
    }

    /// The JSON envelope of a send or reply: `output::outbound_data` (`id`,
    /// `status`, RFC 3339 `scheduled_at`), plus `ids` and `messages` with
    /// several files. `status` is `partial` when some were not sent.
    /// `warnings` is there when a part of the text was changed.
    pub fn cli_envelope(&self) -> Value {
        let mut data = crate::output::outbound_data(&self.id, self.scheduled_at);
        if let Some(ids) = &self.ids {
            data["ids"] = json!(ids);
            data["messages"] = json!(self.messages);
        }
        if let Some(held_by) = self.held_by {
            data["held_by"] = json!(held_by.as_str());
        }
        if !self.warnings.is_empty() {
            data["warnings"] = json!(self.warnings);
        }
        if self.failure.is_some() {
            data["status"] = json!("partial");
        }
        json!({ "data": data, "error": self.failure })
    }

    /// [`Self::cli_envelope`] for the MCP tools, plus `message_id`, the key
    /// they have always returned.
    pub fn envelope(&self) -> Value {
        let mut envelope = self.cli_envelope();
        envelope["data"]["message_id"] = json!(self.id);
        envelope
    }
}

pub fn format_scheduled_at(post_at: i64) -> String {
    chrono::DateTime::from_timestamp(post_at, 0)
        .map(|utc| utc.with_timezone(&chrono::Local))
        .map(|local| local.format("%Y-%m-%d %H:%M %Z").to_string())
        .unwrap_or_else(|| post_at.to_string())
}

pub async fn send(
    db: &Database,
    cfg: &VoidConfig,
    store_path: &Path,
    params: SendParams<'_>,
) -> anyhow::Result<OutboundResult> {
    let agent = AgentContext::detect();
    guard::ensure_agent_may_send(cfg, &agent, "send")?;
    if params.to.is_some() && params.conversation.is_some() {
        anyhow::bail!("--to cannot be combined with --conversation");
    }
    check_signature_from(params.signature, params.signature_from)?;

    let connector_type = parse_connector_type(params.via)
        .ok_or_else(|| anyhow::anyhow!("Unknown connector type: {}", params.via))?;

    let target_type = connector_type.to_string();
    if target_type == void_ntfy::CONNECTOR_ID {
        return send_ntfy(cfg, &agent, params).await;
    }
    for (flag, given) in [
        ("--priority", params.priority.is_some()),
        ("--click", params.click.is_some()),
        ("--tags", !params.tags.is_empty()),
    ] {
        if given {
            anyhow::bail!("{flag} is only supported for ntfy, not for {target_type}");
        }
    }
    params.mentions.check(&agent, &target_type)?;
    let SendTarget { connection, to } = resolve_send(
        db,
        cfg,
        &target_type,
        params.connection,
        params.to,
        params.conversation,
    )?;
    journal::connection(&connection.id);

    let plugin = connectors::by_id(connection.connector_type.as_str())
        .ok_or_else(|| anyhow::anyhow!("Unknown connector type: {}", connection.connector_type))?;

    check_gmail_options(
        &target_type,
        &[
            ("--subject", params.subject),
            ("--cc", params.cc),
            ("--bcc", params.bcc),
            ("--signature-from", params.signature_from),
        ],
        params.signature,
    )?;

    // Gmail accepts `a@x.com,b@y.com`: check each address on its own.
    let mut recipients = if to.contains(',') {
        guard::recipients_from_list(Some(&to))
    } else {
        vec![Recipient::new(
            [params.to, params.conversation, Some(to.as_str())]
                .into_iter()
                .flatten(),
        )]
    };
    recipients.extend(guard::recipients_from_list(params.cc));
    recipients.extend(guard::recipients_from_list(params.bcc));
    recipients.extend(
        params
            .mentions
            .recipients(db, &target_type, &connection.id)?,
    );
    guard::check_recipients(cfg, &agent, "send", &recipients)?;
    let outgoing = params.mentions.render(&target_type, params.message)?;
    mentions::warn(&outgoing.warnings);

    let text = MessageContent::Text {
        body: outgoing.text.clone(),
        subject: params.subject.map(str::to_string),
        append_signature: params.signature,
        signature_from: params.signature_from.map(str::to_string),
        cc: params.cc.map(str::to_string),
        bcc: params.bcc.map(str::to_string),
    };
    if let Some(at) = params.at {
        let conversation = match params.conversation {
            Some(id) => db.get_conversation(id)?,
            None => conversation_of(db, &target_type, &connection.id, &to)?,
        };
        let names = [params.to, params.conversation, Some(to.as_str())];
        let planned = Planned {
            connection,
            plugin,
            conversation,
            target: to.clone(),
            reply: None,
            reply_address: None,
            names: names.into_iter().flatten().map(str::to_string).collect(),
            mentions: params.mentions,
            notify: outgoing.notify,
            unless_reply: params.unless_reply,
            send_at: crate::commands::slack::parse_schedule_time(at)?,
        };
        let done = schedule(db, cfg, store_path, &agent, planned, text, params.files).await?;
        return Ok(done.with_warnings(outgoing.warnings));
    }
    only_scheduled(params.unless_reply)?;

    let attachments = Attachments::prepare(params.files, store_path, plugin, &agent).await?;
    let content = attachments.attach_to(text);

    let to = to.as_str();
    let outgoing = &outgoing;
    let send_one = |content: MessageContent| async move {
        let notify = outgoing.notified_in(content.text());
        if !notify.is_empty() {
            let target = MentionTarget::New {
                recipient: to.to_string(),
            };
            return send_mentioning(connection, store_path, &target, content, &notify).await;
        }
        via_daemon_or_direct(
            Daemon::for_connection(store_path, connection),
            || void_whatsapp::rpc::send_message(store_path, &connection.id, to, content.clone()),
            || async {
                let conn = connector_factory::build_outbound_connector(connection, store_path)?;
                conn.send_message(to, content.clone()).await
            },
        )
        .await
    };
    let sent = attachments.deliver(content, send_one).await?;
    Ok(sent.with_warnings(outgoing.warnings.clone()))
}

/// Send or reply, notifying `notify`: the connector puts them in the message.
/// A daemon of an earlier version refuses it.
async fn send_mentioning(
    connection: &void_core::config::ConnectionConfig,
    store_path: &Path,
    target: &MentionTarget,
    content: MessageContent,
    notify: &[String],
) -> anyhow::Result<String> {
    via_daemon_or_direct(
        Daemon::for_connection(store_path, connection),
        || {
            void_whatsapp::rpc::send_mentioning(
                store_path,
                &connection.id,
                target.clone(),
                void_whatsapp::rpc::message_content_to_rpc(&content),
                notify.to_vec(),
            )
        },
        || async {
            let conn = connector_factory::build_outbound_connector(connection, store_path)?;
            conn.send_mentioning(target, content.clone(), notify).await
        },
    )
    .await
}

/// `send` for ntfy. It has fields no other connector has, a default recipient
/// and its own delayed delivery. It keeps no session, so it never goes
/// through the daemon.
async fn send_ntfy(
    cfg: &VoidConfig,
    agent: &AgentContext,
    params: SendParams<'_>,
) -> anyhow::Result<OutboundResult> {
    for (flag, given) in [
        ("--conversation", params.conversation.is_some()),
        ("--file", !params.files.is_empty()),
        ("--cc", params.cc.is_some()),
        ("--bcc", params.bcc.is_some()),
        ("--signature", params.signature),
        ("--signature-from", params.signature_from.is_some()),
        ("--unless-reply", params.unless_reply),
        ("--mention", !params.mentions.mention.is_empty()),
        (
            "--mention-everyone",
            params.mentions.mention_everyone.is_some(),
        ),
    ] {
        if given {
            anyhow::bail!("{flag} is not supported for ntfy");
        }
    }

    let connection = connection_for_send(cfg, void_ntfy::CONNECTOR_ID, params.connection)?;
    let ntfy = connectors::build_ntfy(connection)?;
    // One valid topic: a comma-separated list is refused here, so the
    // recipient checked below is the one that gets the notification.
    let topic = match params.to {
        Some(to) => void_ntfy::validate_topic(to)?,
        None => ntfy.topic(),
    };
    let recipient = Recipient::topic(topic);
    journal::connection(&connection.id);
    journal::recipient(&recipient.display());
    guard::check_recipients(cfg, agent, "send", &[recipient])?;

    let deliver_at = params
        .at
        .map(crate::commands::slack::parse_schedule_time)
        .transpose()?;
    let notification = void_ntfy::Notification {
        message: params.message,
        title: params.subject,
        priority: params
            .priority
            .map(void_ntfy::Priority::parse)
            .transpose()?,
        tags: params.tags,
        click: params.click,
        deliver_at,
    };
    let id = ntfy.publish(topic, &notification).await?;
    Ok(OutboundResult {
        scheduled_at: deliver_at,
        ..OutboundResult::immediate(id)
    })
}

pub async fn reply(
    db: &Database,
    cfg: &VoidConfig,
    store_path: &Path,
    params: ReplyParams<'_>,
) -> anyhow::Result<OutboundResult> {
    let agent = AgentContext::detect();
    guard::ensure_agent_may_send(cfg, &agent, "reply")?;
    check_signature_from(params.signature, params.signature_from)?;

    let msg = resolve_message(db, params.message_id)?;
    journal::message(0, &msg);

    let conv = db
        .get_conversation(&msg.conversation_id)?
        .ok_or_else(|| anyhow::anyhow!("Conversation not found: {}", msg.conversation_id))?;

    check_gmail_options(
        &msg.connector,
        &[
            ("--cc", params.cc),
            ("--bcc", params.bcc),
            ("--signature-from", params.signature_from),
        ],
        params.signature,
    )?;
    params.mentions.check(&agent, &msg.connector)?;
    let mentioned = params
        .mentions
        .recipients(db, &msg.connector, &msg.connection_id)?;
    let outgoing = params.mentions.render(&msg.connector, params.message)?;

    let connection = connection_of_message(cfg, &msg)?;
    // A Gmail reply goes to addresses of the original (`Reply-To`, or `To` for
    // the account's own mail) that only the original tells for sure: it is
    // read once, checked here and used as it is below.
    let gmail = if connection.connector_type.as_str() == void_gmail::CONNECTOR_ID {
        let connector = connectors::build_gmail(connection, store_path, &cfg.sync)?;
        let target = connector.reply_target(&msg.external_id).await?;
        Some((connector, target))
    } else {
        None
    };
    let addresses = gmail.as_ref().map(|(_, target)| target.addresses());
    let mut recipients = reply_recipients(&conv, addresses.as_deref(), params.cc, params.bcc);
    recipients.extend(mentioned);
    journal::same_target();
    guard::check_recipients(cfg, &agent, "reply", &recipients)?;
    mentions::warn(&outgoing.warnings);

    let plugin = connectors::by_id(connection.connector_type.as_str())
        .ok_or_else(|| anyhow::anyhow!("Unknown connector type: {}", connection.connector_type))?;

    let connector_type = parse_connector_type(&connection.connector_type.to_string())
        .ok_or_else(|| anyhow::anyhow!("Unknown connector type: {}", connection.connector_type))?;

    let reply_id = connectors::build_reply_id(
        connector_type,
        &conv.external_id,
        reply_target_external_id(&msg, connector_type, params.in_thread),
    );
    let text = MessageContent::Text {
        body: outgoing.text.clone(),
        subject: None,
        append_signature: params.signature,
        signature_from: params.signature_from.map(str::to_string),
        cc: params.cc.map(str::to_string),
        bcc: params.bcc.map(str::to_string),
    };
    if let Some(at) = params.at {
        let send_at = crate::commands::slack::parse_schedule_time(at)?;
        if plugin.scheduling == Scheduling::No {
            anyhow::bail!("{} messages cannot be scheduled", service_name(plugin));
        }
        // The addresses checked above are those the reply will go to.
        let address = gmail
            .as_ref()
            .map(|(_, target)| target.header().to_string());
        let names = match &address {
            Some(address) => vec![address.clone()],
            None => vec![conv.id.clone(), conv.external_id.clone()],
        };
        let planned = Planned {
            connection,
            plugin,
            conversation: Some(conv),
            target: reply_id,
            reply: Some((msg.id.clone(), params.in_thread)),
            reply_address: address,
            names,
            mentions: params.mentions,
            notify: outgoing.notify,
            unless_reply: params.unless_reply,
            send_at,
        };
        let done = schedule(db, cfg, store_path, &agent, planned, text, params.files).await?;
        return Ok(done.with_warnings(outgoing.warnings));
    }
    only_scheduled(params.unless_reply)?;

    let attachments = Attachments::prepare(params.files, store_path, plugin, &agent).await?;
    let content = attachments.attach_to(text);

    let gmail = gmail.as_ref();
    let reply_id = reply_id.as_str();
    let quoted = (params.in_thread && plugin.writes_from_store).then_some(&msg);
    let outgoing = &outgoing;
    let send_one = |content: MessageContent| async move {
        if let Some((connector, target)) = gmail {
            return connector.reply_to(target, content).await;
        }
        let notify = outgoing.notified_in(content.text());
        if !notify.is_empty() {
            let target = MentionTarget::Reply {
                message_id: reply_id.to_string(),
                in_thread: params.in_thread,
            };
            return send_mentioning(connection, store_path, &target, content, &notify).await;
        }
        if let Some(quoted) = quoted {
            let conn = connector_factory::build_outbound_connector(connection, store_path)?;
            return conn.reply_quoting(reply_id, quoted, content).await;
        }
        via_daemon_or_direct(
            Daemon::for_connection(store_path, connection),
            || {
                void_whatsapp::rpc::reply_message(
                    store_path,
                    &connection.id,
                    reply_id,
                    content.clone(),
                    params.in_thread,
                )
            },
            || async {
                let conn = connector_factory::build_outbound_connector(connection, store_path)?;
                conn.reply(reply_id, content.clone(), params.in_thread)
                    .await
            },
        )
        .await
    };
    let sent = attachments.deliver(content, send_one).await?;
    Ok(sent.with_warnings(outgoing.warnings.clone()))
}

fn only_scheduled(unless_reply: bool) -> anyhow::Result<()> {
    anyhow::ensure!(
        !unless_reply,
        "--unless-reply is for a message to send later: add --at"
    );
    Ok(())
}

/// Refuse to act on a tombstone.
fn ensure_not_deleted(msg: &Message) -> anyhow::Result<()> {
    anyhow::ensure!(
        !msg.is_deleted(),
        "message {} was deleted by its author or an admin: nothing is left of it",
        msg.id
    );
    Ok(())
}

/// What became of a reaction the service did not refuse.
#[derive(Debug)]
pub struct Reacted {
    /// The message's void id.
    pub message_id: String,
    /// For a service that can take it later.
    pub(crate) remote: Option<RemoteUpdate>,
}

/// Add the user's reaction to a message, or remove it, on the service and in
/// the store.
///
/// It is not a send for the agent guard: an emoji carries nothing an agent
/// could write to someone. The hook permissions apply (`guard::check_command`).
pub async fn react(
    db: &Database,
    cfg: &VoidConfig,
    store_path: &Path,
    params: ReactParams<'_>,
) -> anyhow::Result<Reacted> {
    let msg = resolve_message(db, params.message_id)?;
    journal::message(0, &msg);
    ensure_not_deleted(&msg)?;

    let (name, from_store) = match connectors::by_id(&msg.connector) {
        Some(plugin) if plugin.supports_reactions => (plugin.menu_label, plugin.writes_from_store),
        Some(plugin) => anyhow::bail!("{} cannot send reactions", service_name(plugin)),
        None => anyhow::bail!("{} cannot send reactions", msg.connector),
    };
    if params.emoji.is_none() && !params.remove {
        anyhow::bail!("give the emoji to react with (--emoji), or --remove");
    }
    let conv = db
        .get_conversation(&msg.conversation_id)?
        .ok_or_else(|| anyhow::anyhow!("Conversation not found: {}", msg.conversation_id))?;
    let connection = connection_to_change(cfg, &msg, params.connection, name)?;
    if from_store {
        let conn = connector_factory::build_outbound_connector(connection, store_path)?;
        let remote = react_or_wait(db, conn.as_ref(), &msg, &conv, &params).await?;
        if let Some(reason) = remote.waiting_note(store_path) {
            journal::waiting(reason);
        }
        return Ok(Reacted {
            message_id: msg.id,
            remote: Some(remote),
        });
    }
    let request = ReactionRequest {
        external_id: msg.external_id.clone(),
        conversation_external_id: conv.external_id,
        sender: msg.sender.clone(),
        is_from_me: msg.is_from_me.unwrap_or(false),
        emoji: params.emoji.map(str::to_string),
        remove: params.remove,
    };

    let change = via_daemon_or_direct(
        Daemon::for_connection(store_path, connection),
        || void_whatsapp::rpc::react(store_path, &connection.id, request.clone()),
        || async {
            let conn = connector_factory::build_outbound_connector(connection, store_path)?;
            conn.react(&request).await
        },
    )
    .await?;
    store_reaction(db, &msg.id, change.as_ref());
    Ok(Reacted {
        message_id: msg.id,
        remote: None,
    })
}

/// React now if the service takes it, or keep the reaction for `void sync`.
async fn react_or_wait(
    db: &Database,
    conn: &dyn Connector,
    msg: &void_core::models::Message,
    conv: &Conversation,
    params: &ReactParams<'_>,
) -> anyhow::Result<RemoteUpdate> {
    let service = conn.deferred_reactions(&conv.external_id)?;
    let Some(emoji) = params.emoji else {
        anyhow::bail!(
            "you can have several reactions on one message: say which one to remove (--emoji)"
        );
    };
    let change = NewChange {
        external_id: msg.external_id.clone(),
        reaction: Some(OwnReaction {
            message_id: msg.id.clone(),
            emoji: void_core::emoji::to_character(emoji)?,
        }),
        ..conversation_change(
            conv,
            if params.remove {
                ChangeKind::Unreact
            } else {
                ChangeKind::React
            },
        )
    };
    let mut remote = RemoteUpdate::default();
    match remote_changes::request(db, service.as_ref(), &change, &unix_now).await? {
        Applied::Refused(error) => anyhow::bail!(error),
        applied => remote.add(applied),
    }
    Ok(remote)
}

/// "iMessage" for "iMessage (macOS)".
fn service_name(plugin: &connectors::ConnectorPlugin) -> &'static str {
    let label = plugin.menu_label;
    label.split_once(" (").map_or(label, |(name, _)| name)
}

/// The connection named `explicit`, of the message's service (`name`), or the
/// message's own.
fn connection_to_change<'c>(
    cfg: &'c VoidConfig,
    msg: &Message,
    explicit: Option<&str>,
    name: &str,
) -> anyhow::Result<&'c void_core::config::ConnectionConfig> {
    match explicit {
        Some(id) => cfg
            .find_connection(id)
            .filter(|c| c.connector_type.as_str() == msg.connector)
            .ok_or_else(|| anyhow::anyhow!("No {name} connection '{id}' in config.toml")),
        None => connection_of_message(cfg, msg),
    }
}

/// Apply to the store a reaction the service accepted. A failure is only
/// reported: failing the command would make its caller react again.
fn store_reaction(db: &Database, message_id: &str, change: Option<&ReactionChange>) {
    let stored = match change {
        Some(change) => db.apply_reaction_change(message_id, change),
        None => Ok(false),
    };
    match stored {
        Ok(true) => {}
        Ok(false) => eprintln!(
            "Warning: the service accepted the change without details; void shows it once it is synced."
        ),
        Err(e) => {
            warn!(message_id, error = %e, "failed to store the reaction");
            eprintln!("Warning: the change was made on the service but not stored: {e}");
        }
    }
}

/// Send through the running daemon's connection when it has one, directly
/// otherwise. The daemon serves every connection it runs (TG-09 / WA-16),
/// so a CLI write shares the daemon's session (WhatsApp, Telegram) instead
/// of opening a second one.
///
/// "A daemon holds the lock" does not mean "it serves this connection": it
/// may have been started with `--connectors slack`, or the connection failed
/// its start-up check under `--allow-broken`. When the daemon answers that it
/// does not know the connection, it does not use its session, so the direct
/// route is safe.
///
/// No answer at all proves nothing: the endpoint is also missing while the
/// daemon starts, or restarts its connectors after a change of config.toml.
/// Two processes must not use one session (WhatsApp drops the first), so a
/// connection with a session waits for the endpoint, up to `daemon.wait`. The
/// endpoint comes back before the connection does: a refusal because it is not
/// connected yet is waited for too, since nothing was sent.
pub(crate) async fn via_daemon_or_direct<T, R, RF, D, DF>(
    daemon: Daemon<'_>,
    rpc: R,
    direct: D,
) -> anyhow::Result<T>
where
    R: Fn() -> RF,
    RF: std::future::Future<Output = anyhow::Result<T>>,
    D: FnOnce() -> DF,
    DF: std::future::Future<Output = anyhow::Result<T>>,
{
    let give_up = tokio::time::Instant::now() + daemon.wait;
    while is_daemon_running(daemon.store_path) {
        match rpc().await {
            Ok(v) => return Ok(v),
            Err(e) if is_not_registered(&e) => {
                debug!(error = %e, "daemon does not serve this connection, sending directly");
                break;
            }
            Err(e)
                if daemon.has_session
                    && is_not_connected(&e)
                    && tokio::time::Instant::now() < give_up =>
            {
                debug!(error = %e, "the daemon is not connected yet");
                tokio::time::sleep(DAEMON_POLL).await;
            }
            Err(e) if !is_unreachable(&e) => return Err(e),
            Err(_) if !daemon.has_session => break,
            Err(e) if tokio::time::Instant::now() >= give_up => {
                return Err(e.context(format!(
                    "the sync daemon is running but did not answer within {}s, so nothing was \
                     done. It may be starting: try again, or run `void sync restart`",
                    daemon.wait.as_secs()
                )));
            }
            Err(e) => {
                debug!(error = %e, "the daemon does not answer yet");
                tokio::time::sleep(DAEMON_POLL).await;
            }
        }
    }
    direct().await
}

/// How long a write waits for a daemon that is starting.
const DAEMON_WAIT: std::time::Duration = std::time::Duration::from_secs(15);
const DAEMON_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// The daemon a write may go through.
pub(crate) struct Daemon<'a> {
    store_path: &'a Path,
    /// Whether the connection keeps a session that two processes must not
    /// use at once.
    has_session: bool,
    wait: std::time::Duration,
}

impl<'a> Daemon<'a> {
    pub(crate) fn for_connection(
        store_path: &'a Path,
        connection: &void_core::config::ConnectionConfig,
    ) -> Self {
        let connector = connection.connector_type.as_str();
        Self {
            has_session: [void_whatsapp::CONNECTOR_ID, void_telegram::CONNECTOR_ID]
                .contains(&connector),
            ..Self::with_session(store_path)
        }
    }

    /// For a connection known to keep a session.
    pub(crate) fn with_session(store_path: &'a Path) -> Self {
        Self {
            store_path,
            has_session: true,
            wait: DAEMON_WAIT,
        }
    }
}

/// No endpoint, or nobody behind it.
pub(crate) fn is_unreachable(e: &anyhow::Error) -> bool {
    format!("{e:#}").contains("failed to connect to WhatsApp RPC")
}

/// The daemon answered that its WhatsApp connection is not up. It says so
/// before it writes anything, so asking again cannot send twice.
fn is_not_connected(e: &anyhow::Error) -> bool {
    let text = format!("{e:#}");
    text.contains("WhatsApp sync connection not ready")
        || text.contains("Nothing was written to the socket")
}

/// The daemon answered that it does not serve the connection.
fn is_not_registered(e: &anyhow::Error) -> bool {
    // "no WhatsApp connection registered for" from daemons before WA-16.
    format!("{e:#}").contains("connection registered for")
}

/// Who a reply reaches, for the agent allow-lists and the journal: the
/// `addresses` it goes to for Gmail, the conversation otherwise, and the
/// people in copy.
fn reply_recipients(
    conv: &void_core::models::Conversation,
    addresses: Option<&[String]>,
    cc: Option<&str>,
    bcc: Option<&str>,
) -> Vec<Recipient> {
    let mut recipients: Vec<Recipient> = match addresses {
        Some(addresses) => addresses.iter().map(|a| Recipient::new([a])).collect(),
        None => vec![conversation_recipient(conv)],
    };
    let names: Vec<String> = recipients.iter().map(Recipient::display).collect();
    journal::recipient(&names.join(", "));
    recipients.extend(guard::recipients_from_list(cc));
    recipients.extend(guard::recipients_from_list(bcc));
    recipients
}

/// A conversation is known by its void id and its connector-side id.
pub(crate) fn conversation_recipient(conv: &void_core::models::Conversation) -> Recipient {
    Recipient::new([conv.id.as_str(), conv.external_id.as_str()])
}

/// External id an immediate reply targets: for Slack the bare `ts` (the
/// thread root for a threaded reply), the message itself otherwise.
fn reply_target_external_id(
    msg: &void_core::models::Message,
    connector_type: void_core::models::ConnectorType,
    in_thread: bool,
) -> &str {
    if connector_type != void_core::models::ConnectorType::from_static(void_slack::CONNECTOR_ID) {
        &msg.external_id
    } else if in_thread {
        slack_thread_root_ts(msg)
    } else {
        void_slack::connector::ids::message_ts(&msg.external_id)
    }
}

/// `ts` of the thread a Slack reply should land in.
///
/// Slack requires `thread_ts` to be the parent's `ts`, never a reply's. Sync
/// stores the parent as `reply_to_id` (`{connection_id}-{channel}-{thread_ts}`,
/// or `{connection_id}-{thread_ts}` for rows stored before SLK-14), so a
/// message that is itself a threaded reply resolves to its parent; anything
/// else is (or starts) its own thread.
fn slack_thread_root_ts(msg: &void_core::models::Message) -> &str {
    msg.reply_to_id
        .as_deref()
        .and_then(|id| void_slack::connector::ids::ts_from_row_id(id, &msg.connection_id))
        .unwrap_or_else(|| void_slack::connector::ids::message_ts(&msg.external_id))
}

/// Whether the user wrote `msg`; `None` when void does not know.
fn written_by_me(msg: &Message) -> Option<bool> {
    msg.is_from_me
        .or_else(|| void_core::hooks::is_own_message(msg).then_some(true))
}

/// A message `edit` and `delete` may touch: not deleted, on a service that
/// allows it, and the user's own. Not known to be is a refusal: an admin's
/// account can delete the messages of others.
fn message_to_change(
    db: &Database,
    message_id: &str,
    verb: &str,
) -> anyhow::Result<(Message, Conversation, &'static str)> {
    let msg = resolve_message(db, message_id)?;
    journal::message(0, &msg);
    ensure_not_deleted(&msg)?;
    let plugin = connectors::by_id(&msg.connector)
        .ok_or_else(|| anyhow::anyhow!("void cannot {verb} messages of {}", msg.connector))?;
    let name = service_name(plugin);
    if let Err(why) = plugin.message_changes {
        anyhow::bail!("void cannot {verb} {name} messages: {why}");
    }
    match written_by_me(&msg) {
        Some(true) => {}
        Some(false) => anyhow::bail!(
            "message {} is not yours: void can only {verb} messages you sent",
            msg.id
        ),
        None => anyhow::bail!(
            "void does not know message {} as yours: it can only {verb} messages you sent",
            msg.id
        ),
    }
    let conv = db
        .get_conversation(&msg.conversation_id)?
        .ok_or_else(|| anyhow::anyhow!("Conversation not found: {}", msg.conversation_id))?;
    Ok((msg, conv, name))
}

/// Give a message the user sent a new text, on the service then in the store.
/// Returns the message as it was.
///
/// Guarded like a send: people read what an agent writes there.
pub async fn edit(
    db: &Database,
    cfg: &VoidConfig,
    store_path: &Path,
    params: EditParams<'_>,
) -> anyhow::Result<Message> {
    let agent = AgentContext::detect();
    guard::ensure_agent_may_send(cfg, &agent, params.action)?;

    let (msg, conv, name) = message_to_change(db, params.message_id, "edit")?;
    let recipient = conversation_recipient(&conv);
    journal::recipient(&recipient.display());
    guard::check_recipients(cfg, &agent, params.action, &[recipient])?;
    anyhow::ensure!(
        !params.message.trim().is_empty(),
        "the new text is empty: use `void delete` to take the message back"
    );

    let connection = connection_to_change(cfg, &msg, params.connection, name)?;
    let outgoing = mentions::render_edit(&msg, params.message);
    mentions::warn(&outgoing.warnings);
    let request = EditRequest {
        external_id: msg.external_id.clone(),
        conversation_external_id: conv.external_id,
        sent_at: msg.timestamp,
        media_type: msg.media_type.clone(),
        text: outgoing.text.clone(),
    };
    let edited = via_daemon_or_direct(
        Daemon::for_connection(store_path, connection),
        || void_whatsapp::rpc::edit(store_path, &connection.id, request.clone()),
        || async {
            let conn = connector_factory::build_outbound_connector(connection, store_path)?;
            conn.edit(&request).await
        },
    )
    .await?;
    let body = edited.body.unwrap_or(outgoing.text);
    // The service took this edit just now: it is later than the stored one,
    // whatever the clocks say.
    let at = edited
        .at
        .unwrap_or_else(unix_now)
        .max(msg.edited_at().unwrap_or(0));
    let change = MessageChange::Edited {
        body,
        at,
        // The connector of WhatsApp edits without mentions. The others say
        // them in the text, or send the new version.
        mentions: (msg.connector == void_whatsapp::CONNECTOR_ID).then(Vec::new),
    };
    warn_if_not_stored(&msg.id, db.change_stored_message(&msg.id, &change));
    Ok(msg)
}

/// Delete a message the user sent, on the service then in the store, where a
/// tombstone stays. Returns the message as it was.
pub async fn delete(
    db: &Database,
    cfg: &VoidConfig,
    store_path: &Path,
    params: DeleteParams<'_>,
) -> anyhow::Result<Message> {
    let agent = AgentContext::detect();
    guard::ensure_agent_may_delete(cfg, &agent)?;

    let (msg, conv, _) = message_to_change(db, params.message_id, "delete")?;
    let recipient = conversation_recipient(&conv);
    journal::recipient(&recipient.display());
    guard::check_delete(cfg, &agent, recipient)?;

    let connection = connection_of_message(cfg, &msg)?;
    let request = DeleteRequest {
        external_id: msg.external_id.clone(),
        conversation_external_id: conv.external_id,
        sent_at: msg.timestamp,
        for_me: params.for_me,
    };
    via_daemon_or_direct(
        Daemon::for_connection(store_path, connection),
        || void_whatsapp::rpc::delete(store_path, &connection.id, request.clone()),
        || async {
            let conn = connector_factory::build_outbound_connector(connection, store_path)?;
            conn.delete(&request).await
        },
    )
    .await?;
    warn_if_not_stored(&msg.id, db.mark_message_deleted(&msg.id, unix_now()));
    Ok(msg)
}

/// The service accepted the change, so a failure to store it is only
/// reported: failing the command would make its caller do it again.
fn warn_if_not_stored(message_id: &str, stored: Result<ChangeOutcome, DbError>) {
    if let Err(e) = stored {
        warn!(message_id, error = %e, "failed to store a change of a message");
        eprintln!("Warning: the change was made on the service but not stored: {e}");
    }
}

pub async fn forward(
    db: &Database,
    cfg: &VoidConfig,
    store_path: &Path,
    params: ForwardParams<'_>,
) -> anyhow::Result<String> {
    guard::check_outbound_lists(cfg, "forward", &[Some(params.to), params.cc, params.bcc])?;
    check_signature_from(params.signature, params.signature_from)?;

    let msg = resolve_message(db, params.message_id)?;
    journal::message(0, &msg);
    ensure_not_deleted(&msg)?;
    if params.comment.is_some() {
        check_comment_supported(&msg.connector)?;
    }
    check_gmail_options(
        &msg.connector,
        &[
            ("--cc", params.cc),
            ("--bcc", params.bcc),
            ("--signature-from", params.signature_from),
        ],
        params.signature,
    )?;

    let conv = db
        .get_conversation(&msg.conversation_id)?
        .ok_or_else(|| anyhow::anyhow!("Conversation not found: {}", msg.conversation_id))?;

    let connection = connection_of_message(cfg, &msg)?;

    let comment = params
        .comment
        .map(|c| mentions::plain_comment(&msg.connector, c))
        .transpose()?;
    if let Some(comment) = &comment {
        mentions::warn(&comment.warnings);
    }
    let options = void_core::connector::ForwardOptions {
        comment: comment.as_ref().map(|c| c.text.as_str()),
        append_signature: params.signature,
        signature_from: params.signature_from,
        cc: params.cc,
        bcc: params.bcc,
    };
    via_daemon_or_direct(
        Daemon::for_connection(store_path, connection),
        || {
            void_whatsapp::rpc::forward_message(
                store_path,
                &connection.id,
                &msg.external_id,
                &conv.external_id,
                params.to,
                options,
            )
        },
        || async {
            let conn = connector_factory::build_connector(connection, store_path)?;
            conn.forward(&msg.external_id, &conv.external_id, params.to, options)
                .await
        },
    )
    .await
}

pub async fn archive(
    db: &Database,
    cfg: &VoidConfig,
    store_path: &Path,
    params: ArchiveParams<'_>,
) -> anyhow::Result<Value> {
    // clap refuses these on the command line; the MCP tool comes here directly.
    if params.before.is_some() && !params.message_ids.is_empty() {
        anyhow::bail!("--before cannot be combined with message IDs");
    }
    if params.connector.is_some() && params.before.is_none() {
        anyhow::bail!("--connector requires --before");
    }
    if let Some(before) = params.before {
        return archive_bulk_before(db, before, params.connector);
    }

    if params.message_ids.is_empty() {
        anyhow::bail!("at least one message ID is required (or use --before DATE)");
    }

    archive_by_ids(db, cfg, store_path, params.message_ids).await
}

pub fn mute(
    db: &Database,
    cfg: &mut VoidConfig,
    config_path: &Path,
    params: MuteParams<'_>,
) -> anyhow::Result<Value> {
    use crate::commands::mute::resolve;

    let connector = resolve_connector_filter(params.connector)?;
    let mute = !params.unmute;
    let action = if mute { "muted" } else { "unmuted" };
    let mut results = Vec::new();
    let mut affected_connections = HashSet::new();
    let mut config_changed = false;

    for target in params.targets {
        let matches =
            resolve::resolve_targets(db, target, params.connection, connector.as_deref())?;

        if matches.is_empty() {
            eprintln!("no conversation matching \"{target}\" found");
            results.push(json!({
                "target": target,
                "error": "not found",
            }));
            continue;
        }

        for conv in matches {
            // The mute lives in the connection's `ignore_conversations`: a
            // conversation whose connection is not in this config cannot be
            // (un)muted, and must not be reported as done.
            if cfg.find_connection(&conv.connection_id).is_none() {
                results.push(json!({
                    "id": conv.id,
                    "connection_id": conv.connection_id,
                    "is_muted": conv.is_muted,
                    "error": format!("connection '{}' is not in config.toml", conv.connection_id),
                }));
                continue;
            }
            let changed = if mute {
                cfg.add_ignore_conversation(&conv.connection_id, conv.external_id.clone())
            } else {
                let name = conv.name.as_deref();
                let mut removed =
                    cfg.remove_ignore_conversation(&conv.connection_id, &conv.external_id, name);
                if let Some(id) = db.merged_external_id(&conv.connection_id, &conv.external_id)? {
                    removed |= cfg.remove_ignore_conversation(&conv.connection_id, &id, None);
                }
                removed
            };
            config_changed |= changed;
            affected_connections.insert(conv.connection_id.clone());

            let name = conv.name.as_deref().unwrap_or(&conv.id);
            eprintln!("{action}: {name} [{}] ({})", conv.connector, conv.id);
            results.push(json!({
                "id": conv.id,
                "name": name,
                "connector": conv.connector,
                "connection_id": conv.connection_id,
                "external_id": conv.external_id,
                "is_muted": mute,
            }));
        }
    }

    if config_changed {
        cfg.save(config_path)?;
        for connection_id in &affected_connections {
            if let Some(conn) = cfg.connections.iter().find(|c| c.id == *connection_id) {
                db.sync_ignore_conversations(&conn.id, &conn.ignore_conversations)?;
            }
        }
    }

    // Only now: the mutes take effect when the config is saved.
    let mut batch = Batch::default();
    for row in results {
        batch.push(row);
    }
    Ok(batch.envelope())
}

/// The account a reply (or any outbound action on an existing message) must
/// use: the connection that received the message. Never another account of the
/// same connector type, which would answer from the wrong number or workspace.
pub(crate) fn connection_of_message<'c>(
    cfg: &'c VoidConfig,
    msg: &void_core::models::Message,
) -> anyhow::Result<&'c void_core::config::ConnectionConfig> {
    cfg.find_connection(&msg.connection_id).ok_or_else(|| {
        anyhow::anyhow!(
            "Connection '{}' of message {} is not in config.toml",
            msg.connection_id,
            msg.id
        )
    })
}

/// Account and connector-side recipient of a `send`.
pub(crate) struct SendTarget<'c> {
    pub connection: &'c void_core::config::ConnectionConfig,
    pub to: String,
}

/// Pick the account and recipient of a `send`.
///
/// `--conversation` sends from the conversation's own account (`--connection`
/// must agree with it). Otherwise the account is the first connection of the
/// type, or the one named by `--connection`, and a `#name` recipient is looked
/// up among that account's conversations only.
pub(crate) fn resolve_send<'c>(
    db: &Database,
    cfg: &'c VoidConfig,
    connector_type: &str,
    explicit_connection: Option<&str>,
    to: Option<&str>,
    conversation: Option<&str>,
) -> anyhow::Result<SendTarget<'c>> {
    if let Some(conv_id) = conversation {
        let conv = conversation_for_send(db, conv_id, connector_type)?;
        if let Some(explicit) = explicit_connection {
            if explicit != conv.connection_id {
                anyhow::bail!(
                    "Conversation {conv_id} belongs to connection '{}', not '{explicit}'",
                    conv.connection_id
                );
            }
        }
        let connection = cfg.find_connection(&conv.connection_id).ok_or_else(|| {
            anyhow::anyhow!(
                "Connection '{}' of conversation {conv_id} is not in config.toml",
                conv.connection_id
            )
        })?;
        return Ok(SendTarget {
            connection,
            to: conv.external_id,
        });
    }

    let connection = connection_for_send(cfg, connector_type, explicit_connection)?;
    let to = to.ok_or_else(|| anyhow::anyhow!("Either --to or --conversation is required"))?;
    let to = resolve_channel_name(db, to, connector_type, Some(&connection.id))?;
    Ok(SendTarget { connection, to })
}

/// The connection named `explicit`, or the first one of the type.
fn connection_for_send<'c>(
    cfg: &'c VoidConfig,
    connector_type: &str,
    explicit: Option<&str>,
) -> anyhow::Result<&'c void_core::config::ConnectionConfig> {
    cfg.connections
        .iter()
        .find(|a| a.connector_type.as_str() == connector_type && explicit.is_none_or(|n| a.id == n))
        .ok_or_else(|| {
            guard::not_found(match explicit {
                Some(id) => connector_factory::no_connection_named(connector_type, id),
                None => format!("No {connector_type} connection found in config.toml"),
            })
        })
}

fn conversation_for_send(
    db: &Database,
    conv_id: &str,
    connector_type: &str,
) -> anyhow::Result<void_core::models::Conversation> {
    let conv = db
        .get_conversation(conv_id)?
        .ok_or_else(|| guard::not_found(format!("Conversation not found: {conv_id}")))?;
    if conv.connector != connector_type {
        anyhow::bail!(
            "Conversation {conv_id} belongs to connector {}, not {connector_type}",
            conv.connector
        );
    }
    Ok(conv)
}

/// Map `#name` to the external id of the conversation with that exact name,
/// restricted to `connection_id` when given (two Slack workspaces can both have
/// `#general`). Anything else, or an unknown name, is passed through. A name
/// that several conversations have is an error: one of them is someone else.
fn resolve_channel_name(
    db: &Database,
    to: &str,
    connector_type: &str,
    connection_id: Option<&str>,
) -> anyhow::Result<String> {
    let Some(name) = to.strip_prefix('#') else {
        return Ok(to.to_string());
    };
    let mut found = db.find_conversations_named(name, connector_type)?;
    found.retain(|c| connection_id.is_none_or(|id| c.connection_id == id));
    match found.as_slice() {
        [] => Ok(to.to_string()),
        [one] => Ok(one.external_id.clone()),
        several => {
            let ids: Vec<&str> = several.iter().map(|c| c.id.as_str()).collect();
            anyhow::bail!(
                "several conversations are named \"{name}\": use --conversation with one of {}",
                ids.join(", ")
            )
        }
    }
}

/// Resolve `#channel-name` to a channel ID using the local database, or map a
/// void conversation id to its connector external id when `--conversation` is used.
#[cfg(test)]
pub fn resolve_send_target(
    db: &Database,
    to: Option<&str>,
    conversation: Option<&str>,
    connector_type: &str,
) -> anyhow::Result<String> {
    if let Some(conv_id) = conversation {
        return Ok(conversation_for_send(db, conv_id, connector_type)?.external_id);
    }
    let to = to.ok_or_else(|| anyhow::anyhow!("Either --to or --conversation is required"))?;
    resolve_channel_name(db, to, connector_type, None)
}

fn archive_bulk_before(
    db: &Database,
    date_str: &str,
    connector: Option<&str>,
) -> anyhow::Result<Value> {
    let before_ts = crate::commands::time_args::range_start(date_str, "--before")?;

    let connector_filter = resolve_connector_filter(connector)?;

    let messages = db.bulk_archive_before(before_ts, connector_filter.as_deref())?;
    journal::spread(&messages);
    for msg in &messages {
        cleanup_cached_files(msg);
    }

    Ok(json!({ "data": { "archived_count": messages.len() }, "error": null }))
}

async fn archive_by_ids(
    db: &Database,
    cfg: &VoidConfig,
    store_path: &Path,
    message_ids: &[String],
) -> anyhow::Result<Value> {
    let mut connectors = ConnectorCache::default();
    let mut results = Batch::default();

    for (index, message_id) in message_ids.iter().enumerate() {
        let msg = match resolve_message(db, message_id) {
            Ok(m) => m,
            Err(e) => {
                results.push(json!({
                    "message_id": message_id,
                    "is_archived": false,
                    "error": e.to_string(),
                }));
                continue;
            }
        };
        journal::message(index, &msg);

        let conv = match db.get_conversation(&msg.conversation_id)? {
            Some(c) => c,
            None => {
                results.push(json!({
                    "message_id": message_id,
                    "is_archived": false,
                    "error": "conversation not found",
                }));
                continue;
            }
        };

        let archived = db.mark_message_archived_with_context(&msg.id)?;
        journal::along_with(index, &archived);
        // An explicit archive ends any snooze (and its resurfaced flag).
        db.delete_snooze_for_message(&msg)?;

        let remote = match connectors.get(cfg, store_path, &msg) {
            Ok(conn) => {
                let mut remote =
                    sync_remote_archive(db, conn.as_ref(), &msg, &conv.external_id, &archived)
                        .await?;
                let messages = if archived.is_empty() {
                    std::slice::from_ref(&msg)
                } else {
                    &archived
                };
                if let Err(e) = conn.archived_for_good(db, messages).await {
                    let error = format!("remote archive failed: {e:#}");
                    remote.error.get_or_insert(error);
                }
                remote
            }
            Err(e) => RemoteUpdate::failed(e),
        };

        if archived.is_empty() {
            // Already archived: no row to clean up, but the cached files of the
            // resolved message may still be around from an earlier run.
            cleanup_cached_files(&msg);
        } else {
            for archived_msg in &archived {
                cleanup_cached_files(archived_msg);
            }
        }

        let mut row = json!({
            "message_id": message_id,
            "is_archived": true,
            // Rows newly archived by this call: the message plus its context
            // siblings. Zero means it was already archived.
            "archived_count": archived.len(),
        });
        remote.describe(&mut row, store_path);
        results.push(row);
    }

    Ok(results.envelope())
}

/// Results of a batch write, one row per item in order, noted in the hook
/// journal as they come.
#[derive(Default)]
pub(super) struct Batch(Vec<Value>);

impl Batch {
    pub(super) fn push(&mut self, row: Value) {
        journal::batch_row(self.0.len(), &row);
        self.0.push(row);
    }

    pub(super) fn envelope(self) -> Value {
        batch_envelope(self.0)
    }
}

/// Undo `archive`: put each message back in the inbox with the messages that
/// were archived with it, here and on the remote service.
pub async fn unarchive(
    db: &Database,
    cfg: &VoidConfig,
    store_path: &Path,
    message_ids: &[String],
) -> anyhow::Result<Value> {
    if message_ids.is_empty() {
        anyhow::bail!("at least one message ID is required");
    }

    let mut connectors = ConnectorCache::default();
    let mut results = Batch::default();

    for (index, message_id) in message_ids.iter().enumerate() {
        let msg = match resolve_message(db, message_id) {
            Ok(m) => m,
            Err(e) => {
                results.push(json!({
                    "message_id": message_id,
                    // Unknown: `false` would read as a success.
                    "is_archived": null,
                    "error": e.to_string(),
                }));
                continue;
            }
        };

        journal::message(index, &msg);

        let restored = db.unarchive_message_with_context(&msg.id)?;
        journal::along_with(index, &restored);
        let mut void_only = false;
        let remote = match connectors.get(cfg, store_path, &msg) {
            Ok(conn) => {
                void_only = conn.remote_archive_is_final();
                sync_remote_unarchive(db, conn.as_ref(), &msg, &restored).await?
            }
            Err(e) => RemoteUpdate::failed(e),
        };

        let mut row = json!({
            "message_id": message_id,
            "is_archived": false,
            // Zero means it was not archived.
            "unarchived_count": restored.len(),
        });
        remote.describe(&mut row, store_path);
        if void_only {
            row["remote_synced"] = json!(false);
            row["note"] = json!(format!(
                "restored in void only: {} cannot undo an archive",
                msg.connector
            ));
        }
        results.push(row);
    }

    Ok(results.envelope())
}

/// Envelope of a batch (`archive`, `unarchive`, `snooze`, `unsnooze`, `mute`,
/// and the reads of `message`): one row per item in `data`, and a top-level `error` when any item failed
/// (`error`) or could not be applied on the service (`remote_error`), so a
/// caller checking `error` or the exit code sees it.
pub(crate) fn batch_envelope(results: Vec<Value>) -> Value {
    let has = |r: &Value, key: &str| r.get(key).is_some_and(|v| !v.is_null());
    let total = results.len();
    let failed = results.iter().filter(|r| has(r, "error")).count();
    let remote = results.iter().filter(|r| has(r, "remote_error")).count();
    let mut problems = Vec::new();
    if failed > 0 {
        problems.push(format!("{failed} of {total} item(s) failed"));
    }
    if remote > 0 {
        problems.push(format!(
            "{remote} of {total} item(s) not updated on the remote service"
        ));
    }
    let error = if problems.is_empty() {
        Value::Null
    } else {
        json!(problems.join("; "))
    };
    json!({ "data": results, "error": error })
}

/// Connectors for remote updates of stored messages, built once per
/// connection. A message is only ever updated through its own connection.
#[derive(Default)]
struct ConnectorCache(HashMap<String, Result<std::sync::Arc<dyn Connector>, String>>);

impl ConnectorCache {
    fn get(
        &mut self,
        cfg: &VoidConfig,
        store_path: &Path,
        msg: &void_core::models::Message,
    ) -> Result<std::sync::Arc<dyn Connector>, String> {
        self.0
            .entry(msg.connection_id.clone())
            .or_insert_with(|| {
                let connection = connection_of_message(cfg, msg).map_err(|e| e.to_string())?;
                connector_factory::build_connector(connection, store_path)
                    .map_err(|e| format!("cannot build the {} connector: {e}", msg.connector))
            })
            .clone()
    }
}

fn iso8601(ts: i64) -> Value {
    chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0)
        .map(|dt| json!(dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)))
        .unwrap_or_else(|| json!(ts))
}

fn warn_if_no_daemon(store_path: &Path) {
    if !is_daemon_running(store_path) {
        eprintln!(
            "warning: the sync daemon is not running. Snoozed messages come back only while \
             `void sync start --daemon` runs."
        );
    }
}

/// Snooze messages until `until_ts`: archive each one with its context group
/// (removing it from the Gmail inbox, as `archive` does) and record the
/// wake-up time. The sync daemon brings it back.
pub async fn snooze(
    db: &Database,
    cfg: &VoidConfig,
    store_path: &Path,
    message_ids: &[String],
    until_ts: i64,
) -> anyhow::Result<Value> {
    if message_ids.is_empty() {
        anyhow::bail!("at least one message ID is required");
    }
    let now = chrono::Utc::now().timestamp();
    if until_ts <= now {
        anyhow::bail!("--until must be in the future");
    }

    let mut connectors = ConnectorCache::default();
    let mut results = Batch::default();

    for (index, message_id) in message_ids.iter().enumerate() {
        let msg = match resolve_message(db, message_id) {
            Ok(m) => m,
            Err(e) => {
                results.push(json!({
                    "message_id": message_id,
                    "is_snoozed": false,
                    "error": e.to_string(),
                }));
                continue;
            }
        };
        journal::message(index, &msg);
        let Some(conv) = db.get_conversation(&msg.conversation_id)? else {
            results.push(json!({
                "message_id": message_id,
                "is_snoozed": false,
                "error": "conversation not found",
            }));
            continue;
        };

        // Recorded before the service is called: a command interrupted there
        // must not leave the messages archived with nothing to bring them back.
        let (archived, snooze) = db.archive_until(&msg, now, until_ts)?;
        journal::along_with(index, &archived);
        let remote = match connectors.get(cfg, store_path, &msg) {
            Ok(conn) => {
                sync_remote_archive(db, conn.as_ref(), &msg, &conv.external_id, &archived).await?
            }
            Err(e) => RemoteUpdate::failed(e),
        };

        let mut row = json!({
            "message_id": message_id,
            "is_snoozed": true,
            "snoozed_until": iso8601(snooze.snoozed_until),
            "archived_count": archived.len(),
        });
        remote.describe(&mut row, store_path);
        results.push(row);
    }

    if results.0.iter().any(|r| r["is_snoozed"] == true) {
        warn_if_no_daemon(store_path);
    }
    Ok(results.envelope())
}

/// Put snoozed messages back in the inbox now and forget their snooze.
pub async fn unsnooze(
    db: &Database,
    cfg: &VoidConfig,
    store_path: &Path,
    message_ids: &[String],
) -> anyhow::Result<Value> {
    if message_ids.is_empty() {
        anyhow::bail!("at least one message ID is required");
    }

    let mut connectors = ConnectorCache::default();
    let mut results = Batch::default();

    for (index, message_id) in message_ids.iter().enumerate() {
        let msg = match resolve_message(db, message_id) {
            Ok(m) => m,
            Err(e) => {
                results.push(json!({
                    "message_id": message_id,
                    "is_snoozed": false,
                    "error": e.to_string(),
                }));
                continue;
            }
        };
        journal::message(index, &msg);
        let Some(snooze) = db.snooze_for_message(&msg)?.filter(|s| s.is_active()) else {
            results.push(json!({
                "message_id": message_id,
                "is_snoozed": false,
                "error": "message is not snoozed",
            }));
            continue;
        };

        let remote = match (
            connectors.get(cfg, store_path, &msg),
            db.get_conversation(&snooze.conversation_id)?,
        ) {
            (Ok(conn), Some(conv)) => {
                let mut remote = RemoteUpdate::default();
                remote
                    .unarchive(db, conn.as_ref(), &msg.external_id, &conv)
                    .await?;
                remote.context("remote unarchive failed: ")
            }
            (Err(e), _) => RemoteUpdate::failed(e),
            (Ok(_), None) => RemoteUpdate::failed("conversation not found".into()),
        };
        let unarchived = db.cancel_snooze(&snooze)?;

        let mut row = json!({
            "message_id": message_id,
            "is_snoozed": false,
            "unarchived_count": unarchived,
        });
        remote.describe(&mut row, store_path);
        results.push(row);
    }

    Ok(results.envelope())
}

/// Active snoozes, soonest wake-up first: each entry is the snoozed message
/// (as in `void inbox`) plus `snoozed_at` and `snoozed_until`.
pub fn list_snoozes(db: &Database) -> anyhow::Result<Value> {
    let mut data = Vec::new();
    for snooze in db.list_active_snoozes()? {
        let mut entry = match db.get_message_exact(&snooze.message_id)? {
            Some(msg) => serde_json::to_value(&msg)?,
            None => json!({
                "id": snooze.message_id,
                "conversation_id": snooze.conversation_id,
                "connection_id": snooze.connection_id,
                "connector": snooze.connector,
                "context_id": snooze.context_id,
            }),
        };
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("snoozed_at".into(), iso8601(snooze.snoozed_at));
            obj.insert("snoozed_until".into(), iso8601(snooze.snoozed_until));
        }
        data.push(entry);
    }
    Ok(json!({ "data": data, "error": null }))
}

/// How a change went on the remote service.
#[derive(Debug, Default)]
pub(crate) struct RemoteUpdate {
    /// Why it was not made and will not be.
    error: Option<String>,
    /// Why it waits, and until when at least when that is known.
    waiting: Option<(Option<i64>, String)>,
    /// A new message came before the archive, or the read mark.
    pub(super) overtaken: bool,
}

impl RemoteUpdate {
    pub(super) fn failed(error: String) -> Self {
        Self {
            error: Some(error),
            ..Self::default()
        }
    }

    fn add_error(&mut self, error: String) {
        match &mut self.error {
            Some(errors) => {
                errors.push_str("; ");
                errors.push_str(&error);
            }
            None => self.error = Some(error),
        }
    }

    /// The service has the change, or will.
    pub(super) fn will_be_made(&self) -> bool {
        self.error.is_none() && !self.overtaken
    }

    fn context(mut self, prefix: &str) -> Self {
        self.error = self.error.map(|e| format!("{prefix}{e}"));
        self
    }

    pub(crate) fn add(&mut self, applied: Applied) {
        match applied {
            Applied::Done => {}
            Applied::Overtaken => self.overtaken = true,
            Applied::Waiting { retry_at, reason } => self.waiting = Some((retry_at, reason)),
            Applied::Refused(error) => self.add_error(error),
        }
    }

    async fn unarchive(
        &mut self,
        db: &Database,
        conn: &dyn Connector,
        message: &str,
        conv: &Conversation,
    ) -> anyhow::Result<()> {
        if let Some(service) = conn.deferrable(&conv.external_id) {
            let change = conversation_change(conv, ChangeKind::Unarchive);
            self.add(remote_changes::request(db, service.as_ref(), &change, &unix_now).await?);
        } else if let Err(e) = conn.unarchive(message, &conv.external_id).await {
            warn!(conversation = %conv.external_id, error = %e, "remote unarchive failed");
            self.add_error(e.to_string());
        }
        Ok(())
    }

    /// Why the change waits, for the user: `void sync` makes it later.
    pub(crate) fn waiting_note(&self, store_path: &Path) -> Option<String> {
        let (_, reason) = self.waiting.as_ref()?;
        let missing = if is_daemon_running(store_path) {
            ""
        } else {
            ", but it is not running: start it with `void sync start --daemon`"
        };
        Some(format!(
            "{reason}; `void sync` makes the change later{missing}"
        ))
    }

    /// Add `remote_synced` to a result, and what goes with it.
    pub(crate) fn describe(&self, row: &mut Value, store_path: &Path) {
        let synced = self.error.is_none() && self.waiting.is_none() && !self.overtaken;
        row["remote_synced"] = json!(synced);
        if let Some(error) = &self.error {
            row["remote_error"] = json!(error);
        }
        if let Some((retry_at, _)) = &self.waiting {
            row["remote_pending"] = json!(true);
            if let Some(at) = retry_at {
                row["remote_retry_at"] = local_time(*at);
            }
            row["note"] = json!(self.waiting_note(store_path));
        } else if self.overtaken {
            row["note"] =
                json!("a new message arrived: the conversation stays in the inbox of the service");
        }
    }
}

/// RFC 3339 in the local time zone.
pub(crate) fn local_time(ts: i64) -> Value {
    chrono::DateTime::from_timestamp(ts, 0).map_or_else(
        || json!(ts),
        |at| {
            let local = at.with_timezone(&chrono::Local);
            json!(local.to_rfc3339_opts(chrono::SecondsFormat::Secs, false))
        },
    )
}

pub(super) fn conversation_change(conv: &Conversation, kind: ChangeKind) -> NewChange {
    NewChange {
        conversation_id: conv.id.clone(),
        connection_id: conv.connection_id.clone(),
        external_id: conv.external_id.clone(),
        kind,
        data: None,
        archived_up_to: 0,
        from_inbox: false,
        reaction: None,
    }
}

/// Push an archive to the remote service for every row that was just archived,
/// grouped by conversation so connectors with a bulk endpoint issue one call per
/// conversation instead of one per message.
async fn sync_remote_archive(
    db: &Database,
    conn: &dyn Connector,
    msg: &void_core::models::Message,
    conv_external_id: &str,
    archived: &[void_core::models::Message],
) -> anyhow::Result<RemoteUpdate> {
    // Nothing newly archived: still push the resolved message so remote
    // state converges even when the local row was already archived.
    let nothing_new = archived.is_empty();
    let messages = if nothing_new {
        std::slice::from_ref(msg)
    } else {
        archived
    };
    let mut by_conversation: HashMap<&str, Vec<&void_core::models::Message>> = HashMap::new();
    for m in messages {
        by_conversation
            .entry(m.conversation_id.as_str())
            .or_default()
            .push(m);
    }

    let mut remote = RemoteUpdate::default();
    for (conversation_id, messages) in by_conversation {
        // Prefer each sibling's own conversation external id when available.
        let conv = db.get_conversation(conversation_id)?;
        let external_id = conv
            .as_ref()
            .map_or(conv_external_id, |c| c.external_id.as_str());
        if let Some((conv, service)) = conv.as_ref().zip(conn.deferrable(external_id)) {
            let change = NewChange {
                archived_up_to: messages.iter().map(|m| m.timestamp).max().unwrap_or(0),
                from_inbox: !nothing_new,
                ..conversation_change(conv, ChangeKind::Archive)
            };
            remote.add(remote_changes::request(db, service.as_ref(), &change, &unix_now).await?);
            continue;
        }
        let ids: Vec<&str> = messages.iter().map(|m| m.external_id.as_str()).collect();
        let result = match ids.as_slice() {
            [id] if nothing_new => conn.archive(id, external_id).await,
            ids => conn.archive_batch(ids, external_id).await,
        };
        if let Err(e) = result {
            warn!(conversation = %external_id, error = %e, "remote archive failed");
            remote.add_error(e.to_string());
        }
    }
    Ok(remote.context("remote archive failed: "))
}

/// Put the conversations of `restored` back in the inbox on the remote service,
/// one call each. When nothing was restored, `msg`'s own is still pushed, so
/// that running `unarchive` again repairs a failed remote update.
async fn sync_remote_unarchive(
    db: &Database,
    conn: &dyn Connector,
    msg: &void_core::models::Message,
    restored: &[void_core::models::Message],
) -> anyhow::Result<RemoteUpdate> {
    let mut conversations = std::collections::HashSet::new();
    let mut remote = RemoteUpdate::default();
    for m in std::iter::once(msg).chain(restored) {
        if !conversations.insert(&m.conversation_id) {
            continue;
        }
        let Some(conv) = db.get_conversation(&m.conversation_id)? else {
            remote.add_error("conversation not found".to_string());
            continue;
        };
        remote.unarchive(db, conn, &m.external_id, &conv).await?;
    }
    Ok(remote.context("remote unarchive failed: "))
}

/// Telegram forwards carry no text: refuse `--comment` instead of dropping
/// it, so the caller does not believe a note was delivered.
fn check_comment_supported(connector: &str) -> anyhow::Result<()> {
    if connector == "telegram" {
        anyhow::bail!(
            "Telegram forwards cannot carry a comment: forward without --comment, then send the note with `void send --via telegram`."
        );
    }
    Ok(())
}

/// Refuse what only an email has on another service, whose connector would
/// drop it silently. An empty value asks for nothing.
fn check_gmail_options(
    connector: &str,
    options: &[(&str, Option<&str>)],
    signature: bool,
) -> anyhow::Result<()> {
    if connector == void_gmail::CONNECTOR_ID {
        return Ok(());
    }
    let given = options
        .iter()
        .find(|(_, value)| value.is_some_and(|v| !v.trim().is_empty()))
        .map(|(flag, _)| *flag)
        .or(signature.then_some("--signature"));
    match given {
        Some(flag) => anyhow::bail!(
            "{flag} is only supported for Gmail, not for {}",
            name_of(connector)
        ),
        None => Ok(()),
    }
}

/// Name of a service in a sentence: "iMessage", not "iMessage (macOS)".
fn name_of(connector: &str) -> &str {
    connectors::by_id(connector).map_or(connector, |p| service_name(p))
}

/// An alias without the signature it is for would be dropped silently.
fn check_signature_from(signature: bool, signature_from: Option<&str>) -> anyhow::Result<()> {
    if signature_from.is_some() && !signature {
        anyhow::bail!("--signature-from requires --signature");
    }
    Ok(())
}

/// `slack schedule`: `thread` is the `ts` of the thread to answer in.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn schedule_slack(
    db: &Database,
    cfg: &VoidConfig,
    connection: &void_core::config::ConnectionConfig,
    store_path: &Path,
    channel: &str,
    thread: Option<&str>,
    message: &str,
    mentions: &MentionArgs,
    at: &str,
) -> anyhow::Result<OutboundResult> {
    let send_at = crate::commands::slack::parse_schedule_time(at)?;
    if send_at <= chrono::Utc::now().timestamp() {
        anyhow::bail!("Scheduled time must be in the future.");
    }
    let connector = connection.connector_type.to_string();
    let plugin =
        connectors::by_id(&connector).ok_or_else(|| anyhow::anyhow!("no Slack connector"))?;
    let conversation = conversation_of(db, &connector, &connection.id, channel)?;
    let names = conversation.iter().map(|c| c.id.clone());
    let planned = Planned {
        connection,
        plugin,
        target: match thread {
            Some(ts) => format!("{channel}:{ts}"),
            None => channel.to_string(),
        },
        reply: thread.map(|ts| (ts.to_string(), true)),
        reply_address: None,
        names: std::iter::once(channel.to_string()).chain(names).collect(),
        conversation,
        mentions,
        notify: Vec::new(),
        unless_reply: false,
        send_at,
    };
    schedule_on_service(db, cfg, store_path, &planned, message).await
}

fn cleanup_cached_files(msg: &void_core::models::Message) {
    let files = match msg
        .metadata
        .as_ref()
        .and_then(|m| m.get("files"))
        .and_then(|f| f.as_array())
    {
        Some(f) => f,
        None => return,
    };
    for file in files {
        if let Some(path) = file.get("local_path").and_then(|v| v.as_str()) {
            match std::fs::remove_file(path) {
                Ok(()) => debug!(path, "deleted cached file"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => warn!(path, error = %e, "failed to delete cached file"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use void_core::config::VoidConfig;
    use void_core::models::ConversationKind;

    use std::sync::Mutex;
    use void_core::db::Database as CoreDatabase;
    use void_core::models::{ConnectorType, HealthStatus, Message};
    use void_core::test_fixtures::make_message;

    /// Records the archive calls it receives so grouping can be asserted.
    struct RecordingConnector {
        batches: Mutex<Vec<(String, Vec<String>)>>,
        singles: Mutex<Vec<(String, String)>>,
        unarchived: Mutex<Vec<String>>,
        /// Conversation whose `unarchive` fails.
        failing: Option<&'static str>,
    }

    impl RecordingConnector {
        fn new() -> Self {
            Self {
                batches: Mutex::new(Vec::new()),
                singles: Mutex::new(Vec::new()),
                unarchived: Mutex::new(Vec::new()),
                failing: None,
            }
        }
    }

    #[async_trait::async_trait]
    impl Connector for RecordingConnector {
        fn connector_type(&self) -> ConnectorType {
            ConnectorType::from_static("slack")
        }
        fn connection_id(&self) -> &str {
            "test-slack"
        }
        async fn authenticate(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn start_sync(
            &self,
            _db: std::sync::Arc<CoreDatabase>,
            _cancel: tokio_util::sync::CancellationToken,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn health_check(&self) -> anyhow::Result<HealthStatus> {
            anyhow::bail!("not used")
        }
        async fn send_message(
            &self,
            _to: &str,
            _content: MessageContent,
        ) -> anyhow::Result<String> {
            anyhow::bail!("not used")
        }
        async fn reply(
            &self,
            _message_id: &str,
            _content: MessageContent,
            _in_thread: bool,
        ) -> anyhow::Result<String> {
            anyhow::bail!("not used")
        }
        async fn archive(
            &self,
            external_id: &str,
            conversation_external_id: &str,
        ) -> anyhow::Result<()> {
            self.singles.lock().unwrap().push((
                conversation_external_id.to_string(),
                external_id.to_string(),
            ));
            Ok(())
        }
        async fn archive_batch(
            &self,
            external_ids: &[&str],
            conversation_external_id: &str,
        ) -> anyhow::Result<()> {
            self.batches.lock().unwrap().push((
                conversation_external_id.to_string(),
                external_ids.iter().map(|s| s.to_string()).collect(),
            ));
            Ok(())
        }
        async fn unarchive(&self, _: &str, conversation: &str) -> anyhow::Result<()> {
            if self.failing == Some(conversation) {
                anyhow::bail!("offline");
            }
            self.unarchived.lock().unwrap().push(conversation.into());
            Ok(())
        }
    }

    fn seed_conversation(db: &Database, id: &str, external_id: &str) {
        db.upsert_conversation(&Conversation {
            id: id.into(),
            connection_id: "test-slack".into(),
            connector: "slack".into(),
            external_id: external_id.into(),
            name: None,
            kind: ConversationKind::Channel,
            last_message_at: None,
            unread_count: None,
            is_muted: false,
            metadata: None,
        })
        .expect("seed conversation");
    }

    #[tokio::test]
    async fn a_deleted_message_is_not_reacted_to() {
        let db = CoreDatabase::open_in_memory().unwrap();
        db.upsert_conversation(&void_core::test_fixtures::make_conversation(
            "c1",
            "test-slack",
            "C1",
        ))
        .unwrap();
        db.upsert_message(&stub_message("m1", "c1", "1.1")).unwrap();
        db.mark_message_deleted("m1", 1).unwrap();
        let react = ReactParams {
            message_id: "m1",
            emoji: Some("eyes"),
            remove: false,
            connection: None,
        };
        let cfg = VoidConfig::default();
        let dir = std::env::temp_dir();
        let error = super::react(&db, &cfg, &dir, react).await.unwrap_err();
        assert!(error.to_string().contains("was deleted"), "{error}");
    }

    fn stub_message(id: &str, conversation_id: &str, external_id: &str) -> Message {
        let mut msg = make_message(id, conversation_id, "test-slack", "body", 0);
        msg.external_id = external_id.into();
        msg
    }

    /// A forged `From` must not get a reply past an allow-list: the addresses
    /// it goes to are checked, all of them.
    #[test]
    fn a_gmail_reply_is_checked_against_where_it_goes() {
        let db = test_db();
        seed_conversation(&db, "c1", "t1");
        let conv = db.get_conversation("c1").unwrap().unwrap();
        let mut cfg = VoidConfig::default();
        cfg.mcp.allowed_recipients = vec!["boss@x.com".into(), "t1".into()];
        let agent = AgentContext {
            hook: None,
            mcp: true,
        };
        let check = |addresses: Option<&[&str]>, cc: Option<&str>| {
            let addresses: Option<Vec<String>> =
                addresses.map(|a| a.iter().map(|a| a.to_string()).collect());
            let recipients = reply_recipients(&conv, addresses.as_deref(), cc, None);
            guard::check_recipients(&cfg, &agent, "reply", &recipients)
        };
        assert!(check(Some(&["boss@x.com"]), None).is_ok());
        assert!(check(Some(&["evil@y.com"]), None).is_err());
        assert!(check(Some(&["boss@x.com", "evil@y.com"]), None).is_err());
        assert!(check(Some(&["boss@x.com"]), Some("evil@y.com")).is_err());
        assert!(check(Some(&[]), None).is_err());
        assert!(
            check(None, None).is_ok(),
            "other connectors: the conversation"
        );
    }

    #[test]
    fn slack_thread_root_ts_uses_parent_for_threaded_reply() {
        let mut msg = stub_message("test-slack-1700000005.000200", "c1", "1700000005.000200");
        msg.reply_to_id = Some("test-slack-1700000000.000100".into());
        assert_eq!(slack_thread_root_ts(&msg), "1700000000.000100");
    }

    #[test]
    fn slack_thread_root_ts_keeps_own_ts_for_parent_and_top_level() {
        let mut parent = stub_message("test-slack-1700000000.000100", "c1", "1700000000.000100");
        parent.reply_to_id = Some("test-slack-1700000000.000100".into());
        assert_eq!(slack_thread_root_ts(&parent), "1700000000.000100");

        let top_level = stub_message("test-slack-1700000009.000300", "c1", "1700000009.000300");
        assert_eq!(slack_thread_root_ts(&top_level), "1700000009.000300");
    }

    #[test]
    fn slack_thread_root_ts_ignores_reply_to_id_from_other_connection() {
        let mut msg = stub_message("test-slack-1700000005.000200", "c1", "1700000005.000200");
        msg.reply_to_id = Some("other-1700000000.000100".into());
        assert_eq!(slack_thread_root_ts(&msg), "1700000005.000200");
    }

    /// SLK-14: messages stored as `channel:ts` (with a `{conn}-{channel}-{ts}`
    /// parent) resolve to bare Slack ts values.
    #[test]
    fn slack_ids_in_channel_ts_format_resolve_to_bare_ts() {
        let mut msg = stub_message(
            "test-slack-C1-1700000005.000200",
            "c1",
            "C1:1700000005.000200",
        );
        let slack = ConnectorType::from_static(void_slack::CONNECTOR_ID);
        assert_eq!(slack_thread_root_ts(&msg), "1700000005.000200");
        assert_eq!(
            reply_target_external_id(&msg, slack, false),
            "1700000005.000200"
        );
        msg.reply_to_id = Some("test-slack-C1-1700000000.000100".into());
        assert_eq!(slack_thread_root_ts(&msg), "1700000000.000100");
        assert_eq!(
            reply_target_external_id(&msg, slack, true),
            "1700000000.000100"
        );
    }

    #[test]
    fn reply_target_external_id_uses_thread_root_only_for_slack_in_thread() {
        let mut msg = stub_message("test-slack-1700000005.000200", "c1", "1700000005.000200");
        msg.reply_to_id = Some("test-slack-1700000000.000100".into());
        let slack = ConnectorType::from_static(void_slack::CONNECTOR_ID);
        let whatsapp = ConnectorType::from_static("whatsapp");

        assert_eq!(
            reply_target_external_id(&msg, slack, true),
            "1700000000.000100"
        );
        assert_eq!(
            reply_target_external_id(&msg, slack, false),
            "1700000005.000200"
        );
        assert_eq!(
            reply_target_external_id(&msg, whatsapp, true),
            "1700000005.000200"
        );
    }

    #[tokio::test]
    async fn sync_remote_archive_groups_siblings_by_conversation() {
        let db = test_db();
        seed_conversation(&db, "c1", "C111");
        seed_conversation(&db, "c2", "C222");
        let conn = RecordingConnector::new();

        let archived = vec![
            stub_message("m1", "c1", "ts-1"),
            stub_message("m2", "c1", "ts-2"),
            stub_message("m3", "c2", "ts-3"),
        ];

        let error = sync_remote_archive(&db, &conn, &archived[0], "C111", &archived)
            .await
            .expect("sync")
            .error;

        assert_eq!(error, None);
        assert!(conn.singles.lock().unwrap().is_empty());
        let mut batches = conn.batches.lock().unwrap().clone();
        batches.sort();
        assert_eq!(
            batches,
            vec![
                (
                    "C111".to_string(),
                    vec!["ts-1".to_string(), "ts-2".to_string()]
                ),
                ("C222".to_string(), vec!["ts-3".to_string()]),
            ],
            "one batch call per conversation"
        );
    }

    #[tokio::test]
    async fn sync_remote_archive_falls_back_to_single_when_nothing_new() {
        let db = test_db();
        seed_conversation(&db, "c1", "C111");
        let conn = RecordingConnector::new();
        let msg = stub_message("m1", "c1", "ts-1");

        let error = sync_remote_archive(&db, &conn, &msg, "C111", &[])
            .await
            .expect("sync")
            .error;

        assert_eq!(error, None);
        assert!(conn.batches.lock().unwrap().is_empty());
        assert_eq!(
            *conn.singles.lock().unwrap(),
            vec![("C111".to_string(), "ts-1".to_string())]
        );
    }

    #[tokio::test]
    async fn sync_remote_unarchive_calls_each_conversation_once_and_reports_failures() {
        let db = test_db();
        seed_conversation(&db, "c1", "C111");
        seed_conversation(&db, "c2", "C222");
        let rows = vec![
            stub_message("m1", "c1", "ts-1"),
            stub_message("m2", "c1", "ts-2"),
            stub_message("m3", "c2", "ts-3"),
        ];

        let conn = RecordingConnector::new();
        let error = sync_remote_unarchive(&db, &conn, &rows[0], &rows).await;
        assert_eq!(error.unwrap().error, None);
        assert_eq!(*conn.unarchived.lock().unwrap(), ["C111", "C222"]);

        // Nothing restored: the remote is still told, to repair a past failure.
        let conn = RecordingConnector::new();
        let error = sync_remote_unarchive(&db, &conn, &rows[0], &[]).await;
        assert_eq!(error.unwrap().error, None);
        assert_eq!(*conn.unarchived.lock().unwrap(), ["C111"]);

        let conn = RecordingConnector {
            failing: Some("C111"),
            ..RecordingConnector::new()
        };
        let error = sync_remote_unarchive(&db, &conn, &rows[0], &rows).await;
        assert_eq!(
            error.unwrap().error.as_deref(),
            Some("remote unarchive failed: offline")
        );
        assert_eq!(*conn.unarchived.lock().unwrap(), ["C222"]);
    }

    fn test_db() -> Database {
        Database::open(std::path::Path::new(":memory:")).expect("in-memory db")
    }

    fn seed_self_chat(db: &Database) {
        db.upsert_conversation(&Conversation {
            id: "wa_whatsapp_94004066660357@lid".into(),
            connection_id: "whatsapp".into(),
            connector: "whatsapp".into(),
            external_id: "94004066660357@lid".into(),
            name: Some("Message yourself".into()),
            kind: ConversationKind::SelfChat,
            last_message_at: None,
            unread_count: None,
            is_muted: false,
            metadata: None,
        })
        .expect("seed conversation");
    }

    #[test]
    fn resolve_send_target_conversation_returns_external_id() {
        let db = test_db();
        seed_self_chat(&db);
        let target = resolve_send_target(
            &db,
            None,
            Some("wa_whatsapp_94004066660357@lid"),
            "whatsapp",
        )
        .unwrap();
        assert_eq!(target, "94004066660357@lid");
    }

    #[test]
    fn resolve_send_target_passthrough_non_channel() {
        let db = test_db();
        let target = resolve_send_target(&db, Some("33600000000"), None, "whatsapp").unwrap();
        assert_eq!(target, "33600000000");
    }

    fn two_account_config() -> VoidConfig {
        VoidConfig::parse(
            r#"
[[connections]]
id = "wa-perso"
type = "whatsapp"

[[connections]]
id = "wa-work"
type = "whatsapp"

[[connections]]
id = "slack-a"
type = "slack"

[[connections]]
id = "slack-b"
type = "slack"
"#,
        )
        .expect("config")
    }

    fn seed_conv(db: &Database, id: &str, connection_id: &str, connector: &str, name: &str) {
        db.upsert_conversation(&Conversation {
            id: id.into(),
            connection_id: connection_id.into(),
            connector: connector.into(),
            external_id: format!("ext-{id}"),
            name: Some(name.into()),
            kind: ConversationKind::Group,
            last_message_at: None,
            unread_count: None,
            is_muted: false,
            metadata: None,
        })
        .expect("seed conversation");
    }

    #[test]
    fn reply_uses_the_account_that_received_the_message() {
        let cfg = two_account_config();
        let mut msg = make_message("m1", "c1", "wa-work", "hi", 0);
        msg.connector = "whatsapp".into();
        assert_eq!(connection_of_message(&cfg, &msg).unwrap().id, "wa-work");

        msg.connection_id = "wa-gone".into();
        let err = connection_of_message(&cfg, &msg).unwrap_err().to_string();
        assert!(err.contains("wa-gone"), "{err}");
    }

    #[test]
    fn send_conversation_uses_the_conversation_account() {
        let db = test_db();
        let cfg = two_account_config();
        seed_conv(&db, "wa-work-chat", "wa-work", "whatsapp", "Team");

        let target = resolve_send(&db, &cfg, "whatsapp", None, None, Some("wa-work-chat")).unwrap();
        assert_eq!(target.connection.id, "wa-work");
        assert_eq!(target.to, "ext-wa-work-chat");

        let err = resolve_send(
            &db,
            &cfg,
            "whatsapp",
            Some("wa-perso"),
            None,
            Some("wa-work-chat"),
        )
        .err()
        .expect("contradicting --connection is refused")
        .to_string();
        assert!(err.contains("wa-work"), "{err}");
    }

    #[test]
    fn an_unknown_connection_is_named_in_the_error() {
        let cfg = two_account_config();
        let error = |id| {
            connection_for_send(&cfg, "slack", id)
                .err()
                .map(|e| e.to_string())
        };
        assert_eq!(
            error(Some("typo")).unwrap(),
            "No slack connection named 'typo' in config.toml"
        );
        assert_eq!(error(None), None);
    }

    #[test]
    fn send_channel_name_is_resolved_in_the_chosen_workspace() {
        let db = test_db();
        let cfg = two_account_config();
        seed_conv(&db, "a-general", "slack-a", "slack", "general");
        seed_conv(&db, "b-general", "slack-b", "slack", "general");

        let target =
            resolve_send(&db, &cfg, "slack", Some("slack-b"), Some("#general"), None).unwrap();
        assert_eq!(target.connection.id, "slack-b");
        assert_eq!(target.to, "ext-b-general");

        let target = resolve_send(&db, &cfg, "slack", None, Some("#general"), None).unwrap();
        assert_eq!(target.connection.id, "slack-a");
        assert_eq!(target.to, "ext-a-general");
    }

    #[test]
    fn unmute_forgets_the_conversation_merged_into_the_target() {
        let db = test_db();
        let mut cfg = two_account_config();
        seed_conv(&db, "a-old", "slack-a", "slack", "old");
        seed_conv(&db, "a-new", "slack-a", "slack", "new");
        cfg.add_ignore_conversation("slack-a", "ext-a-old".into());
        db.sync_ignore_conversations("slack-a", &["ext-a-old".into()])
            .unwrap();
        db.merge_conversation("a-old", "a-new").unwrap();
        assert!(db.get_conversation("a-new").unwrap().unwrap().is_muted);

        let dir = tempfile::tempdir().unwrap();
        let params = MuteParams {
            targets: &["a-new".into()],
            unmute: true,
            connection: None,
            connector: None,
        };
        mute(&db, &mut cfg, &dir.path().join("config.toml"), params).unwrap();
        assert!(!db.get_conversation("a-new").unwrap().unwrap().is_muted);
        let slack = cfg.find_connection("slack-a").unwrap();
        assert!(slack.ignore_conversations.is_empty());
    }

    /// More than ten names that contain it hid the exact one, and the text was
    /// sent to "#dev" as it is.
    #[test]
    fn a_channel_name_is_found_among_many_that_contain_it() {
        let db = test_db();
        let cfg = two_account_config();
        for n in 0..12 {
            let id = format!("a-dev-{n}");
            seed_conv(&db, &id, "slack-a", "slack", &format!("dev-{n}"));
            db.touch_conversation(&id, 1_000).unwrap();
        }
        seed_conv(&db, "a-dev", "slack-a", "slack", "dev");
        let send_to = |to| resolve_send(&db, &cfg, "slack", None, Some(to), None).map(|t| t.to);
        assert_eq!(send_to("#dev").unwrap(), "ext-a-dev");
        assert_eq!(send_to("#Dev").unwrap(), "#Dev");

        seed_conv(&db, "a-dev-bis", "slack-a", "slack", "dev");
        let err = send_to("#dev").unwrap_err().to_string();
        assert!(err.contains("a-dev, a-dev-bis"), "{err}");
    }

    #[test]
    fn scheduled_send_refuses_options_it_would_drop() {
        let db = test_db();
        let cfg = VoidConfig::parse(
            "[[connections]]\nid = \"slack-a\"\ntype = \"slack\"\nuser_token = \"xoxp-1\"\napp_token = \"xapp-1\"\n",
        )
        .unwrap();
        let mentions = MentionArgs::default();
        let params = |files, cc| SendParams {
            to: Some("C123"),
            conversation: None,
            via: "slack",
            connection: None,
            message: "report",
            subject: None,
            signature: false,
            signature_from: None,
            cc,
            bcc: None,
            files,
            at: Some("30d"),
            unless_reply: false,
            priority: None,
            click: None,
            tags: &[],
            mentions: &mentions,
        };
        let store = std::env::temp_dir();
        let none = FileArgs::default();
        let err = run(send(&db, &cfg, &store, params(&none, Some("x@y.z"))))
            .err()
            .expect("--cc with --at is refused")
            .to_string();
        assert!(err.contains("--cc"), "{err}");
    }

    /// A store whose daemon lock is held, as by a running daemon.
    fn locked_store() -> (tempfile::TempDir, void_core::sync::FileLock) {
        let store = tempfile::tempdir().unwrap();
        let lock = void_core::sync::FileLock::acquire(&store.path().join("LOCK")).unwrap();
        (store, lock)
    }

    fn daemon(store: &Path, has_session: bool) -> Daemon<'_> {
        Daemon {
            store_path: store,
            has_session,
            wait: std::time::Duration::from_millis(600),
        }
    }

    /// The real client error for a store whose daemon serves no socket.
    async fn no_endpoint(store: &Path) -> anyhow::Result<String> {
        void_whatsapp::rpc::send_message(store, "wa", "336", MessageContent::from_text("hi")).await
    }

    #[test]
    fn a_connection_without_session_does_not_wait_for_the_endpoint() {
        let (store, _lock) = locked_store();
        let id = run(via_daemon_or_direct(
            daemon(store.path(), false),
            || no_endpoint(store.path()),
            || async { Ok("direct-id".to_string()) },
        ))
        .unwrap();
        assert_eq!(id, "direct-id");
    }

    /// CH-7: the endpoint is missing while the daemon restarts its connectors.
    #[test]
    fn a_session_is_never_opened_next_to_a_running_daemon() {
        let (store, _lock) = locked_store();
        let err = run(via_daemon_or_direct::<String, _, _, _, _>(
            daemon(store.path(), true),
            || no_endpoint(store.path()),
            || async { panic!("must not send directly") },
        ))
        .unwrap_err();
        assert!(format!("{err:#}").contains("did not answer"), "{err:#}");

        // Back before the end of the wait: sent through the daemon.
        let calls = std::cell::Cell::new(0);
        let id = run(via_daemon_or_direct(
            daemon(store.path(), true),
            || {
                calls.set(calls.get() + 1);
                let ready = calls.get() > 1;
                let store = store.path();
                async move {
                    if ready {
                        return Ok("rpc-id".to_string());
                    }
                    no_endpoint(store).await
                }
            },
            || async { panic!("must not send directly") },
        ))
        .unwrap();
        assert_eq!((id.as_str(), calls.get()), ("rpc-id", 2));
    }

    /// R2-CH-8: the endpoint is back, the WhatsApp connection is not yet.
    #[test]
    fn a_daemon_that_is_not_connected_yet_is_waited_for() {
        let (store, _lock) = locked_store();
        let wa = std::sync::Arc::new(void_whatsapp::connector::WhatsAppConnector::new(
            "wa",
            "/nonexistent/wa.db",
        ));
        let calls = std::cell::Cell::new(0);
        let id = run(via_daemon_or_direct(
            daemon(store.path(), true),
            || {
                calls.set(calls.get() + 1);
                let ready = calls.get() > 1;
                let wa = std::sync::Arc::clone(&wa);
                async move {
                    if ready {
                        return Ok("rpc-id".to_string());
                    }
                    // What the daemon answers.
                    wa.send_via_sync("33612345678", MessageContent::from_text("hi"))
                        .await
                }
            },
            || async { panic!("must not send directly") },
        ))
        .unwrap();
        assert_eq!((id.as_str(), calls.get()), ("rpc-id", 2));

        // Still down at the end: its own error.
        let down = "WhatsApp send aborted on connection 'wa': the connection has no live socket \
                    (disconnected or reconnecting). Nothing was written to the socket, the \
                    message was not sent.";
        let err = run(via_daemon_or_direct::<String, _, _, _, _>(
            daemon(store.path(), true),
            || async { anyhow::bail!(down) },
            || async { panic!("must not send directly") },
        ))
        .unwrap_err();
        assert_eq!(err.to_string(), down);
    }

    #[test]
    fn a_daemon_that_does_not_serve_the_connection_leaves_it_to_the_command() {
        let (store, lock) = locked_store();
        let id = run(via_daemon_or_direct(
            daemon(store.path(), true),
            || async { anyhow::bail!("no WhatsApp connection registered for 'wa'") },
            || async { Ok("direct-id".to_string()) },
        ))
        .unwrap();
        assert_eq!(id, "direct-id");

        // A real send failure from the daemon is not retried directly (that
        // would open a second session next to the daemon's).
        let err = run(via_daemon_or_direct::<String, _, _, _, _>(
            daemon(store.path(), true),
            || async { anyhow::bail!("recipient not on WhatsApp") },
            || async { panic!("must not send directly") },
        ))
        .unwrap_err();
        assert!(err.to_string().contains("recipient"));

        // No daemon: straight away.
        drop(lock);
        let id = run(via_daemon_or_direct(
            daemon(store.path(), true),
            || async { panic!("no daemon to ask") },
            || async { Ok("direct-id".to_string()) },
        ))
        .unwrap();
        assert_eq!(id, "direct-id");
    }

    #[test]
    fn outbound_envelope_shape() {
        let sent = OutboundResult::immediate("m1".into()).envelope();
        assert_eq!(sent["data"]["id"], "m1");
        assert_eq!(sent["data"]["message_id"], "m1");
        assert_eq!(sent["data"]["status"], "sent");
        assert_eq!(sent["error"], Value::Null);
        let scheduled = OutboundResult::scheduled("Q1".into(), 1_900_000_000).envelope();
        assert_eq!(scheduled["data"]["status"], "scheduled");
        assert_eq!(scheduled["data"]["scheduled_at"], "2030-03-17T17:46:40Z");
    }

    #[tokio::test]
    async fn a_forward_never_leaves_from_another_account() {
        let db = test_db();
        seed_conv(&db, "c1", "removed", "slack", "general");
        let mut msg = make_message("m1", "c1", "removed", "hi", 1);
        msg.connector = "slack".into();
        db.upsert_message(&msg).unwrap();
        let params = ForwardParams {
            message_id: "m1",
            to: "C9",
            comment: None,
            signature: false,
            signature_from: None,
            cc: None,
            bcc: None,
        };
        let store = tempfile::tempdir().unwrap();
        let err = forward(&db, &two_account_config(), store.path(), params)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("'removed'"), "{err}");
    }

    #[test]
    fn a_comment_is_refused_where_it_would_be_dropped() {
        assert!(check_comment_supported("telegram").is_err());
        assert!(check_comment_supported("gmail").is_ok());
        assert!(check_comment_supported("slack").is_ok());
    }

    #[test]
    fn archive_requires_ids_or_before() {
        let db = test_db();
        let cfg = VoidConfig::default();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt
            .block_on(archive(
                &db,
                &cfg,
                std::path::Path::new("/tmp"),
                ArchiveParams {
                    message_ids: &[],
                    before: None,
                    connector: None,
                },
            ))
            .unwrap_err();
        assert!(err.to_string().contains("message ID is required"));
    }

    fn seed_thread(db: &Database) {
        seed_conversation(db, "c1", "C1");
        for (id, ts) in [("m1", 1_000), ("m2", 1_100)] {
            let mut msg = stub_message(id, "c1", id);
            msg.timestamp = ts;
            msg.context_id = Some("t1".into());
            db.upsert_message(&msg).unwrap();
        }
    }

    fn run<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Runtime::new().unwrap().block_on(f)
    }

    #[test]
    fn snooze_archives_group_and_lists_it() {
        let db = test_db();
        seed_thread(&db);
        let cfg = VoidConfig::default();
        let until = chrono::Utc::now().timestamp() + 3_600;
        let store = std::env::temp_dir();

        let value = run(snooze(&db, &cfg, &store, &["m2".to_string()], until)).unwrap();
        let row = &value["data"][0];
        assert_eq!(row["is_snoozed"], true);
        assert_eq!(row["archived_count"], 2);
        assert!(db.get_message("m1").unwrap().unwrap().is_archived);

        let listed = list_snoozes(&db).unwrap();
        let entries = listed["data"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["id"], "m2");
        assert_eq!(entries[0]["snoozed_until"], row["snoozed_until"]);
    }

    #[test]
    fn snooze_rejects_past_time_and_reports_unknown_ids() {
        let db = test_db();
        seed_thread(&db);
        let cfg = VoidConfig::default();
        let store = std::env::temp_dir();
        assert!(run(snooze(&db, &cfg, &store, &["m1".to_string()], 1)).is_err());

        let until = chrono::Utc::now().timestamp() + 60;
        let value = run(snooze(&db, &cfg, &store, &["nope".to_string()], until)).unwrap();
        let err = value["data"][0]["error"].as_str().unwrap();
        assert!(err.contains("not found"), "{err}");
        assert_eq!(value["error"], "1 of 1 item(s) failed");
    }

    #[test]
    fn unsnooze_brings_group_back_and_errors_when_not_snoozed() {
        let db = test_db();
        seed_thread(&db);
        let cfg = VoidConfig::default();
        let store = std::env::temp_dir();
        let until = chrono::Utc::now().timestamp() + 3_600;
        run(snooze(&db, &cfg, &store, &["m2".to_string()], until)).unwrap();

        let value = run(unsnooze(&db, &cfg, &store, &["m1".to_string()])).unwrap();
        assert_eq!(value["data"][0]["unarchived_count"], 2);
        assert!(!db.get_message("m2").unwrap().unwrap().is_archived);
        assert!(list_snoozes(&db).unwrap()["data"]
            .as_array()
            .unwrap()
            .is_empty());

        let value = run(unsnooze(&db, &cfg, &store, &["m1".to_string()])).unwrap();
        assert_eq!(value["data"][0]["error"], "message is not snoozed");
    }

    /// DB-05: an id read back from the database is looked up exactly. A
    /// snooze whose message is gone must not list `acct-100` for `100`.
    #[test]
    fn list_snoozes_does_not_suffix_match_the_snoozed_id() {
        let db = test_db();
        seed_conversation(&db, "c1", "C1");
        let other = stub_message("acct-100", "c1", "x");
        db.upsert_message(&other).unwrap();
        let gone = stub_message("100", "c1", "y");
        let now = chrono::Utc::now().timestamp();
        db.snooze_message(&gone, now, now + 3_600).unwrap();

        let listed = list_snoozes(&db).unwrap();
        let entry = &listed["data"][0];
        assert_eq!(entry["id"], "100", "{entry}");
        assert!(
            entry.get("body").is_none(),
            "not the other message: {entry}"
        );
    }

    #[test]
    fn mute_reports_conversations_of_unknown_connections() {
        let db = test_db();
        seed_conversation(&db, "c1", "C1"); // connection "test-slack"
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let mut cfg = VoidConfig::default();
        cfg.save(&config_path).unwrap();

        let value = mute(
            &db,
            &mut cfg,
            &config_path,
            MuteParams {
                targets: &["c1".to_string()],
                unmute: false,
                connection: None,
                connector: None,
            },
        )
        .unwrap();
        let row = &value["data"][0];
        assert_eq!(row["is_muted"], false, "{row}");
        assert!(
            row["error"].as_str().unwrap().contains("test-slack"),
            "{row}"
        );
        assert!(!db.get_conversation("c1").unwrap().unwrap().is_muted);
    }

    #[test]
    fn archive_clears_snooze() {
        let db = test_db();
        seed_thread(&db);
        let cfg = VoidConfig::default();
        let store = std::env::temp_dir();
        let until = chrono::Utc::now().timestamp() + 3_600;
        run(snooze(&db, &cfg, &store, &["m2".to_string()], until)).unwrap();

        run(archive_by_ids(&db, &cfg, &store, &["m2".to_string()])).unwrap();
        assert!(db.list_active_snoozes().unwrap().is_empty());
    }

    #[test]
    fn unarchive_restores_what_archive_took_and_ends_the_snooze() {
        let db = test_db();
        seed_thread(&db);
        let cfg = VoidConfig::default();
        let store = std::env::temp_dir();
        let ids = ["m2".to_string(), "nope".to_string()];

        run(archive_by_ids(&db, &cfg, &store, &ids[..1])).unwrap();
        let value = run(unarchive(&db, &cfg, &store, &ids)).unwrap();
        let row = &value["data"][0];
        assert_eq!(row["is_archived"], false);
        assert_eq!(row["unarchived_count"], 2);
        // No such connection in this config: not updated remotely, and said so.
        assert_eq!(row["remote_synced"], false);
        assert!(row["remote_error"].is_string(), "{row}");
        let unknown = &value["data"][1];
        assert_eq!(unknown["is_archived"], Value::Null);
        assert!(unknown["error"].as_str().unwrap().contains("not found"));
        assert!(!db.get_message("m1").unwrap().unwrap().is_archived);

        // Not archived: not an error.
        let value = run(unarchive(&db, &cfg, &store, &ids[..1])).unwrap();
        assert_eq!(value["data"][0]["unarchived_count"], 0);
        assert!(value["data"][0].get("error").is_none());

        let until = chrono::Utc::now().timestamp() + 3_600;
        run(snooze(&db, &cfg, &store, &ids[..1], until)).unwrap();
        let value = run(unarchive(&db, &cfg, &store, &ids[..1])).unwrap();
        assert_eq!(value["data"][0]["unarchived_count"], 2);
        assert!(db.list_active_snoozes().unwrap().is_empty());
    }
}
