//! `edit` and `delete`: what is asked to Slack, and what its answers become.

use wiremock::matchers::{body_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use void_core::connector::Connector;
use void_core::own_messages::{DeleteRequest, EditRequest, EditedMessage};

use super::sync_tests::test_connector;

const TS: &str = "1741700000.000100";

fn edit() -> EditRequest {
    EditRequest {
        external_id: format!("C1:{TS}"),
        conversation_external_id: "C1".into(),
        sent_at: 1_741_700_000,
        media_type: None,
        text: "a & b".into(),
    }
}

fn delete(for_me: bool) -> DeleteRequest {
    DeleteRequest {
        external_id: format!("C1:{TS}"),
        conversation_external_id: "C1".into(),
        sent_at: 1_741_700_000,
        for_me,
    }
}

async fn slack(
    api_method: &str,
    asked: serde_json::Value,
    answer: serde_json::Value,
) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/{api_method}")))
        .and(body_json(asked))
        .respond_with(ResponseTemplate::new(200).set_body_json(answer))
        .expect(1)
        .mount(&server)
        .await;
    server
}

async fn edited(answer: serde_json::Value) -> anyhow::Result<EditedMessage> {
    let asked = serde_json::json!({"channel": "C1", "ts": TS, "text": "a & b"});
    let server = slack("chat.update", asked, answer).await;
    test_connector(&server.uri()).edit(&edit()).await
}

async fn deleted(answer: serde_json::Value) -> anyhow::Result<()> {
    let asked = serde_json::json!({"channel": "C1", "ts": TS});
    let server = slack("chat.delete", asked, answer).await;
    test_connector(&server.uri()).delete(&delete(false)).await
}

#[tokio::test]
async fn an_edit_gives_the_version_slack_keeps() {
    let done = edited(serde_json::json!({"ok": true, "ts": TS, "text": "a &amp; b",
        "message": {"ts": TS, "text": "a &amp; b", "edited": {"user": "UME", "ts": "1741700060.000000"}}}))
    .await
    .unwrap();
    assert_eq!(
        done,
        EditedMessage {
            body: Some("a &amp; b".into()),
            at: Some(1_741_700_060)
        }
    );
    // The files stay described, as after a sync.
    let done = edited(serde_json::json!({"ok": true, "text": "a",
        "message": {"ts": TS, "text": "a", "files": [{"id": "F1", "name": "x.pdf"}]}}))
    .await
    .unwrap();
    assert_eq!(done.body.as_deref(), Some("a\n📎 x.pdf"));
    // An answer of another shape is still a success.
    let done = edited(serde_json::json!({"ok": true, "text": "a", "message": "?"}))
        .await
        .unwrap();
    assert_eq!(done.body.as_deref(), Some("a"));
}

#[tokio::test]
async fn a_deletion_is_idempotent() {
    deleted(serde_json::json!({"ok": true})).await.unwrap();
    deleted(serde_json::json!({"ok": false, "error": "message_not_found"}))
        .await
        .unwrap();
}

#[tokio::test]
async fn refusals_are_said_in_plain_words() {
    let refused = |code: &str| serde_json::json!({"ok": false, "error": code});
    let late = edited(refused("edit_window_closed")).await.unwrap_err();
    assert!(late.to_string().contains("too late"), "{late}");
    let gone = edited(refused("message_not_found")).await.unwrap_err();
    assert!(gone.to_string().contains("any more"), "{gone}");
    let kept = deleted(refused("cant_delete_message")).await.unwrap_err();
    assert!(
        kept.to_string().contains("the time it allows is over"),
        "{kept}"
    );
    let other = deleted(refused("channel_not_found")).await.unwrap_err();
    assert!(other.to_string().contains("channel_not_found"), "{other}");

    // Never for everyone instead.
    let offline = test_connector("http://127.0.0.1:9");
    let for_me = offline.delete(&delete(true)).await.unwrap_err();
    assert!(for_me.to_string().contains("--for-me"), "{for_me}");
}
