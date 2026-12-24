use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::db::Database;
use crate::mentions::{Member, MentionTarget};
use crate::models::{ConnectorType, HealthStatus, Identity, Message, MessageContent};
use crate::own_messages::{DeleteRequest, EditRequest, EditedMessage};
use crate::reactions::{ReactionChange, ReactionRequest};
use crate::read_state::ReadRequest;
use crate::remote_changes::ApplyChange;
use crate::scheduled::{common_failure, Outgoing, ScheduleOp, ScheduleReply, SendFailure};

/// Options for [`Connector::forward`].
#[derive(Debug, Clone, Copy, Default)]
pub struct ForwardOptions<'a> {
    /// Optional comment/note above the forwarded content.
    pub comment: Option<&'a str>,
    /// Append the account Gmail HTML signature (Gmail only).
    pub append_signature: bool,
    /// Send-as alias whose signature to use (Gmail only; requires `append_signature`).
    pub signature_from: Option<&'a str>,
    /// Cc recipient(s), comma-separated (Gmail only).
    pub cc: Option<&'a str>,
    /// Bcc recipient(s), comma-separated (Gmail only).
    pub bcc: Option<&'a str>,
}

impl<'a> ForwardOptions<'a> {
    pub fn with_comment(comment: Option<&'a str>) -> Self {
        Self {
            comment,
            ..Default::default()
        }
    }
}

/// What [`Connector::fetch_thread`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FetchedThread {
    /// Messages that were missing and are now stored.
    pub stored: usize,
    /// Messages missing here that were not stored, because the sync is to
    /// deliver them: as new messages, with their hooks.
    pub left_to_sync: usize,
}

#[async_trait]
pub trait Connector: Send + Sync {
    fn connector_type(&self) -> ConnectorType;
    fn connection_id(&self) -> &str;

    /// The user's own ids, when they are known without asking the service.
    /// Recorded by the engine when the sync starts. An identity without ids is
    /// for a connector nobody writes through (feeds): none of its messages is
    /// the user's. Default: `None`; the connector calls
    /// [`Database::learn_identity`] once the service told it.
    fn own_identity(&self) -> Option<Identity> {
        None
    }

    /// Run the interactive authentication flow. Default: nothing to do
    /// (public feeds, or credentials taken from the config as they are).
    async fn authenticate(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Start continuous sync. Runs until the cancellation token is triggered.
    async fn start_sync(&self, db: Arc<Database>, cancel: CancellationToken) -> anyhow::Result<()>;

    /// Check connectivity and auth status.
    async fn health_check(&self) -> anyhow::Result<HealthStatus>;

    /// Send a new message to a recipient. Default: refused, for read-only
    /// (feed) connectors.
    async fn send_message(&self, _to: &str, _content: MessageContent) -> anyhow::Result<String> {
        anyhow::bail!("{} is a read-only connector", self.connector_type())
    }

    /// Reply to an existing message. If `in_thread` is true, reply in-thread
    /// (Slack thread, WhatsApp quote). Default: refused, for read-only
    /// (feed) connectors.
    async fn reply(
        &self,
        _message_id: &str,
        _content: MessageContent,
        _in_thread: bool,
    ) -> anyhow::Result<String> {
        anyhow::bail!("{} is a read-only connector", self.connector_type())
    }

    /// Tell the service that the user has read a conversation up to a message.
    /// Only for `void read`: others may see it. Returns what the user has to
    /// know about how it was done. Default: refused.
    async fn mark_read(&self, _request: &ReadRequest) -> anyhow::Result<Option<String>> {
        anyhow::bail!("{} cannot mark this as read", self.connector_type())
    }

    /// Mark a conversation as unread from a message on. Returns what the user
    /// has to know about how it was done. Default: refused.
    async fn mark_unread(&self, _request: &ReadRequest) -> anyhow::Result<Option<String>> {
        anyhow::bail!("{} cannot mark this as unread", self.connector_type())
    }

    /// For a service whose limits can refuse a change that may as well be made
    /// later: how to change `conversation_external_id` there. Its archive
    /// and unarchive then go through [`crate::remote_changes::request`], and
    /// [`Connector::archive`], [`Connector::archive_batch`] and
    /// [`Connector::unarchive`] are not called for it. `None`: they are.
    fn deferrable(&self, _conversation_external_id: &str) -> Option<Box<dyn ApplyChange>> {
        None
    }

    /// Likewise for its read mark, instead of [`Connector::mark_read`].
    fn deferred_read(&self, conversation_external_id: &str) -> Option<Box<dyn ApplyChange>> {
        self.deferrable(conversation_external_id)
    }

    /// Archive a message on the remote service (e.g., remove from inbox).
    /// `external_id` is the platform-specific message identifier.
    /// `conversation_external_id` is the platform-specific conversation/channel ID.
    async fn archive(
        &self,
        _external_id: &str,
        _conversation_external_id: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// Put an archived conversation back in the inbox on the remote service
    /// (e.g., add the Gmail `INBOX` label back). Used by `void unarchive` and
    /// when a snooze ends.
    /// Connectors whose archive is local-only keep the default no-op.
    async fn unarchive(
        &self,
        _external_id: &str,
        _conversation_external_id: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// Archive several messages of the same conversation.
    ///
    /// Default implementation archives them one by one and reports an error if
    /// any call failed, without aborting the rest. Connectors with a bulk
    /// endpoint should override this to issue a single request.
    async fn archive_batch(
        &self,
        external_ids: &[&str],
        conversation_external_id: &str,
    ) -> anyhow::Result<()> {
        let mut failed = 0usize;
        for external_id in external_ids {
            if self
                .archive(external_id, conversation_external_id)
                .await
                .is_err()
            {
                failed += 1;
            }
        }
        if failed > 0 {
            anyhow::bail!(
                "{failed}/{} remote archive calls failed for {}",
                external_ids.len(),
                self.connector_type()
            );
        }
        Ok(())
    }

    /// `void archive` archived `messages` in `db`; not called for a snooze,
    /// unlike [`Connector::archive_batch`]. For a service whose archive cannot
    /// be undone, or that needs the store to know what to do. An error is
    /// reported like one of `archive_batch`.
    async fn archived_for_good(&self, _db: &Database, _messages: &[Message]) -> anyhow::Result<()> {
        Ok(())
    }

    /// Whether the service cannot take back what `void archive` did there:
    /// `void unarchive` then says that it restored the message in void only.
    fn remote_archive_is_final(&self) -> bool {
        false
    }

    /// Forward a message to another recipient.
    /// `external_id` is the platform-specific message identifier.
    /// `conversation_external_id` is the platform-specific conversation/channel ID.
    /// `to` is the recipient (email address, channel ID, etc.).
    async fn forward(
        &self,
        _external_id: &str,
        _conversation_external_id: &str,
        _to: &str,
        _options: ForwardOptions<'_>,
    ) -> anyhow::Result<String> {
        anyhow::bail!("Forward is not supported for {}", self.connector_type())
    }

    /// The bytes of the media of a message, for a service where only the
    /// connection that syncs may read it. Default: refused.
    async fn download_media(
        &self,
        _external_id: &str,
        _conversation_external_id: &str,
    ) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!(
            "{} files are not downloaded through the sync daemon",
            self.connector_type()
        )
    }

    /// Read the thread that holds `message` from the service and store in `db`
    /// the messages that are missing there. They are history: stored archived,
    /// without hooks. Default: refused.
    async fn fetch_thread(
        &self,
        _db: &Database,
        _message: &Message,
    ) -> anyhow::Result<FetchedThread> {
        anyhow::bail!(
            "void cannot read a thread again from {}: it only has what the sync stored",
            self.connector_type()
        )
    }

    /// Add or remove the user's emoji reaction on a message. Returns what
    /// changed, to be applied to the stored message; `None` when the service
    /// accepted it without saying what the message's reactions are now.
    /// Default: refused, for services without reactions.
    async fn react(&self, _request: &ReactionRequest) -> anyhow::Result<Option<ReactionChange>> {
        anyhow::bail!("{} cannot send reactions", self.connector_type())
    }

    /// Send a message that notifies `mentions`, people given by their ids.
    /// The place of each is `@{<id>}` in the text. Only for a service whose
    /// text alone cannot say a mention. Default: refused, so that no mention
    /// is dropped.
    async fn send_mentioning(
        &self,
        _target: &MentionTarget,
        _content: MessageContent,
        _mentions: &[String],
    ) -> anyhow::Result<String> {
        anyhow::bail!("{} cannot send mentions", self.connector_type())
    }

    /// Who is in a conversation, asked to the service. Names and `is_me` are
    /// completed by [`Database::complete_members`]. Default: refused.
    async fn members(&self, _conversation_external_id: &str) -> anyhow::Result<Vec<Member>> {
        anyhow::bail!(
            "{} does not list the members of a conversation",
            self.connector_type()
        )
    }

    /// Give a message the user sent a new text. Default: refused.
    async fn edit(&self, _request: &EditRequest) -> anyhow::Result<EditedMessage> {
        anyhow::bail!("{} cannot edit messages", self.connector_type())
    }

    /// Delete a message the user sent, for everyone unless
    /// [`DeleteRequest::for_me`]. Default: refused.
    async fn delete(&self, _request: &DeleteRequest) -> anyhow::Result<()> {
        anyhow::bail!("{} cannot delete messages", self.connector_type())
    }

    /// For a service whose limits can refuse a reaction that may as well be
    /// made later: how to react there, in `conversation_external_id`. `void
    /// react` then goes through [`crate::remote_changes::request`], and
    /// [`Connector::react`] is not called. An error when the messages of this
    /// conversation take no reaction.
    fn deferred_reactions(
        &self,
        _conversation_external_id: &str,
    ) -> anyhow::Result<Box<dyn ApplyChange>> {
        anyhow::bail!("{} cannot send reactions", self.connector_type())
    }

    /// [`Connector::reply`] in thread, for a service that wants the content of
    /// the message it quotes. Default: a plain `reply`.
    async fn reply_quoting(
        &self,
        message_id: &str,
        _quoted: &Message,
        content: MessageContent,
    ) -> anyhow::Result<String> {
        self.reply(message_id, content, true).await
    }

    /// Whether a message can leave now: a connector that keeps a session says
    /// no until its sync is connected. A scheduled message waits for it.
    fn ready_to_send(&self) -> bool {
        true
    }

    /// Send a scheduled message. Unlike the other ways to send, no request
    /// that may have reached the service is ever made again, and a reply goes
    /// to [`crate::scheduled::OutgoingReply::address`] when there is one.
    async fn send_scheduled(&self, message: Outgoing<'_>) -> anyhow::Result<String> {
        let Outgoing {
            target,
            reply,
            content,
            mentions,
        } = message;
        if !mentions.is_empty() {
            let target = match reply {
                None => MentionTarget::New {
                    recipient: target.to_string(),
                },
                Some(reply) => MentionTarget::Reply {
                    message_id: target.to_string(),
                    in_thread: reply.in_thread,
                },
            };
            return self.send_mentioning(&target, content, &mentions).await;
        }
        match reply {
            None => self.send_message(target, content).await,
            Some(reply) => match reply.quoted {
                Some(quoted) => self.reply_quoting(target, quoted, content).await,
                None => self.reply(target, content, reply.in_thread).await,
            },
        }
    }

    /// What an error of [`Connector::send_scheduled`] or
    /// [`Connector::scheduling`] proves. Anything but
    /// [`SendFailure::Unknown`] must be certain.
    fn send_failure(&self, error: &anyhow::Error) -> SendFailure {
        common_failure(error)
    }

    /// Schedule a message on the service itself, or change one it holds.
    /// Default: refused, void then holds the messages.
    async fn scheduling(&self, _op: &ScheduleOp) -> anyhow::Result<ScheduleReply> {
        anyhow::bail!("{} cannot schedule messages", self.connector_type())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A feed connector implementing only what it must.
    struct Feed;

    #[async_trait]
    impl Connector for Feed {
        fn connector_type(&self) -> ConnectorType {
            ConnectorType::from_static("feed")
        }
        fn connection_id(&self) -> &str {
            "f"
        }
        async fn start_sync(
            &self,
            _db: Arc<Database>,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn health_check(&self) -> anyhow::Result<HealthStatus> {
            Ok(HealthStatus {
                connection_id: "f".into(),
                connector_type: self.connector_type(),
                ok: true,
                message: String::new(),
                last_sync: None,
                message_count: None,
                warning: None,
            })
        }
    }

    #[tokio::test]
    async fn read_only_defaults_refuse_writes() {
        let mut feed = Feed;
        feed.authenticate().await.unwrap();
        let send = feed
            .send_message("x", MessageContent::from_text("hi"))
            .await
            .unwrap_err();
        assert_eq!(send.to_string(), "feed is a read-only connector");
        let reply = feed
            .reply("c:m", MessageContent::from_text("hi"), false)
            .await
            .unwrap_err();
        assert_eq!(reply.to_string(), "feed is a read-only connector");
        assert!(feed
            .forward("m", "c", "to", ForwardOptions::default())
            .await
            .is_err());
        let react = feed
            .react(&ReactionRequest {
                external_id: "m".into(),
                conversation_external_id: "c".into(),
                sender: "s".into(),
                is_from_me: false,
                emoji: Some("eyes".into()),
                remove: false,
            })
            .await
            .unwrap_err();
        assert_eq!(react.to_string(), "feed cannot send reactions");
        let error = feed.mark_read(&ReadRequest::default()).await.unwrap_err();
        assert!(error.to_string().contains("cannot mark"), "{error}");
        let mention = feed
            .send_mentioning(
                &MentionTarget::New {
                    recipient: "x".into(),
                },
                MessageContent::from_text("@{U1}"),
                &["U1".into()],
            )
            .await
            .unwrap_err();
        assert_eq!(mention.to_string(), "feed cannot send mentions");
        assert!(feed.members("c").await.is_err());
        let edit = EditRequest {
            external_id: "m".into(),
            conversation_external_id: "c".into(),
            sent_at: 1,
            media_type: None,
            text: "new".into(),
        };
        let edit = feed.edit(&edit).await.unwrap_err();
        assert_eq!(edit.to_string(), "feed cannot edit messages");
        let delete = DeleteRequest {
            external_id: "m".into(),
            conversation_external_id: "c".into(),
            sent_at: 1,
            for_me: false,
        };
        let delete = feed.delete(&delete).await.unwrap_err();
        assert_eq!(delete.to_string(), "feed cannot delete messages");
        feed.archive("m", "c").await.unwrap();
    }
}
