use void_core::connector::Connector;
use void_core::models::ConnectorType;

use super::LinkedInConnector;
use crate::CONNECTOR_ID;

#[test]
fn linkedin_connector_new_sets_ids() {
    let c = LinkedInConnector::new("linkedin", "key", "api.example.com:443", "acc-1", 1800, 15);
    assert_eq!(c.connection_id(), "linkedin");
    assert_eq!(c.connector_type(), ConnectorType::from_static(CONNECTOR_ID));
}

fn file_content(path: std::path::PathBuf) -> void_core::models::MessageContent {
    void_core::models::MessageContent::File {
        more_files: Vec::new(),
        path,
        caption: Some("see attached".into()),
        mime_type: None,
        subject: None,
        append_signature: false,
        signature_from: None,
        cc: None,
        bcc: None,
    }
}

/// POLL-18: replying to a chat with a file sends it; only post comment
/// replies refuse attachments.
#[tokio::test]
async fn a_chat_reply_can_carry_a_file() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/chats/chat-1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "m9"})))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("doc.pdf");
    std::fs::write(&file, b"%PDF").unwrap();
    let c = LinkedInConnector::new("li", "key", &server.uri(), "acc-1", 1800, 15);

    let id = c
        .reply(
            "linkedin_li_chat-1:linkedin_li_m1",
            file_content(file.clone()),
            false,
        )
        .await
        .unwrap();
    assert_eq!(id, "m9");

    let err = c
        .reply(
            "linkedin_li_post_123:linkedin_li_comment_4",
            file_content(file),
            false,
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("post comment"), "{err}");
}
