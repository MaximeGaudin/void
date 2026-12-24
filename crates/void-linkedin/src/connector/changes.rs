//! Changes that can wait, made on LinkedIn. See [`void_core::remote_changes`].

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use void_core::remote_changes::{ApplyChange, ChangeKind, Refusal, RemoteChange};

use super::send::chat_id_from_conv_external;
use crate::api::UnipileClient;
use crate::error::LinkedInError;
use crate::voyager::VoyagerClient;

/// When LinkedIn limits requests without saying for how long.
const LIMITED_PAUSE: Duration = Duration::from_secs(3600);

/// With the session of a cookies file, read at each change.
pub(super) struct FromCookies(pub(super) PathBuf);

#[async_trait]
impl ApplyChange for FromCookies {
    async fn apply(&self, change: &RemoteChange) -> Result<(), Refusal> {
        let client = VoyagerClient::from_file(&self.0).map_err(|e| refusal(e, change, None))?;
        client.apply(change).await
    }
}

#[async_trait]
impl ApplyChange for VoyagerClient {
    async fn apply(&self, change: &RemoteChange) -> Result<(), Refusal> {
        let result = match change.kind {
            ChangeKind::Archive | ChangeKind::Unarchive => {
                let id = super::native::archivable(&change.connection_id, &change.external_id);
                let Some(id) = id else {
                    return Err(Refusal::ForGood("not a LinkedIn conversation".into()));
                };
                self.set_archived(id, change.kind == ChangeKind::Archive)
                    .await
            }
            ChangeKind::Read => {
                let id = super::native::archivable(&change.connection_id, &change.external_id);
                let Some(id) = id else {
                    return Err(Refusal::ForGood("not a LinkedIn conversation".into()));
                };
                self.mark_read(id).await
            }
            ChangeKind::React | ChangeKind::Unreact => {
                let (id, emoji) = reaction(change)?;
                self.set_reaction(id, emoji, change.kind == ChangeKind::React)
                    .await
            }
            ChangeKind::Accept | ChangeKind::Ignore => {
                let (id, secret) = invitation(change)?;
                self.answer_invitation(id, secret, change.kind.as_str())
                    .await
            }
        };
        let Err(e) = result else { return Ok(()) };
        // LinkedIn just limited it: the pause this started.
        let pause = match self.check_limits().await {
            Err(LinkedInError::Paused { wait, .. }) => Some(wait),
            _ => None,
        };
        Err(refusal(e, change, pause))
    }
}

/// Through Unipile, which answers invitations, reacts and marks as read, but does
/// not archive.
pub(super) struct UnipileChanges {
    pub(super) client: UnipileClient,
    pub(super) account_id: String,
}

#[async_trait]
impl ApplyChange for UnipileChanges {
    async fn apply(&self, change: &RemoteChange) -> Result<(), Refusal> {
        let result = match change.kind {
            ChangeKind::Accept | ChangeKind::Ignore => {
                let (id, secret) = invitation(change)?;
                let accept = change.kind == ChangeKind::Accept;
                self.client
                    .answer_invitation(&self.account_id, id, secret, accept)
                    .await
            }
            ChangeKind::React | ChangeKind::Unreact => {
                let (id, emoji) = reaction(change)?;
                self.client
                    .set_reaction(id, emoji, change.kind == ChangeKind::React)
                    .await
            }
            ChangeKind::Read => {
                let id = chat_id_from_conv_external(&change.connection_id, &change.external_id)
                    .map_err(|e| Refusal::ForGood(e.to_string()))?;
                self.client.mark_read(&id).await
            }
            ChangeKind::Archive | ChangeKind::Unarchive => {
                return Err(Refusal::ForGood("not available with Unipile".into()))
            }
        };
        result.map_err(|e| refusal(e, change, None))
    }
}

/// The service's id of the message, and the emoji.
fn reaction(change: &RemoteChange) -> Result<(&str, &str), Refusal> {
    let prefix = format!("linkedin_{}_", change.connection_id);
    change
        .external_id
        .strip_prefix(&prefix)
        .zip(change.reaction.as_ref().map(|r| r.emoji.as_str()))
        .ok_or_else(|| Refusal::ForGood("not a LinkedIn message".into()))
}

fn invitation(change: &RemoteChange) -> Result<(&str, &str), Refusal> {
    let data = change.data.as_ref();
    let field = |name: &str| data.and_then(|d| d[name].as_str());
    field("id")
        .zip(field("secret"))
        .ok_or_else(|| Refusal::ForGood("the invitation is not known".into()))
}

/// `pause`: how long LinkedIn's client waits after having been limited.
fn refusal(e: LinkedInError, change: &RemoteChange, pause: Option<Duration>) -> Refusal {
    let not_now = |e: LinkedInError, retry_in| Refusal::NotNow {
        error: e.to_string(),
        retry_in,
    };
    match e {
        LinkedInError::Paused { wait, .. } => not_now(e, Some(wait)),
        LinkedInError::Throttled | LinkedInError::ApiChanged(_) => {
            not_now(e, Some(pause.unwrap_or(LIMITED_PAUSE)))
        }
        LinkedInError::Auth(_) => not_now(e, None),
        LinkedInError::Connection(_) => Refusal::Failed {
            error: e.to_string(),
            sent: false,
        },
        LinkedInError::Unconfirmed(e) => Refusal::Failed {
            error: format!("no confirmation from LinkedIn ({e})"),
            sent: true,
        },
        LinkedInError::Rejected(e) if change.kind.is_answer() => Refusal::ForGood(format!(
            "LinkedIn refused the answer ({e}): the invitation may have been answered or \
             withdrawn already, check on linkedin.com"
        )),
        LinkedInError::Rejected(e) if change.kind.is_reaction() => {
            Refusal::ForGood(format!("LinkedIn refused the reaction ({e})"))
        }
        LinkedInError::Rejected(e) if change.kind == ChangeKind::Read => Refusal::ForGood(format!(
            "LinkedIn did not mark the conversation as read ({e})"
        )),
        LinkedInError::Rejected(e) => {
            Refusal::ForGood(format!("LinkedIn did not move the conversation ({e})"))
        }
        e @ (LinkedInError::Media(_)
        | LinkedInError::Decode(_)
        | LinkedInError::OtherAccount(_)) => Refusal::ForGood(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use serde_json::json;
    use tokio_util::sync::CancellationToken;
    use void_core::connector::Connector;
    use void_core::db::Database;
    use void_core::models::Message;
    use void_core::remote_changes::{drain, request, Applied, NewChange};
    use void_core::test_fixtures::make_conversation;
    use wiremock::matchers::{method, path, path_regex, query_param, query_param_contains};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::super::invitations;
    use super::super::native::NativeLinkedInConnector;
    use super::super::LinkedInConnector;
    use super::*;
    use crate::voyager::{Limits, Recipient, Session};

    const CONVERSATIONS: &str = "/voyager/api/voyagerMessagingDashMessengerConversations";

    /// A command, or the daemon after a restart: only the store is shared.
    fn process(server: &MockServer, cookies: &Path) -> VoyagerClient {
        let limits = Limits {
            min_gap: Duration::ZERO,
            jitter: Duration::ZERO,
            ..Limits::default()
        };
        let session = Session::load(cookies).unwrap();
        VoyagerClient::new(&server.uri(), session, limits, Some(cookies)).unwrap()
    }

    fn cookies(dir: &tempfile::TempDir) -> PathBuf {
        let file = dir.path().join("linkedin-li.cookies");
        std::fs::write(&file, "li_at=a; JSESSIONID=b").unwrap();
        file
    }

    /// Let `secs` pass for the limits, whose times are in a file.
    fn pass(cookies: &Path, secs: i64) {
        let file = PathBuf::from(format!("{}.limits.json", cookies.display()));
        let text = std::fs::read_to_string(&file).unwrap();
        let mut state: serde_json::Value = serde_json::from_str(&text).unwrap();
        for list in ["requests", "sends"] {
            for at in state[list].as_array_mut().unwrap() {
                *at = json!(at.as_i64().unwrap() - secs * 1000);
            }
        }
        let paused = state["paused_until"].as_i64().unwrap();
        state["paused_until"] = json!(paused - secs * 1000);
        std::fs::write(&file, state.to_string()).unwrap();
    }

    fn change(n: usize, kind: ChangeKind) -> NewChange {
        NewChange {
            conversation_id: format!("li-2-{n}"),
            connection_id: "li".into(),
            external_id: format!("linkedin_li_2-{n}"),
            kind,
            data: None,
            archived_up_to: 0,
            from_inbox: true,
            reaction: None,
        }
    }

    async fn linkedin(archive_status: u16) -> MockServer {
        let server = MockServer::start().await;
        let me = json!({"miniProfile": {"entityUrn": "urn:li:fs_miniProfile:ME",
            "objectUrn": "urn:li:member:1", "firstName": "Me", "lastName": "X"}});
        Mock::given(path("/voyager/api/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(me))
            .mount(&server)
            .await;
        Mock::given(path(CONVERSATIONS))
            .respond_with(ResponseTemplate::new(archive_status))
            .mount(&server)
            .await;
        Mock::given(query_param("action", "createMessage"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        server
    }

    /// The conversations moved so far, in order.
    async fn moved(server: &MockServer) -> Vec<String> {
        let requests = server.received_requests().await.unwrap();
        let moves = requests.iter().filter(|r| r.url.path() == CONVERSATIONS);
        moves
            .map(|r| {
                let body: serde_json::Value = r.body_json().unwrap();
                let urn = body["conversationUrns"][0].as_str().unwrap();
                let id = urn.trim_end_matches(')').rsplit(',').next().unwrap();
                let action = r.url.query().unwrap().trim_start_matches("action=");
                format!("{action} {id}")
            })
            .collect()
    }

    /// The case of the issue: 30 conversations in a row, restarts, and a reply.
    #[tokio::test]
    async fn thirty_archives_are_all_made_within_the_limits() {
        let server = linkedin(200).await;
        let dir = tempfile::tempdir().unwrap();
        let cookies = cookies(&dir);
        let store = dir.path().join("void.db");
        let start = unix();
        let mut waiting = 0;
        for n in 0..30 {
            let db = Database::open(&store).unwrap();
            let client = process(&server, &cookies);
            let change = change(n, ChangeKind::Archive);
            match request(&db, &client, &change, &|| start).await.unwrap() {
                Applied::Done => assert_eq!(waiting, 0),
                Applied::Waiting { retry_at, reason } => {
                    waiting += 1;
                    let wait = retry_at.unwrap() - start;
                    assert!((3500..=3602).contains(&wait), "{wait}");
                    assert!(reason.contains("hourly share"), "{reason}");
                }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!((moved(&server).await.len(), waiting), (10, 20));

        // The other half of the limit is for messages.
        let client = process(&server, &cookies);
        for _ in 0..10 {
            let to = Recipient::Conversation("2-1");
            client.send(to, "hi", None).await.unwrap();
        }
        let refused = client.send(Recipient::Conversation("2-1"), "hi", None);
        assert!(matches!(refused.await, Err(LinkedInError::Paused { .. })));

        let mut hour = Vec::new();
        for poll in 1..=8 {
            pass(&cookies, 1800);
            let db = Database::open(&store).unwrap();
            let client = process(&server, &cookies);
            let before = moved(&server).await.len();
            let now = start + poll * 1800;
            drain(&db, "li", &client, true, Duration::ZERO, &|| now)
                .await
                .unwrap();
            hour.push(moved(&server).await.len() - before);
        }
        assert!(hour.windows(2).all(|h| h[0] + h[1] <= 10), "{hour:?}");
        let expected: Vec<_> = (0..30).map(|n| format!("addCategory 2-{n}")).collect();
        assert_eq!(moved(&server).await, expected);
        let db = Database::open(&store).unwrap();
        assert!(db.remote_changes("li").unwrap().is_empty());
    }

    fn unix() -> i64 {
        void_core::remote_changes::unix_now()
    }

    #[tokio::test]
    async fn every_refusal_is_classified() {
        for status in [400, 404, 429, 500, 503] {
            let server = linkedin(status).await;
            let dir = tempfile::tempdir().unwrap();
            let cookies = cookies(&dir);
            let db = Database::open_in_memory().unwrap();
            let client = process(&server, &cookies);
            let archive = change(1, ChangeKind::Archive);
            let applied = request(&db, &client, &archive, &unix).await.unwrap();
            match (status, &applied) {
                (400 | 404, Applied::Refused(e)) => assert!(e.contains(&status.to_string())),
                // The pause of the client, two hours.
                (429, Applied::Waiting { retry_at, .. }) => {
                    assert!(retry_at.unwrap() > unix() + 7000);
                }
                (_, Applied::Waiting { reason, .. }) => {
                    assert!(reason.contains("no confirmation"), "{reason}");
                }
                _ => panic!("{status}: {applied:?}"),
            }
            // Not in a loop.
            for _ in 0..3 {
                drain(&db, "li", &client, true, Duration::ZERO, &unix)
                    .await
                    .unwrap();
            }
            assert_eq!(moved(&server).await.len(), 1, "{status}");
        }
    }

    #[tokio::test]
    async fn a_refused_session_keeps_the_changes_until_the_login() {
        let server = linkedin(401).await;
        let dir = tempfile::tempdir().unwrap();
        let cookies = cookies(&dir);
        let db = Database::open_in_memory().unwrap();
        for n in 0..3 {
            let client = process(&server, &cookies);
            let applied = request(&db, &client, &change(n, ChangeKind::Archive), &unix).await;
            let Applied::Waiting { retry_at, reason } = applied.unwrap() else {
                panic!("not waiting");
            };
            assert_eq!(retry_at, None);
            assert!(reason.contains("log in"), "{reason}");
        }
        drain(
            &db,
            "li",
            &process(&server, &cookies),
            true,
            Duration::ZERO,
            &unix,
        )
        .await
        .unwrap();
        assert_eq!(moved(&server).await.len(), 1);
        assert_eq!(db.remote_changes("li").unwrap().len(), 3);

        let later = std::time::SystemTime::now() + Duration::from_secs(60);
        let file = std::fs::File::options().write(true).open(&cookies).unwrap();
        file.set_modified(later).unwrap();
        let server = linkedin(200).await;
        drain(
            &db,
            "li",
            &process(&server, &cookies),
            true,
            Duration::ZERO,
            &unix,
        )
        .await
        .unwrap();
        assert_eq!(moved(&server).await.len(), 3);
    }

    #[test]
    fn only_linkedin_conversations_can_wait() {
        let native = NativeLinkedInConnector::new("li", Path::new("/nonexistent"), 60, 15);
        assert!(native.deferrable("linkedin_li_2-abc").is_some());
        let unipile = LinkedInConnector::new("li", "k", "http://127.0.0.1:1", "acc", 60, 15);
        for other in ["linkedin_li_invitation_1", "linkedin_li_post_ugcPost-1"] {
            assert!(native.deferrable(other).is_none(), "{other}");
            assert!(unipile.deferrable(other).is_none(), "{other}");
        }
        // Unipile cannot archive: in void only.
        assert!(unipile.deferrable("linkedin_li_chat").is_none());
        assert!(unipile.deferred_read("linkedin_li_chat").is_some());
        assert!(native.deferred_read("linkedin_li_2-abc").is_some());
        for other in ["linkedin_li_invitation_1", "linkedin_li_post_ugcPost-1"] {
            assert!(native.deferred_read(other).is_none(), "{other}");
            assert!(unipile.deferred_read(other).is_none(), "{other}");
        }
    }

    /// A read mark is made once per request, and waits for the same limits.
    #[tokio::test]
    async fn a_read_mark_shares_the_limits_of_archives() {
        let server = linkedin(200).await;
        let dir = tempfile::tempdir().unwrap();
        let cookies = cookies(&dir);
        let db = Database::open_in_memory().unwrap();
        let client = process(&server, &cookies);
        for n in 0..10 {
            let archive = change(n, ChangeKind::Archive);
            let applied = request(&db, &client, &archive, &unix).await.unwrap();
            assert_eq!(applied, Applied::Done);
        }
        let read = change(1, ChangeKind::Read);
        let applied = request(&db, &client, &read, &unix).await.unwrap();
        assert!(matches!(applied, Applied::Waiting { .. }), "{applied:?}");
        pass(&cookies, 3_601);
        let later = || unix() + 3_700;
        drain(&db, "li", &client, true, Duration::ZERO, &later)
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let last = requests.last().unwrap();
        assert!(last.url.query().unwrap().starts_with("ids=List("));
        assert!(db.remote_changes("li").unwrap().is_empty());
    }

    #[tokio::test]
    async fn unipile_marks_the_whole_chat_as_read() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/api/v1/chats/chat"))
            .and(wiremock::matchers::body_json(
                json!({"action": "setReadStatus", "value": true}),
            ))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let service = UnipileChanges {
            client: UnipileClient::with_api_base(&format!("{}/api/v1", server.uri()), "k"),
            account_id: "acc".into(),
        };
        let db = Database::open_in_memory().unwrap();
        let read = NewChange {
            external_id: "linkedin_li_chat".into(),
            ..change(1, ChangeKind::Read)
        };
        let applied = request(&db, &service, &read, &unix).await.unwrap();
        assert_eq!(applied, Applied::Done);
    }

    #[tokio::test]
    async fn without_cookies_a_change_waits() {
        let native = NativeLinkedInConnector::new("li", Path::new("/nonexistent"), 60, 15);
        let db = Database::open_in_memory().unwrap();
        let service = native.changes();
        let archive = change(1, ChangeKind::Archive);
        let applied = request(&db, service.as_ref(), &archive, &unix).await;
        assert!(matches!(
            applied.unwrap(),
            Applied::Waiting { retry_at: None, .. }
        ));
    }

    /// Reactions share the half of the limits that archives have, and the sync
    /// makes the rest.
    #[tokio::test]
    async fn reactions_past_the_limits_are_made_later() {
        let server = linkedin(200).await;
        for action in ["reactWithEmoji", "unreactWithEmoji"] {
            Mock::given(method("POST"))
                .and(path("/voyager/api/voyagerMessagingDashMessengerMessages"))
                .and(query_param("action", action))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
        }
        let dir = tempfile::tempdir().unwrap();
        let cookies = cookies(&dir);
        let db = Database::open_in_memory().unwrap();
        let react = |n: usize, kind| NewChange {
            external_id: format!("linkedin_li_2-m{n}"),
            from_inbox: false,
            reaction: Some(void_core::remote_changes::OwnReaction {
                message_id: format!("li-2-m{n}"),
                emoji: "👍".into(),
            }),
            ..change(1, kind)
        };
        let client = process(&server, &cookies);
        let start = unix();
        let mut waiting = 0;
        for n in 0..12 {
            // One conversation, with an archive in the middle.
            let new = match n {
                5 => change(1, ChangeKind::Archive),
                _ => react(n, ChangeKind::React),
            };
            let applied = request(&db, &client, &new, &|| start).await.unwrap();
            waiting += usize::from(matches!(applied, Applied::Waiting { .. }));
        }
        assert_eq!(waiting, 2);
        // Taken back before it left.
        let undone = react(11, ChangeKind::Unreact);
        let undone = request(&db, &client, &undone, &|| start).await.unwrap();
        assert_eq!(undone, Applied::Done);
        pass(&cookies, 3700);
        let client = process(&server, &cookies);
        drain(&db, "li", &client, true, Duration::ZERO, &|| start + 3700)
            .await
            .unwrap();
        assert!(db.remote_changes("li").unwrap().is_empty());

        let requests = server.received_requests().await.unwrap();
        let reactions: Vec<serde_json::Value> = requests
            .iter()
            .filter(|r| r.url.query() == Some("action=reactWithEmoji"))
            .map(|r| r.body_json().unwrap())
            .collect();
        assert_eq!(reactions.len(), 10);
        let urn = |n| format!("urn:li:msg_message:(urn:li:fsd_profile:ME,2-m{n})");
        assert_eq!(reactions[9], json!({"messageUrn": urn(10), "emoji": "👍"}));
        assert!(!requests
            .iter()
            .any(|r| r.url.query() == Some("action=unreactWithEmoji")));
        assert_eq!(moved(&server).await.len(), 1);

        let removal = react(0, ChangeKind::Unreact);
        let removed = request(&db, &client, &removal, &unix).await.unwrap();
        assert_eq!(removed, Applied::Done);
        let last = server.received_requests().await.unwrap().pop().unwrap();
        assert_eq!(last.url.query(), Some("action=unreactWithEmoji"));
    }

    fn invitation_store() -> Database {
        let db = Database::open_in_memory().unwrap();
        let mut conv = make_conversation("li-invitation-1", "li", "linkedin_li_invitation_1");
        conv.connector = "linkedin".into();
        conv.metadata = Some(json!({"source": invitations::SOURCE, "pending": true,
            "invitation_id": "1"}));
        db.upsert_conversation(&conv).unwrap();
        db.upsert_message(&Message::new(
            "linkedin",
            "li",
            "li-invitation-1",
            "li-invitation-1-message",
            "linkedin_li_invitation_1_message",
        ))
        .unwrap();
        db.set_sync_state("li", "linkedin_invitation_secret_1", "s3cret")
            .unwrap();
        db
    }

    /// As `void linkedin invitations accept` and `ignore` do.
    async fn answer(db: &Database, service: &dyn ApplyChange, answer: invitations::Answer) {
        let conv = invitations::answerable(db, None).unwrap().remove(0);
        let secret = invitations::secret(db, &conv).unwrap().unwrap();
        let change = invitations::answer_change(&conv, &secret, answer);
        let applied = request(db, service, &change, &unix).await.unwrap();
        assert!(matches!(applied, Applied::Waiting { .. }), "{applied:?}");
        invitations::end(db, conv, Some(answer)).unwrap();
    }

    /// The daemon of both transports gives the last answer.
    #[tokio::test]
    async fn the_sync_gives_the_last_answer() {
        for browser in [true, false] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path_regex("invit"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/voyager/api/me"))
                .respond_with(ResponseTemplate::new(200).set_body_json(
                    json!({"miniProfile": {"entityUrn": "urn:li:fs_miniProfile:ME"}}),
                ))
                .mount(&server)
                .await;
            // An empty inbox; the rest of the poll fails.
            let empty = json!({"messengerConversationsByCategoryQuery": {"elements": []}});
            Mock::given(query_param_contains("queryId", "messengerConversations"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": empty})))
                .mount(&server)
                .await;
            let db = Arc::new(invitation_store());
            // Offline, or logged out.
            let nowhere = NativeLinkedInConnector::new("li", Path::new("/nonexistent"), 60, 15);
            let service = nowhere.changes();
            answer(&db, service.as_ref(), invitations::Answer::Accept).await;
            // Taking it out of the inbox changes nothing.
            db.set_conversation_archived("li-invitation-1", true)
                .unwrap();
            answer(&db, service.as_ref(), invitations::Answer::Ignore).await;

            let cancel = CancellationToken::new();
            let dir = tempfile::tempdir().unwrap();
            let cookies = cookies(&dir);
            let sync = async {
                if browser {
                    let client = process(&server, &cookies);
                    let c = NativeLinkedInConnector::new("li", &cookies, 60, 15);
                    c.sync_with(&client, db.clone(), cancel.clone()).await
                } else {
                    LinkedInConnector::new("li", "k", &server.uri(), "acc", 60, 15)
                        .start_sync(db.clone(), cancel.clone())
                        .await
                }
            };
            let done = async {
                while db.remote_change("li-invitation-1").unwrap().is_some() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                cancel.cancel();
            };
            let both = async { tokio::join!(sync, done) };
            tokio::time::timeout(Duration::from_secs(20), both)
                .await
                .expect("the answer is given")
                .0
                .unwrap();
            let requests = server.received_requests().await.unwrap();
            let posts: Vec<_> = requests
                .iter()
                .filter(|r| r.method.as_str() == "POST")
                .collect();
            assert_eq!(posts.len(), 1);
            let sent = String::from_utf8_lossy(&posts[0].body).into_owned();
            assert!(sent.contains("s3cret"), "{sent}");
            let ignored = sent.contains("decline") || posts[0].url.as_str().contains("ignore");
            assert!(ignored, "{sent}");
        }
    }
}
