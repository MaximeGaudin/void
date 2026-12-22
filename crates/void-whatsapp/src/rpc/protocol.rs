//! JSON-RPC-style request/response types for WhatsApp daemon IPC.

use serde::{Deserialize, Serialize};
use void_core::models::MessageContent;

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
    },
    File {
        path: String,
        caption: Option<String>,
    },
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
    match content {
        MessageContent::Text { body, .. } => RpcContent::Text { text: body.clone() },
        MessageContent::File { path, caption, .. } => RpcContent::File {
            // The daemon runs in the store directory: a relative path must be
            // resolved here, against the caller's working directory.
            path: std::path::absolute(path)
                .unwrap_or_else(|_| path.clone())
                .to_string_lossy()
                .into_owned(),
            caption: caption.clone(),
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
        RpcContent::Text { text } => MessageContent::from_text(text),
        RpcContent::File { path, caption } => MessageContent::File {
            path: path.into(),
            caption,
            mime_type: None,
            subject: None,
            append_signature: false,
            signature_from: None,
            cc: None,
            bcc: None,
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
                content: RpcContent::Text { text: "re".into() },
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
            path: "/tmp/pic.jpg".into(),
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
                assert_eq!(path, std::path::PathBuf::from("/tmp/pic.jpg"));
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
            path: "/tmp/doc.pdf".into(),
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
                assert_eq!(path, std::path::PathBuf::from("/tmp/doc.pdf"));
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
        })
        .is_ok());
    }

    #[test]
    fn daemon_side_check_refuses_relative_paths() {
        let content = RpcContent::File {
            path: "void.db".into(),
            caption: None,
        };
        let err = check_rpc_content(&content).unwrap_err();
        assert!(err.to_string().contains("relative"), "{err}");
        assert!(check_rpc_content(&RpcContent::Text { text: "x".into() }).is_ok());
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
