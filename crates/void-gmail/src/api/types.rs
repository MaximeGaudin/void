use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailProfile {
    pub email_address: Option<String>,
    pub history_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageListResponse {
    pub messages: Option<Vec<MessageRef>>,
    pub next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct MessageRef {
    pub id: String,
    #[serde(rename = "threadId")]
    pub thread_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailMessage {
    pub id: Option<String>,
    pub thread_id: Option<String>,
    pub snippet: Option<String>,
    pub internal_date: Option<String>,
    pub label_ids: Option<Vec<String>>,
    pub payload: Option<MessagePayload>,
    /// What the store says of a message read from there: whether the account
    /// sent it, `Some(None)` when void does not know.
    #[serde(skip)]
    pub stored_from_me: Option<Option<bool>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagePayload {
    pub mime_type: Option<String>,
    /// Set when the whole message is a single attachment.
    #[serde(default)]
    pub filename: Option<String>,
    pub headers: Option<Vec<MessageHeader>>,
    pub body: Option<MessagePartBody>,
    pub parts: Option<Vec<MessagePart>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagePart {
    pub mime_type: Option<String>,
    pub filename: Option<String>,
    pub headers: Option<Vec<MessageHeader>>,
    pub body: Option<MessagePartBody>,
    pub parts: Option<Vec<MessagePart>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagePartBody {
    pub data: Option<String>,
    pub size: Option<u64>,
    pub attachment_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct MessageHeader {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FileAttachment {
    pub filename: String,
    pub mime_type: Option<String>,
    pub size: Option<u64>,
    pub attachment_id: String,
}

/// How an attachment is used by the HTML body. Kept out of [`FileAttachment`],
/// which is also what the store holds.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Embedding {
    /// The part's `Content-ID` without the angle brackets: what a `cid:` link
    /// of the HTML names.
    pub content_id: Option<String>,
    /// Shown in the body (`Content-Disposition: inline`, or a `Content-ID`
    /// and no disposition) rather than offered as a file.
    pub inline: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryListResponse {
    pub history: Option<Vec<HistoryRecord>>,
    pub history_id: Option<String>,
    pub next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryRecord {
    pub messages_added: Option<Vec<HistoryMessageAdded>>,
    pub labels_added: Option<Vec<HistoryLabelChange>>,
    pub labels_removed: Option<Vec<HistoryLabelChange>>,
}

#[derive(Debug, Deserialize)]
pub struct HistoryMessageAdded {
    pub message: MessageRef,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryLabelChange {
    pub message: MessageRef,
    pub label_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailThread {
    pub id: Option<String>,
    pub snippet: Option<String>,
    pub messages: Option<Vec<GmailMessage>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentResponse {
    pub data: Option<String>,
    pub size: Option<u64>,
}

impl AttachmentResponse {
    /// The attachment's bytes (Gmail sends base64url, padding optional).
    pub fn bytes(&self) -> Result<Vec<u8>, crate::error::GmailError> {
        let data = self
            .data
            .as_deref()
            .ok_or_else(|| crate::error::GmailError::Parse("attachment has no data".into()))?;
        super::message::decode_base64url(data)
            .map_err(|e| crate::error::GmailError::Parse(format!("invalid attachment data: {e}")))
    }
}

#[derive(Debug, Deserialize)]
pub struct LabelListResponse {
    pub labels: Option<Vec<GmailLabel>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailLabel {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub label_type: Option<String>,
    pub messages_total: Option<u64>,
    pub messages_unread: Option<u64>,
    pub threads_total: Option<u64>,
    pub threads_unread: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftListResponse {
    pub drafts: Option<Vec<DraftRef>>,
    pub next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftRef {
    pub id: String,
    pub message: Option<MessageRef>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailDraft {
    pub id: Option<String>,
    pub message: Option<GmailMessage>,
}

/// A draft with its source (`format=raw`).
#[derive(Debug, Deserialize)]
pub struct RawDraft {
    pub message: Option<RawMessage>,
}

#[derive(Debug, Deserialize)]
pub struct RawMessage {
    pub id: Option<String>,
    /// The whole RFC 2822 message, base64url.
    pub raw: Option<String>,
}

impl GmailDraft {
    /// A draft known only from `drafts.list` (ids, no headers).
    pub fn from_ref(r: DraftRef) -> Self {
        Self {
            id: Some(r.id),
            message: r.message.map(|m| GmailMessage {
                id: Some(m.id),
                thread_id: Some(m.thread_id),
                snippet: None,
                internal_date: None,
                label_ids: None,
                payload: None,
                stored_from_me: None,
            }),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendAsListResponse {
    pub send_as: Option<Vec<SendAsAlias>>,
}

/// A send-as alias, including its HTML signature from Gmail settings.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendAsAlias {
    pub send_as_email: Option<String>,
    pub display_name: Option<String>,
    pub signature: Option<String>,
    pub is_primary: Option<bool>,
    pub is_default: Option<bool>,
    /// `accepted`, or `pending`: Gmail then does not send from it. Absent for
    /// the account's own address.
    pub verification_status: Option<String>,
}
