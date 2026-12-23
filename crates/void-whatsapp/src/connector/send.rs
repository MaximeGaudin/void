//! Building and sending WhatsApp messages; JID and reply ID parsing.

use wa_rs::Jid;
use wa_rs_proto::whatsapp::message::ExtendedTextMessage;
use wa_rs_proto::whatsapp::{ContextInfo, Message as WaMessage};

use void_core::models::MessageContent;

/// Build a WaMessage from MessageContent.
pub(crate) fn build_wa_message(
    content: &MessageContent,
    context_info: Option<ContextInfo>,
) -> anyhow::Result<WaMessage> {
    match content {
        MessageContent::Text { body, .. } => {
            if let Some(ctx) = context_info {
                Ok(WaMessage {
                    extended_text_message: Some(Box::new(ExtendedTextMessage {
                        text: Some(body.clone()),
                        context_info: Some(Box::new(ctx)),
                        ..Default::default()
                    })),
                    ..Default::default()
                })
            } else {
                Ok(WaMessage {
                    conversation: Some(body.clone()),
                    ..Default::default()
                })
            }
        }
        MessageContent::File { .. } => Err(anyhow::Error::msg(
            "Use upload_and_build_media_message for file content",
        )),
    }
}

/// Parse a JID string. Bare phone numbers get `@s.whatsapp.net` appended.
pub fn parse_jid(input: &str) -> anyhow::Result<Jid> {
    if input.contains('@') {
        let (user, server) = input
            .split_once('@')
            .ok_or_else(|| anyhow::Error::msg(format!("invalid JID: {input}")))?;
        Ok(Jid::new(user, server))
    } else {
        Ok(Jid::new(input, "s.whatsapp.net"))
    }
}

/// Servers a send can be addressed to.
const SENDABLE_SERVERS: &[&str] = &["s.whatsapp.net", "lid", "g.us", "newsletter", "broadcast"];

/// Turn a recipient given on the command line (or stored as a conversation
/// id) into the JID to send to, or refuse it.
///
/// `parse_jid` takes its input as is, so `+33 6 12 34 56 78` became the JID
/// `+33 6 12 34 56 78@s.whatsapp.net` and an unresolved `#Family` became
/// `#Family@s.whatsapp.net`: sent to, and stored as a conversation that does
/// not exist on WhatsApp.
pub fn normalize_recipient(input: &str) -> anyhow::Result<Jid> {
    let input = input.trim();
    if let Some(name) = input.strip_prefix('#') {
        anyhow::bail!("no WhatsApp conversation named '{name}'");
    }
    let (user, server) = match input.split_once('@') {
        Some((user, server)) => (user.trim(), server.trim()),
        None => (input, "s.whatsapp.net"),
    };
    if !SENDABLE_SERVERS.contains(&server) {
        anyhow::bail!("invalid WhatsApp recipient '{input}': unknown server '{server}'");
    }
    if server == "s.whatsapp.net" {
        // A phone number, with or without formatting. Anything else (letters,
        // a name) is not an address.
        let formatting_only = user
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '+' | ' ' | '-' | '.' | '(' | ')'));
        let digits = normalize_phone(user);
        if !formatting_only || !(7..=15).contains(&digits.len()) {
            anyhow::bail!(
                "invalid WhatsApp recipient '{input}': expected a phone number with country \
                 code (7 to 15 digits) or a JID"
            );
        }
        return Ok(Jid::new(&digits, server));
    }
    if user.is_empty() {
        anyhow::bail!("invalid WhatsApp recipient '{input}': empty user part");
    }
    Ok(Jid::new(user, server))
}

/// The address to send a 1:1 message to, given the phone number known for a
/// LID contact.
///
/// wa-rs addresses the sender's own devices by phone number. In a stanza sent
/// to a LID they do not get their copy, so the message never showed on the
/// sender's phone (#162). Addressing both sides by phone number, as WhatsApp
/// messages to a phone JID already are, keeps the stanza consistent.
pub(crate) fn address_dm_by_phone(jid: Jid, phone: Option<&str>) -> Jid {
    match phone {
        Some(phone) if jid.is_lid() => Jid::new(phone, "s.whatsapp.net"),
        _ => jid,
    }
}

/// Normalize a phone number for WhatsApp JID: strip `+` and spaces.
pub fn normalize_phone(phone: &str) -> String {
    phone.chars().filter(|c| c.is_ascii_digit()).collect()
}
