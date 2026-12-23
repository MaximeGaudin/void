use serde::{Deserialize, Serialize};

use super::connector::ConnectorType;
use super::serde_ts::epoch_iso8601_opt;

/// A file to send, already on disk. Its name is the one the recipient sees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedFile {
    pub path: std::path::PathBuf,
    /// `None`: the connector tells the type from the name.
    pub mime_type: Option<String>,
}

#[derive(Debug, Clone)]
pub enum MessageContent {
    Text {
        body: String,
        /// Email subject (Gmail only).
        subject: Option<String>,
        /// Append the account Gmail HTML signature (Gmail only).
        append_signature: bool,
        /// Send-as alias whose signature to use (Gmail only; requires `append_signature`).
        signature_from: Option<String>,
        /// Cc recipient(s), comma-separated (Gmail only).
        cc: Option<String>,
        /// Bcc recipient(s), comma-separated (Gmail only).
        bcc: Option<String>,
    },
    File {
        path: std::path::PathBuf,
        caption: Option<String>,
        mime_type: Option<String>,
        /// Email subject (Gmail only). When absent, attachment sends use the filename.
        subject: Option<String>,
        /// Append the account Gmail HTML signature (Gmail only).
        append_signature: bool,
        /// Send-as alias whose signature to use (Gmail only; requires `append_signature`).
        signature_from: Option<String>,
        /// Cc recipient(s), comma-separated (Gmail only).
        cc: Option<String>,
        /// Bcc recipient(s), comma-separated (Gmail only).
        bcc: Option<String>,
        /// Files after the first one, in the same message. Only given to a
        /// connector whose service takes several (Gmail, Slack).
        more_files: Vec<AttachedFile>,
    },
}

impl MessageContent {
    pub fn from_text(body: impl Into<String>) -> Self {
        Self::Text {
            body: body.into(),
            subject: None,
            append_signature: false,
            signature_from: None,
            cc: None,
            bcc: None,
        }
    }

    /// The textual payload to send: the body for [`Text`](Self::Text), or the
    /// caption (empty when absent) for [`File`](Self::File).
    pub fn text(&self) -> &str {
        match self {
            MessageContent::Text { body, .. } => body.as_str(),
            MessageContent::File { caption, .. } => caption.as_deref().unwrap_or(""),
        }
    }

    /// Every file of the message, in order; empty for [`Text`](Self::Text).
    pub fn files(&self) -> Vec<AttachedFile> {
        match self {
            MessageContent::Text { .. } => Vec::new(),
            MessageContent::File {
                path,
                mime_type,
                more_files,
                ..
            } => {
                let first = AttachedFile {
                    path: path.clone(),
                    mime_type: mime_type.clone(),
                };
                std::iter::once(first)
                    .chain(more_files.iter().cloned())
                    .collect()
            }
        }
    }

    /// Email subject when sending via Gmail.
    pub fn subject(&self) -> Option<&str> {
        match self {
            MessageContent::Text { subject, .. } | MessageContent::File { subject, .. } => {
                subject.as_deref()
            }
        }
    }

    /// Whether to append a Gmail HTML signature (ignored by other connectors).
    pub fn append_signature(&self) -> bool {
        match self {
            MessageContent::Text {
                append_signature, ..
            }
            | MessageContent::File {
                append_signature, ..
            } => *append_signature,
        }
    }

    /// Optional send-as alias for the Gmail signature (ignored by other connectors).
    pub fn signature_from(&self) -> Option<&str> {
        match self {
            MessageContent::Text { signature_from, .. }
            | MessageContent::File { signature_from, .. } => signature_from.as_deref(),
        }
    }

    /// Optional Cc recipients for Gmail (ignored by other connectors).
    pub fn cc(&self) -> Option<&str> {
        match self {
            MessageContent::Text { cc, .. } | MessageContent::File { cc, .. } => cc.as_deref(),
        }
    }

    /// Optional Bcc recipients for Gmail (ignored by other connectors).
    pub fn bcc(&self) -> Option<&str> {
        match self {
            MessageContent::Text { bcc, .. } | MessageContent::File { bcc, .. } => bcc.as_deref(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthStatus {
    pub connection_id: String,
    pub connector_type: ConnectorType,
    pub ok: bool,
    pub message: String,
    #[serde(with = "epoch_iso8601_opt")]
    pub last_sync: Option<i64>,
    pub message_count: Option<i64>,
    /// Something the user should fix although the connection works (`ok`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

impl HealthStatus {
    /// A status with no `last_sync` and no `message_count`; add them with
    /// [`HealthStatus::with_last_sync`] / [`HealthStatus::with_message_count`].
    pub fn new(
        connection_id: impl Into<String>,
        connector_type: ConnectorType,
        ok: bool,
        message: impl Into<String>,
    ) -> Self {
        Self {
            connection_id: connection_id.into(),
            connector_type,
            ok,
            message: message.into(),
            last_sync: None,
            message_count: None,
            warning: None,
        }
    }

    /// Healthy, with `message`.
    pub fn healthy(
        connection_id: impl Into<String>,
        connector_type: ConnectorType,
        message: impl Into<String>,
    ) -> Self {
        Self::new(connection_id, connector_type, true, message)
    }

    /// Unhealthy, with `message` explaining why.
    pub fn unhealthy(
        connection_id: impl Into<String>,
        connector_type: ConnectorType,
        message: impl Into<String>,
    ) -> Self {
        Self::new(connection_id, connector_type, false, message)
    }

    /// Set the time of the last successful sync (epoch seconds).
    pub fn with_last_sync(mut self, last_sync: Option<i64>) -> Self {
        self.last_sync = last_sync;
        self
    }

    /// Set the number of stored messages.
    pub fn with_message_count(mut self, count: Option<i64>) -> Self {
        self.message_count = count;
        self
    }

    /// Set the warning shown next to the message.
    pub fn with_warning(mut self, warning: Option<String>) -> Self {
        self.warning = warning;
        self
    }
}
