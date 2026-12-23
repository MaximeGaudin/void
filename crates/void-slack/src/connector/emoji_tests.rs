//! Custom emoji: reading, storing, aliases.

use std::collections::BTreeMap;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use void_core::db::Database;

use super::emoji::{
    custom_emoji, emoji_status, resolve_emoji, EmojiStatus, ResolvedEmoji, EMOJI_STATUS_KEY,
};
use super::sync_tests::test_connector;

const URL: &str = "https://emoji.slack-edge.com/T1/party-blob/1.gif";

fn list(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    let owned = |(k, v): &(&str, &str)| (k.to_string(), v.to_string());
    entries.iter().map(owned).collect()
}

async fn mount(server: &MockServer, body: serde_json::Value, times: u64) -> wiremock::MockGuard {
    Mock::given(method("GET"))
        .and(path("/emoji.list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .expect(times)
        .mount_as_scoped(server)
        .await
}

fn set_status(db: &Database, checked_ago: i64, error: Option<&str>) {
    let status = EmojiStatus {
        checked_at: chrono::Utc::now().timestamp() - checked_ago,
        refreshed_at: None,
        error: error.map(str::to_string),
    };
    let status = serde_json::to_string(&status).unwrap();
    db.set_sync_state("test-slack", EMOJI_STATUS_KEY, &status)
        .unwrap();
}

/// Run the worker for a moment: long enough to read what is due.
async fn run_worker(server: &MockServer, db: &Database) {
    let connector = test_connector(&server.uri());
    let stop = CancellationToken::new();
    let worker = connector.emoji_worker(db, &stop);
    let _ = tokio::time::timeout(Duration::from_millis(500), worker).await;
}

#[test]
fn aliases_end_at_an_image_a_character_or_nothing() {
    let list = list(&[
        ("party-blob", URL),
        ("pb", "alias:party-blob"),
        ("pb2", "alias:pb"),
        ("ok-hand", "alias:thumbsup"),
        ("tone", "alias:+1::skin-tone-4"),
        ("lost", "alias:deleted-one"),
        ("a", "alias:b"),
        ("b", "alias:a"),
        ("self", "alias:self"),
    ]);
    let resolve = |name: &str| resolve_emoji(&list, &list[name]);
    let expected = |url: Option<&str>, character: Option<&str>, alias_for: Option<&str>| {
        let own = |v: Option<&str>| v.map(str::to_string);
        ResolvedEmoji {
            url: own(url),
            character: own(character),
            alias_for: own(alias_for),
        }
    };
    assert_eq!(resolve("party-blob"), expected(Some(URL), None, None));
    for alias in ["pb", "pb2"] {
        assert_eq!(
            resolve(alias),
            expected(Some(URL), None, Some("party-blob"))
        );
    }
    assert_eq!(
        resolve("ok-hand"),
        expected(None, Some("👍"), Some("thumbsup"))
    );
    assert_eq!(
        resolve("tone"),
        expected(None, Some("👍🏽"), Some("+1::skin-tone-4"))
    );
    assert_eq!(resolve("lost"), expected(None, None, Some("deleted-one")));
    assert_eq!(resolve("a"), expected(None, None, Some("b")));
    assert_eq!(resolve("self"), expected(None, None, Some("self")));
}

#[tokio::test]
async fn the_list_is_read_when_a_day_old_and_not_before() {
    let server = MockServer::start().await;
    let db = Database::open_in_memory().unwrap();
    let body = serde_json::json!({"ok": true, "emoji": {"party-blob": URL}});

    let first = mount(&server, body, 1).await;
    run_worker(&server, &db).await;
    drop(first);
    let expected = vec![("test-slack".to_string(), list(&[("party-blob", URL)]))];
    assert_eq!(custom_emoji(&db, None).unwrap(), expected);
    assert_eq!(custom_emoji(&db, Some("slack")).unwrap(), expected);
    assert!(custom_emoji(&db, Some("other")).unwrap().is_empty());
    let status = emoji_status(&db, "test-slack").unwrap();
    assert_eq!(status.refreshed_at, Some(status.checked_at));

    // A restart soon after asks nothing.
    let fresh = mount(&server, serde_json::json!({"ok": true, "emoji": {}}), 0).await;
    set_status(&db, 23 * 3600, None);
    run_worker(&server, &db).await;
    drop(fresh);

    let old = mount(&server, serde_json::json!({"ok": true, "emoji": {}}), 1).await;
    set_status(&db, 25 * 3600, None);
    run_worker(&server, &db).await;
    drop(old);
    assert!(custom_emoji(&db, None).unwrap()[0].1.is_empty());
}

#[tokio::test]
async fn a_missing_scope_keeps_the_list_and_is_tried_again_at_the_next_start() {
    let server = MockServer::start().await;
    let db = Database::open_in_memory().unwrap();
    let ok = serde_json::json!({"ok": true, "emoji": {"party-blob": URL}});
    let refused =
        serde_json::json!({"ok": false, "error": "missing_scope", "needed": "emoji:read"});

    let guard = mount(&server, ok.clone(), 1).await;
    test_connector(&server.uri()).refresh_emoji(&db).await;
    drop(guard);
    let read_at = emoji_status(&db, "test-slack").unwrap().refreshed_at;

    let guard = mount(&server, refused, 1).await;
    test_connector(&server.uri()).refresh_emoji(&db).await;
    drop(guard);
    let status = emoji_status(&db, "test-slack").unwrap();
    assert!(status.missing_scope());
    assert_eq!(status.refreshed_at, read_at);
    assert_eq!(custom_emoji(&db, None).unwrap()[0].1.len(), 1);

    let guard = mount(&server, ok, 1).await;
    run_worker(&server, &db).await;
    drop(guard);
    assert_eq!(emoji_status(&db, "test-slack").unwrap().error, None);
}

#[tokio::test]
async fn an_event_has_the_list_read_again() {
    let server = MockServer::start().await;
    let db = Database::open_in_memory().unwrap();
    set_status(&db, 0, None);
    let body = serde_json::json!({"ok": true, "emoji": {"new": URL}});
    let _guard = mount(&server, body, 1).await;

    let connector = test_connector(&server.uri());
    for name in ["new", "new2"] {
        let payload = serde_json::json!({
            "event": {"type": "emoji_changed", "subtype": "add", "name": name, "value": URL}
        });
        connector.handle_socket_event(&payload, &db).await;
    }
    let stop = CancellationToken::new();
    let worker = connector.emoji_worker(&db, &stop);
    let wait = async {
        while custom_emoji(&db, None).unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        stop.cancel();
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(worker, wait)
    })
    .await
    .unwrap();
    assert!(custom_emoji(&db, None).unwrap()[0].1.contains_key("new"));
}
