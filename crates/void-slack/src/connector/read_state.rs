//! How far the user has read.
//!
//! Slack keeps one place per conversation, `last_read`. It announces its moves
//! (`channel_marked`, `im_marked`) on its former RTM API only, not to an app
//! that uses the Events API. So the conversations with something unread are
//! asked again and again, a few at a time.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use void_core::db::{Database, ReadPlace};
use void_core::read_state::ReadRequest;

use super::ids::{message_external_id, message_ts};
use super::sync::ts_sort_key;
use crate::api::MISSING_SCOPE;
use crate::connector::SlackConnector;
use crate::error::SlackError;

/// Pause between two rounds. With [`PER_ROUND`], it stays well under the
/// limit of `conversations.info`, about 50 requests a minute.
const ROUND_EVERY: Duration = Duration::from_secs(120);
const PER_ROUND: usize = 40;
const SPACING: Duration = Duration::from_millis(if cfg!(test) { 1 } else { 1_000 });
/// A conversation silent for longer is not asked for.
const ACTIVE_DAYS: i64 = 7;
const MAX_CANDIDATES: i64 = 2_000;

/// When each conversation was last asked for, so that those the user never
/// reads do not keep the others waiting.
#[derive(Default)]
pub(crate) struct Asked(HashMap<String, Instant>);

/// The `ts` right before `ts`: everything from `ts` on is unread then.
fn just_before(ts: &str) -> String {
    match ts_sort_key(ts) {
        (secs, 0) => format!("{}.999999", secs - 1),
        (secs, micros) => format!("{secs}.{:06}", micros - 1),
    }
}

/// Whether an error is about the conversation asked for, not about the
/// connection: the next one can still answer.
pub(super) fn is_about_one(e: &SlackError) -> bool {
    const CODES: &[&str] = &[
        "channel_not_found",
        "not_in_channel",
        "is_archived",
        "is_inactive",
        "invalid_channel",
        "method_not_supported_for_channel_type",
        "team_access_not_granted",
    ];
    matches!(e, SlackError::Api(text) if text.rsplit(' ').next().is_some_and(|code| CODES.contains(&code)))
}

fn explain(e: SlackError) -> anyhow::Error {
    match e {
        SlackError::Api(text) if text.ends_with(MISSING_SCOPE) => anyhow::anyhow!(
            "the Slack app may not change what is read: add the user scopes channels:write, \
             groups:write, im:write and mpim:write to it on https://api.slack.com/apps, \
             reinstall it, and give the new token to `void setup`"
        ),
        e => e.into(),
    }
}

impl SlackConnector {
    /// Slack takes any place, older ones included: ask where the user is
    /// first, so that reading an old message leaves the newer ones read.
    pub(crate) async fn mark_read_there(&self, request: &ReadRequest) -> anyhow::Result<()> {
        let channel = &request.conversation_external_id;
        let ts = message_ts(&request.external_id);
        let last_read = self.api.last_read(channel).await?;
        if last_read.is_some_and(|last| ts_sort_key(&last) >= ts_sort_key(ts)) {
            debug!(channel, ts, "already read in Slack");
            return Ok(());
        }
        info!(connection_id = %self.connection_id, channel, ts, "marking as read in Slack");
        self.api
            .conversations_mark(channel, ts)
            .await
            .map_err(explain)
    }

    pub(crate) async fn mark_unread_there(&self, request: &ReadRequest) -> anyhow::Result<()> {
        let channel = &request.conversation_external_id;
        let ts = message_ts(&request.external_id);
        let last_read = self.api.last_read(channel).await?;
        if last_read.is_some_and(|last| ts_sort_key(&last) < ts_sort_key(ts)) {
            debug!(channel, ts, "already unread in Slack");
            return Ok(());
        }
        info!(connection_id = %self.connection_id, channel, ts, "marking as unread in Slack");
        self.api
            .conversations_mark(channel, &just_before(ts))
            .await
            .map_err(explain)
    }

    /// Follow what the user reads in Slack.
    pub(crate) async fn read_state_worker(&self, db: &Database, stop: &CancellationToken) {
        let mut asked = Asked::default();
        loop {
            tokio::select! {
                _ = stop.cancelled() => return,
                result = self.follow_reads(db, &mut asked) => if let Err(e) = result {
                    warn!(connection_id = %self.connection_id, error = %e, "could not follow what is read in Slack");
                }
            }
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = tokio::time::sleep(ROUND_EVERY) => {}
            }
        }
    }

    /// One round. Stops at an error that the next request would meet too.
    pub(crate) async fn follow_reads(
        &self,
        db: &Database,
        asked: &mut Asked,
    ) -> anyhow::Result<()> {
        let since = chrono::Utc::now().timestamp() - ACTIVE_DAYS * 86_400;
        let mut conversations =
            db.conversations_to_follow(&self.connection_id, since, MAX_CANDIDATES)?;
        conversations.sort_by_key(|c| asked.0.get(&c.id).copied());
        for conv in conversations.into_iter().take(PER_ROUND) {
            asked.0.insert(conv.id.clone(), Instant::now());
            let before = db.known_read_up_to(&conv.id)?;
            let last_read = match self.api.last_read(&conv.external_id).await {
                Err(e) if is_about_one(&e) => {
                    debug!(connection_id = %self.connection_id, channel = %conv.external_id, error = %e, "cannot tell what is read there");
                    None
                }
                answer => answer?,
            };
            if let Some(last_read) = last_read {
                let place = message_external_id(&conv.external_id, &last_read);
                let place = ReadPlace {
                    external_id: &place,
                    timestamp: ts_sort_key(&last_read).0,
                };
                db.follow_read_up_to(&conv.id, place, before.as_deref(), 0)?;
            }
            tokio::time::sleep(SPACING).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{body_partial_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use void_core::connector::Connector;
    use void_core::models::Message;
    use void_core::test_fixtures::make_conversation;

    use super::*;
    use crate::connector::sync_tests::test_connector;

    fn ts(n: i64) -> String {
        format!(
            "{}.{:06}",
            chrono::Utc::now().timestamp() / 1000 * 1000 - 5_000 + n,
            n
        )
    }

    fn message(n: i64) -> Message {
        let ts = ts(n);
        Message {
            timestamp: ts_sort_key(&ts).0,
            sender: "U2".into(),
            ..Message::new(
                "slack",
                "test-slack",
                "test-slack-C1",
                format!("test-slack-C1-{ts}"),
                message_external_id("C1", &ts),
            )
        }
    }

    fn seeded() -> Database {
        let db = Database::open_in_memory().unwrap();
        let mut conv = make_conversation("test-slack-C1", "test-slack", "C1");
        conv.last_message_at = Some(chrono::Utc::now().timestamp());
        db.upsert_conversation(&conv).unwrap();
        for n in 1..=3 {
            db.upsert_message(&message(n)).unwrap();
        }
        db
    }

    async fn last_read_is(server: &MockServer, ts: Option<String>) -> wiremock::MockGuard {
        let mut channel = json!({"id": "C1", "name": "general", "is_channel": true});
        if let Some(ts) = ts {
            channel["last_read"] = ts.into();
        }
        Mock::given(method("GET"))
            .and(path("/conversations.info"))
            .and(query_param("channel", "C1"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"ok": true, "channel": channel})),
            )
            .mount_as_scoped(server)
            .await
    }

    fn request(n: i64) -> ReadRequest {
        ReadRequest::new("C1", &message(n), &[])
    }

    async fn marks(server: &MockServer, expected: Option<String>) -> wiremock::MockGuard {
        let mock = Mock::given(method("POST")).and(path("/conversations.mark"));
        let mock = match &expected {
            Some(ts) => mock.and(body_partial_json(json!({"channel": "C1", "ts": ts}))),
            None => mock,
        };
        mock.respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
            .expect(u64::from(expected.is_some()))
            .mount_as_scoped(server)
            .await
    }

    #[tokio::test]
    async fn marking_never_goes_back() {
        let server = MockServer::start().await;
        let connector = test_connector(&server.uri());
        {
            let _info = last_read_is(&server, Some(ts(1))).await;
            let _mark = marks(&server, Some(ts(2))).await;
            connector.mark_read(&request(2)).await.unwrap();
        }
        let _info = last_read_is(&server, Some(ts(3))).await;
        let _mark = marks(&server, None).await;
        connector.mark_read(&request(2)).await.unwrap();
    }

    #[tokio::test]
    async fn unread_is_the_place_before_the_message() {
        assert_eq!(just_before("10.000100"), "10.000099");
        assert_eq!(just_before("10.000000"), "9.999999");
        let server = MockServer::start().await;
        let connector = test_connector(&server.uri());
        {
            let _info = last_read_is(&server, Some(ts(3))).await;
            let _mark = marks(&server, Some(just_before(&ts(2)))).await;
            connector.mark_unread(&request(2)).await.unwrap();
        }
        // More is unread already: it must not become read.
        let _info = last_read_is(&server, Some(ts(1))).await;
        let _mark = marks(&server, None).await;
        connector.mark_unread(&request(3)).await.unwrap();
    }

    #[tokio::test]
    async fn a_missing_scope_is_explained() {
        let server = MockServer::start().await;
        let _info = last_read_is(&server, Some(ts(1))).await;
        Mock::given(path("/conversations.mark"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"ok": false, "error": "missing_scope"})),
            )
            .mount(&server)
            .await;
        let connector = test_connector(&server.uri());
        let error = connector.mark_read(&request(2)).await.unwrap_err();
        assert!(error.to_string().contains("im:write"), "{error}");
    }

    #[tokio::test]
    async fn a_channel_that_fails_does_not_stop_the_round() {
        for (error, goes_on) in [
            ("channel_not_found", true),
            ("not_in_channel", true),
            ("missing_scope", false),
            ("invalid_auth", false),
        ] {
            let server = MockServer::start().await;
            let connector = test_connector(&server.uri());
            let db = seeded();
            // More recent, so asked for first.
            let mut left = make_conversation("test-slack-C0", "test-slack", "C0");
            left.last_message_at = Some(chrono::Utc::now().timestamp() + 60);
            db.upsert_conversation(&left).unwrap();
            Mock::given(path("/conversations.info"))
                .and(query_param("channel", "C0"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!({"ok": false, "error": error})),
                )
                .expect(1)
                .mount(&server)
                .await;
            let _info = last_read_is(&server, Some(ts(3))).await;
            let result = connector.follow_reads(&db, &mut Asked::default()).await;
            assert_eq!(result.is_ok(), goes_on, "{error}");
            let good = db.get_conversation("test-slack-C1").unwrap().unwrap();
            assert_eq!(good.unread_count, goes_on.then_some(0), "{error}");
        }
    }

    #[tokio::test]
    async fn what_is_read_in_slack_is_followed() {
        let server = MockServer::start().await;
        let connector = test_connector(&server.uri());
        let db = seeded();
        let count = || {
            let conv = db.get_conversation("test-slack-C1").unwrap().unwrap();
            conv.unread_count
        };
        for (last_read, expected) in [(None, None), (Some(ts(1)), Some(2)), (Some(ts(3)), Some(0))]
        {
            let _info = last_read_is(&server, last_read).await;
            connector
                .follow_reads(&db, &mut Asked::default())
                .await
                .unwrap();
            assert_eq!(count(), expected);
        }
        // Everything is read: nothing more to ask for, until a message comes.
        let asked = server.received_requests().await.unwrap().len();
        connector
            .follow_reads(&db, &mut Asked::default())
            .await
            .unwrap();
        assert_eq!(server.received_requests().await.unwrap().len(), asked);
        db.upsert_message(&message(4)).unwrap();
        assert_eq!(count(), Some(1));
    }
}
