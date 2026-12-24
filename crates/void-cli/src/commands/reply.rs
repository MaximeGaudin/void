use std::path::Path;

use clap::Args;
use schemars::JsonSchema;
use serde::Deserialize;
use tracing::info;
use void_core::config::VoidConfig;
use void_core::db::Database;

use crate::service::attach::FileArgs;
use crate::service::mentions::MentionArgs;
use crate::service::writes::{self, OutboundResult, ReplyParams};

/// `void reply` parameters, also the MCP `reply` tool's.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct ReplyArgs {
    /// Message ID to reply to
    pub message_id: String,
    /// Message text
    #[arg(long)]
    pub message: String,
    #[command(flatten)]
    #[serde(flatten)]
    pub files: FileArgs,
    #[command(flatten)]
    #[serde(flatten)]
    pub mentions: MentionArgs,
    /// Reply in thread (Slack) or as a quote (WhatsApp, LinkedIn)
    #[arg(long)]
    #[serde(default)]
    pub in_thread: bool,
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
    /// Schedule for later, local time ("14:00", "tomorrow 9:00", "2026-12-24 09:00"). See `void scheduled`
    #[arg(long, value_parser = crate::commands::time_args::instant_arg)]
    pub at: Option<String>,
    /// With --at: do not send it if someone else writes in the conversation before
    #[arg(long, requires = "at")]
    #[serde(default)]
    pub unless_reply: bool,
}

impl ReplyArgs {
    /// Reply (or schedule the reply): the one call behind `void reply` and
    /// the MCP `reply` tool.
    pub async fn execute(
        &self,
        db: &Database,
        cfg: &VoidConfig,
        store_path: &Path,
    ) -> anyhow::Result<OutboundResult> {
        let cc = crate::output::join_list(&self.cc);
        let bcc = crate::output::join_list(&self.bcc);
        let params = ReplyParams {
            message_id: &self.message_id,
            message: &self.message,
            files: &self.files,
            mentions: &self.mentions,
            in_thread: self.in_thread,
            signature: self.signature,
            signature_from: self.signature_from.as_deref(),
            cc: cc.as_deref(),
            bcc: bcc.as_deref(),
            at: self.at.as_deref(),
            unless_reply: self.unless_reply,
        };
        let sent = writes::reply(db, cfg, store_path, params).await?;
        crate::service::journal::object(&sent.id);
        Ok(sent)
    }
}

pub async fn run(args: &ReplyArgs) -> anyhow::Result<()> {
    info!(message_id = %args.message_id, "reply");
    let db = crate::context::open_db()?;
    let result = args
        .execute(&db, crate::context::config(), &crate::context::store_path())
        .await?;

    if let Some(post_at) = result.scheduled_at {
        let dt = writes::format_scheduled_at(post_at);
        eprintln!("Reply scheduled for {dt} (id: {})", result.id);
    } else if result.failure.is_none() {
        eprintln!("Reply sent (id: {})", result.id);
    }
    crate::output::emit_envelope(&result.cli_envelope())
}

#[cfg(test)]
mod tests {
    use void_core::models::ConnectorType;

    use crate::connectors;

    #[test]
    fn build_reply_id_linkedin_joins_conv_and_message_external_ids() {
        let id = connectors::build_reply_id(
            ConnectorType::from_static("linkedin"),
            "linkedin_linkedin_chat-abc",
            "linkedin_linkedin_msg-xyz",
        );
        assert_eq!(id, "linkedin_linkedin_chat-abc:linkedin_linkedin_msg-xyz");
    }

    #[test]
    fn build_reply_id_whatsapp_joins_conv_and_message_external_ids() {
        let id = connectors::build_reply_id(
            ConnectorType::from_static("whatsapp"),
            "120363@g.us",
            "msg-abc",
        );
        assert_eq!(id, "120363@g.us:msg-abc");
    }

    #[test]
    fn build_reply_id_slack_joins_conv_and_message_external_ids() {
        let id = connectors::build_reply_id(
            ConnectorType::from_static("slack"),
            "C08UDH5JE57",
            "1776936528.857609",
        );
        assert_eq!(id, "C08UDH5JE57:1776936528.857609");
    }

    #[test]
    fn build_reply_id_telegram_joins_conv_and_message_external_ids() {
        let id =
            connectors::build_reply_id(ConnectorType::from_static("telegram"), "chat-42", "msg-99");
        assert_eq!(id, "chat-42:msg-99");
    }

    #[test]
    fn build_reply_id_gmail_uses_message_external_id_only() {
        let id = connectors::build_reply_id(
            ConnectorType::from_static("gmail"),
            "thread-ignored",
            "msg-rfc822-id",
        );
        assert_eq!(id, "msg-rfc822-id");
    }

    #[test]
    fn build_reply_id_hackernews_uses_message_external_id_only() {
        let id = connectors::build_reply_id(
            ConnectorType::from_static("hackernews"),
            "story-1",
            "comment-42",
        );
        assert_eq!(id, "comment-42");
    }

    #[test]
    fn build_reply_id_googlenews_uses_message_external_id_only() {
        let id = connectors::build_reply_id(
            ConnectorType::from_static("googlenews"),
            "feed",
            "article-7",
        );
        assert_eq!(id, "article-7");
    }

    #[test]
    fn build_reply_id_github_uses_message_external_id_only() {
        let id = connectors::build_reply_id(
            ConnectorType::from_static("github"),
            "github_github_owner_repo",
            "github_github_notification_1",
        );
        assert_eq!(id, "github_github_notification_1");
    }

    #[test]
    fn build_reply_id_reddit_joins_conv_and_message_external_ids() {
        let id = connectors::build_reply_id(
            ConnectorType::from_static("reddit"),
            "reddit_reddit_post_abc123",
            "reddit_reddit_comment_c1",
        );
        assert_eq!(id, "reddit_reddit_post_abc123:reddit_reddit_comment_c1");
    }
}
