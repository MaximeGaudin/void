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

/// What each answer proves about a scheduled message.
#[tokio::test]
async fn only_what_proves_that_nothing_left_is_tried_again() {
    use void_core::models::MessageContent;
    use void_core::scheduled::SendFailure;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let failure = |uri: String| async move {
        let c = LinkedInConnector::new("li", "key", &uri, "acc-1", 1800, 15);
        let sent = c.send_message("linkedin_li_chat-1", MessageContent::from_text("hello"));
        c.send_failure(&sent.await.unwrap_err())
    };
    for (status, expected) in [
        (400, "refused"),
        (401, "refused"),
        (429, "later"),
        (500, "unknown"),
        (504, "unknown"),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status))
            .expect(1)
            .mount(&server)
            .await;
        let got = match failure(server.uri()).await {
            SendFailure::NotSent { .. } => "later",
            SendFailure::Refused => "refused",
            SendFailure::Unknown => "unknown",
        };
        assert_eq!(got, expected, "HTTP {status}");
    }
    // Accepted: an answer that cannot be read is not a failure.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let c = LinkedInConnector::new("li", "key", &server.uri(), "acc-1", 1800, 15);
    let sent = c.send_message("linkedin_li_chat-1", MessageContent::from_text("hello"));
    assert!(sent.await.is_ok());

    let nobody = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let uri = format!("http://{}", nobody.local_addr().unwrap());
    drop(nobody);
    let later = SendFailure::NotSent { retry_in: None };
    assert_eq!(failure(uri).await, later, "nothing listens there");
}

#[test]
fn a_message_over_the_limits_waits_as_long_as_they_say() {
    use crate::error::LinkedInError;
    use std::time::Duration;
    use void_core::scheduled::SendFailure;

    let native = super::native::NativeLinkedInConnector::new(
        "li",
        std::path::Path::new("nowhere"),
        1800,
        15,
    );
    let wait = Duration::from_secs(1234);
    let paused = LinkedInError::Paused {
        reason: "too many messages",
        wait,
    };
    assert_eq!(
        native.send_failure(&paused.into()),
        SendFailure::NotSent {
            retry_in: Some(wait)
        }
    );
    let lost = LinkedInError::Unconfirmed("reset".into());
    assert_eq!(native.send_failure(&lost.into()), SendFailure::Unknown);
}

/// GH-236: Unipile lists who is in a chat.
#[tokio::test]
async fn members_of_a_chat_are_asked_to_unipile() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/chats/chat-1/attendees"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"cursor": null, "items": [
                {"id": "a1", "provider_id": "ACoBOB", "name": "Bob", "is_self": 0,
                 "profile_url": "https://www.linkedin.com/in/bob-b/", "picture_url": "https://x/b"},
                {"id": "a2", "provider_id": "ACoME", "name": "Me", "is_self": 1}
            ]}),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let c = LinkedInConnector::new("li", "key", &server.uri(), "acc-1", 1800, 15);
    let members = c.members("linkedin_li_chat-1").await.unwrap();
    assert_eq!(members.len(), 2);
    assert_eq!(members[0].id, "ACoBOB");
    assert_eq!(members[0].handle.as_deref(), Some("bob-b"));
    assert_eq!(members[0].is_me, Some(false));
    assert_eq!(members[1].is_me, Some(true));
    assert!(c.members("linkedin_li_post_123").await.is_err());
}
