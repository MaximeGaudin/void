//! WhatsApp "Message yourself" (notes-to-self) detection and outbound routing.

use wa_rs::client::Client;
use wa_rs::types::message::MessageSource;
use wa_rs::Jid;
use wa_rs_binary::jid::JidExt;

use void_core::db::Database;
use void_core::models::Identity;

use super::jid_alias;
use super::send::{normalize_phone, parse_jid};

pub const SELF_CHAT_DISPLAY_NAME: &str = "Message yourself";

/// Own WhatsApp identifiers discovered at runtime (phone JID + LID).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OwnIdentity {
    pub phone_jid: Option<String>,
    pub lid_jid: Option<String>,
}

impl OwnIdentity {
    pub fn update_from_connected(&mut self, phone: Option<Jid>, lid: Option<Jid>) {
        if let Some(pn) = phone {
            self.phone_jid = Some(pn.to_non_ad().to_string());
        }
        if let Some(lid) = lid {
            self.lid_jid = Some(lid.to_non_ad().to_string());
        }
    }

    pub fn update_from_message(&mut self, source: &MessageSource) {
        let sender = source.sender.to_non_ad().to_string();
        if source.sender.is_lid() {
            if self.lid_jid.is_none() {
                self.lid_jid = Some(sender);
            }
        } else if self.phone_jid.is_none() {
            self.phone_jid = Some(sender);
        }
    }

    /// Notes-to-self thread: chat JID is the account's own @lid.
    pub fn is_self_chat(&self, chat_jid: &str) -> bool {
        let Some(own_lid) = self.lid_jid.as_deref() else {
            return false;
        };
        jid_same_user(chat_jid, own_lid)
    }

    /// Whether an outbound target refers to this account (phone or LID).
    pub fn is_own_address(&self, address: &str) -> bool {
        if let Some(phone) = self.phone_jid.as_deref() {
            if jid_or_phone_same_user(address, phone) {
                return true;
            }
        }
        if let Some(lid) = self.lid_jid.as_deref() {
            if jid_same_user(address, lid) {
                return true;
            }
        }
        false
    }

    pub fn should_route_as_self_chat(&self, target: &str) -> bool {
        self.is_self_chat(target) || self.is_own_address(target)
    }

    /// Remember my ids in the store, and say who sent the messages stored
    /// before they were known.
    pub fn save(&self, db: &Database, connection_id: &str) {
        let ids = [&self.phone_jid, &self.lid_jid].into_iter().flatten();
        let me = Identity::new(ids.cloned());
        if me.ids.is_empty() {
            return;
        }
        if let Err(e) = db.learn_identity(connection_id, crate::CONNECTOR_ID, &me) {
            tracing::warn!(connection_id, error = %e, "cannot record my own WhatsApp ids");
        }
    }

    /// The `sender` stored for my own messages, whichever path stored them
    /// (history, live from the phone, sent by void): my LID, else my phone
    /// JID, else the connection id.
    pub fn own_sender(&self, connection_id: &str) -> String {
        self.lid_jid
            .clone()
            .or_else(|| self.phone_jid.clone())
            .unwrap_or_else(|| connection_id.to_string())
    }

    /// The JID the notes to self are stored under, when `chat_jid` is their
    /// chat. WhatsApp names it by my LID or by my phone number; void files it
    /// under the LID, unless it only has a conversation under the number.
    pub(super) fn stored_self_chat(
        &self,
        db: &Database,
        connection_id: &str,
        chat_jid: &str,
    ) -> Option<String> {
        if self.is_self_chat(chat_jid) {
            return Some(chat_jid.to_string());
        }
        let lid = self
            .self_chat_jid()
            .filter(|_| self.is_own_address(chat_jid))?;
        let exists = |jid| jid_alias::conversation_exists(db, connection_id, jid);
        let jid = if exists(chat_jid) && !exists(lid) {
            chat_jid
        } else {
            lid
        };
        Some(jid.to_string())
    }

    pub fn self_chat_jid(&self) -> Option<&str> {
        self.lid_jid.as_deref()
    }

    pub async fn enrich_from_client(&self, client: &Client) -> Self {
        let mut identity = self.clone();
        if identity.lid_jid.is_none() {
            if let Some(lid) = client.get_lid().await {
                identity.lid_jid = Some(lid.to_non_ad().to_string());
            }
        }
        if identity.phone_jid.is_none() {
            if let Some(pn) = client.get_pn().await {
                identity.phone_jid = Some(pn.to_non_ad().to_string());
            }
        }
        identity
    }
}

fn jid_same_user(a: &str, b: &str) -> bool {
    match (parse_jid(a), parse_jid(b)) {
        (Ok(left), Ok(right)) => left.is_same_user_as(&right),
        _ => false,
    }
}

fn jid_or_phone_same_user(address: &str, phone_jid: &str) -> bool {
    if jid_same_user(address, phone_jid) {
        return true;
    }
    let normalized = normalize_phone(address);
    parse_jid(phone_jid)
        .ok()
        .is_some_and(|jid| jid.user == normalized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wa_rs::types::message::MessageSource;

    fn identity() -> OwnIdentity {
        OwnIdentity {
            phone_jid: Some("33600000000@s.whatsapp.net".into()),
            lid_jid: Some("94004066660357@lid".into()),
        }
    }

    #[test]
    fn is_self_chat_matches_own_lid() {
        let id = identity();
        assert!(id.is_self_chat("94004066660357@lid"));
        assert!(!id.is_self_chat("33600000000@s.whatsapp.net"));
        assert!(!id.is_self_chat("120363@g.us"));
    }

    #[test]
    fn is_own_address_accepts_phone_and_lid() {
        let id = identity();
        assert!(id.is_own_address("33600000000"));
        assert!(id.is_own_address("+33600000000"));
        assert!(id.is_own_address("33600000000@s.whatsapp.net"));
        assert!(id.is_own_address("94004066660357@lid"));
        assert!(!id.is_own_address("33612345678"));
    }

    #[test]
    fn should_route_own_phone_to_self_chat() {
        let id = identity();
        assert!(id.should_route_as_self_chat("33600000000"));
        assert!(id.should_route_as_self_chat("94004066660357@lid"));
    }

    #[test]
    fn update_from_message_records_lid_sender() {
        let mut id = OwnIdentity::default();
        let source = MessageSource {
            chat: parse_jid("94004066660357@lid").unwrap(),
            sender: parse_jid("94004066660357@lid").unwrap(),
            is_from_me: true,
            ..Default::default()
        };
        id.update_from_message(&source);
        assert_eq!(id.lid_jid.as_deref(), Some("94004066660357@lid"));
    }
}
