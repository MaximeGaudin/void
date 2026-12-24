use void_core::connector::Connector;
use void_core::db::Database;
use void_core::models::MessageContent;
use void_core::scheduled::{Outgoing, OutgoingReply, ScheduleOp, ScheduleReply, SendFailure};
use wiremock::matchers::{body_partial_json, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::scheduled::CaughtUp;
use super::SlackConnector;

fn connector(server: &MockServer) -> SlackConnector {
    let dir = std::env::temp_dir();
    SlackConnector::new("s", "xoxp", "xapp", None, None, &dir, None)
        .unwrap()
        .with_api_base_url(&server.uri())
}

fn text(target: &str) -> Outgoing<'_> {
    Outgoing {
        target,
        reply: None,
        content: MessageContent::from_text("hi"),
        mentions: Vec::new(),
    }
}

async fn answer(server: &MockServer, call: &str, response: ResponseTemplate, times: u64) {
    Mock::given(method("POST"))
        .and(path(call))
        .respond_with(response)
        .expect(times)
        .mount(server)
        .await;
}

/// A 5xx or an `internal_error` may hide a message that was posted.
#[tokio::test]
async fn a_scheduled_message_is_posted_once_whatever_slack_answers() {
    let ok = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
    let cases = [
        (ResponseTemplate::new(503), SendFailure::Unknown),
        (
            ok(serde_json::json!({"ok": false, "error": "internal_error"})),
            SendFailure::Unknown,
        ),
        (
            ok(serde_json::json!({"ok": false, "error": "not_in_channel"})),
            SendFailure::Refused,
        ),
        (
            ResponseTemplate::new(429).insert_header("Retry-After", "0"),
            SendFailure::NotSent { retry_in: None },
        ),
    ];
    for (response, expected) in cases {
        let server = MockServer::start().await;
        answer(&server, "/chat.postMessage", response, 1).await;
        let slack = connector(&server);
        let error = slack.send_scheduled(text("C1")).await.unwrap_err();
        assert_eq!(slack.send_failure(&error), expected, "{error:#}");
    }
}

#[tokio::test]
async fn no_connection_means_not_sent() {
    let server = MockServer::start().await;
    let slack = connector(&server);
    drop(server);
    let slack = slack.with_api_base_url("http://127.0.0.1:1");
    let error = slack.send_scheduled(text("C1")).await.unwrap_err();
    assert_eq!(
        slack.send_failure(&error),
        SendFailure::NotSent { retry_in: None }
    );
}

#[tokio::test]
async fn a_scheduled_reply_goes_to_its_thread() {
    let server = MockServer::start().await;
    Mock::given(path("/chat.postMessage"))
        .and(body_partial_json(
            serde_json::json!({"channel": "C1", "thread_ts": "17.1"}),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "ts": "18.2"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let message = Outgoing {
        reply: Some(OutgoingReply {
            in_thread: true,
            address: None,
            quoted: None,
        }),
        ..text("C1:17.1")
    };
    let id = connector(&server).send_scheduled(message).await.unwrap();
    assert_eq!(id, "18.2");
}

#[tokio::test]
async fn scheduling_on_slack_is_asked_once() {
    let server = MockServer::start().await;
    let failed = ResponseTemplate::new(500);
    answer(&server, "/chat.scheduleMessage", failed, 1).await;
    let slack = connector(&server);
    let op = ScheduleOp::Schedule {
        target: "C1".into(),
        reply: None,
        text: "hi".into(),
        send_at: 2_000_000_000,
    };
    let error = slack.scheduling(&op).await.unwrap_err();
    assert_eq!(slack.send_failure(&error), SendFailure::Unknown);
}

#[tokio::test]
async fn lists_every_page_and_deletes() {
    let server = MockServer::start().await;
    let page = |id: &str, next: &str| {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "scheduled_messages": [
                {"id": id, "channel_id": "C1", "post_at": 2_000_000_000, "date_created": 1, "text": "hi"}
            ],
            "response_metadata": {"next_cursor": next}
        }))
    };
    Mock::given(path("/chat.scheduledMessages.list"))
        .and(query_param("cursor", "more"))
        .respond_with(page("Q2", ""))
        .mount(&server)
        .await;
    Mock::given(path("/chat.scheduledMessages.list"))
        .respond_with(page("Q1", "more"))
        .mount(&server)
        .await;
    Mock::given(path("/chat.deleteScheduledMessage"))
        .and(body_partial_json(
            serde_json::json!({"channel": "C1", "scheduled_message_id": "Q1"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;
    let slack = connector(&server);
    let listed = slack.scheduling(&ScheduleOp::List { known: vec![] }).await;
    let ScheduleReply::Held { messages } = listed.unwrap() else {
        panic!("not a list");
    };
    let ids: Vec<_> = messages.iter().map(|m| m.service_id.as_str()).collect();
    assert_eq!(ids, ["Q1", "Q2"]);

    // The target of a reply in a thread.
    let delete = ScheduleOp::Delete {
        target: "C1:17.1".into(),
        service_id: "Q1".into(),
    };
    assert_eq!(
        slack.scheduling(&delete).await.unwrap(),
        ScheduleReply::Done
    );
}

#[tokio::test]
async fn slack_refuses_to_delete_in_the_last_minute() {
    let server = MockServer::start().await;
    let refused = ResponseTemplate::new(200)
        .set_body_json(serde_json::json!({"ok": false, "error": "invalid_scheduled_message_id"}));
    answer(&server, "/chat.deleteScheduledMessage", refused, 1).await;
    let slack = connector(&server);
    let delete = ScheduleOp::Delete {
        target: "C1".into(),
        service_id: "Q1".into(),
    };
    let error = slack.scheduling(&delete).await.unwrap_err();
    assert!(error.to_string().contains("within a minute"), "{error}");
    assert_eq!(slack.send_failure(&error), SendFailure::Refused);
}

#[test]
fn caught_up_needs_the_socket_before_the_reading() {
    let db = Database::open_in_memory().unwrap();
    let known = || {
        let at = db.get_sync_state("s", "caught_up_at").unwrap();
        at.is_some_and(|at| !at.is_empty())
    };
    let state = CaughtUp::default();
    let before = state.session();
    state.connected();
    state.read_all(&db, "s", before, 1);
    assert!(!known(), "the socket came up during the reading");
    let first = state.session();
    state.read_all(&db, "s", first, 1);
    assert!(known());
    state.disconnected(&db, "s");
    assert!(!known());
    state.read_all(&db, "s", first, 1);
    assert!(!known(), "the socket is down");
    state.connected();
    state.read_all(&db, "s", first, 1);
    assert!(!known(), "it was down during the reading");
    state.read_all(&db, "s", state.session(), 1);
    assert!(known());
}

/// The token works, so the check passes, and names the scopes it lacks.
#[tokio::test]
async fn the_health_check_warns_about_missing_scopes() {
    use crate::permissions::USER_SCOPES;
    let all: Vec<&str> = USER_SCOPES.iter().map(|s| s.name).collect();
    let some: Vec<&str> = all.iter().copied().filter(|s| *s != "files:read").collect();
    let ask = |scopes: Option<String>| async move {
        let server = MockServer::start().await;
        let mut answer = ResponseTemplate::new(200)
            .set_body_json(serde_json::json!({"ok": true, "user": "alice", "user_id": "U1"}));
        if let Some(scopes) = scopes {
            answer = answer.insert_header("x-oauth-scopes", scopes.as_str());
        }
        Mock::given(path("/auth.test"))
            .respond_with(answer)
            .mount(&server)
            .await;
        let status = connector(&server).health_check().await.unwrap();
        assert!(status.ok, "{}", status.message);
        status.warning
    };
    let warning = ask(Some(some.join(","))).await.unwrap();
    assert!(
        warning.starts_with("1 missing permission: `files:read`"),
        "{warning}"
    );
    assert_eq!(ask(Some(all.join(","))).await, None);
    assert_eq!(ask(None).await, None, "Slack did not say");
}
