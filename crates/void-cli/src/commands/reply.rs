use clap::Args;
use tracing::info;

use crate::service::writes::{self, ReplyParams};

#[derive(Debug, Args)]
pub struct ReplyArgs {
    /// Message ID to reply to
    pub message_id: String,
    /// Message text
    #[arg(long)]
    pub message: String,
    /// File to attach
    #[arg(long)]
    pub file: Option<String>,
    /// Reply in thread (Slack) or as quote (WhatsApp)
    #[arg(long)]
    pub in_thread: bool,
    /// Append the account's Gmail signature (gmail only).
    /// Pass a body without an existing signature — re-appending doubles it.
    #[arg(long)]
    pub signature: bool,
    /// Send-as alias whose signature to use (requires --signature; gmail only).
    #[arg(long, requires = "signature")]
    pub signature_from: Option<String>,
    /// Cc recipient(s), repeat or comma-separate (gmail only)
    #[arg(long, value_delimiter = ',')]
    pub cc: Vec<String>,
    /// Bcc recipient(s), repeat or comma-separate (gmail only)
    #[arg(long, value_delimiter = ',')]
    pub bcc: Vec<String>,
    /// Schedule for later, local time ("14:00", "tomorrow 9:00", "2026-12-24 09:00"; Slack only)
    #[arg(long, value_parser = crate::commands::time_args::instant_arg)]
    pub at: Option<String>,
}

pub async fn run(args: &ReplyArgs) -> anyhow::Result<()> {
    info!(message_id = %args.message_id, "reply");
    let cfg = crate::context::void_config();
    let db = crate::context::open_db()?;
    let store_path = crate::context::store_path();

    let cc = crate::output::join_list(&args.cc);
    let bcc = crate::output::join_list(&args.bcc);
    let params = ReplyParams {
        message_id: &args.message_id,
        message: &args.message,
        file: args.file.as_deref(),
        in_thread: args.in_thread,
        signature: args.signature,
        signature_from: args.signature_from.as_deref(),
        cc: cc.as_deref(),
        bcc: bcc.as_deref(),
        at: args.at.as_deref(),
    };

    let result = writes::reply(&db, cfg, &store_path, params).await?;

    if let Some(post_at) = result.scheduled_at {
        let dt = writes::format_scheduled_at(post_at);
        eprintln!("Reply scheduled for {dt} (id: {})", result.id);
    } else {
        eprintln!("Reply sent (id: {})", result.id);
    }
    crate::output::emit(crate::output::outbound_data(
        &result.id,
        result.scheduled_at,
    ))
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
