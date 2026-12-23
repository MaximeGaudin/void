//! Editing and deleting messages the user sent.

use grammers_client::client::Client;
use grammers_client::message::{InputMessage, Message as TgMessage};
use grammers_mtsender::InvocationError;
use grammers_session::types::{PeerKind, PeerRef};
use grammers_tl_types as tl;
use tracing::warn;

use void_core::own_messages::EditedMessage;

/// The message as Telegram has it now, checked to be the user's. A group
/// admin could delete the messages of others, and Telegram looks up an id of a
/// private chat or small group without checking the chat.
async fn own_message(client: &Client, peer: PeerRef, msg_id: i32) -> anyhow::Result<TgMessage> {
    let found = client.get_messages_by_id(peer, &[msg_id]).await?;
    let Some(message) = found.into_iter().flatten().next() else {
        anyhow::bail!("Telegram does not have this message any more in this chat");
    };
    anyhow::ensure!(
        message.outgoing(),
        "Telegram says that this message is not yours: void only edits and deletes your own"
    );
    Ok(message)
}

pub(crate) async fn edit(
    client: &Client,
    peer: PeerRef,
    msg_id: i32,
    text: &str,
) -> anyhow::Result<EditedMessage> {
    let current = own_message(client, peer, msg_id).await?;
    client
        .edit_message(peer, msg_id, new_version(&current.raw, text))
        .await
        .map_err(|e| refusal(e, "edit"))?;
    // The edit is done: failing to read it back is not a failure.
    match client.get_messages_by_id(peer, &[msg_id]).await {
        Ok(found) => {
            Ok(found
                .into_iter()
                .flatten()
                .next()
                .map_or_else(EditedMessage::default, |message| EditedMessage {
                    body: super::extract::extract_text(&message),
                    at: message.edit_date().map(|at| at.as_second()),
                }))
        }
        Err(e) => {
            warn!(msg_id, error = %e, "could not read the edited message back");
            Ok(EditedMessage::default())
        }
    }
}

/// `text`, with a link preview only if the message has one.
fn new_version(current: &tl::enums::Message, text: &str) -> InputMessage {
    let preview = matches!(
        current,
        tl::enums::Message::Message(m) if matches!(m.media, Some(tl::enums::MessageMedia::WebPage(_)))
    );
    InputMessage::new().text(text).link_preview(preview)
}

pub(crate) async fn delete(
    client: &Client,
    peer: PeerRef,
    msg_id: i32,
    for_me: bool,
) -> anyhow::Result<()> {
    if for_me {
        check_for_me(peer.id.kind())?;
    }
    own_message(client, peer, msg_id).await?;
    let deleted = if for_me {
        let request = tl::functions::messages::DeleteMessages {
            revoke: false,
            id: vec![msg_id],
        };
        client.invoke(&request).await.map(
            |tl::enums::messages::AffectedMessages::Messages(affected)| affected.pts_count as usize,
        )
    } else {
        client.delete_messages(peer, &[msg_id]).await
    };
    let deleted = deleted.map_err(|e| refusal(e, "delete"))?;
    anyhow::ensure!(deleted > 0, "Telegram did not delete the message");
    Ok(())
}

fn check_for_me(kind: PeerKind) -> anyhow::Result<()> {
    anyhow::ensure!(
        kind != PeerKind::Channel,
        "Telegram has no deletion only for you in channels and large groups: leave out --for-me \
         to delete the message for everyone"
    );
    Ok(())
}

/// The limits depend on the chat and on the user's rights in it, so Telegram
/// decides; its error is put in plain words.
fn refusal(error: InvocationError, verb: &str) -> anyhow::Error {
    let InvocationError::Rpc(rpc) = &error else {
        return error.into();
    };
    let why = match rpc.name.as_str() {
        "MESSAGE_EDIT_TIME_EXPIRED" => {
            "too late to edit this message: Telegram allows it for 48 hours in most chats"
        }
        "MESSAGE_DELETE_FORBIDDEN" => {
            "Telegram does not let you delete this message: it is too late, or this chat does \
             not allow it"
        }
        "MESSAGE_NOT_MODIFIED" => "the new text is the same as the current one",
        "MESSAGE_AUTHOR_REQUIRED" => "Telegram only lets the author change this message",
        "MESSAGE_ID_INVALID" => {
            return anyhow::anyhow!("Telegram cannot {verb} this message (MESSAGE_ID_INVALID)")
        }
        _ => return error.into(),
    };
    anyhow::anyhow!("{why} ({})", rpc.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn told(name: &str, verb: &str) -> String {
        let rpc = tl::types::RpcError {
            error_code: 400,
            error_message: name.into(),
        };
        refusal(InvocationError::Rpc(rpc.into()), verb).to_string()
    }

    #[test]
    fn limits_are_said_in_plain_words() {
        assert!(told("MESSAGE_EDIT_TIME_EXPIRED", "edit").contains("too late"));
        assert!(told("MESSAGE_DELETE_FORBIDDEN", "delete").contains("too late"));
        assert!(told("MESSAGE_NOT_MODIFIED", "edit").contains("same"));
        assert!(told("CHAT_WRITE_FORBIDDEN", "edit").contains("CHAT_WRITE_FORBIDDEN"));
    }

    #[test]
    fn a_deletion_for_me_is_refused_where_it_would_be_for_everyone() {
        assert!(check_for_me(PeerKind::User).is_ok());
        assert!(check_for_me(PeerKind::Chat).is_ok());
        let error = check_for_me(PeerKind::Channel).unwrap_err().to_string();
        assert!(error.contains("--for-me"), "{error}");
    }
}
