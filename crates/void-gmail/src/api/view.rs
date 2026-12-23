//! [`MessageView`]: the one JSON shape `void gmail search` and
//! `void gmail thread` print for a message (and so the MCP `run` tool).

use serde::Serialize;

use super::{FileAttachment, GmailMessage};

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
    /// The readable body; only in full views (`gmail thread`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    pub attachments: Vec<FileAttachment>,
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
            body: None,
            attachments: m.file_attachments(),
        }
    }

    /// The summary plus the readable body (thread view).
    pub fn full(m: &GmailMessage) -> Self {
        Self {
            body: m.display_body(),
            ..Self::summary(m)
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
}
