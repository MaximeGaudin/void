use serde::{Deserialize, Serialize};

/// Who the user is on one connection. Read with
/// [`Database::identity`](crate::db::Database::identity).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    /// Every id the service uses for the user, as in [`sender`]: a Slack user
    /// id, a WhatsApp phone JID and LID, mail addresses... Empty when nobody
    /// writes through this connection (feeds).
    ///
    /// [`sender`]: super::Message::sender
    pub ids: Vec<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
}

impl Identity {
    pub fn new(ids: impl IntoIterator<Item = String>) -> Self {
        let mut identity = Self::default();
        identity.add_ids(ids);
        identity
    }

    pub fn with_name(mut self, name: Option<String>) -> Self {
        self.name = name.filter(|n| !n.trim().is_empty());
        self
    }

    /// Add the ids that are not there yet; empty ones are ignored.
    pub fn add_ids(&mut self, ids: impl IntoIterator<Item = String>) {
        for id in ids {
            if !id.is_empty() && !self.has_id(&id) {
                self.ids.push(id);
            }
        }
    }

    /// Whether `id` is one of the user's own.
    pub fn has_id(&self, id: &str) -> bool {
        let id = comparable(id);
        self.ids.iter().any(|own| comparable(own) == id)
    }

    /// Whether a message written by `sender` is the user's. `None` when that
    /// cannot be told: no sender, or a WhatsApp address of a kind (phone
    /// number or LID) whose own id is not known yet.
    pub fn is_sender(&self, sender: &str) -> Option<bool> {
        if self.ids.is_empty() {
            return Some(false);
        }
        if sender.is_empty() || sender == "unknown" {
            return None;
        }
        if self.has_id(sender) {
            return Some(true);
        }
        if let Some(server) = whatsapp_server(sender) {
            if !self.ids.iter().any(|own| own.ends_with(server)) {
                return None;
            }
        }
        Some(false)
    }
}

fn whatsapp_server(id: &str) -> Option<&'static str> {
    ["@s.whatsapp.net", "@lid"]
        .into_iter()
        .find(|server| id.ends_with(server))
}

/// `id` in the form two spellings of it share: mail addresses ignore case,
/// WhatsApp ones may name the device (`33612345678:5@s.whatsapp.net`).
pub(crate) fn comparable(id: &str) -> String {
    match (whatsapp_server(id), id.split_once('@')) {
        (Some(server), Some((user, _))) => {
            let user = user.split([':', '.']).next().unwrap_or(user);
            format!("{user}{server}")
        }
        (None, Some(_)) => id.to_lowercase(),
        _ => id.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(ids: &[&str]) -> Identity {
        Identity::new(ids.iter().map(|id| id.to_string()))
    }

    #[test]
    fn every_spelling_of_an_own_id_is_the_user() {
        let wa = of(&["33600000000@s.whatsapp.net", "940040@lid"]);
        for own in [
            "33600000000@s.whatsapp.net",
            "33600000000:12@s.whatsapp.net",
            "940040@lid",
            "940040:3@lid",
        ] {
            assert_eq!(wa.is_sender(own), Some(true), "{own}");
        }
        assert_eq!(wa.is_sender("33611111111@s.whatsapp.net"), Some(false));
        assert_eq!(of(&["me@x.com"]).is_sender("Me@X.com"), Some(true));
        // Slack and LinkedIn ids are case-sensitive.
        assert_eq!(of(&["ACoAB"]).is_sender("ACoAb"), Some(false));
    }

    #[test]
    fn what_cannot_be_told_is_unknown() {
        let phone_only = of(&["33600000000@s.whatsapp.net"]);
        assert_eq!(phone_only.is_sender("940040@lid"), None);
        assert_eq!(phone_only.is_sender("120363@g.us"), Some(false));
        assert_eq!(of(&["U1"]).is_sender(""), None);
        assert_eq!(of(&["U1"]).is_sender("unknown"), None);
        assert_eq!(Identity::default().is_sender("unknown"), Some(false));
    }

    #[test]
    fn ids_are_kept_once() {
        let mut me = of(&["me@x.com", "", "ME@x.com"]);
        me.add_ids(["alias@x.com".to_string()]);
        assert_eq!(me.ids, ["me@x.com", "alias@x.com"]);
    }
}
