//! Beta: LinkedIn connector on LinkedIn's own web API, without Unipile.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use tracing::info;
use void_core::connector::Connector;
use void_core::db::Database;
use void_core::models::{
    ConnectorType, Conversation, ConversationKind, HealthStatus, Message, MessageContent,
};
use void_core::poll::{fatal, run_polling, PollHealth, PollOutcome, PollSpec};

use crate::error::LinkedInError;
use crate::voyager::{self, random_up_to, ApiReport, Recipient, VoyagerClient};
use crate::CONNECTOR_ID;

/// The inbox is never polled more often than this, whatever the config says.
pub const MIN_POLL_INTERVAL_SECS: u64 = 15 * 60;

/// End of the last complete walk, minus [`OVERLAP_MS`]; epoch milliseconds.
const WATERMARK_KEY: &str = "linkedin_native_after_ms";
/// Not the key of the Unipile connector, whose place a connection may take.
const BACKFILL_KEY: &str = "linkedin_native_backfill_done";
const OVERLAP_MS: i64 = 5 * 60 * 1000;
const DAY_MS: i64 = 24 * 3600 * 1000;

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
        let own_id = tokio::sync::OnceCell::new();
        let (client, own_id, db) = (&client, &own_id, &db);
        let spec = PollSpec::new(
            format!("linkedin:{}", self.connection_id),
            self.poll_interval,
        )
        .persist_in(Arc::clone(db), self.connection_id.clone());
        run_polling(spec, cancel, self.health.clone(), |ctx| async move {
            let poll = async {
                let own_id = own_id
                    .get_or_try_init(|| async { client.me().await.map(|me| me.id().to_string()) })
                    .await?;
                Walk {
                    client,
                    db,
                    connection_id: &self.connection_id,
                    own_id,
                }
                .poll(self.backfill_days)
                .await
            };
            // Requests are spaced by seconds: stop between two of them.
            let result = tokio::select! {
                () = ctx.cancel.cancelled() => return Ok(PollOutcome::Continue),
                result = poll => result,
            };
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
        if let Err(e) = checked {
            status.ok = false;
            status.message = e.to_string();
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
        let recipient = match to.strip_prefix(&prefix) {
            Some(id) => Recipient::Conversation(id),
            None if to.starts_with("2-") => Recipient::Conversation(to),
            None if to.starts_with("ACo") => Recipient::Member(to),
            None => anyhow::bail!(
                "unknown LinkedIn recipient: use a conversation, or a member id (ACo...)"
            ),
        };
        self.send(recipient, &content).await
    }

    /// LinkedIn's own replies to one message are not supported: the text is
    /// sent in its conversation.
    async fn reply(
        &self,
        message_id: &str,
        content: MessageContent,
        _in_thread: bool,
    ) -> anyhow::Result<String> {
        let (conversation, _) = void_core::models::parse_reply_id(message_id)?;
        let id = super::send::chat_id_from_conv_external(&self.connection_id, &conversation)?;
        self.send(Recipient::Conversation(&id), &content).await
    }
}

impl NativeLinkedInConnector {
    async fn send(
        &self,
        recipient: Recipient<'_>,
        content: &MessageContent,
    ) -> anyhow::Result<String> {
        if super::send::file_path_for_message_content(content).is_some() {
            anyhow::bail!("LinkedIn through a browser session (beta) cannot send files yet");
        }
        let text = content.text();
        if text.trim().is_empty() {
            anyhow::bail!("the message is empty");
        }
        let client = VoyagerClient::from_file(&self.cookies_file)?;
        Ok(client.send_text(recipient, text).await?)
    }
}

enum Synced {
    /// No activity since the last time: nothing was requested.
    Unchanged,
    Read,
    /// Some messages could not be read; it is read again at the next poll.
    Partly,
}

struct Walk<'a> {
    client: &'a VoyagerClient,
    db: &'a Database,
    connection_id: &'a str,
    own_id: &'a str,
}

impl Walk<'_> {
    async fn poll(&self, backfill_days: u64) -> anyhow::Result<()> {
        if self
            .db
            .get_sync_state(self.connection_id, BACKFILL_KEY)?
            .is_some()
        {
            return self.walk(backfill_days).await;
        }
        // History, not news: no `new_message` hook fires for it.
        void_core::hooks::without_hooks(self.walk(backfill_days)).await?;
        self.db
            .set_sync_state(self.connection_id, BACKFILL_KEY, "1")?;
        void_core::status!(
            "[linkedin:{}] backfill complete, listening for new messages",
            self.connection_id
        );
        Ok(())
    }

    /// Read the conversations active since the last complete walk.
    ///
    /// Each one is marked as read up to its last activity, so a walk cut by
    /// the request budget resumes instead of starting over, and a poll with
    /// nothing new makes a single request.
    async fn walk(&self, backfill_days: u64) -> anyhow::Result<()> {
        let started = chrono::Utc::now().timestamp_millis();
        let days = i64::try_from(backfill_days).unwrap_or(i64::MAX);
        let oldest = started.saturating_sub(days.saturating_mul(DAY_MS));
        let since = self
            .db
            .get_sync_state(self.connection_id, WATERMARK_KEY)?
            .and_then(|v| v.parse::<i64>().ok())
            .map_or(oldest, |mark| mark.max(oldest));

        let mut cursor: Option<String> = None;
        let mut read = 0u32;
        // Something could not be read: walk the same period again next time,
        // by then void may have been updated.
        let mut complete = true;
        loop {
            let page = self
                .client
                .conversations(self.own_id, cursor.as_deref())
                .await?;
            let recent: Vec<_> = page
                .elements
                .iter()
                .filter(|c| c.last_activity_at >= since && !c.id().is_empty())
                .collect();
            for conversation in &recent {
                match self.sync_conversation(conversation, oldest).await? {
                    Synced::Unchanged => {}
                    Synced::Read => read += 1,
                    Synced::Partly => complete = false,
                }
            }
            complete &= page.skipped == 0;
            // Most recently active first: a page without any is past them all.
            let next = page.metadata.next_cursor.filter(|c| !c.is_empty());
            if recent.is_empty() || next.is_none() || next == cursor {
                break;
            }
            cursor = next;
        }
        if complete {
            self.db.set_sync_state(
                self.connection_id,
                WATERMARK_KEY,
                &(started - OVERLAP_MS).to_string(),
            )?;
        }
        info!(
            connection_id = self.connection_id,
            conversations = read,
            "LinkedIn walk finished"
        );
        Ok(())
    }

    async fn sync_conversation(
        &self,
        conversation: &voyager::Conversation,
        oldest: i64,
    ) -> anyhow::Result<Synced> {
        let id = conversation.id();
        let external_id = format!("linkedin_{}_{id}", self.connection_id);
        let conv = Conversation {
            id: format!("{}-{id}", self.connection_id),
            connection_id: self.connection_id.to_string(),
            connector: CONNECTOR_ID.to_string(),
            external_id: external_id.clone(),
            name: conversation.display_name(self.own_id),
            kind: if conversation.group_chat {
                ConversationKind::Group
            } else {
                ConversationKind::Dm
            },
            last_message_at: Some(conversation.last_activity_at / 1000),
            unread_count: conversation.unread(),
            is_muted: false,
            metadata: None,
        };
        self.db.upsert_conversation(&conv)?;

        let seen_key = format!("linkedin_native_seen_{id}");
        let seen = self
            .db
            .get_sync_state(self.connection_id, &seen_key)?
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0);
        if seen >= conversation.last_activity_at {
            return Ok(Synced::Unchanged);
        }

        let since = oldest.max(seen.saturating_sub(OVERLAP_MS));
        let mut messages = Vec::new();
        let mut page = self
            .client
            .messages_before(
                &conversation.entity_urn,
                chrono::Utc::now().timestamp_millis(),
            )
            .await?;
        let mut cursor: Option<String> = None;
        let mut skipped = 0;
        loop {
            skipped += page.skipped;
            let reached = page.elements.iter().any(|m| m.delivered_at < since);
            let empty = page.elements.is_empty();
            messages.extend(page.elements);
            let previous = page.metadata.prev_cursor.filter(|c| !c.is_empty());
            let Some(previous) =
                previous.filter(|p| !reached && !empty && cursor.as_ref() != Some(p))
            else {
                break;
            };
            page = self
                .client
                .messages_previous(&conversation.entity_urn, &previous)
                .await?;
            cursor = Some(previous);
        }

        // Message senders may come without their name.
        let participants: HashMap<_, _> = conversation
            .conversation_participants
            .iter()
            .map(|p| (p.id(), p))
            .collect();
        messages.sort_by_key(|m| m.delivered_at);
        for message in &messages {
            if message.delivered_at >= since && !message.is_recalled() && !message.id().is_empty() {
                self.store(message, &conv, &participants)?;
            }
        }
        if skipped > 0 {
            return Ok(Synced::Partly);
        }
        // Only once all is stored: a walk cut before reads it again.
        self.db.set_sync_state(
            self.connection_id,
            &seen_key,
            &conversation.last_activity_at.to_string(),
        )?;
        Ok(Synced::Read)
    }

    fn store(
        &self,
        message: &voyager::Message,
        conv: &Conversation,
        participants: &HashMap<&str, &voyager::Participant>,
    ) -> anyhow::Result<()> {
        let id = message.id();
        let external_id = format!("linkedin_{}_{id}", self.connection_id);
        let body = message.text();
        // Stored before and not edited since.
        if self
            .db
            .find_message_by_external_id(self.connection_id, &external_id)?
            .is_some_and(|m| m.body == body)
        {
            return Ok(());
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
        let stored = Message {
            sender: sender_id.to_string(),
            sender_name: name.clone(),
            sender_avatar_url: sender.avatar_url(),
            body: body.clone(),
            timestamp: message.delivered_at / 1000,
            media_type: message.media_type().map(str::to_string),
            metadata: Some(metadata.into()),
            context_id: Some(conv.external_id.clone()),
            ..Message::new(
                CONNECTOR_ID,
                self.connection_id,
                &conv.id,
                format!("{}-{id}", self.connection_id),
                external_id,
            )
        };
        if self.db.upsert_message(&stored)? {
            let direction = if sender_id == self.own_id {
                "sent"
            } else {
                "new"
            };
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
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voyager::{Limits, Session};
    use serde_json::json;
    use wiremock::matchers::{method, query_param_contains};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer, per_hour: usize) -> VoyagerClient {
        let limits = Limits {
            min_gap: Duration::ZERO,
            jitter: Duration::ZERO,
            per_hour,
            ..Limits::default()
        };
        let session = Session::parse("li_at=a; JSESSIONID=b").ok().unwrap();
        VoyagerClient::new(&server.uri(), session, limits, None).unwrap()
    }

    fn walk<'a>(client: &'a VoyagerClient, db: &'a Database) -> Walk<'a> {
        Walk {
            client,
            db,
            connection_id: "li",
            own_id: "ME",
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

        let before = server.received_requests().await.unwrap().len();
        walk(&client, &db).poll(15).await.unwrap();
        let after = server.received_requests().await.unwrap().len();
        assert_eq!(after - before, 1);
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

        let err = walk(&client(&server, 2), &db).poll(15).await.unwrap_err();
        assert!(matches!(
            err.downcast_ref(),
            Some(LinkedInError::Paused { .. })
        ));
        assert!(db.get_sync_state("li", BACKFILL_KEY).unwrap().is_none());
        assert!(db.get_sync_state("li", WATERMARK_KEY).unwrap().is_none());

        walk(&client(&server, 100), &db).poll(15).await.unwrap();
        assert!(db.get_sync_state("li", BACKFILL_KEY).unwrap().is_some());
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
        let client = client(&server, 100);
        for _ in 0..2 {
            walk(&client, &db).poll(15).await.unwrap();
        }
        assert!(db
            .find_message_by_external_id("li", "linkedin_li_m-ok")
            .unwrap()
            .is_some());
        assert!(db.get_sync_state("li", WATERMARK_KEY).unwrap().is_none());
        assert!(client.api_report().await.is_breaking());
    }

    /// Refused before any request: there are no cookies to make one with.
    #[tokio::test]
    async fn what_cannot_be_sent_is_refused_first() {
        let c = NativeLinkedInConnector::new("li", Path::new("/nonexistent"), 60, 15);
        assert_eq!(c.poll_interval.as_secs(), MIN_POLL_INTERVAL_SECS);
        assert!(!c.health_check().await.unwrap().ok);
        let file = MessageContent::File {
            path: "/tmp/cv.pdf".into(),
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
            ("2-c", file, "cannot send files"),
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
    }
}
