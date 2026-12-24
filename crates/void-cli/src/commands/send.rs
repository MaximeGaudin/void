use std::path::Path;

use clap::Args;
use schemars::JsonSchema;
use serde::Deserialize;
use tracing::info;
use void_core::config::VoidConfig;
use void_core::db::Database;

use crate::service::attach::FileArgs;
use crate::service::mentions::MentionArgs;
use crate::service::writes::{self, OutboundResult, SendParams};

/// `void send` parameters, also the MCP `send` tool's (one definition, so
/// the CLI and the tool cannot drift).
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct SendArgs {
    #[command(flatten)]
    #[serde(flatten)]
    pub recipient: SendRecipientArgs,
    /// Connector to send with
    #[arg(long, alias = "connector", value_parser = crate::output::connector_arg)]
    pub via: String,
    /// Connection to use (for multi-connection connectors)
    #[arg(long)]
    pub connection: Option<String>,
    /// Message text
    #[arg(long)]
    pub message: String,
    /// Email subject (gmail) or notification title (ntfy)
    #[arg(long)]
    pub subject: Option<String>,
    /// Append the account's Gmail signature (gmail only).
    /// Pass a body without an existing signature — re-appending doubles it.
    #[arg(long)]
    #[serde(default)]
    pub signature: bool,
    /// Send-as alias whose signature to use (requires --signature; gmail only).
    #[arg(long, requires = "signature")]
    pub signature_from: Option<String>,
    /// Cc recipient(s), repeat or comma-separate (gmail only)
    #[arg(long, value_delimiter = ',')]
    #[serde(default, deserialize_with = "crate::output::de_list")]
    #[schemars(with = "Option<String>", transform = crate::output::no_schema_default)]
    pub cc: Vec<String>,
    /// Bcc recipient(s), repeat or comma-separate (gmail only)
    #[arg(long, value_delimiter = ',')]
    #[serde(default, deserialize_with = "crate::output::de_list")]
    #[schemars(with = "Option<String>", transform = crate::output::no_schema_default)]
    pub bcc: Vec<String>,
    #[command(flatten)]
    #[serde(flatten)]
    pub files: FileArgs,
    #[command(flatten)]
    #[serde(flatten)]
    pub mentions: MentionArgs,
    /// Schedule for later, local time ("14:00", "tomorrow 9:00", "2026-12-24 09:00"). See `void scheduled`
    #[arg(long, value_parser = crate::commands::time_args::instant_arg)]
    pub at: Option<String>,
    /// With --at: do not send it if someone else writes in the conversation before
    #[arg(long, requires = "at")]
    #[serde(default)]
    pub unless_reply: bool,
    /// Notification priority: min, low, default, high or urgent (ntfy only)
    #[arg(long, value_parser = void_ntfy::Priority::NAMES)]
    pub priority: Option<String>,
    /// Address opened by a tap on the notification (ntfy only)
    #[arg(long)]
    pub click: Option<String>,
    /// Notification tag(s) or emoji names, repeat or comma-separate (ntfy only)
    #[arg(long, value_delimiter = ',')]
    #[serde(default, deserialize_with = "crate::output::de_list")]
    #[schemars(with = "Option<String>", transform = crate::output::no_schema_default)]
    pub tags: Vec<String>,
}

/// One of the two is required, except for ntfy (see
/// [`SendArgs::lacks_recipient`]).
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
#[group(multiple = false)]
pub struct SendRecipientArgs {
    /// Recipient (phone number, email, channel or user ID), or "#name" for the
    /// conversation in void with exactly that name; optional for ntfy, where
    /// it is a topic and defaults to the connection's
    #[arg(long = "to")]
    pub to: Option<String>,
    /// void conversation id (e.g. wa_whatsapp_94004066660357@lid for WhatsApp notes-to-self)
    #[arg(long)]
    pub conversation: Option<String>,
}

impl SendArgs {
    /// Whether the required recipient is missing. An ntfy connection has a
    /// topic of its own to send to.
    pub fn lacks_recipient(&self) -> bool {
        self.recipient.to.is_none() && self.recipient.conversation.is_none() && !self.is_ntfy()
    }

    fn is_ntfy(&self) -> bool {
        crate::output::parse_connector_type(&self.via)
            .is_some_and(|c| c.as_str() == void_ntfy::CONNECTOR_ID)
    }

    /// `--to` for logs and the hook journal: an ntfy topic works like a
    /// password.
    pub fn shown_recipient(&self) -> Option<String> {
        match &self.recipient.to {
            Some(topic) if self.is_ntfy() => Some(void_core::config::redact_token(topic)),
            to => to.clone(),
        }
    }

    /// Send (or schedule) the message: the one call behind `void send` and
    /// the MCP `send` tool.
    pub async fn execute(
        &self,
        db: &Database,
        cfg: &VoidConfig,
        store_path: &Path,
    ) -> anyhow::Result<OutboundResult> {
        let cc = crate::output::join_list(&self.cc);
        let bcc = crate::output::join_list(&self.bcc);
        let params = SendParams {
            to: self.recipient.to.as_deref(),
            conversation: self.recipient.conversation.as_deref(),
            via: &self.via,
            connection: self.connection.as_deref(),
            message: &self.message,
            subject: self.subject.as_deref(),
            signature: self.signature,
            signature_from: self.signature_from.as_deref(),
            cc: cc.as_deref(),
            bcc: bcc.as_deref(),
            files: &self.files,
            mentions: &self.mentions,
            at: self.at.as_deref(),
            unless_reply: self.unless_reply,
            priority: self.priority.as_deref(),
            click: self.click.as_deref(),
            tags: &self.tags,
        };
        let sent = writes::send(db, cfg, store_path, params).await?;
        crate::service::journal::object(&sent.id);
        Ok(sent)
    }
}

pub async fn run(args: &SendArgs) -> anyhow::Result<()> {
    info!(
        via = %args.via,
        to = ?args.shown_recipient(),
        conversation = ?args.recipient.conversation,
        "send"
    );
    let db = crate::context::open_db()?;
    let result = args
        .execute(&db, crate::context::config(), &crate::context::store_path())
        .await?;

    if let Some(post_at) = result.scheduled_at {
        let dt = writes::format_scheduled_at(post_at);
        eprintln!("Message scheduled for {dt} (id: {})", result.id);
    } else if result.failure.is_none() {
        eprintln!("Message sent (id: {})", result.id);
    }
    crate::output::emit_envelope(&result.cli_envelope())
}

#[cfg(test)]
mod tests {
    use void_core::db::Database;
    use void_core::models::{Conversation, ConversationKind};

    use crate::service::writes::resolve_send_target;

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
    fn resolve_target_conversation_returns_external_id() {
        let db = test_db();
        seed_self_chat(&db);
        let conv = db
            .get_conversation("wa_whatsapp_94004066660357@lid")
            .unwrap()
            .unwrap();
        assert_eq!(conv.external_id, "94004066660357@lid");
        assert_eq!(conv.kind, ConversationKind::SelfChat);
    }

    #[test]
    fn resolve_target_passthrough_non_channel() {
        let db = test_db();
        let target = resolve_send_target(&db, Some("33600000000"), None, "whatsapp").unwrap();
        assert_eq!(target, "33600000000");
    }
}
