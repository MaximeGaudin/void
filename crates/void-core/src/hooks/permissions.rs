//! `[permissions]` of a hook: what its agent may do through void.
//!
//! Every setting narrows; an absent one restricts nothing, but
//! `allow_mention_everyone`, which is no by default. They are enforced
//! by void itself (commands, MCP tools), whatever the agent's own options.

use serde::{Deserialize, Serialize};

/// An answer to a LinkedIn invitation to connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InvitationAnswer {
    Accept,
    Ignore,
}

impl InvitationAnswer {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accept => "accept",
            Self::Ignore => "ignore",
        }
    }
}

impl std::str::FromStr for InvitationAnswer {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        [Self::Accept, Self::Ignore]
            .into_iter()
            .find(|answer| answer.as_str() == s)
            .ok_or_else(|| format!("unknown invitation answer '{s}': use accept or ignore"))
    }
}

/// Unknown keys are an error: a misspelled one would silently lift a limit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookPermissions {
    /// Commands it may run: a full name (`gmail draft create`) or a group
    /// (`gmail draft`, but see [`needs_own_name`]). Absent: all of them but
    /// `gmail unsubscribe`, `read` and `unread`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commands: Option<Vec<String>>,
    /// Connections (accounts) it may read and change, by id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connections: Option<Vec<String>>,
    /// `false` forbids sending; `true` allows it for this hook alone, to its
    /// own `allowed_recipients`. Absent: the `[hooks]` setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_send: Option<bool>,
    /// Recipients it may send to, on top of the `[hooks]` list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_recipients: Option<Vec<String>>,
    /// Whether a message it sends may notify everyone of a conversation
    /// (`--mention-everyone`), when it may send at all. Absent: no.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_mention_everyone: Option<bool>,
    /// `true` lets it delete messages the user sent; `allowed_recipients` then
    /// also limits the conversations. Absent: it may not, whatever it may send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_delete: Option<bool>,
    /// Answers it may give to LinkedIn invitations, whatever it may send: to
    /// the one that started the run, or to any, up to `max_actions`, for a
    /// schedule. Absent: an answer is guarded like sending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_invitations: Option<Vec<InvitationAnswer>>,
    /// Changes one run may make; `0` for none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_actions: Option<u32>,
}

/// Commands a group does not include: a hook has to list them by their full
/// name. `gmail draft` was given to hooks when nothing in it could send.
pub fn needs_own_name(path: &str) -> bool {
    path == "gmail draft send" || off_by_default(path)
}

/// Commands a hook may only run when it lists them, even if it has no
/// `commands`. Unsubscribing follows a link written by the sender, and tells
/// them that the address is read. `read` tells the sender on WhatsApp, and
/// hides from the user what they have not seen; a hook that archives has no
/// need for it. Cancelling a scheduled message silences the user, and nobody
/// notices before it is too late.
fn off_by_default(path: &str) -> bool {
    matches!(
        path,
        "gmail unsubscribe" | "read" | "unread" | "scheduled cancel"
    )
}

impl HookPermissions {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// Refuse lists that say nothing: `commands = []` could be meant as "all"
    /// or as "none".
    pub fn validate(&self) -> Result<(), String> {
        for (key, list) in [
            ("commands", &self.commands),
            ("connections", &self.connections),
            ("allowed_recipients", &self.allowed_recipients),
        ] {
            let Some(list) = list else { continue };
            if list.is_empty() || list.iter().any(|v| v.trim().is_empty()) {
                return Err(format!(
                    "[permissions] {key} is empty or has an empty value: list what is allowed, \
                     or remove the key to allow everything"
                ));
            }
        }
        if self.answer_invitations.as_ref().is_some_and(Vec::is_empty) {
            return Err(
                "[permissions] answer_invitations is empty: list \"accept\", \"ignore\" \
                        or both, or remove the key"
                    .into(),
            );
        }
        Ok(())
    }

    /// Whether the command `path` (`gmail draft create`) may run.
    pub fn allows_command(&self, path: &str) -> bool {
        let Some(commands) = &self.commands else {
            return !off_by_default(path);
        };
        commands.iter().any(|allowed| {
            let mut words = path.split(' ');
            let mut allowed = allowed.split_whitespace().peekable();
            allowed.peek().is_some()
                && allowed.all(|word| words.next() == Some(word))
                && (words.next().is_none() || !needs_own_name(path))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_commands(commands: &[&str]) -> HookPermissions {
        HookPermissions {
            commands: Some(commands.iter().map(|c| c.to_string()).collect()),
            ..Default::default()
        }
    }

    #[test]
    fn commands_match_whole_words_and_groups() {
        assert!(HookPermissions::default().allows_command("send"));
        let p = with_commands(&["inbox", "gmail draft"]);
        for allowed in ["inbox", "gmail draft create", "gmail draft list"] {
            assert!(p.allows_command(allowed), "{allowed}");
        }
        for refused in ["send", "gmail", "gmail search", "inbox2", "messages"] {
            assert!(!p.allows_command(refused), "{refused}");
        }
        assert!(!p.allows_command("gmail draft send"));
        let scheduled = with_commands(&["scheduled"]);
        assert!(scheduled.allows_command("scheduled edit"));
        assert!(!scheduled.allows_command("scheduled cancel"));
        assert!(!HookPermissions::default().allows_command("scheduled cancel"));
        assert!(with_commands(&["scheduled cancel"]).allows_command("scheduled cancel"));
        assert!(with_commands(&["gmail  draft send"]).allows_command("gmail draft send"));
        let unsubscribe = "gmail unsubscribe";
        assert!(!HookPermissions::default().allows_command(unsubscribe));
        assert!(!with_commands(&["gmail", "inbox"]).allows_command(unsubscribe));
        assert!(with_commands(&[unsubscribe]).allows_command(unsubscribe));
        for mark in ["read", "unread"] {
            assert!(!HookPermissions::default().allows_command(mark));
            assert!(!with_commands(&["archive", "inbox"]).allows_command(mark));
            assert!(with_commands(&[mark]).allows_command(mark));
        }
        assert!(!with_commands(&["read"]).allows_command("unread"));
        assert!(!with_commands(&["message"]).allows_command("messages"));
        assert!(!with_commands(&[]).allows_command("inbox"));
        assert!(!with_commands(&[" "]).allows_command("inbox"));
    }

    #[test]
    fn a_misspelled_key_or_an_empty_list_is_an_error() {
        assert!(toml::from_str::<HookPermissions>("command = [\"inbox\"]").is_err());
        for bad in [
            "commands = []",
            "connections = [\"\"]",
            "allowed_recipients = []",
            "answer_invitations = []",
        ] {
            let p: HookPermissions = toml::from_str(bad).unwrap();
            assert!(p.validate().is_err(), "{bad}");
        }
        let p: HookPermissions = toml::from_str("max_actions = 0\nallow_send = false").unwrap();
        assert!(p.validate().is_ok() && !p.is_empty());
    }

    #[test]
    fn an_unknown_invitation_answer_is_an_error() {
        let p: HookPermissions =
            toml::from_str("answer_invitations = [\"accept\", \"ignore\"]").unwrap();
        assert!(p.validate().is_ok());
        assert_eq!(
            p.answer_invitations.unwrap(),
            [InvitationAnswer::Accept, InvitationAnswer::Ignore]
        );
        let error = toml::from_str::<HookPermissions>("answer_invitations = [\"decline\"]")
            .unwrap_err()
            .to_string();
        for part in ["decline", "accept", "ignore"] {
            assert!(error.contains(part), "{error}");
        }
    }
}
