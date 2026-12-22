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
    assert!(health.message.contains("Invalid Credentials"), "{}", health.message);
}
