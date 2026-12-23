//! What Slack answers to an edit or a deletion of the user's own message.

use void_core::own_messages::EditedMessage;

use crate::api::{ChatUpdateResponse, SlackMessage};
use crate::error::SlackError;

use super::mapping::{body_with_files, parse_ts};

/// The new version, as a sync would store it.
pub(super) fn edited(updated: ChatUpdateResponse) -> EditedMessage {
    let Ok(message) = serde_json::from_value::<SlackMessage>(updated.message) else {
        return EditedMessage {
            body: updated.text,
            at: None,
        };
    };
    let text = message.text.or(updated.text);
    EditedMessage {
        body: text.map(|text| match message.files.as_slice() {
            [] => text,
            files => body_with_files(&text, files),
        }),
        at: message.edited.and_then(|e| parse_ts(e.ts.as_deref()?)),
    }
}

/// How long a message can be changed is a setting of the workspace, so Slack
/// decides; its error is put in plain words.
pub(super) fn refusal(error: SlackError) -> anyhow::Error {
    let SlackError::Api(text) = &error else {
        return error.into();
    };
    let code = text.rsplit(' ').next().unwrap_or_default();
    let why = match code {
        "edit_window_closed" => {
            "too late to edit this message: the time your Slack workspace allows is over"
        }
        "cant_update_message" => "Slack does not let you edit this message",
        "cant_delete_message" => {
            "Slack does not let you delete this message: your workspace forbids it, or the time \
             it allows is over"
        }
        "compliance_exports_prevent_deletion" => {
            "Slack does not let you delete this message: your workspace keeps every message for \
             its compliance exports"
        }
        "message_not_found" => "Slack does not have this message any more",
        "missing_scope" => {
            "your Slack app needs the user scope `chat:write` to edit and delete messages"
        }
        _ => return error.into(),
    };
    anyhow::anyhow!("{why} ({code})")
}
