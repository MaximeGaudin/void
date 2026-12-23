mod changes;
mod extract;
pub mod invitations;
mod media;
pub mod native;
mod native_history;
mod native_invitations;
#[cfg(test)]
mod native_model;
mod native_posts;
mod posts_sync;
mod profiles;
mod send;
mod sync;
mod unipile_invitations;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use tracing::info;
use void_core::connector::Connector;
use void_core::db::Database;
use void_core::mentions::Member;
use void_core::models::{ConnectorType, HealthStatus, MessageContent};
use void_core::poll::PollHealth;
use void_core::remote_changes::ApplyChange;

use self::changes::UnipileChanges;
use crate::api::UnipileClient;
use crate::error::LinkedInError;
use crate::CONNECTOR_ID;

pub struct LinkedInConnector {
    config_id: String,
    api_key: String,
    dsn: String,
    account_id: String,
    poll_interval_secs: u64,
    backfill_days: u64,
    full_comment_walk_secs: i64,
    health: PollHealth,
}

/// Default for [`LinkedInConnector::with_full_comment_walk_hours`].
pub const DEFAULT_FULL_COMMENT_WALK_HOURS: u64 = 6;

impl LinkedInConnector {
    pub fn new(
        connection_id: &str,
        api_key: &str,
        dsn: &str,
        account_id: &str,
        poll_interval_secs: u64,
        backfill_days: u64,
    ) -> Self {
        Self {
            config_id: connection_id.to_string(),
            api_key: api_key.to_string(),
            dsn: dsn.to_string(),
            account_id: account_id.to_string(),
            poll_interval_secs,
            backfill_days,
            full_comment_walk_secs: hours_to_secs(DEFAULT_FULL_COMMENT_WALK_HOURS),
            health: PollHealth::new(),
        }
    }

    /// Walk every post's comments at least once per `hours`, even when its
    /// `comment_counter` did not change (`linkedin_full_comment_walk_hours`).
    /// Unipile does not say whether that counter includes replies, so the
    /// counter alone cannot be trusted to announce every new reply. `0`
    /// walks every post on every poll.
    pub fn with_full_comment_walk_hours(mut self, hours: u64) -> Self {
        self.full_comment_walk_secs = hours_to_secs(hours);
        self
    }

    fn client(&self) -> UnipileClient {
        UnipileClient::new(&self.dsn, &self.api_key)
    }

    /// How to answer an invitation, react, or mark as read.
    pub fn changes(&self) -> Box<dyn ApplyChange> {
        Box::new(UnipileChanges {
            client: self.client(),
            account_id: self.account_id.clone(),
        })
    }

    /// Not the comments of a post, nor an invitation.
    fn is_chat(&self, conversation: &str) -> bool {
        conversation.starts_with(&format!("linkedin_{}_", self.config_id))
            && !send::is_post_conversation(conversation)
            && !invitations::is_invitation(&self.config_id, conversation)
    }

    pub async fn download_media(
        &self,
        message_id: &str,
        attachment_id: &str,
    ) -> Result<Vec<u8>, LinkedInError> {
        media::download_media(&self.client(), message_id, attachment_id).await
    }
}

const NOT_A_MESSAGE: &str =
    "void reacts to the messages of LinkedIn conversations, not to comments or invitations";

fn hours_to_secs(hours: u64) -> i64 {
    i64::try_from(hours.saturating_mul(3600)).unwrap_or(i64::MAX)
}

/// Pages of members read of one chat; a LinkedIn group has 300 people at most.
const MAX_MEMBER_PAGES: usize = 4;

#[async_trait]
impl Connector for LinkedInConnector {
    fn connector_type(&self) -> ConnectorType {
        ConnectorType::from_static(CONNECTOR_ID)
    }

    fn connection_id(&self) -> &str {
        &self.config_id
    }

    async fn authenticate(&mut self) -> anyhow::Result<()> {
        let client = self.client();
        let account = client
            .get_account(&self.account_id)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let account_type = account.r#type.as_deref().unwrap_or("unknown");
        info!(
            connection_id = %self.config_id,
            account_id = %self.account_id,
            account_type,
            "LinkedIn (Unipile) authenticated"
        );
        eprintln!("  ✓ LinkedIn account connected via Unipile (type: {account_type})");
        Ok(())
    }

    async fn start_sync(&self, db: Arc<Database>, cancel: CancellationToken) -> anyhow::Result<()> {
        sync::run_sync(
            &self.client(),
            &self.account_id,
            &db,
            &self.config_id,
            self.poll_interval_secs,
            self.backfill_days,
            self.full_comment_walk_secs,
            self.health.clone(),
            cancel,
        )
        .await
    }

    async fn health_check(&self) -> anyhow::Result<HealthStatus> {
        let (ok, message) = match self.client().get_account(&self.account_id).await {
            Ok(account) => {
                let account_type = account.r#type.as_deref().unwrap_or("unknown");
                (
                    true,
                    format!(
                        "Unipile account {} connected ({account_type})",
                        self.account_id
                    ),
                )
            }
            Err(e) => (false, format!("Unipile health check failed: {e}")),
        };
        let mut status = void_core::poll::health_status(
            &self.config_id,
            ConnectorType::from_static(CONNECTOR_ID),
            &self.health,
            &message,
        );
        if !ok {
            status.ok = false;
            status.message = message;
        }
        Ok(status)
    }

    async fn send_message(&self, to: &str, content: MessageContent) -> anyhow::Result<String> {
        invitations::refuse_message(&self.config_id, to)?;
        let client = self.client();
        let text = content.text();
        let file = send::file_path_for_message_content(&content);

        // LinkedIn provider member IDs (for new 1:1 chats) typically start with ACo/AE.
        let is_new_recipient = to.starts_with("ACo") || to.starts_with("AE");

        if is_new_recipient {
            let msg_id = client
                .start_new_chat(&self.account_id, to, text, file)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            return Ok(msg_id);
        }

        let chat_id = send::chat_id_from_conv_external(&self.config_id, to)
            .unwrap_or_else(|_| to.to_string());
        let msg_id = client
            .send_message_in_chat(&chat_id, text, file, None)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(msg_id)
    }

    async fn reply(
        &self,
        message_id: &str,
        content: MessageContent,
        in_thread: bool,
    ) -> anyhow::Result<String> {
        let (conv_ext_id, msg_ext_id) = void_core::models::parse_reply_id(message_id)?;
        invitations::refuse_message(&self.config_id, &conv_ext_id)?;
        let text = content.text();
        let file = send::file_path_for_message_content(&content);

        if send::is_post_conversation(&conv_ext_id) {
            // Only post comments lack attachments; a chat reply sends the file.
            if file.is_some() {
                anyhow::bail!("LinkedIn post comment replies do not support file attachments yet");
            }
            let post_id = send::post_id_from_conv_external(&self.config_id, &conv_ext_id)?;
            let comment_id = send::comment_id_from_msg_external(&self.config_id, &msg_ext_id)?;
            let post = self
                .client()
                .get_post(&self.account_id, &post_id)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if post.social_id.is_empty() {
                anyhow::bail!("post {post_id} has no social_id for comment reply");
            }
            let msg_id = self
                .client()
                .send_post_comment(&self.account_id, &post.social_id, text, Some(&comment_id))
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            return Ok(msg_id);
        }

        let chat_id = send::chat_id_from_conv_external(&self.config_id, &conv_ext_id)?;
        let quoted = in_thread
            .then(|| send::chat_id_from_conv_external(&self.config_id, &msg_ext_id))
            .transpose()?;
        let msg_id = self
            .client()
            .send_message_in_chat(&chat_id, text, file, quoted.as_deref())
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(msg_id)
    }

    fn deferred_read(&self, conversation: &str) -> Option<Box<dyn ApplyChange>> {
        self.is_chat(conversation).then(|| self.changes())
    }

    /// Asked to Unipile, which keeps the chats: LinkedIn is not involved.
    async fn members(&self, conversation: &str) -> anyhow::Result<Vec<Member>> {
        invitations::refuse_message(&self.config_id, conversation)?;
        if send::is_post_conversation(conversation) {
            anyhow::bail!("a LinkedIn post has no members");
        }
        let chat_id = send::chat_id_from_conv_external(&self.config_id, conversation)?;
        let client = self.client();
        let mut members = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_MEMBER_PAGES {
            let page = client
                .list_chat_attendees(&chat_id, cursor.as_deref())
                .await?;
            members.extend(page.items.into_iter().map(|a| Member {
                is_me: a.is_me(),
                handle: a.profile_url.as_deref().and_then(native::public_id),
                id: a.provider_id,
                name: a.name,
                avatar_url: a.picture_url,
            }));
            cursor = page.cursor.filter(|c| !c.is_empty());
            if cursor.is_none() {
                return Ok(members);
            }
        }
        anyhow::bail!("this LinkedIn chat has too many members: void does not list them")
    }

    fn deferred_reactions(&self, conversation: &str) -> anyhow::Result<Box<dyn ApplyChange>> {
        if !self.is_chat(conversation) {
            anyhow::bail!("{NOT_A_MESSAGE}");
        }
        Ok(self.changes())
    }
}
