//! `[permissions]` of a hook: what its agent may do through void.
//!
//! Every setting narrows; an absent one restricts nothing. They are enforced
//! by void itself (commands, MCP tools), whatever the agent's own options.

use serde::{Deserialize, Serialize};

/// Unknown keys are an error: a misspelled one would silently lift a limit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookPermissions {
    /// Commands it may run: a full name (`gmail draft create`) or a group
    /// (`gmail draft`).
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
    /// Changes one run may make; `0` for none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_actions: Option<u32>,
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
        Ok(())
    }

    /// Whether the command `path` (`gmail draft create`) may run.
    pub fn allows_command(&self, path: &str) -> bool {
        self.commands.as_ref().is_none_or(|commands| {
            commands.iter().any(|allowed| {
                let mut words = path.split(' ');
                let mut allowed = allowed.split_whitespace().peekable();
                allowed.peek().is_some() && allowed.all(|word| words.next() == Some(word))
            })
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
        ] {
            let p: HookPermissions = toml::from_str(bad).unwrap();
            assert!(p.validate().is_err(), "{bad}");
        }
        let p: HookPermissions = toml::from_str("max_actions = 0\nallow_send = false").unwrap();
        assert!(p.validate().is_ok() && !p.is_empty());
    }
}
