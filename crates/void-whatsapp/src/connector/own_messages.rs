//! Editing and deleting for everyone messages the user sent.
//!
//! The content is end-to-end encrypted, so WhatsApp's server does not say that
//! a change comes too late: it takes it, and the recipients' apps ignore it.
//! The time limits of the official app are therefore checked here, before
//! anything is sent.

use void_core::own_messages::{DeleteRequest, EditRequest};
use wa_rs::Jid;
use wa_rs_binary::jid::JidExt;

/// How long a message can be edited after it was sent.
const EDIT_WINDOW_SECS: i64 = 15 * 60;
/// How long a message can be deleted for everyone: 2 days and 12 hours.
const DELETE_WINDOW_SECS: i64 = 60 * 3600;

/// Refuse an edit that would do nothing for the recipients.
pub(crate) fn check_edit(request: &EditRequest, now: i64) -> anyhow::Result<()> {
    if let Some(media) = &request.media_type {
        anyhow::bail!(
            "void can only edit text messages on WhatsApp: message {} is of type {media}",
            request.external_id
        );
    }
    anyhow::ensure!(
        now - request.sent_at <= EDIT_WINDOW_SECS,
        "too late to edit message {}: WhatsApp allows it for 15 minutes after sending",
        request.external_id
    );
    Ok(())
}

/// Refuse a deletion that would do nothing for the recipients.
pub(crate) fn check_delete(request: &DeleteRequest, now: i64) -> anyhow::Result<()> {
    anyhow::ensure!(
        !request.for_me,
        "void cannot delete a WhatsApp message only for you: do it in the app, or leave out \
         --for-me to delete it for everyone"
    );
    anyhow::ensure!(
        now - request.sent_at <= DELETE_WINDOW_SECS,
        "too late to delete message {} for everyone: WhatsApp allows it for 2 days and 12 hours \
         after sending",
        request.external_id
    );
    Ok(())
}

/// Only direct chats and groups: not channels, broadcasts or statuses.
pub(crate) fn check_chat(to: &Jid) -> anyhow::Result<()> {
    anyhow::ensure!(
        to.is_group() || matches!(to.server.as_str(), "s.whatsapp.net" | "lid"),
        "void can only edit and delete WhatsApp messages of direct chats and groups, not of {to}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::send::parse_jid;
    use super::*;

    const SENT: i64 = 1_700_000_000;

    fn edit(media_type: Option<&str>) -> EditRequest {
        EditRequest {
            external_id: "M1".into(),
            conversation_external_id: "33611111111@s.whatsapp.net".into(),
            sent_at: SENT,
            media_type: media_type.map(Into::into),
            text: "new".into(),
        }
    }

    fn delete(for_me: bool) -> DeleteRequest {
        DeleteRequest {
            external_id: "M1".into(),
            conversation_external_id: "33611111111@s.whatsapp.net".into(),
            sent_at: SENT,
            for_me,
        }
    }

    #[test]
    fn time_limits_are_said_in_plain_words() {
        assert!(check_edit(&edit(None), SENT + 15 * 60).is_ok());
        let late = check_edit(&edit(None), SENT + 15 * 60 + 1).unwrap_err();
        assert!(late.to_string().contains("15 minutes"), "{late}");
        assert!(check_delete(&delete(false), SENT + 60 * 3600).is_ok());
        let late = check_delete(&delete(false), SENT + 60 * 3600 + 1).unwrap_err();
        assert!(late.to_string().contains("2 days and 12 hours"), "{late}");
    }

    #[test]
    fn what_void_cannot_do_is_refused() {
        let caption = check_edit(&edit(Some("image")), SENT).unwrap_err();
        assert!(caption.to_string().contains("image"), "{caption}");
        let for_me = check_delete(&delete(true), SENT).unwrap_err();
        assert!(for_me.to_string().contains("--for-me"), "{for_me}");
        for chat in ["33611111111@s.whatsapp.net", "777@lid", "120363@g.us"] {
            assert!(check_chat(&parse_jid(chat).unwrap()).is_ok(), "{chat}");
        }
        for chat in ["123@newsletter", "status@broadcast"] {
            assert!(check_chat(&parse_jid(chat).unwrap()).is_err(), "{chat}");
        }
    }
}
