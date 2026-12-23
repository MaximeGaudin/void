use void_core::db::Database;
use void_core::links::SlackLink;
use void_core::models::Message;

use crate::output::resolve_connector_filter;
use crate::service::guard::not_found;

/// Resolve a user-supplied identifier to a message.
///
/// Accepts:
/// - A Slack permalink URL — resolved via `(channel_id, ts)` across Slack
///   connections, independent of the URL's workspace subdomain.
/// - A void internal message ID (exact match).
/// - A Slack message id from before SLK-14 (`<connection>-<ts>`), now stored
///   as `<connection>-<channel>-<ts>`.
pub fn resolve_message(db: &Database, input: &str) -> anyhow::Result<Message> {
    if let Some(link) = SlackLink::parse(input) {
        return db
            .find_slack_message_by_link(&link.channel_id, &link.message_ts)?
            .ok_or_else(|| {
                not_found(format!(
                    "Message not found for Slack link (channel: {}, ts: {})",
                    link.channel_id, link.message_ts
                ))
            });
    }

    if let Some(msg) = db.get_message(input)? {
        return Ok(msg);
    }
    legacy_slack_message(db, input)?.ok_or_else(|| not_found(format!("Message not found: {input}")))
}

/// A Slack message addressed by its pre-SLK-14 id `<connection>-<ts>`.
fn legacy_slack_message(db: &Database, input: &str) -> anyhow::Result<Option<Message>> {
    let Some((connection_id, ts)) = input.rsplit_once('-') else {
        return Ok(None);
    };
    let looks_like_ts = ts.contains('.') && ts.chars().all(|c| c.is_ascii_digit() || c == '.');
    if !looks_like_ts {
        return Ok(None);
    }
    Ok(db.get_message(ts)?.filter(|m| {
        m.connector == void_slack::CONNECTOR_ID
            && m.connection_id == connection_id
            && void_slack::connector::ids::message_ts(&m.external_id) == ts
    }))
}

/// Ensure a message belongs to the expected connector, or bail with a
/// descriptive error mentioning both the actual and expected connectors.
pub fn check_forward_connector(
    message_id: &str,
    actual: &str,
    expected: &str,
) -> anyhow::Result<()> {
    if actual != expected {
        anyhow::bail!(
            "Message {} is from connector '{}', not {}.",
            message_id,
            actual,
            expected
        );
    }
    Ok(())
}

/// Resolve a user-supplied identifier for the `messages` command.
///
/// If the input is a Slack link, resolves the message and its conversation
/// against the local DB, using the Slack-native `(channel_id, ts)` pair.
/// Otherwise, treats the input as a void conversation ID for listing.
#[derive(Debug, PartialEq, Eq)]
pub enum MessagesTarget {
    /// A specific Slack message pulled from a permalink.
    Link {
        message_id: String,
        conversation_id: String,
    },
    /// A conversation to list messages from.
    ConversationId(String),
    /// Recent messages for a connector (`void messages linkedin`, `void messages li`).
    Connector { connector: String },
    /// A Slack permalink that could not be resolved (e.g. not yet synced, or
    /// the channel doesn't exist locally). Callers decide whether to fall
    /// back (list the channel) or surface an error.
    UnresolvedSlackLink {
        channel_id: String,
        message_ts: String,
        /// The workspace subdomain, kept for diagnostics.
        workspace: String,
    },
}

pub fn resolve_messages_target(db: &Database, input: &str) -> anyhow::Result<MessagesTarget> {
    if let Some(link) = SlackLink::parse(input) {
        if let Some(msg) = db.find_slack_message_by_link(&link.channel_id, &link.message_ts)? {
            return Ok(MessagesTarget::Link {
                message_id: msg.id,
                conversation_id: msg.conversation_id,
            });
        }
        // Message not synced — see if we at least know the conversation so
        // the caller can fall back to listing it.
        return Ok(MessagesTarget::UnresolvedSlackLink {
            channel_id: link.channel_id,
            message_ts: link.message_ts,
            workspace: link.workspace,
        });
    }

    if db.get_conversation(input)?.is_some() {
        return Ok(MessagesTarget::ConversationId(input.to_string()));
    }

    if let Ok(Some(connector)) = resolve_connector_filter(Some(input)) {
        return Ok(MessagesTarget::Connector { connector });
    }

    let matches = db.find_conversations_by_name_contains(input, None)?;
    match matches.len() {
        0 => Ok(MessagesTarget::ConversationId(input.to_string())),
        1 => Ok(MessagesTarget::ConversationId(matches[0].id.clone())),
        n => anyhow::bail!(
            "Ambiguous conversation name \"{input}\" ({n} matches). Use the conversation id, e.g. {}",
            matches[0].id
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use void_core::models::{Conversation, ConversationKind, Message};

    fn test_db() -> Database {
        Database::open_in_memory().unwrap()
    }

    fn insert_slack_message(
        db: &Database,
        connection_id: &str,
        channel_ext: &str,
        message_ts: &str,
        body: &str,
    ) -> (String, String) {
        let conv_id = format!("{connection_id}-{channel_ext}");
        let msg_id = format!("{connection_id}-{channel_ext}-{message_ts}");
        let conv = Conversation {
            id: conv_id.clone(),
            connection_id: connection_id.into(),
            connector: "slack".into(),
            external_id: channel_ext.into(),
            name: Some("channel".into()),
            kind: ConversationKind::Channel,
            last_message_at: Some(1),
            unread_count: None,
            is_muted: false,
            metadata: None,
        };
        db.upsert_conversation(&conv).unwrap();
        let msg = Message {
            id: msg_id.clone(),
            conversation_id: conv_id.clone(),
            connection_id: connection_id.into(),
            connector: "slack".into(),
            external_id: format!("{channel_ext}:{message_ts}"),
            sender: "U1".into(),
            sender_name: Some("Alice".into()),
            sender_avatar_url: None,
            body: Some(body.into()),
            timestamp: 1,
            synced_at: None,
            is_archived: false,
            is_saved: false,
            reply_to_id: None,
            media_type: None,
            metadata: None,
            context_id: None,
            context: None,
            is_from_me: None,
            is_read: None,
            mentions: None,
        };
        db.upsert_message(&msg).unwrap();
        (conv_id, msg_id)
    }

    #[test]
    fn forward_connector_guard_accepts_match() {
        assert!(check_forward_connector("id1", "slack", "slack").is_ok());
    }

    #[test]
    fn forward_connector_guard_rejects_mismatch() {
        let err = check_forward_connector("id1", "gmail", "slack")
            .unwrap_err()
            .to_string();
        assert!(err.contains("gmail"));
        assert!(err.contains("slack"));
    }

    #[test]
    fn resolve_messages_target_slack_link_finds_message_across_connections() {
        // Real scenario: URL uses workspace `acme` but the message is
        // stored under connection `slack`. The resolver must still find it.
        let db = test_db();
        let (conv_id, msg_id) =
            insert_slack_message(&db, "slack", "C0123ABCDEF", "1776936528.857609", "hi");

        let url = "https://acme.slack.com/archives/C0123ABCDEF/p1776936528857609?thread_ts=1776932503.025469";
        let target = resolve_messages_target(&db, url).unwrap();

        match target {
            MessagesTarget::Link {
                message_id,
                conversation_id,
            } => {
                assert_eq!(message_id, msg_id);
                assert_eq!(conversation_id, conv_id);
            }
            other => panic!("expected Link, got {other:?}"),
        }
    }

    #[test]
    fn resolve_messages_target_returns_unresolved_when_not_synced() {
        let db = test_db();
        let url = "https://acme.slack.com/archives/C0123ABCDEF/p1776936528857609";
        let target = resolve_messages_target(&db, url).unwrap();
        assert_eq!(
            target,
            MessagesTarget::UnresolvedSlackLink {
                channel_id: "C0123ABCDEF".into(),
                message_ts: "1776936528.857609".into(),
                workspace: "acme".into(),
            }
        );
    }

    #[test]
    fn resolve_messages_target_plain_conversation_id() {
        let db = test_db();
        let target = resolve_messages_target(&db, "slack-uuid-C123").unwrap();
        assert_eq!(
            target,
            MessagesTarget::ConversationId("slack-uuid-C123".into())
        );
    }

    #[test]
    fn resolve_message_finds_slack_link_across_connections() {
        let db = test_db();
        let (_, msg_id) =
            insert_slack_message(&db, "slack", "C0123ABCDEF", "1776936528.857609", "hi");

        let url = "https://acme.slack.com/archives/C0123ABCDEF/p1776936528857609";
        let msg = resolve_message(&db, url).unwrap();
        assert_eq!(msg.id, msg_id);
    }

    /// SLK-14: an id handed out before the `channel:ts` identity still
    /// resolves to the migrated row.
    #[test]
    fn resolve_message_accepts_legacy_slack_id() {
        let db = test_db();
        let (_, msg_id) =
            insert_slack_message(&db, "slack", "C0123ABCDEF", "1776936528.857609", "hi");
        let msg = resolve_message(&db, "slack-1776936528.857609").unwrap();
        assert_eq!(msg.id, msg_id);
        assert!(resolve_message(&db, "other-1776936528.857609").is_err());
    }

    #[test]
    fn resolve_message_returns_error_when_slack_link_unresolved() {
        let db = test_db();
        let url = "https://acme.slack.com/archives/C0123ABCDEF/p1776936528857609";
        let err = resolve_message(&db, url).unwrap_err().to_string();
        assert!(err.contains("C0123ABCDEF"));
        assert!(err.contains("1776936528.857609"));
    }
}
