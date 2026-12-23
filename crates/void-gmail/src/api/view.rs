//! [`MessageView`]: the one JSON shape `void gmail search` and
//! `void gmail thread` print for a message (and so the MCP `run` tool).

use serde::Serialize;

use super::{Embedding, FileAttachment, GmailMessage};

/// The HTML body as printed by `gmail thread --html`.
#[derive(Debug, Clone, Serialize)]
pub struct HtmlView {
    /// `null` when the message has no HTML part, or when it was not readable.
    pub html: Option<String>,
    /// Only when the message has an HTML part that could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub html_error: Option<String>,
}

/// An attachment as printed by the CLI.
#[derive(Debug, Clone, Serialize)]
pub struct AttachmentView {
    #[serde(flatten)]
    pub file: FileAttachment,
    /// `content_id` and `inline`; only with `gmail thread --html`.
    #[serde(flatten)]
    pub embedding: Option<Embedding>,
}

/// A Gmail message as printed by the CLI. Field names are the ones the
/// commands always printed (`threadId` in camelCase, the rest as is).
#[derive(Debug, Clone, Serialize)]
pub struct MessageView {
    pub id: Option<String>,
    #[serde(rename = "threadId")]
    pub thread_id: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub cc: Option<String>,
    pub bcc: Option<String>,
    pub subject: Option<String>,
    pub date: Option<String>,
    /// Same value as `date` (kept for existing readers).
    pub timestamp: Option<String>,
    pub snippet: Option<String>,
    pub labels: Option<Vec<String>>,
    /// Whether the account wrote it; see [`GmailMessage::is_from_me`].
    pub is_from_me: Option<bool>,
    /// The readable body; only in full views (`gmail thread`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// `html` and `html_error`; only with `gmail thread --html`.
    #[serde(flatten)]
    pub html: Option<HtmlView>,
    pub attachments: Vec<AttachmentView>,
}

impl MessageView {
    /// Headers, snippet and attachments, without the body (search results).
    pub fn summary(m: &GmailMessage) -> Self {
        let date = m.timestamp_rfc3339();
        Self {
            id: m.id.clone(),
            thread_id: m.thread_id.clone(),
            from: m.get_header("From"),
            to: m.get_header("To"),
            cc: m.get_header("Cc"),
            bcc: m.get_header("Bcc"),
            subject: m.get_header("Subject"),
            timestamp: date.clone(),
            date,
            snippet: m.snippet.clone(),
            labels: m.label_ids.clone(),
            is_from_me: m.is_from_me(),
            body: None,
            html: None,
            attachments: m
                .file_attachments()
                .into_iter()
                .map(|file| AttachmentView {
                    file,
                    embedding: None,
                })
                .collect(),
        }
    }

    /// The summary plus the readable body (thread view).
    pub fn full(m: &GmailMessage) -> Self {
        Self {
            body: m.display_body(),
            ..Self::summary(m)
        }
    }

    /// The full view plus the HTML body, given by
    /// [`GmailConnector::thread_html`](crate::connector::GmailConnector::thread_html).
    pub fn with_html(m: &GmailMessage, html: anyhow::Result<Option<String>>) -> Self {
        let html = match html {
            Ok(html) => HtmlView {
                html,
                html_error: None,
            },
            Err(e) => HtmlView {
                html: None,
                html_error: Some(format!("{e:#}")),
            },
        };
        Self {
            html: Some(html),
            attachments: m
                .attachments_with_embedding()
                .into_iter()
                .map(|(file, embedding)| AttachmentView {
                    file,
                    embedding: Some(embedding),
                })
                .collect(),
            ..Self::full(m)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message() -> GmailMessage {
        serde_json::from_value(serde_json::json!({
            "id": "m1",
            "threadId": "t1",
            "snippet": "hi",
            "internalDate": "1700000000000",
            "labelIds": ["INBOX"],
            "payload": {
                "mimeType": "text/plain",
                "headers": [
                    {"name": "From", "value": "a@x.com"},
                    {"name": "Subject", "value": "Hello"}
                ],
                "body": {"data": "aGVsbG8"}
            }
        }))
        .unwrap()
    }

    /// GML-18: search and thread print the same keys; only the thread view
    /// adds `body`.
    #[test]
    fn summary_and_full_share_one_shape() {
        let keys = |v: &MessageView| -> Vec<String> {
            let mut k: Vec<String> = serde_json::to_value(v)
                .unwrap()
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            k.sort();
            k
        };
        let summary = MessageView::summary(&message());
        assert_eq!(
            keys(&summary),
            [
                "attachments",
                "bcc",
                "cc",
                "date",
                "from",
                "id",
                "is_from_me",
                "labels",
                "snippet",
                "subject",
                "threadId",
                "timestamp",
                "to"
            ]
        );
        let full = MessageView::full(&message());
        assert_eq!(full.body.as_deref(), Some("hello"));
        let mut expected = keys(&summary);
        expected.push("body".into());
        expected.sort();
        assert_eq!(keys(&full), expected);
        assert_eq!(full.subject.as_deref(), Some("Hello"));
        assert_eq!(full.date, full.timestamp);
    }

    /// GH-216: the exact text printed without `--html`.
    #[test]
    fn views_without_html_are_unchanged() {
        let mut m = message();
        m.payload = serde_json::from_value(serde_json::json!({
            "mimeType": "multipart/mixed", "parts": [
                {"mimeType": "text/plain", "body": {"data": "aGVsbG8"}},
                {"mimeType": "image/png", "filename": "a.png",
                 "headers": [{"name": "Content-ID", "value": "<a>"}],
                 "body": {"attachmentId": "A1", "size": 3}},
                {"mimeType": "image/png", "filename": "",
                 "headers": [{"name": "Content-ID", "value": "<b>"}],
                 "body": {"attachmentId": "A2", "size": 3}}]
        }))
        .unwrap();
        let head = r#"{"id":"m1","threadId":"t1","from":null,"to":null,"cc":null,"bcc":null,"subject":null,"date":"2023-11-14T22:13:20Z","timestamp":"2023-11-14T22:13:20Z","snippet":"hi","labels":["INBOX"],"is_from_me":false,"#;
        let tail = r#""attachments":[{"filename":"a.png","mime_type":"image/png","size":3,"attachment_id":"A1"}]}"#;
        assert_eq!(
            serde_json::to_string(&MessageView::summary(&m)).unwrap(),
            format!("{head}{tail}")
        );
        assert_eq!(
            serde_json::to_string(&MessageView::full(&m)).unwrap(),
            format!(r#"{head}"body":"hello",{tail}"#)
        );
    }

    /// GH-226: from Gmail's labels, else what the store says.
    #[test]
    fn is_from_me_follows_the_labels_or_the_store() {
        let mut m = message();
        let shown = |m: &GmailMessage| MessageView::summary(m).is_from_me;
        assert_eq!(shown(&m), Some(false));
        m.label_ids = Some(vec!["SENT".into(), "INBOX".into()]);
        assert_eq!(shown(&m), Some(true));
        m.label_ids = Some(vec!["DRAFT".into()]);
        assert_eq!(shown(&m), Some(true));
        // An archived and read message has no label at all.
        m.label_ids = None;
        assert_eq!(shown(&m), Some(false));
        m.stored_from_me = Some(Some(true));
        assert_eq!(shown(&m), Some(true));
        m.stored_from_me = Some(None);
        assert_eq!(shown(&m), None);
    }
}
