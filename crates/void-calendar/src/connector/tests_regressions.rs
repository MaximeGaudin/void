//! Regression tests for defects found by the December 2026 audit
//! (`audit/connectors-google.md`). They drive the real `CalendarConnector`
//! against a wiremock server through its test-only base-URL hook.

use void_core::connector::Connector;
use void_core::db::Database;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::types::{CalendarConnector, CreateEventParams};

const EVENTS: &str = "/calendar/v3/calendars/primary/events";

fn conn(server: &MockServer, cals: &[&str]) -> CalendarConnector {
    CalendarConnector::new(
        "cal",
        None,
        cals.iter().map(|s| s.to_string()).collect(),
        std::path::Path::new("/nonexistent-void-calendar-test-store"),
        60,
    )
    .with_api_base_url(&server.uri())
}

fn google_error(code: u16, message: &str) -> ResponseTemplate {
    ResponseTemplate::new(code).set_body_json(serde_json::json!({
        "error": {"code": code, "message": message, "errors": [{"reason": "forbidden"}]}
    }))
}

fn all_events(db: &Database) -> Vec<void_core::models::CalendarEvent> {
    db.list_events(None, None, None, None, 1000).unwrap()
}

// CAL-04: a rejected insert is an error and stores nothing.
#[tokio::test]
async fn create_event_rejected_by_google_is_an_error_and_stores_nothing() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(EVENTS))
        .respond_with(google_error(403, "denied"))
        .mount(&server)
        .await;
    let db = Database::open_in_memory().unwrap();
    let c = conn(&server, &["primary"]);
    let params = CreateEventParams {
        title: "Dentist",
        description: None,
        start: "2026-12-23T09:00:00Z",
        end: "2026-12-23T09:30:00Z",
        meet: false,
        attendees: None,
        visibility: None,
        transparency: None,
    };
    let err = c.create_event(&params, &db).await.expect_err("403");
    assert!(err.to_string().contains("denied"), "{err}");
    assert!(all_events(&db).is_empty());

    // A 2xx without an id is not a created event either.
    server.reset().await;
    Mock::given(method("POST"))
        .and(path(EVENTS))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&server)
        .await;
    assert!(c.create_event(&params, &db).await.is_err());
    assert!(all_events(&db).is_empty());
}

// CAL-04: the health check fails on a 401.
#[tokio::test]
async fn health_check_fails_on_401() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/calendar/v3/users/me/calendarList"))
        .respond_with(google_error(401, "Invalid Credentials"))
        .mount(&server)
        .await;
    let c = conn(&server, &["primary"]);
    let health = c.health_check().await.unwrap();
    assert!(!health.ok);
    assert!(
        health.message.contains("Invalid Credentials"),
        "{}",
        health.message
    );
}

fn timed_event(id: &str, title: &str, day: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id, "summary": title,
        "start": {"dateTime": format!("{day}T10:00:00Z")},
        "end": {"dateTime": format!("{day}T11:00:00Z")}
    })
}

fn stored_titles(db: &Database) -> Vec<String> {
    let mut titles: Vec<String> = all_events(db).into_iter().map(|e| e.title).collect();
    titles.sort();
    titles
}

// CAL-01: a 410 on the sync token rebuilds the calendar and replaces the token.
#[tokio::test]
async fn expired_sync_token_resyncs_the_calendar() {
    use wiremock::matchers::{query_param, query_param_is_missing};
    let server = MockServer::start().await;
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .and(query_param("syncToken", "stale"))
        .respond_with(google_error(410, "Sync token is no longer valid"))
        .mount(&server)
        .await;
    // Windowed backfill (singleEvents=true).
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .and(query_param("singleEvents", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": [timed_event("ev1", "Resynced", &today)]
        })))
        .mount(&server)
        .await;
    // Token bootstrap (no filters).
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .and(query_param_is_missing("singleEvents"))
        .and(query_param_is_missing("syncToken"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": [], "nextSyncToken": "fresh"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .and(query_param("syncToken", "fresh"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": [], "nextSyncToken": "fresh"
        })))
        .mount(&server)
        .await;

    let db = Database::open_in_memory().unwrap();
    db.set_sync_state("cal", "sync_token:primary", "stale")
        .unwrap();
    // An event deleted remotely while the token was dead must not survive.
    let ghost: crate::api::GoogleCalendarEvent =
        serde_json::from_value(timed_event("ghost", "Deleted remotely", &today)).unwrap();
    db.upsert_event(&super::mapping::map_event(&ghost, "cal", "primary").unwrap())
        .unwrap();

    let c = conn(&server, &["primary"]);
    c.incremental_sync(&db).await.unwrap();
    assert_eq!(
        db.get_sync_state("cal", "sync_token:primary")
            .unwrap()
            .as_deref(),
        Some("fresh")
    );
    assert_eq!(stored_titles(&db), ["Resynced"]);

    // The next poll uses the fresh token: no more 410.
    c.incremental_sync(&db).await.unwrap();
    let stale = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.query().unwrap_or("").contains("syncToken=stale"))
        .count();
    assert_eq!(stale, 1);
}

// CAL-01: an error whose URL happens to contain "410" is not a 410.
#[tokio::test]
async fn server_error_with_410_in_the_url_is_an_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&server)
        .await;
    let db = Database::open_in_memory().unwrap();
    db.set_sync_state("cal", "sync_token:primary", "CPj410abc")
        .unwrap();
    let c = conn(&server, &["primary"]);
    assert!(c.incremental_sync(&db).await.is_err());
}

fn windowed_requests(reqs: &[wiremock::Request]) -> usize {
    reqs.iter()
        .filter(|r| r.url.query().unwrap_or("").contains("timeMin"))
        .count()
}

// CAL-02: an old window is extended, and its instances are stored.
#[tokio::test]
async fn window_is_rolled_forward_when_it_runs_out() {
    use wiremock::matchers::query_param;
    let server = MockServer::start().await;
    let in_70_days = (chrono::Utc::now() + chrono::Duration::days(70))
        .format("%Y-%m-%d")
        .to_string();
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .and(query_param("syncToken", "tok"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": [], "nextSyncToken": "tok"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .and(query_param("singleEvents", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": [timed_event("weekly_20270301T100000Z", "Team sync", &in_70_days)]
        })))
        .mount(&server)
        .await;

    let db = Database::open_in_memory().unwrap();
    db.set_sync_state("cal", "sync_token:primary", "tok")
        .unwrap();
    let ten_days = (chrono::Utc::now() + chrono::Duration::days(10)).timestamp();
    db.set_sync_state("cal", "window_end:primary", &ten_days.to_string())
        .unwrap();

    let c = conn(&server, &["primary"]);
    c.initial_sync(&db).await.unwrap(); // restart with a token
    c.incremental_sync(&db).await.unwrap();
    assert_eq!(stored_titles(&db), ["Team sync"]);
    let end: i64 = db
        .get_sync_state("cal", "window_end:primary")
        .unwrap()
        .unwrap()
        .parse()
        .unwrap();
    assert!(end > (chrono::Utc::now() + chrono::Duration::days(80)).timestamp());

    // Window now far ahead: the next poll makes no windowed request.
    let before = windowed_requests(&server.received_requests().await.unwrap());
    c.incremental_sync(&db).await.unwrap();
    let after = windowed_requests(&server.received_requests().await.unwrap());
    assert_eq!(before, 1);
    assert_eq!(after, 1);
}

fn store_instance(db: &Database, id: &str, title: &str, day: &str) {
    let ev: crate::api::GoogleCalendarEvent =
        serde_json::from_value(timed_event(id, title, day)).unwrap();
    db.upsert_event(&super::mapping::map_event(&ev, "cal", "primary").unwrap())
        .unwrap();
}

fn stored_ids(db: &Database) -> Vec<String> {
    let mut ids: Vec<String> = all_events(db).into_iter().map(|e| e.external_id).collect();
    ids.sort();
    ids
}

// CAL-03: a series edit arriving as a master replaces its stored occurrences,
// and a cancelled master removes them.
#[tokio::test]
async fn recurring_master_replaces_and_deletes_its_occurrences() {
    use wiremock::matchers::query_param;
    let server = MockServer::start().await;
    let db = Database::open_in_memory().unwrap();
    store_instance(&db, "abc_20261221T090000Z", "Weekly sync", "2026-12-21");
    store_instance(&db, "abc_20261228T090000Z", "Weekly sync", "2026-12-28");
    store_instance(&db, "other", "Unrelated", "2026-12-22");
    db.set_sync_state("cal", "sync_token:primary", "tok")
        .unwrap();
    let far = (chrono::Utc::now() + chrono::Duration::days(85)).timestamp();
    db.set_sync_state("cal", "window_end:primary", &far.to_string())
        .unwrap();

    Mock::given(method("GET"))
        .and(path(EVENTS))
        .and(query_param("syncToken", "tok"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": [{
                "id": "abc", "summary": "Weekly sync (moved)",
                "recurrence": ["RRULE:FREQ=WEEKLY;BYDAY=MO"],
                "start": {"dateTime": "2024-01-08T10:00:00Z"},
                "end": {"dateTime": "2024-01-08T10:30:00Z"}
            }],
            "nextSyncToken": "tok2"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{EVENTS}/abc/instances")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": [
                timed_event("abc_20261221T100000Z", "Weekly sync (moved)", "2026-12-21"),
                timed_event("abc_20261228T100000Z", "Weekly sync (moved)", "2026-12-28")
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .and(query_param("syncToken", "tok2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": [{"id": "abc", "status": "cancelled"}],
            "nextSyncToken": "tok3"
        })))
        .mount(&server)
        .await;

    let c = conn(&server, &["primary"]);
    c.incremental_sync(&db).await.unwrap();
    assert_eq!(
        stored_ids(&db),
        ["abc_20261221T100000Z", "abc_20261228T100000Z", "other"]
    );
    assert!(all_events(&db)
        .iter()
        .filter(|e| e.external_id.starts_with("abc_"))
        .all(|e| e.title == "Weekly sync (moved)"));

    c.incremental_sync(&db).await.unwrap();
    assert_eq!(stored_ids(&db), ["other"]);
}

// CAL-05: a delta spread over two pages is applied entirely and the token advances.
#[tokio::test]
async fn incremental_sync_follows_next_page_token() {
    use wiremock::matchers::{query_param, query_param_is_missing};
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .and(query_param("syncToken", "tok"))
        .and(query_param_is_missing("pageToken"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": [timed_event("ev1", "page1", "2026-03-11")],
            "nextPageToken": "p2"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .and(query_param("pageToken", "p2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": [timed_event("ev2", "page2", "2026-03-12")],
            "nextSyncToken": "tok2"
        })))
        .mount(&server)
        .await;
    let db = Database::open_in_memory().unwrap();
    db.set_sync_state("cal", "sync_token:primary", "tok")
        .unwrap();
    let far = (chrono::Utc::now() + chrono::Duration::days(85)).timestamp();
    db.set_sync_state("cal", "window_end:primary", &far.to_string())
        .unwrap();
    let c = conn(&server, &["primary"]);
    c.incremental_sync(&db).await.unwrap();
    assert_eq!(stored_titles(&db), ["page1", "page2"]);
    assert_eq!(
        db.get_sync_state("cal", "sync_token:primary")
            .unwrap()
            .as_deref(),
        Some("tok2")
    );
}

// CAL-06: a calendar added after the first sync is backfilled.
#[tokio::test]
async fn calendar_added_later_is_backfilled() {
    use wiremock::matchers::{query_param, query_param_is_missing};
    let server = MockServer::start().await;
    let team = "/calendar/v3/calendars/team/events";
    let soon = (chrono::Utc::now() + chrono::Duration::days(1))
        .format("%Y-%m-%d")
        .to_string();
    Mock::given(method("GET"))
        .and(path(team))
        .and(query_param("singleEvents", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": [timed_event("t1", "Team offsite", &soon)]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(team))
        .and(query_param_is_missing("singleEvents"))
        .and(query_param_is_missing("syncToken"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": [], "nextSyncToken": "team-tok"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(team))
        .and(query_param("syncToken", "team-tok"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": [], "nextSyncToken": "team-tok"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": [], "nextSyncToken": "tok"
        })))
        .mount(&server)
        .await;

    let db = Database::open_in_memory().unwrap();
    db.set_sync_state("cal", "sync_token:primary", "tok")
        .unwrap(); // primary synced earlier
    let c = conn(&server, &["primary", "team"]);
    c.initial_sync(&db).await.unwrap();
    assert_eq!(stored_titles(&db), ["Team offsite"]);
    assert_eq!(
        db.get_sync_state("cal", "sync_token:team")
            .unwrap()
            .as_deref(),
        Some("team-tok")
    );
    // Restart with every token present: no network at all.
    let before = server.received_requests().await.unwrap().len();
    c.initial_sync(&db).await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), before);
}

// CAL-07: an all-day event shows on its own day only, in every time zone.
#[test]
fn all_day_event_shows_on_one_local_day_in_every_time_zone() {
    let ev: crate::api::GoogleCalendarEvent = serde_json::from_value(serde_json::json!({
        "id": "bday", "summary": "Birthday",
        "start": {"date": "2026-06-11"}, "end": {"date": "2026-06-12"}
    }))
    .unwrap();
    for offset in ["+02:00", "-04:00", "+00:00"] {
        let tz: chrono::FixedOffset = offset.parse().unwrap();
        let db = Database::open_in_memory().unwrap();
        let stored = super::mapping::map_event_in(&ev, "cal", "primary", &tz).unwrap();
        assert!(stored.all_day);
        db.upsert_event(&stored).unwrap();
        // The same bounds `void calendar --day` uses: local midnight to the next.
        let day = |d: &str| {
            let from =
                chrono::DateTime::parse_from_rfc3339(&format!("{d}T00:00:00{offset}")).unwrap();
            let to = from + chrono::Duration::days(1);
            db.list_events(Some(from.timestamp()), Some(to.timestamp()), None, None, 10)
                .unwrap()
                .len()
        };
        assert_eq!(
            (day("2026-06-10"), day("2026-06-11"), day("2026-06-12")),
            (0, 1, 0),
            "time zone {offset}"
        );
    }
}

// CAL-07: a multi-day all-day event covers each of its days and no other.
#[test]
fn multi_day_all_day_event_covers_its_days() {
    let tz: chrono::FixedOffset = "+01:00".parse().unwrap();
    let (start, end) = super::mapping::all_day_bounds("2026-01-05", Some("2026-01-08"), &tz);
    let midnight = |d: &str| {
        chrono::DateTime::parse_from_rfc3339(&format!("{d}T00:00:00+01:00"))
            .unwrap()
            .timestamp()
    };
    assert_eq!(start, midnight("2026-01-05"));
    assert_eq!(end, midnight("2026-01-08"));
}

// CAL-09: a poll reuses the in-memory token instead of re-reading the file.
#[tokio::test]
async fn get_client_reuses_the_token_between_polls() {
    let dir = tempfile::tempdir().unwrap();
    let token_path = super::calendar_token_path(dir.path(), "cal");
    void_gmail::auth::TokenCache {
        access_token: "ya29.live".into(),
        refresh_token: Some("1//r".into()),
        expires_at: Some(chrono::Utc::now().timestamp() + 3600),
    }
    .save(&token_path)
    .unwrap();
    let c = CalendarConnector::new("cal", None, vec![], dir.path(), 60);
    c.get_client().await.unwrap();
    std::fs::remove_file(&token_path).unwrap();
    // The file is gone: only the cached token can serve this call.
    c.get_client().await.expect("token served from memory");
}

// CAL-12: an RSVP sends every other guest back unchanged (optional flag,
// display name, resource, attendee without email) and only edits the owner.
#[tokio::test]
async fn rsvp_round_trips_other_guests_fields() {
    let server = MockServer::start().await;
    let event = serde_json::json!({
        "id": "ev1", "summary": "Review",
        "start": {"dateTime": "2026-09-30T07:00:00Z"}, "end": {"dateTime": "2026-09-30T07:30:00Z"},
        "attendees": [
            {"email": "carol@example.com", "displayName": "Carol", "optional": true,
             "responseStatus": "accepted", "comment": "late", "additionalGuests": 1},
            {"id": "room-1", "displayName": "Room 1", "resource": true, "responseStatus": "accepted"},
            {"email": "owner@example.com", "responseStatus": "needsAction", "self": true}
        ]
    });
    let event_path = format!("{EVENTS}/ev1");
    Mock::given(method("GET"))
        .and(path(event_path.clone()))
        .respond_with(ResponseTemplate::new(200).set_body_json(event.clone()))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path(event_path))
        .respond_with(ResponseTemplate::new(200).set_body_json(event))
        .mount(&server)
        .await;
    let api = crate::api::CalendarApiClient::with_base_url("t", &server.uri());
    super::events::respond_with_client(&api, "primary", "ev1", None, "declined", Some("sorry"))
        .await
        .unwrap();
    let reqs = server.received_requests().await.unwrap();
    let patch = reqs.iter().find(|r| r.method.as_str() == "PATCH").unwrap();
    let body: serde_json::Value = serde_json::from_slice(&patch.body).unwrap();
    let atts = body["attendees"].as_array().unwrap();
    assert_eq!(
        atts[0],
        serde_json::json!({"email": "carol@example.com", "displayName": "Carol", "optional": true,
            "responseStatus": "accepted", "comment": "late", "additionalGuests": 1})
    );
    assert_eq!(
        atts[1],
        serde_json::json!({"id": "room-1", "displayName": "Room 1", "resource": true,
            "responseStatus": "accepted"})
    );
    assert!(atts[1].get("email").is_none(), "no empty email invented");
    assert_eq!(atts[2]["responseStatus"], "declined");
    assert_eq!(atts[2]["comment"], "sorry");
}

// CAL-11: mutations target the calendar the event was synced from, and a
// delete drops the local row.
#[tokio::test]
async fn update_and_delete_target_the_events_own_calendar() {
    use super::types::UpdateEventParams;
    let server = MockServer::start().await;
    let team_event = "/calendar/v3/calendars/team/events/t1";
    Mock::given(method("PATCH"))
        .and(path(team_event))
        .respond_with(ResponseTemplate::new(200).set_body_json(timed_event(
            "t1",
            "Offsite v2",
            "2026-12-23",
        )))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path(team_event))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("void.db")).unwrap();
    let ev: crate::api::GoogleCalendarEvent =
        serde_json::from_value(timed_event("t1", "Offsite", "2026-12-23")).unwrap();
    db.upsert_event(&super::mapping::map_event(&ev, "cal", "team").unwrap())
        .unwrap();

    let c = CalendarConnector::new(
        "cal",
        None,
        vec!["primary".into(), "team".into()],
        dir.path(),
        60,
    )
    .with_api_base_url(&server.uri());
    let params = UpdateEventParams {
        event_id: "cal-t1",
        title: Some("Offsite v2"),
        description: None,
        start: None,
        end: None,
        send_updates: None,
        visibility: None,
        transparency: None,
    };
    let updated = c.update_event(&params, &db).await.unwrap();
    assert_eq!(updated.calendar_name.as_deref(), Some("team"));

    c.delete_event("cal-t1", None).await.unwrap();
    assert!(
        all_events(&db).is_empty(),
        "deleted event must leave the store"
    );
}

// CAL-13: event and calendar ids are percent-encoded as one path segment.
#[tokio::test]
async fn ids_cannot_change_the_endpoint() {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    let api = crate::api::CalendarApiClient::with_base_url("t", &server.uri());
    api.delete_event("team@group.calendar.google.com", "x?sendUpdates=none", None)
        .await
        .unwrap();
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(
        reqs[0].url.path(),
        "/calendar/v3/calendars/team%40group.calendar.google.com/events/x%3FsendUpdates%3Dnone"
    );
    assert_eq!(reqs[0].url.query(), None);
}

// GML-08 (Calendar): a failed first sync is retried by the poll loop.
#[tokio::test]
async fn calendar_initial_sync_failure_is_not_fatal() {
    use wiremock::matchers::{query_param, query_param_is_missing};
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .respond_with(google_error(401, "Invalid Credentials"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .and(query_param("singleEvents", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"items": []})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .and(query_param_is_missing("singleEvents"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": [], "nextSyncToken": "tok"})))
        .mount(&server)
        .await;
    let db = std::sync::Arc::new(Database::open_in_memory().unwrap());
    let cancel = tokio_util::sync::CancellationToken::new();
    let c = CalendarConnector::new(
        "cal",
        None,
        vec![],
        std::path::Path::new("/nonexistent-void-calendar-test-store"),
        1,
    )
    .with_api_base_url(&server.uri());
    let watcher_db = db.clone();
    let stopper = cancel.clone();
    tokio::spawn(async move {
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if watcher_db
                .get_sync_state("cal", "sync_token:primary")
                .unwrap()
                .is_some_and(|t| !t.is_empty())
            {
                break;
            }
        }
        stopper.cancel();
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        c.start_sync(db.clone(), cancel),
    )
    .await
    .expect("loop stops on cancel")
    .expect("start_sync must not fail on a failed first sync");
    assert_eq!(
        db.get_sync_state("cal", "sync_token:primary")
            .unwrap()
            .as_deref(),
        Some("tok")
    );
}

// CAL-09: `refresh` pulls the latest changes into the store on demand.
#[tokio::test]
async fn refresh_pulls_changes_before_a_read() {
    use wiremock::matchers::query_param;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .and(query_param("syncToken", "tok"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": [timed_event("ev9", "Just booked", "2026-12-24")],
            "nextSyncToken": "tok2"})))
        .expect(1)
        .mount(&server)
        .await;
    let db = Database::open_in_memory().unwrap();
    db.set_sync_state("cal", "sync_token:primary", "tok")
        .unwrap();
    let far = (chrono::Utc::now() + chrono::Duration::days(85)).timestamp();
    db.set_sync_state("cal", "window_end:primary", &far.to_string())
        .unwrap();
    conn(&server, &["primary"]).refresh(&db).await.unwrap();
    assert_eq!(stored_titles(&db), ["Just booked"]);
}

// CMD-15: Calendar keeps its own token file; a token stored under the
// former shared name is copied once and the former file (maybe Gmail's) is
// left untouched.
#[tokio::test]
async fn calendar_token_moves_to_its_own_file() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = void_gmail::auth::token_cache_path(dir.path(), "work");
    void_gmail::auth::TokenCache {
        access_token: "ya29.shared".into(),
        refresh_token: Some("1//r".into()),
        expires_at: Some(chrono::Utc::now().timestamp() + 3600),
    }
    .save(&legacy)
    .unwrap();
    let c = CalendarConnector::new("work", None, vec![], dir.path(), 60);
    c.get_client().await.unwrap();
    let own = super::calendar_token_path(dir.path(), "work");
    assert!(own.ends_with("work-calendar-token.json"));
    assert_eq!(
        void_gmail::auth::TokenCache::load(&own)
            .unwrap()
            .access_token,
        "ya29.shared"
    );
    assert!(legacy.exists(), "the Gmail-named file is not touched");

    // Once migrated, a new Gmail token no longer reaches Calendar.
    void_gmail::auth::TokenCache {
        access_token: "ya29.gmail".into(),
        refresh_token: Some("1//g".into()),
        expires_at: Some(chrono::Utc::now().timestamp() + 3600),
    }
    .save(&legacy)
    .unwrap();
    let c = CalendarConnector::new("work", None, vec![], dir.path(), 60);
    c.get_client().await.unwrap();
    assert_eq!(
        void_gmail::auth::TokenCache::load(&own)
            .unwrap()
            .access_token,
        "ya29.shared"
    );
}

/// #185: a request in flight does not hold back a stop.
#[tokio::test]
async fn a_stop_does_not_wait_for_a_slow_request() {
    use void_core::connector::Connector;
    let server = MockServer::start().await;
    let slow = std::time::Duration::from_secs(60);
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_delay(slow))
        .mount(&server)
        .await;
    let db = std::sync::Arc::new(Database::open_in_memory().unwrap());
    let cancel = tokio_util::sync::CancellationToken::new();
    let calendar = conn(&server, &["primary"]);
    let stop = async {
        while server.received_requests().await.unwrap().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        cancel.cancel();
        let limit = void_core::sync::IN_FLIGHT_GRACE * 3;
        tokio::time::sleep(limit).await;
        panic!("still running {limit:?} after the stop");
    };
    tokio::select! {
        result = calendar.start_sync(db, cancel.clone()) => result.unwrap(),
        () = stop => {}
    }
}

// GP-7: a calendar that is gone does not stop the ones after it, and is still
// reported.
#[tokio::test]
async fn a_failing_calendar_does_not_stop_the_others() {
    let server = MockServer::start().await;
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    Mock::given(path("/calendar/v3/calendars/gone/events"))
        .respond_with(google_error(404, "Not Found"))
        .mount(&server)
        .await;
    Mock::given(path(EVENTS))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": [timed_event("ev1", "Stand-up", &today)], "nextSyncToken": "tok"
        })))
        .mount(&server)
        .await;
    let c = conn(&server, &["gone", "primary"]);

    for first_sync in [true, false] {
        let db = Database::open_in_memory().unwrap();
        let result = if first_sync {
            c.initial_sync(&db).await
        } else {
            c.incremental_sync(&db).await
        };
        let err = result.unwrap_err().to_string();
        assert!(err.contains("gone") && !err.contains("primary"), "{err}");
        assert_eq!(stored_titles(&db), ["Stand-up"], "{first_sync}");
    }

    let db = Database::open_in_memory().unwrap();
    let (events, errors) = c.search_events("stand", None, None, &db).await.unwrap();
    assert_eq!((events.len(), errors.len()), (1, 1));
    let c = conn(&server, &["gone"]);
    assert!(c.search_events("stand", None, None, &db).await.is_err());
}

// GP-10: the token is taken before the window is listed, so a change made in
// between is not lost, and it is kept only once the window is stored.
#[tokio::test]
async fn the_sync_token_is_taken_before_the_window_and_stored_after() {
    use wiremock::matchers::{query_param, query_param_is_missing};
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    for stored in [None, Some("stale")] {
        let server = MockServer::start().await;
        Mock::given(query_param("syncToken", "stale"))
            .respond_with(google_error(410, "gone"))
            .mount(&server)
            .await;
        Mock::given(query_param("syncToken", "fresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": [], "nextSyncToken": "fresh"
            })))
            .mount(&server)
            .await;
        Mock::given(query_param("singleEvents", "true"))
            .respond_with(google_error(403, "not now"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(query_param("singleEvents", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": [timed_event("ev1", "Stand-up", &today)]
            })))
            .mount(&server)
            .await;
        Mock::given(query_param_is_missing("singleEvents"))
            .and(query_param_is_missing("syncToken"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": [], "nextSyncToken": "fresh"
            })))
            .mount(&server)
            .await;
        let db = Database::open_in_memory().unwrap();
        if let Some(token) = stored {
            db.set_sync_state("cal", "sync_token:primary", token)
                .unwrap();
        }
        let token = || db.get_sync_state("cal", "sync_token:primary").unwrap();

        let c = conn(&server, &["primary"]);
        c.incremental_sync(&db).await.unwrap_err();
        assert_eq!(token().as_deref(), stored);
        let requests = server.received_requests().await.unwrap();
        let listing = |windowed: bool| {
            requests.iter().position(|r| {
                let query = r.url.query().unwrap_or_default();
                !query.contains("syncToken") && query.contains("singleEvents") == windowed
            })
        };
        assert!(listing(false) < listing(true), "{stored:?}");

        c.incremental_sync(&db).await.unwrap();
        assert_eq!(token().as_deref(), Some("fresh"));
        assert_eq!(stored_titles(&db), ["Stand-up"]);
    }
}

// GP-9: a meeting in two calendars has one id and one row. Removed from one
// calendar, it stays as long as the row is the other's.
#[tokio::test]
async fn a_meeting_removed_from_one_calendar_stays_in_the_other() {
    let server = MockServer::start().await;
    let team = "/calendar/v3/calendars/team/events";
    let cancelled = serde_json::json!({"id": "ev1", "status": "cancelled"});
    Mock::given(path(team))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": [cancelled], "nextSyncToken": "tok"
        })))
        .mount(&server)
        .await;
    let db = Database::open_in_memory().unwrap();
    let far = (chrono::Utc::now() + chrono::Duration::days(90)).timestamp();
    db.set_sync_state("cal", "sync_token:team", "tok").unwrap();
    db.set_sync_state("cal", "window_end:team", &far.to_string())
        .unwrap();
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let event = serde_json::from_value(timed_event("ev1", "Stand-up", &today)).unwrap();
    let c = conn(&server, &["primary", "team"]);
    for (calendar, left) in [("primary", 1), ("team", 0)] {
        db.upsert_event(&super::mapping::map_event(&event, "cal", calendar).unwrap())
            .unwrap();
        c.sync_calendars(&db, &["team"]).await.unwrap();
        assert_eq!(all_events(&db).len(), left, "{calendar}");
    }
}

// R2-GS-1: when the row is that of the calendar the meeting left, it goes to
// another calendar that still has the meeting.
#[tokio::test]
async fn a_meeting_removed_from_the_calendar_of_its_row_goes_to_the_other() {
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let far = (chrono::Utc::now() + chrono::Duration::days(90)).timestamp();
    let copy = |status: &str| {
        let mut event = timed_event("ev1", "Stand-up", &today);
        event["status"] = status.into();
        ResponseTemplate::new(200).set_body_json(event)
    };
    let mut series = timed_event("ev1", "Stand-up", &today);
    series["recurrence"] = serde_json::json!(["RRULE:FREQ=DAILY"]);
    let series = ResponseTemplate::new(200).set_body_json(series);
    let quota = ResponseTemplate::new(403).set_body_json(serde_json::json!({
        "error": {"message": "Slow down", "errors": [{"reason": "rateLimitExceeded"}]}
    }));
    // The answer of the other calendar, the stored id, and the calendar of the
    // row afterwards, or an error.
    for (answer, id, expected) in [
        (copy("confirmed"), "ev1", Ok(Some("primary"))),
        (series, "ev1_1", Ok(Some("primary"))),
        (copy("cancelled"), "ev1", Ok(None)),
        (google_error(404, "Not Found"), "ev1", Ok(None)),
        (google_error(403, "Forbidden"), "ev1", Ok(None)),
        (google_error(401, "expired"), "ev1", Err(Some("team"))),
        (quota, "ev1", Err(Some("team"))),
    ] {
        let server = MockServer::start().await;
        Mock::given(path("/calendar/v3/calendars/team/events"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": [{"id": "ev1", "status": "cancelled"}], "nextSyncToken": "new"
            })))
            .mount(&server)
            .await;
        Mock::given(path(format!("{EVENTS}/ev1")))
            .respond_with(answer)
            .mount(&server)
            .await;
        Mock::given(path(format!("{EVENTS}/ev1/instances")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": [timed_event("ev1_1", "Stand-up", &today)]
            })))
            .mount(&server)
            .await;
        let db = Database::open_in_memory().unwrap();
        db.set_sync_state("cal", "sync_token:team", "old").unwrap();
        db.set_sync_state("cal", "window_end:team", &far.to_string())
            .unwrap();
        let event = serde_json::from_value(timed_event(id, "Stand-up", &today)).unwrap();
        db.upsert_event(&super::mapping::map_event(&event, "cal", "team").unwrap())
            .unwrap();
        let c = conn(&server, &["primary", "team"]);
        let synced = c.sync_calendars(&db, &["team"]).await;
        let token = db.get_sync_state("cal", "sync_token:team").unwrap();
        let calendar = all_events(&db).pop().and_then(|e| e.calendar_name);
        match expected {
            Ok(expected) => {
                synced.unwrap();
                assert_eq!(calendar.as_deref(), expected);
                assert_eq!(token.as_deref(), Some("new"));
            }
            // Applied again by the next poll.
            Err(expected) => {
                synced.unwrap_err();
                assert_eq!(calendar.as_deref(), expected);
                assert_eq!(token.as_deref(), Some("old"));
            }
        }
    }
}

// R2-GS-1: the same when the calendar is rebuilt: the meeting it lost
// meanwhile is still in the other one.
#[tokio::test]
async fn a_rebuilt_calendar_leaves_its_former_meetings_to_the_others() {
    use wiremock::matchers::query_param;
    let server = MockServer::start().await;
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let team = "/calendar/v3/calendars/team/events";
    Mock::given(path(team))
        .and(query_param("syncToken", "stale"))
        .respond_with(google_error(410, "gone"))
        .mount(&server)
        .await;
    for (calendar, items) in [
        (team, vec![]),
        (EVENTS, vec![timed_event("ev1", "Stand-up", &today)]),
    ] {
        Mock::given(path(calendar))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": items, "nextSyncToken": "new"
            })))
            .mount(&server)
            .await;
    }
    let db = Database::open_in_memory().unwrap();
    db.set_sync_state("cal", "sync_token:team", "stale")
        .unwrap();
    for id in ["ev1", "ev2"] {
        let event = serde_json::from_value(timed_event(id, "Stand-up", &today)).unwrap();
        db.upsert_event(&super::mapping::map_event(&event, "cal", "team").unwrap())
            .unwrap();
    }
    let c = conn(&server, &["primary", "team"]);
    c.sync_calendars(&db, &["team"]).await.unwrap();
    let left = all_events(&db);
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].external_id, "ev1");
}

// R3-CO-8: a token that Google refuses before its expiry is not used again.
#[tokio::test]
async fn a_token_refused_before_its_expiry_is_not_used_again() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(google_error(401, "Invalid Credentials"))
        .mount(&server)
        .await;
    let store = tempfile::tempdir().unwrap();
    let file = store.path().join("token.json");
    void_gmail::auth::TokenCache {
        access_token: "ya29.old".into(),
        refresh_token: None,
        expires_at: Some(chrono::Utc::now().timestamp() + 3600),
    }
    .save(&file)
    .unwrap();
    let c = conn(&server, &["primary"]);
    let token = || c.token.get(&c.http, &file, "cal", None);
    assert_eq!(token().await.unwrap(), "ya29.old");

    let db = Database::open_in_memory().unwrap();
    db.set_sync_state("cal", "sync_token:primary", "t").unwrap();
    c.incremental_sync(&db).await.unwrap_err();
    // It has to be refreshed, which this file does not allow.
    let error = token().await.unwrap_err().to_string();
    assert!(error.contains("no refresh token"), "{error}");
}

#[tokio::test]
async fn the_health_check_warns_about_permissions_that_were_unticked() {
    let ask = |scope: String| async move {
        let server = MockServer::start().await;
        Mock::given(path("/calendar/v3/users/me/calendarList"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        Mock::given(path("/tokeninfo"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"scope": scope})),
            )
            .mount(&server)
            .await;
        let health = conn(&server, &["primary"]).health_check().await.unwrap();
        assert!(health.ok, "{}", health.message);
        health.warning
    };
    let read_only = "https://www.googleapis.com/auth/calendar.readonly";
    let warning = ask(read_only.into()).await.unwrap();
    assert!(warning.starts_with("1 missing permission: `calendar.events`"));
    assert_eq!(ask(super::SCOPES.into()).await, None);
    assert_eq!(
        ask("https://www.googleapis.com/auth/calendar".into()).await,
        None
    );
}
