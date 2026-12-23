//! JSON-RPC-style request/response types for the sync daemon IPC (WhatsApp,
//! and send / reply / forward / react / edit / delete for every connector the daemon runs).

use serde::{Deserialize, Serialize};
use void_core::models::MessageContent;
use void_core::own_messages::{DeleteRequest, EditRequest, EditedMessage};
use void_core::reactions::{ReactionChange, ReactionRequest};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RpcRequest {
    pub connection_id: String,
    #[serde(flatten)]
    pub method: RpcMethod,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum RpcMethod {
    Send {
        to: String,
        content: RpcContent,
    },
    Reply {
        message_id: String,
        content: RpcContent,
        in_thread: bool,
    },
    /// Forward a stored message (any connector but WhatsApp).
    Forward {
        external_id: String,
        conversation_external_id: String,
        to: String,
        #[serde(default, skip_serializing_if = "RpcEmailFields::is_empty")]
        email: RpcEmailFields,
    },
    /// Add or remove the user's reaction on a stored message.
    React {
        #[serde(flatten)]
        request: ReactionRequest,
    },
    /// Give a message the user sent a new text.
    Edit {
        #[serde(flatten)]
        request: EditRequest,
    },
    /// Delete a message the user sent.
    Delete {
        #[serde(flatten)]
        request: DeleteRequest,
    },
    DownloadMedia {
        #[serde(flatten)]
        params: RpcDownloadParams,
    },
    /// Download into `path` (absolute) on the daemon side, streaming, instead
    /// of returning the bytes base64-encoded in one JSON line.
    DownloadMediaToFile {
        #[serde(flatten)]
        params: RpcDownloadParams,
        path: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RpcDownloadParams {
    pub direct_path: String,
    pub media_key: String,
    pub file_sha256: String,
    pub file_enc_sha256: String,
    pub file_length: u64,
    pub media_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RpcContent {
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "RpcEmailFields::is_empty")]
        email: RpcEmailFields,
    },
    File {
        path: String,
        caption: Option<String>,
        #[serde(default, skip_serializing_if = "RpcEmailFields::is_empty")]
        email: RpcEmailFields,
    },
}

/// The e-mail parts of a message (Gmail), so a send through the daemon
/// keeps its subject, signature and copies. `comment` is only used by
/// `Forward`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RpcEmailFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub append_signature: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bcc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

impl RpcContent {
    /// Plain text, without e-mail parts.
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            email: RpcEmailFields::default(),
        }
    }
}

impl RpcEmailFields {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Options for [`void_core::connector::Connector::forward`].
    pub fn forward_options(&self) -> void_core::connector::ForwardOptions<'_> {
        void_core::connector::ForwardOptions {
            comment: self.comment.as_deref(),
            append_signature: self.append_signature,
            signature_from: self.signature_from.as_deref(),
            cc: self.cc.as_deref(),
            bcc: self.bcc.as_deref(),
        }
    }

    pub fn from_forward_options(options: &void_core::connector::ForwardOptions<'_>) -> Self {
        Self {
            subject: None,
            append_signature: options.append_signature,
            signature_from: options.signature_from.map(str::to_string),
            cc: options.cc.map(str::to_string),
            bcc: options.bcc.map(str::to_string),
            comment: options.comment.map(str::to_string),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RpcResponse {
    #[serde(flatten)]
    pub body: RpcResponseBody,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "status", content = "data")]
pub enum RpcResponseBody {
    #[serde(rename = "ok")]
    Ok { result: RpcResult },
    #[serde(rename = "error")]
    Error { error: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RpcResult {
    MessageId { message_id: String },
    Reacted { change: Option<ReactionChange> },
    Edited { edited: EditedMessage },
    Deleted,
    MediaBytes { data_base64: String },
    FileWritten { path: String, bytes: u64 },
}

impl RpcRequest {
    pub fn encode_line(&self) -> anyhow::Result<String> {
        Ok(format!("{}\n", serde_json::to_string(self)?))
    }

    pub fn decode_line(line: &str) -> anyhow::Result<Self> {
        Ok(serde_json::from_str(line.trim())?)
    }
}

impl RpcResponse {
    pub fn encode_line(&self) -> anyhow::Result<String> {
        Ok(format!("{}\n", serde_json::to_string(self)?))
    }

    pub fn decode_line(line: &str) -> anyhow::Result<Self> {
        Ok(serde_json::from_str(line.trim())?)
    }

    pub fn ok(result: RpcResult) -> Self {
        Self {
            body: RpcResponseBody::Ok { result },
        }
    }

    pub fn error(error: impl Into<String>) -> Self {
        Self {
            body: RpcResponseBody::Error {
                error: error.into(),
            },
        }
    }
}

pub fn message_content_to_rpc(content: &MessageContent) -> RpcContent {
    let email = |subject: &Option<String>,
                 append_signature: bool,
                 signature_from: &Option<String>,
                 cc: &Option<String>,
                 bcc: &Option<String>| RpcEmailFields {
        subject: subject.clone(),
        append_signature,
        signature_from: signature_from.clone(),
        cc: cc.clone(),
        bcc: bcc.clone(),
        comment: None,
    };
    match content {
        MessageContent::Text {
            body,
            subject,
            append_signature,
            signature_from,
            cc,
            bcc,
        } => RpcContent::Text {
            text: body.clone(),
            email: email(subject, *append_signature, signature_from, cc, bcc),
        },
        MessageContent::File {
            path,
            caption,
            subject,
            append_signature,
            signature_from,
            cc,
            bcc,
            ..
        } => RpcContent::File {
            // The daemon runs in the store directory: a relative path must be
            // resolved here, against the caller's working directory.
            path: std::path::absolute(path)
                .unwrap_or_else(|_| path.clone())
                .to_string_lossy()
                .into_owned(),
            caption: caption.clone(),
            email: email(subject, *append_signature, signature_from, cc, bcc),
        },
    }
}

/// Refuse a file path the daemon would resolve against its own working
/// directory (the store directory) instead of the caller's.
pub fn check_rpc_content(content: &RpcContent) -> anyhow::Result<()> {
    if let RpcContent::File { path, .. } = content {
        if !std::path::Path::new(path).is_absolute() {
            anyhow::bail!(
                "file path '{path}' is relative; the daemon needs an absolute path \
                 (it would be resolved against the store directory)"
            );
        }
    }
    Ok(())
}

pub fn rpc_to_message_content(content: RpcContent) -> MessageContent {
    match content {
        RpcContent::Text { text, email } => MessageContent::Text {
            body: text,
            subject: email.subject,
            append_signature: email.append_signature,
            signature_from: email.signature_from,
            cc: email.cc,
            bcc: email.bcc,
        },
        RpcContent::File {
            path,
            caption,
            email,
        } => MessageContent::File {
            path: path.into(),
            caption,
            mime_type: None,
            subject: email.subject,
            append_signature: email.append_signature,
            signature_from: email.signature_from,
            cc: email.cc,
            bcc: email.bcc,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trip_send() {
        let req = RpcRequest {
            connection_id: "whatsapp".into(),
            method: RpcMethod::Send {
                to: "33612345678".into(),
                content: RpcContent::Text {
                    text: "hello".into(),
                    email: Default::default(),
                },
            },
        };
        let line = req.encode_line().unwrap();
        let parsed = RpcRequest::decode_line(&line).unwrap();
        assert_eq!(parsed, req);
    }

    #[test]
    fn response_round_trip_media() {
        let resp = RpcResponse::ok(RpcResult::MediaBytes {
            data_base64: "AQID".into(),
        });
        let line = resp.encode_line().unwrap();
        let parsed = RpcResponse::decode_line(&line).unwrap();
        assert_eq!(parsed, resp);
    }

    #[test]
    fn response_error_round_trip() {
        let resp = RpcResponse::error("not connected");
        let line = resp.encode_line().unwrap();
        let parsed = RpcResponse::decode_line(&line).unwrap();
        assert_eq!(
            parsed.body,
            RpcResponseBody::Error {
                error: "not connected".into(),
            }
        );
    }

    #[test]
    fn request_round_trip_reply_in_thread() {
        let req = RpcRequest {
            connection_id: "wa".into(),
            method: RpcMethod::Reply {
                message_id: "120363@g.us:MSG1".into(),
                content: RpcContent::Text {
                    text: "re".into(),
                    email: Default::default(),
                },
                in_thread: true,
            },
        };
        let parsed = RpcRequest::decode_line(&req.encode_line().unwrap()).unwrap();
        assert_eq!(parsed, req);
    }

    #[test]
    fn request_round_trip_download_media() {
        let req = RpcRequest {
            connection_id: "wa".into(),
            method: RpcMethod::DownloadMedia {
                params: RpcDownloadParams {
                    direct_path: "/v/t62".into(),
                    media_key: "a2V5".into(),
                    file_sha256: "c2hh".into(),
                    file_enc_sha256: "ZW5j".into(),
                    file_length: 4096,
                    media_type: "image".into(),
                },
            },
        };
        let parsed = RpcRequest::decode_line(&req.encode_line().unwrap()).unwrap();
        assert_eq!(parsed, req);
    }

    /// A Gmail send through the daemon keeps its subject and copies, and
    /// an old-style request without them still decodes.
    #[test]
    fn email_fields_survive_the_round_trip() {
        let original = MessageContent::Text {
            body: "hi".into(),
            subject: Some("Report".into()),
            append_signature: true,
            signature_from: Some("me@x.com".into()),
            cc: Some("a@x.com".into()),
            bcc: Some("b@x.com".into()),
        };
        let req = RpcRequest {
            connection_id: "gm".into(),
            method: RpcMethod::Send {
                to: "c@x.com".into(),
                content: message_content_to_rpc(&original),
            },
        };
        let parsed = RpcRequest::decode_line(&req.encode_line().unwrap()).unwrap();
        let RpcMethod::Send { content, .. } = parsed.method else {
            panic!("expected send");
        };
        match rpc_to_message_content(content) {
            MessageContent::Text {
                subject,
                append_signature,
                signature_from,
                cc,
                bcc,
                ..
            } => {
                assert_eq!(subject.as_deref(), Some("Report"));
                assert!(append_signature);
                assert_eq!(signature_from.as_deref(), Some("me@x.com"));
                assert_eq!(cc.as_deref(), Some("a@x.com"));
                assert_eq!(bcc.as_deref(), Some("b@x.com"));
            }
            other => panic!("expected text, got {other:?}"),
        }

        let legacy = r#"{"connection_id":"wa","method":"send","to":"1","content":{"type":"text","text":"x"}}"#;
        assert!(RpcRequest::decode_line(legacy).is_ok());
    }

    #[test]
    fn decode_line_rejects_malformed_json() {
        assert!(RpcRequest::decode_line("{not json").is_err());
        assert!(RpcResponse::decode_line("garbage").is_err());
    }

    #[test]
    fn message_content_round_trip_text() {
        let original = MessageContent::from_text("hello world");
        match rpc_to_message_content(message_content_to_rpc(&original)) {
            MessageContent::Text { body, .. } => assert_eq!(body, "hello world"),
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn message_content_round_trip_file_with_caption() {
        let original = MessageContent::File {
            path: std::env::temp_dir().join("pic.jpg"),
            caption: Some("look".into()),
            mime_type: Some("image/jpeg".into()),
            subject: None,
            append_signature: false,
            signature_from: None,
            cc: None,
            bcc: None,
        };
        match rpc_to_message_content(message_content_to_rpc(&original)) {
            MessageContent::File {
                path,
                caption,
                mime_type,
                ..
            } => {
                assert_eq!(path, std::env::temp_dir().join("pic.jpg"));
                assert_eq!(caption.as_deref(), Some("look"));
                // The daemon detects the type from the file itself.
                assert!(mime_type.is_none());
            }
            other => panic!("expected file, got {other:?}"),
        }
    }

    #[test]
    fn message_content_round_trip_file_without_optionals() {
        let original = MessageContent::File {
            path: std::env::temp_dir().join("doc.pdf"),
            caption: None,
            mime_type: None,
            subject: None,
            append_signature: false,
            signature_from: None,
            cc: None,
            bcc: None,
        };
        match rpc_to_message_content(message_content_to_rpc(&original)) {
            MessageContent::File {
                path,
                caption,
                mime_type,
                ..
            } => {
                assert_eq!(path, std::env::temp_dir().join("doc.pdf"));
                assert!(caption.is_none());
                assert!(mime_type.is_none());
            }
            other => panic!("expected file, got {other:?}"),
        }
    }

    #[test]
    fn relative_file_path_is_made_absolute_on_the_caller_side() {
        let content = MessageContent::File {
            path: "photo.jpg".into(),
            caption: None,
            mime_type: None,
            subject: None,
            append_signature: false,
            signature_from: None,
            cc: None,
            bcc: None,
        };
        let RpcContent::File { path, .. } = message_content_to_rpc(&content) else {
            panic!("file content expected");
        };
        let expected = std::env::current_dir().unwrap().join("photo.jpg");
        assert_eq!(std::path::PathBuf::from(&path), expected);
        assert!(check_rpc_content(&RpcContent::File {
            path,
            caption: None,
            email: Default::default(),
        })
        .is_ok());
    }

    #[test]
    fn daemon_side_check_refuses_relative_paths() {
        let content = RpcContent::File {
            path: "void.db".into(),
            caption: None,
            email: Default::default(),
        };
        let err = check_rpc_content(&content).unwrap_err();
        assert!(err.to_string().contains("relative"), "{err}");
        assert!(check_rpc_content(&RpcContent::text("x")).is_ok());
    }

    #[test]
    fn download_to_file_request_round_trip() {
        let req = RpcRequest {
            connection_id: "wa".into(),
            method: RpcMethod::DownloadMediaToFile {
                params: RpcDownloadParams {
                    direct_path: "/v/x".into(),
                    media_key: "AQ==".into(),
                    file_sha256: "Ag==".into(),
                    file_enc_sha256: "Aw==".into(),
                    file_length: 4,
                    media_type: "image".into(),
                },
                path: "/tmp/out.jpg".into(),
            },
        };
        let line = req.encode_line().unwrap();
        assert!(
            line.contains("\"method\":\"download_media_to_file\""),
            "{line}"
        );
        assert_eq!(RpcRequest::decode_line(&line).unwrap(), req);
    }
}
