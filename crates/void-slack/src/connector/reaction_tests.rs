//! Reactions: sent, received live, and re-read from the history.

use wiremock::matchers::{body_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use void_core::connector::Connector;
use void_core::db::Database;
use void_core::reactions::{ReactionChange, ReactionRequest};

use super::sync_tests::{channel_json, mount_users_and_channels, seed_message, test_connector};

const TS: &str = "1741700000.000100";
const ID: &str = "test-slack-C1-1741700000.000100";

fn request(emoji: Option<&str>, remove: bool) -> ReactionRequest {
    ReactionRequest {
        external_id: format!("C1:{TS}"),
        conversation_external_id: "C1".into(),
        sender: "U1".into(),
        is_from_me: false,
        emoji: emoji.map(Into::into),
        remove,
    }
}

async fn slack(api_method: &str, name: &str, answer: serde_json::Value) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/{api_method}")))
        .and(body_json(
            serde_json::json!({"channel": "C1", "timestamp": TS, "name": name}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(answer))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/auth.test"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "user_id": "UME"})),
        )
        .mount(&server)
        .await;
    server
}

fn mine(name: &str, added: bool, changed: bool) -> ReactionChange {
    ReactionChange::Named {
        name: name.into(),
        user: "UME".into(),
        is_from_me: Some(true),
        added,
        changed,
    }
}

#[tokio::test]
async fn react_adds_and_removes_by_name() {
    let ok = serde_json::json!({"ok": true});
    let server = slack("reactions.add", "+1", ok.clone()).await;
    let change = test_connector(&server.uri())
        .react(&request(Some("👍"), false))
        .await
        .unwrap();
    assert_eq!(change, Some(mine("+1", true, true)));

    let server = slack("reactions.remove", "party_parrot", ok).await;
    let change = test_connector(&server.uri())
        .react(&request(Some(":party_parrot:"), true))
        .await
        .unwrap();
    assert_eq!(change, Some(mine("party_parrot", false, true)));
}

#[tokio::test]
async fn nothing_to_change_is_a_success() {
    let answer = serde_json::json!({"ok": false, "error": "already_reacted"});
    let server = slack("reactions.add", "eyes", answer).await;
    let change = test_connector(&server.uri())
        .react(&request(Some("eyes"), false))
        .await
        .unwrap();
    assert_eq!(change, Some(mine("eyes", true, false)));

    let answer = serde_json::json!({"ok": false, "error": "no_reaction"});
    let server = slack("reactions.remove", "eyes", answer).await;
    let change = test_connector(&server.uri())
        .react(&request(Some("eyes"), true))
        .await
        .unwrap();
    assert_eq!(change, Some(mine("eyes", false, false)));
}

#[tokio::test]
async fn refused_reactions_are_errors() {
    let answer = serde_json::json!({"ok": false, "error": "invalid_name"});
    let server = slack("reactions.add", "nope", answer).await;
    let err = test_connector(&server.uri())
        .react(&request(Some("nope"), false))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("invalid_name"), "{err}");

    let offline = test_connector("http://127.0.0.1:9");
    let err = offline.react(&request(None, true)).await.unwrap_err();
    assert!(err.to_string().contains("--emoji"), "{err}");
}

fn reactions(db: &Database) -> serde_json::Value {
    db.get_message(ID)
        .unwrap()
        .unwrap()
        .metadata
        .unwrap_or_default()["reactions"]
        .clone()
}

fn event(kind: &str, user: &str, name: &str) -> serde_json::Value {
    serde_json::json!({"event": {"type": kind, "user": user, "reaction": name,
        "item": {"type": "message", "channel": "C1", "ts": TS}, "event_ts": "1741700009.000100"}})
}

#[tokio::test]
async fn live_reactions_are_stored_and_the_echo_of_ours_is_not_counted_twice() {
    let connector = test_connector("http://127.0.0.1:9");
    connector.self_user_id.set("UME".into()).unwrap();
    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", TS);

    db.apply_reaction_change(ID, &mine("eyes", true, true))
        .unwrap();
    for user in ["UME", "U2"] {
        let added = event("reaction_added", user, "eyes");
        connector.handle_socket_event(&added, &db).await;
    }
    assert_eq!(
        reactions(&db),
        serde_json::json!([{"name": "eyes", "count": 2, "users": ["UME", "U2"], "is_from_me": true}])
    );

    // An edit does not list the reactions: they stay.
    let edit = serde_json::json!({"event": {"type": "message", "subtype": "message_changed",
        "channel": "C1", "message": {"type": "message", "ts": TS, "user": "", "text": "edited"}}});
    connector.handle_socket_event(&edit, &db).await;
    let edited = db.get_message(ID).unwrap().unwrap();
    assert_eq!(edited.body.as_deref(), Some("edited"));
    assert_eq!(reactions(&db)[0]["count"], 2);

    let removed = event("reaction_removed", "UME", "eyes");
    connector.handle_socket_event(&removed, &db).await;
    assert_eq!(
        reactions(&db),
        serde_json::json!([{"name": "eyes", "count": 1, "users": ["U2"], "is_from_me": false}])
    );

    // A file, or a message void does not have.
    for item in [
        serde_json::json!({"type": "file", "file": "F1"}),
        serde_json::json!({"type": "message", "channel": "C9", "ts": TS}),
    ] {
        let mut other = event("reaction_added", "U2", "eyes");
        other["event"]["item"] = item;
        connector.handle_socket_event(&other, &db).await;
    }
    assert_eq!(reactions(&db)[0]["count"], 1);
}

async fn history_with(reactions: serde_json::Value) -> MockServer {
    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![channel_json("C1", "one")]).await;
    let mut message = serde_json::json!({"ts": TS, "user": "U1", "text": "seed"});
    if !reactions.is_null() {
        message["reactions"] = reactions;
    }
    Mock::given(path("/conversations.history"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "messages": [message]})),
        )
        .mount(&server)
        .await;
    server
}

async fn resync(db: &Database, reactions: serde_json::Value) {
    let server = history_with(reactions).await;
    let connector = test_connector(&server.uri());
    connector.self_user_id.set("UME".into()).unwrap();
    connector.catch_up(db).await.unwrap();
}

#[tokio::test]
async fn history_tells_the_users_own_reactions() {
    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", TS);
    let listed = serde_json::json!([
        {"name": "eyes", "count": 2, "users": ["U2", "UME"]},
        {"name": "tada", "count": 1, "users": ["U2"]},
        {"name": "fire", "count": 60, "users": ["U2"]},
    ]);
    resync(&db, listed).await;
    let stored = reactions(&db);
    assert_eq!(
        stored[0],
        serde_json::json!({"name": "eyes", "count": 2, "users": ["U2", "UME"], "is_from_me": true})
    );
    assert_eq!(stored[1]["is_from_me"], false);
    assert!(stored[2].get("is_from_me").is_none(), "the list is cut");

    resync(&db, serde_json::Value::Null).await;
    assert!(reactions(&db).is_null(), "removed while void was offline");
}

#[tokio::test]
async fn a_history_page_read_before_a_reaction_does_not_undo_it() {
    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", TS);
    // Later than any page this test reads.
    db.apply_reaction_change(ID, &mine("eyes", true, true))
        .unwrap();
    db.edit_message_metadata(ID, |m| {
        m["reactions_updated_at"] = serde_json::json!(i64::MAX);
    })
    .unwrap();
    resync(&db, serde_json::Value::Null).await;
    assert_eq!(reactions(&db)[0]["is_from_me"], true);
}
