//! Mentions: names learnt from Slack, and what a sent text may notify.

use std::time::Duration;

use tokio_util::sync::CancellationToken;
use wiremock::matchers::{body_partial_json, method, path, query_param};
use wiremock::{Mock, MockGuard, MockServer, ResponseTemplate};

use void_core::connector::{Connector, ForwardOptions};
use void_core::db::Database;
use void_core::mentions::{slack_mentions, Mention, MentionKind};

use super::emoji::EmojiStatus;
use super::mentions::{groups_status, parse_mention_id, render_mentions, without_mentions};
use super::sync_tests::{seed_message, test_connector};
use super::{SlackConnector, GROUPS_STATUS_KEY};

async fn mount(
    server: &MockServer,
    api: &str,
    query: Option<(&str, &str)>,
    body: serde_json::Value,
    times: u64,
) -> MockGuard {
    let mut mock = Mock::given(method("GET")).and(path(api));
    if let Some((key, value)) = query {
        mock = mock.and(query_param(key, value));
    }
    mock.respond_with(ResponseTemplate::new(200).set_body_json(body))
        .expect(times)
        .mount_as_scoped(server)
        .await
}

fn user(id: &str, name: &str) -> serde_json::Value {
    serde_json::json!({"ok": true, "user": {"id": id, "name": id.to_lowercase(), "real_name": name}})
}

async fn receive(connector: &SlackConnector, db: &Database, ts: &str, text: &str) {
    let payload = serde_json::json!({
        "event": {"type": "message", "channel": "C1", "user": "UME", "text": text, "ts": ts}
    });
    connector.handle_socket_event(&payload, db).await;
}

fn mentions(db: &Database, ts: &str) -> Vec<Mention> {
    let mut msg = [db
        .get_message_exact(&format!("test-slack-C1-{ts}"))
        .unwrap()
        .unwrap()];
    db.fill_mentions(&mut msg, false).unwrap();
    msg[0].mentions.clone().unwrap()
}

fn store() -> Database {
    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700000.000100");
    db
}

/// One request per unknown id, whatever the answer.
#[tokio::test]
async fn an_unknown_id_is_asked_once_and_the_answer_is_stored() {
    let server = MockServer::start().await;
    let unknown = serde_json::json!({"ok": false, "error": "user_not_found"});
    let _g = [
        mount(
            &server,
            "/users.info",
            Some(("user", "U9")),
            user("U9", "Zed"),
            1,
        )
        .await,
        mount(&server, "/users.info", Some(("user", "U404")), unknown, 1).await,
        mount(
            &server,
            "/conversations.info",
            Some(("channel", "C9")),
            serde_json::json!({"ok": true, "channel": {"id": "C9", "name": "ops"}}),
            1,
        )
        .await,
    ];
    let db = store();
    let text = "<@U9> <@U404> <#C9> <#C8|with-a-name>";
    // The second connector stands for a restart: nothing is asked again.
    for (i, connector) in [test_connector(&server.uri()), test_connector(&server.uri())]
        .iter()
        .enumerate()
    {
        connector.users.insert(
            "UME",
            super::mapping::CachedUser {
                name: "Me".into(),
                avatar_url: None,
                handle: None,
            },
        );
        receive(connector, &db, &format!("174170000{i}.000200"), text).await;
    }
    let found = mentions(&db, "1741700001.000200");
    let names: Vec<_> = found.iter().map(|m| m.name.as_deref()).collect();
    assert_eq!(names, [Some("Zed"), None, Some("ops"), Some("with-a-name")]);
}

#[tokio::test]
async fn an_edited_message_has_new_mentions_and_a_deleted_one_none() {
    let server = MockServer::start().await;
    let connector = test_connector(&server.uri());
    let db = store();
    let ts = "1741700001.000200";
    receive(&connector, &db, ts, "<@U1>").await;
    assert_eq!(mentions(&db, ts)[0].id, "U1");
    let event = |event: serde_json::Value| serde_json::json!({ "event": event });
    let edited = event(serde_json::json!({
        "type": "message", "subtype": "message_changed", "channel": "C1",
        "message": {"type": "message", "user": "UME", "text": "<@U2>", "ts": ts,
                    "edited": {"ts": "1741700005.000000"}}
    }));
    connector.handle_socket_event(&edited, &db).await;
    let found = mentions(&db, ts);
    assert_eq!((found.len(), found[0].id.as_str()), (1, "U2"));
    let deleted = event(serde_json::json!({
        "type": "message", "subtype": "message_deleted", "channel": "C1", "deleted_ts": ts
    }));
    connector.handle_socket_event(&deleted, &db).await;
    assert_eq!(mentions(&db, ts), []);
}

/// Run the worker for a moment: long enough to read what is due.
async fn run_worker(server: &MockServer, db: &Database) {
    let connector = test_connector(&server.uri());
    connector.self_user_id.set("UME".into()).unwrap();
    let stop = CancellationToken::new();
    let worker = connector.mentions_worker(db, &stop);
    let _ = tokio::time::timeout(Duration::from_millis(500), worker).await;
}

async fn mount_directory(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/users.list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "members": [{"id": "U1", "name": "alice", "real_name": "Alice"}]
        })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn user_groups_are_read_with_their_members_once_a_day() {
    let server = MockServer::start().await;
    mount_directory(&server).await;
    let groups = serde_json::json!({"ok": true, "usergroups": [
        {"id": "S1", "name": "Backend team", "handle": "backend", "users": ["U1", "UME"]},
        {"id": "S2", "name": "Sales", "handle": "sales", "users": ["U1"]},
        {"id": "S3", "name": "Old", "handle": "old"},
    ]});
    let db = store();
    let connector = test_connector(&server.uri());
    let ts = "1741700001.000200";
    let text = "<!subteam^S1> <!subteam^S2> <!subteam^S3> <!subteam^S404|@x> <@U1>";
    receive(&connector, &db, ts, text).await;
    {
        let _once = mount(&server, "/usergroups.list", None, groups, 1).await;
        run_worker(&server, &db).await;
        run_worker(&server, &db).await;
    }
    let found = mentions(&db, ts);
    let shown: Vec<_> = found.iter().map(|m| (m.name.as_deref(), m.is_me)).collect();
    assert_eq!(
        shown,
        [
            (Some("backend"), Some(true)),
            (Some("sales"), Some(false)),
            (Some("old"), None),
            (Some("x"), None),
            // From the directory, for a message stored before void kept names.
            (Some("Alice"), None),
        ]
    );
    let asked = db.known_ids("test-slack", MentionKind::Group).unwrap();
    assert_eq!(asked.len(), 4, "S404 is not asked again");
}

#[tokio::test]
async fn without_the_scope_the_groups_keep_their_id_and_slack_is_left_alone() {
    let server = MockServer::start().await;
    mount_directory(&server).await;
    let refused = serde_json::json!({
        "ok": false, "error": "missing_scope", "needed": "usergroups:read"
    });
    let _once = mount(&server, "/usergroups.list", None, refused, 1).await;
    let db = store();
    let connector = test_connector(&server.uri());
    connector.self_user_id.set("UME".into()).unwrap();
    let stop = CancellationToken::new();
    let ts = "1741700001.000200";
    let worker = connector.mentions_worker(&db, &stop);
    let messages = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        receive(&connector, &db, ts, "<!subteam^S1>").await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        stop.cancel();
    };
    tokio::join!(worker, messages);
    assert!(groups_status(&db, "test-slack").unwrap().missing_scope());
    let found = mentions(&db, ts);
    assert_eq!((found[0].name.as_deref(), found[0].is_me), (None, None));
}

#[tokio::test]
async fn a_new_group_is_read_when_a_message_names_it() {
    let server = MockServer::start().await;
    mount_directory(&server).await;
    let groups = serde_json::json!({"ok": true, "usergroups": [
        {"id": "S1", "name": "New", "handle": "new", "users": []}
    ]});
    let _once = mount(&server, "/usergroups.list", None, groups, 1).await;
    let db = store();
    let fresh = EmojiStatus {
        checked_at: chrono::Utc::now().timestamp(),
        refreshed_at: None,
        error: None,
    };
    let fresh = serde_json::to_string(&fresh).unwrap();
    db.set_sync_state("test-slack", GROUPS_STATUS_KEY, &fresh)
        .unwrap();
    let connector = test_connector(&server.uri());
    let ts = "1741700001.000200";
    receive(&connector, &db, ts, "<!subteam^S1>").await;
    let stop = CancellationToken::new();
    let worker = connector.mentions_worker(&db, &stop);
    let _ = tokio::time::timeout(Duration::from_millis(500), worker).await;
    assert_eq!(mentions(&db, ts)[0].name.as_deref(), Some("new"));
}

#[tokio::test]
async fn members_are_listed_with_names_from_the_directory() {
    let server = MockServer::start().await;
    let page = |ids: &[&str], next: &str| {
        serde_json::json!({
            "ok": true, "members": ids, "response_metadata": {"next_cursor": next}
        })
    };
    let _g = [
        mount(
            &server,
            "/conversations.members",
            Some(("cursor", "p2")),
            page(&["UME"], ""),
            1,
        )
        .await,
        mount(
            &server,
            "/users.info",
            Some(("user", "U1")),
            user("U1", "Alice"),
            1,
        )
        .await,
        mount(
            &server,
            "/users.info",
            Some(("user", "UME")),
            user("UME", "Me"),
            1,
        )
        .await,
    ];
    Mock::given(method("GET"))
        .and(path("/conversations.members"))
        .respond_with(ResponseTemplate::new(200).set_body_json(page(&["U1"], "p2")))
        .with_priority(10)
        .mount(&server)
        .await;
    let connector = test_connector(&server.uri());
    connector.self_user_id.set("UME".into()).unwrap();
    let members = connector.members("C1").await.unwrap();
    let shown: Vec<_> = members
        .iter()
        .map(|m| {
            (
                m.id.as_str(),
                m.name.as_deref(),
                m.handle.as_deref(),
                m.is_me,
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            ("U1", Some("Alice"), Some("u1"), Some(false)),
            ("UME", Some("Me"), Some("ume"), Some(true)),
        ]
    );
}

/// A forward quotes a text that notified people once already.
#[tokio::test]
async fn a_forward_notifies_nobody_again() {
    let server = MockServer::start().await;
    let original = "<@U1> <!channel> <!subteam^S1> see <#C1|general>";
    let _g = [
        mount(
            &server,
            "/conversations.history",
            None,
            serde_json::json!({"ok": true, "messages": [
                {"type": "message", "user": "U2", "text": original, "ts": "1.1"}
            ]}),
            1,
        )
        .await,
        mount(
            &server,
            "/users.info",
            Some(("user", "U1")),
            user("U1", "Alice <!here>"),
            1,
        )
        .await,
        mount(
            &server,
            "/users.info",
            Some(("user", "U2")),
            user("U2", "Bob <!here>"),
            1,
        )
        .await,
    ];
    let expected = "_Forwarded from Bob !here:_\n\
                    > @Alice !here @channel &lt;!subteam^S1> see <#C1|general>\n";
    Mock::given(method("POST"))
        .and(path("/chat.postMessage"))
        .and(body_partial_json(serde_json::json!({"text": expected})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "ts": "2.1"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let connector = test_connector(&server.uri());
    connector
        .forward("1.1", "C1", "C2", ForwardOptions::default())
        .await
        .unwrap();
}

fn users(ids: &[&str]) -> Vec<(MentionKind, String)> {
    ids.iter().map(|id| parse_mention_id(id).unwrap()).collect()
}

#[test]
fn a_text_notifies_only_who_is_asked_for() {
    let typed = "<@U1> <@U2|bob> <!subteam^S1|@x> <!channel> <!here> <!everyone> <!group> \
                 <!subteam^S1 <https://x.com|site> <#C1> <!date^1^{date}|now> @here a < b";
    let rendered = render_mentions(typed, &[], None, &[]);
    let left: Vec<_> = slack_mentions(&rendered.text)
        .into_iter()
        .map(|m| m.kind)
        .collect();
    assert_eq!(left, [MentionKind::Channel], "{}", rendered.text);
    assert!(!rendered.text.contains("<!group"));
    for kept in [
        "<https://x.com|site>",
        "<!date^1^{date}|now>",
        "@here a < b",
    ] {
        assert!(rendered.text.contains(kept), "{}", rendered.text);
    }
    assert_eq!(rendered.neutralized[0], "<@U1>");
    assert_eq!(rendered.neutralized.len(), 8);
    assert_eq!(without_mentions(typed), rendered.text);
}

#[test]
fn mentions_go_where_they_are_asked() {
    let text = |text: &str, ids: &[&str], everyone| {
        let rendered = render_mentions(text, &users(ids), everyone, &[]);
        (rendered.text, rendered.neutralized.len())
    };
    assert_eq!(
        text("Hi @{U123} and @{S123}", &["U123", "S123"], None),
        ("Hi <@U123> and <!subteam^S123>".into(), 0)
    );
    assert_eq!(
        text("Hi", &["U123", "U123"], None),
        ("<@U123> Hi".into(), 0)
    );
    assert_eq!(text("", &["U123"], None), ("<@U123>".into(), 0));
    // The markup of the same id is fine.
    assert_eq!(text("<@U123>!", &["@U123"], None), ("<@U123>!".into(), 0));
    assert_eq!(
        text("<@U123> <@U456>", &["U123"], None),
        ("<@U123> &lt;@U456>".into(), 1)
    );
    // Without --mention, a place is text.
    assert_eq!(
        text("@{U456} @{channel}", &[], None),
        ("@{U456} @{channel}".into(), 0)
    );
    assert_eq!(
        text("@{here} up <!channel>", &[], Some("here")),
        ("<!here> up &lt;!channel>".into(), 1)
    );
    assert_eq!(
        text("up", &[], Some("channel")),
        ("<!channel> up".into(), 0)
    );
}

#[test]
fn an_edit_keeps_the_mentions_the_message_had() {
    let kept = slack_mentions("<@U1|al> <!here>");
    let rendered = render_mentions("<@U1> <!here> <@U2>", &[], None, &kept);
    assert_eq!(rendered.text, "<@U1> <!here> &lt;@U2>");
}

#[test]
fn only_slack_ids_can_be_mentioned() {
    for (given, kind, id) in [
        ("U012AB3CD", MentionKind::User, "U012AB3CD"),
        ("@W012AB3CD", MentionKind::User, "W012AB3CD"),
        ("<@U012AB3CD|al>", MentionKind::User, "U012AB3CD"),
        ("S045EF", MentionKind::Group, "S045EF"),
        ("<!subteam^S045EF>", MentionKind::Group, "S045EF"),
    ] {
        assert_eq!(parse_mention_id(given).unwrap(), (kind, id.to_string()));
    }
    for given in [
        "alice",
        "channel",
        "<!channel>",
        "C012AB3CD",
        "",
        "U1>x",
        "<!here",
    ] {
        assert!(parse_mention_id(given).is_err(), "{given}");
    }
}
