//! CAL-09 option 1: push notifications through `events.watch`.

use std::sync::Arc;
use std::time::Duration;

use void_core::connector::Connector;
use void_core::db::Database;
use wiremock::matchers::{body_partial_json, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::push::{PushConfig, StoredChannel};
use super::types::CalendarConnector;
use crate::api::CalendarApiClient;

const URL: &str = "https://void.example.com/calendar-push";

fn push_cfg(listen: std::net::SocketAddr) -> PushConfig {
    PushConfig {
        url: URL.into(),
        listen,
    }
}

fn conn(server: &MockServer, cals: &[&str], push: Option<PushConfig>) -> CalendarConnector {
    CalendarConnector::new(
        "cal",
        None,
        cals.iter().map(|s| s.to_string()).collect(),
        std::path::Path::new("/nonexistent-void-calendar-test-store"),
        3600,
    )
    .with_push(push)
    .with_api_base_url(&server.uri())
}

fn free_addr() -> std::net::SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap()
}

fn in_days_ms(days: i64) -> i64 {
    (chrono::Utc::now() + chrono::Duration::days(days)).timestamp_millis()
}

fn watch_ok(resource: &str, expiration: i64) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "kind": "api#channel",
        "resourceId": resource,
        "expiration": expiration.to_string(),
    }))
}

async fn mount_watch(server: &MockServer, cal: &str, resource: &str, times: u64) {
    Mock::given(method("POST"))
        .and(path(format!("/calendar/v3/calendars/{cal}/events/watch")))
        .and(body_partial_json(
            serde_json::json!({"type": "web_hook", "address": URL}),
        ))
        .respond_with(watch_ok(resource, in_days_ms(7)))
        .expect(times)
        .mount(server)
        .await;
}

fn stored(c: &CalendarConnector, db: &Database, cal: &str) -> StoredChannel {
    c.stored_channel(db, cal).expect("stored channel")
}

#[tokio::test]
async fn watch_and_stop_calls() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/calendar/v3/calendars/a%40b.c/events/watch"))
        .and(body_partial_json(serde_json::json!({
            "id": "chan", "token": "secret", "type": "web_hook", "address": URL
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "chan", "resourceId": "res", "expiration": "1900000000000"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/calendar/v3/channels/stop"))
        .and(body_partial_json(
            serde_json::json!({"id": "chan", "resourceId": "res"}),
        ))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/calendar/v3/channels/stop"))
        .and(body_partial_json(serde_json::json!({"id": "gone"})))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let api = CalendarApiClient::with_base_url("t", &server.uri());

    let ch = api
        .watch_events("a@b.c", "chan", "secret", URL)
        .await
        .unwrap();
    assert_eq!(ch.resource_id.as_deref(), Some("res"));
    assert_eq!(ch.expiration, Some(1_900_000_000_000));
    api.stop_channel("chan", "res").await.unwrap();
    // An expired channel is already stopped.
    api.stop_channel("gone", "res").await.unwrap();
}

#[tokio::test]
async fn channels_are_opened_per_calendar_with_random_secrets() {
    let server = MockServer::start().await;
    mount_watch(&server, "primary", "r1", 1).await;
    mount_watch(&server, "work", "r2", 1).await;
    let db = Database::open_in_memory().unwrap();
    let c = conn(&server, &["primary", "work"], None);
    let cfg = push_cfg(free_addr());

    c.ensure_channels(&db, &cfg).await;

    let (a, b) = (stored(&c, &db, "primary"), stored(&c, &db, "work"));
    assert_ne!(a.id, b.id);
    assert_ne!(a.token, b.token);
    assert!(a.token.len() >= 32);
    assert_eq!(a.resource_id, "r1");
    assert_eq!(a.address, URL);
    assert!(a.expiration > in_days_ms(6));
    assert!(!a.verified);
    assert_eq!(c.push_channels.lock().unwrap().len(), 2);

    // Nothing is due: a second check makes no call (expect(1) above).
    c.ensure_channels(&db, &cfg).await;
}

#[tokio::test]
async fn channel_is_renewed_before_expiry_and_old_one_stopped() {
    let server = MockServer::start().await;
    mount_watch(&server, "primary", "r-new", 1).await;
    Mock::given(method("POST"))
        .and(path("/calendar/v3/channels/stop"))
        .and(body_partial_json(
            serde_json::json!({"id": "old", "resourceId": "r-old"}),
        ))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    let db = Database::open_in_memory().unwrap();
    let old = StoredChannel {
        id: "old".into(),
        token: "old-token".into(),
        resource_id: "r-old".into(),
        // Within the renewal margin.
        expiration: (chrono::Utc::now() + chrono::Duration::hours(1)).timestamp_millis(),
        address: URL.into(),
        verified: true,
    };
    db.set_sync_state(
        "cal",
        "push_channel:primary",
        &serde_json::to_string(&old).unwrap(),
    )
    .unwrap();
    let c = conn(&server, &["primary"], None);

    c.ensure_channels(&db, &push_cfg(free_addr())).await;

    let new = stored(&c, &db, "primary");
    assert_ne!(new.id, "old");
    assert_eq!(new.resource_id, "r-new");
    let registry = c.push_channels.lock().unwrap();
    assert!(registry.contains_key(&new.id));
    assert!(
        !registry.contains_key("old"),
        "a stopped channel is refused"
    );
}

#[tokio::test]
async fn channel_for_an_old_url_is_replaced() {
    let server = MockServer::start().await;
    mount_watch(&server, "primary", "r-new", 1).await;
    Mock::given(method("POST"))
        .and(path("/calendar/v3/channels/stop"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    let db = Database::open_in_memory().unwrap();
    let old = StoredChannel {
        id: "old".into(),
        token: "t".into(),
        resource_id: "r-old".into(),
        expiration: in_days_ms(5),
        address: "https://old.example.com/hook".into(),
        verified: true,
    };
    db.set_sync_state(
        "cal",
        "push_channel:primary",
        &serde_json::to_string(&old).unwrap(),
    )
    .unwrap();
    let c = conn(&server, &["primary"], None);
    c.ensure_channels(&db, &push_cfg(free_addr())).await;
    assert_eq!(stored(&c, &db, "primary").address, URL);
}

#[tokio::test]
async fn push_off_stops_channels_left_by_a_previous_run() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/calendar/v3/channels/stop"))
        .and(body_partial_json(serde_json::json!({"id": "left"})))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    let db = Database::open_in_memory().unwrap();
    let left = StoredChannel {
        id: "left".into(),
        token: "t".into(),
        resource_id: "r".into(),
        expiration: in_days_ms(5),
        address: URL.into(),
        verified: false,
    };
    db.set_sync_state(
        "cal",
        "push_channel:primary",
        &serde_json::to_string(&left).unwrap(),
    )
    .unwrap();
    let c = conn(&server, &["primary"], None);
    c.stop_stored_channels(&db).await;
    assert!(c.stored_channel(&db, "primary").is_none());

    // Nothing stored: no call at all.
    c.stop_stored_channels(&db).await;
}

#[test]
fn poll_slows_down_only_while_push_is_healthy() {
    let c = CalendarConnector::new("cal", None, vec![], std::path::Path::new("/x"), 60);
    assert_eq!(c.poll_period(false), Duration::from_secs(60));
    assert_eq!(c.poll_period(true), Duration::from_secs(15 * 60));
    let slow = CalendarConnector::new("cal", None, vec![], std::path::Path::new("/x"), 7200);
    assert_eq!(slow.poll_period(true), Duration::from_secs(7200));

    let db = Database::open_in_memory().unwrap();
    assert!(!c.push_healthy(&db), "no channel yet");
}

async fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
    for _ in 0..200 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

/// Start the daemon loop with push on, after the first poll has run.
async fn start_with_push(
    server: &MockServer,
) -> (
    Arc<CalendarConnector>,
    Arc<Database>,
    std::net::SocketAddr,
    tokio_util::sync::CancellationToken,
) {
    mount_watch(server, "primary", "res", 1).await;
    Mock::given(method("GET"))
        .and(path("/calendar/v3/calendars/primary/events"))
        .and(query_param("syncToken", "tok"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"items": [], "nextSyncToken": "tok2"})),
        )
        .expect(1)
        .mount(server)
        .await;
    let db = Arc::new(Database::open_in_memory().unwrap());
    db.set_sync_state("cal", "sync_token:primary", "tok")
        .unwrap();
    let far = (chrono::Utc::now() + chrono::Duration::days(85)).timestamp();
    db.set_sync_state("cal", "window_end:primary", &far.to_string())
        .unwrap();
    let addr = free_addr();
    let c = Arc::new(conn(server, &["primary"], Some(push_cfg(addr))));
    let cancel = tokio_util::sync::CancellationToken::new();
    {
        let (c, db, cancel) = (c.clone(), db.clone(), cancel.clone());
        tokio::spawn(async move { c.start_sync(db, cancel).await });
    }
    wait_for("first poll", || {
        db.get_sync_state("cal", "sync_token:primary").unwrap() == Some("tok2".into())
    })
    .await;
    (c, db, addr, cancel)
}

async fn notify(
    addr: std::net::SocketAddr,
    channel: &str,
    token: &str,
    state: &str,
) -> reqwest::StatusCode {
    reqwest::Client::new()
        .post(format!("http://{addr}/calendar-push"))
        .header("X-Goog-Channel-ID", channel)
        .header("X-Goog-Channel-Token", token)
        .header("X-Goog-Resource-State", state)
        .header("X-Goog-Resource-ID", "res")
        .send()
        .await
        .unwrap()
        .status()
}

fn requests_with_token(received: &[wiremock::Request], token: &str) -> usize {
    received
        .iter()
        .filter(|r| {
            r.url
                .query_pairs()
                .any(|(k, v)| k == "syncToken" && v == token)
        })
        .count()
}

#[tokio::test]
async fn notification_with_the_right_token_triggers_a_sync() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/calendar/v3/calendars/primary/events"))
        .and(query_param("syncToken", "tok2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": [{
                "id": "ev1", "summary": "Pushed", "status": "confirmed",
                "start": {"dateTime": "2026-12-24T09:00:00Z"},
                "end": {"dateTime": "2026-12-24T10:00:00Z"}
            }],
            "nextSyncToken": "tok3"})))
        .expect(1)
        .mount(&server)
        .await;
    let (c, db, addr, cancel) = start_with_push(&server).await;
    let ch = stored(&c, &db, "primary");

    // The opening `sync` message proves reachability but syncs nothing.
    assert_eq!(
        notify(addr, &ch.id, &ch.token, "sync").await,
        reqwest::StatusCode::OK
    );
    wait_for("verified channel", || stored(&c, &db, "primary").verified).await;
    assert!(c.push_healthy(&db));

    // A burst of change notifications is folded into one sync (expect(1)).
    for _ in 0..3 {
        assert_eq!(
            notify(addr, &ch.id, &ch.token, "exists").await,
            reqwest::StatusCode::OK
        );
    }
    wait_for("pushed event", || {
        db.list_events(None, None, None, None, 10)
            .unwrap()
            .iter()
            .any(|e| e.title == "Pushed")
    })
    .await;
    tokio::time::sleep(super::push::DEBOUNCE + Duration::from_millis(500)).await;
    assert_eq!(
        requests_with_token(&server.received_requests().await.unwrap(), "tok2"),
        1
    );
    cancel.cancel();
}

#[tokio::test]
async fn notification_with_a_bad_token_is_refused_and_syncs_nothing() {
    let server = MockServer::start().await;
    let (c, db, addr, cancel) = start_with_push(&server).await;
    let ch = stored(&c, &db, "primary");

    assert_eq!(
        notify(addr, &ch.id, "wrong-token", "exists").await,
        reqwest::StatusCode::FORBIDDEN
    );
    assert_eq!(
        notify(addr, "unknown-channel", &ch.token, "exists").await,
        reqwest::StatusCode::FORBIDDEN
    );
    let missing = reqwest::Client::new()
        .post(format!("http://{addr}/"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), reqwest::StatusCode::FORBIDDEN);
    let get = reqwest::Client::new()
        .get(format!("http://{addr}/"))
        .header("X-Goog-Channel-ID", &ch.id)
        .header("X-Goog-Channel-Token", &ch.token)
        .send()
        .await
        .unwrap();
    assert_eq!(get.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED);

    tokio::time::sleep(super::push::DEBOUNCE + Duration::from_millis(500)).await;
    assert_eq!(
        requests_with_token(&server.received_requests().await.unwrap(), "tok2"),
        0,
        "a refused notification triggers no sync"
    );
    assert!(!stored(&c, &db, "primary").verified);
    cancel.cancel();
}

// G2 follow-up: `void doctor` summarises the stored channels.
#[test]
fn channel_summary_counts_verified_expiring_and_expired() {
    use super::push::push_channels_summary;
    let db = Database::open_in_memory().unwrap();
    let now = in_days_ms(0);
    let put = |cal: &str, expiration: i64, verified: bool| {
        let channel = StoredChannel {
            id: format!("id-{cal}"),
            token: "t".into(),
            resource_id: "r".into(),
            expiration,
            address: "https://void.example.com/cal".into(),
            verified,
        };
        db.set_sync_state(
            "cal",
            &format!("push_channel:{cal}"),
            &serde_json::to_string(&channel).unwrap(),
        )
        .unwrap();
    };
    assert_eq!(push_channels_summary(&db, "cal", now).unwrap().total, 0);
    put("a", in_days_ms(5), true);
    put("b", now + 3600 * 1000, false); // due for renewal
    put("c", now - 1000, true); // expired
    db.set_sync_state("cal", "push_channel:d", "").unwrap(); // stopped
    put_other(&db);
    let s = push_channels_summary(&db, "cal", now).unwrap();
    assert_eq!(
        (s.total, s.verified, s.expiring, s.expired),
        (3, 2, 1, 1),
        "{s:?}"
    );
    assert_eq!(s.next_expiry_ms, Some(now + 3600 * 1000));
}

fn put_other(db: &Database) {
    db.set_sync_state(
        "other",
        "push_channel:a",
        r#"{"id":"x","token":"t","resource_id":"r","expiration":1,"address":"a"}"#,
    )
    .unwrap();
}
