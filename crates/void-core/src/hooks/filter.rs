//! Optional filters of a `new_message` trigger, checked by the daemon before
//! anything is queued.
//!
//! Values of one filter are ORed, filters are ANDed, an absent filter accepts
//! everything. A filter that cannot be evaluated (invalid regex, empty list,
//! unknown conversation) rejects the message: a broken filter must never turn
//! a narrow hook into one that runs for everything.

use serde::{Deserialize, Serialize};

use crate::models::{Conversation, ConversationKind, Message};

/// Filters of [`Trigger::NewMessage`](super::Trigger), next to `connector`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageFilter {
    /// Connection (account) that received the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    /// Sender addresses or connector-side IDs, `*` matching any text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Vec<String>>,
    /// Conversation IDs, void's or the connector's, `*` matching any text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<Vec<ConversationKind>>,
    /// Regular expression searched in the subject and in the body.
    #[serde(default, rename = "match", skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// Whether the message mentions the user, or a user group the user is in.
    /// A message of which void cannot tell is rejected either way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mentions_me: Option<bool>,
}

/// The filter that rejected a message, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    /// Field name in `[trigger]`.
    pub filter: &'static str,
    pub reason: String,
}

impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "`{}`: {}", self.filter, self.reason)
    }
}

fn reject(filter: &'static str, reason: impl Into<String>) -> Option<Rejection> {
    Some(Rejection {
        filter,
        reason: reason.into(),
    })
}

/// A [`MessageFilter`] checked and with its regex compiled.
#[derive(Debug)]
pub struct MessageMatcher<'a> {
    filter: &'a MessageFilter,
    regex: Option<regex::Regex>,
}

impl MessageFilter {
    /// Whether no filter is set.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Check the filters; the error says which one is wrong.
    pub fn validate(&self) -> Result<(), String> {
        self.compile().map(|_| ())
    }

    /// Check the filters and prepare them to be matched against messages.
    pub fn compile(&self) -> Result<MessageMatcher<'_>, String> {
        if self
            .connection
            .as_deref()
            .is_some_and(|c| c.trim().is_empty())
        {
            return Err("trigger filter `connection` is empty".into());
        }
        for (name, values) in [("from", &self.from), ("conversation", &self.conversation)] {
            let Some(values) = values else { continue };
            if values.is_empty() {
                return Err(format!(
                    "trigger filter `{name}` is an empty list: remove it to accept every message"
                ));
            }
            if values.iter().any(|v| v.trim().is_empty()) {
                return Err(format!("trigger filter `{name}` contains an empty value"));
            }
        }
        if self.kind.as_ref().is_some_and(Vec::is_empty) {
            return Err(
                "trigger filter `kind` is an empty list: remove it to accept every message".into(),
            );
        }
        let regex = match self.pattern.as_deref() {
            None => None,
            Some("") => return Err("trigger filter `match` is empty".into()),
            Some(pattern) => Some(
                regex::Regex::new(pattern)
                    .map_err(|e| format!("invalid regex in trigger filter `match`: {e}"))?,
            ),
        };
        Ok(MessageMatcher {
            filter: self,
            regex,
        })
    }
}

impl MessageMatcher<'_> {
    /// The first filter that rejects `msg`, `None` when all accept it.
    /// `conversation` is the message's conversation as stored; the mentions
    /// of `msg` are filled ([`Database::fill_mentions`]).
    ///
    /// [`Database::fill_mentions`]: crate::db::Database::fill_mentions
    pub fn rejection(
        &self,
        msg: &Message,
        conversation: Option<&Conversation>,
    ) -> Option<Rejection> {
        let f = self.filter;
        if let Some(wanted) = &f.connection {
            if !same_id(wanted, &msg.connection_id) {
                return reject(
                    "connection",
                    format!(
                        "the message was received by '{}', not '{wanted}'",
                        msg.connection_id
                    ),
                );
            }
        }
        if let Some(from) = &f.from {
            // Never `sender_name`: the sender chooses it.
            if !from.iter().any(|p| wildcard_match(p.trim(), &msg.sender)) {
                return reject(
                    "from",
                    format!("the sender is '{}', which matches no entry", msg.sender),
                );
            }
        }
        if let Some(ids) = &f.conversation {
            let external = conversation.map(|c| c.external_id.as_str());
            if !ids.iter().any(|id| {
                let id = id.trim();
                wildcard_match(id, &msg.conversation_id)
                    || external.is_some_and(|e| wildcard_match(id, e))
            }) {
                return reject(
                    "conversation",
                    format!(
                        "the message is in conversation '{}', which is not listed",
                        msg.conversation_id
                    ),
                );
            }
        }
        if let Some(kinds) = &f.kind {
            match conversation {
                Some(c) if kinds.contains(&c.kind) => {}
                Some(c) => {
                    return reject(
                        "kind",
                        format!(
                            "the conversation is of kind '{}', which is not listed",
                            c.kind
                        ),
                    )
                }
                None => return reject("kind", "the conversation is not in the store"),
            }
        }
        if let Some(regex) = &self.regex {
            let subject = msg
                .metadata
                .as_ref()
                .and_then(|m| m.get("subject"))
                .and_then(|s| s.as_str());
            if ![subject, msg.body.as_deref()]
                .into_iter()
                .flatten()
                .any(|text| regex.is_match(text))
            {
                return reject(
                    "match",
                    "neither the subject nor the body matches the regex",
                );
            }
        }
        if let Some(wanted) = f.mentions_me {
            let reason = match msg.mentions_me() {
                Some(said) if said == wanted => return None,
                Some(true) => "the message mentions you",
                Some(false) => "the message does not mention you",
                None => "void cannot tell whether the message mentions you",
            };
            return reject("mentions_me", reason);
        }
        None
    }
}

/// Same rule as `[hooks] allowed_recipients`: IDs compare case-insensitively.
fn same_id(wanted: &str, actual: &str) -> bool {
    wanted.trim().to_lowercase() == actual.trim().to_lowercase()
}

/// Case-insensitive match of the whole `text`, `*` standing for any text.
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern = pattern.to_lowercase();
    let text = text.trim().to_lowercase();
    let Some((prefix, rest)) = pattern.split_once('*') else {
        return pattern == text;
    };
    let Some(mut text) = text.strip_prefix(prefix) else {
        return false;
    };
    let (middle, suffix) = rest.rsplit_once('*').unwrap_or(("", rest));
    for part in middle.split('*') {
        match text.find(part) {
            Some(at) => text = &text[at + part.len()..],
            None => return false,
        }
    }
    text.ends_with(suffix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::make_conversation;

    fn list(values: &[&str]) -> Option<Vec<String>> {
        Some(values.iter().map(|s| s.to_string()).collect())
    }

    fn mail() -> Message {
        Message {
            sender: "Alice@Example.com".into(),
            sender_name: Some("bob@example.org".into()),
            body: Some("The site is down".into()),
            metadata: Some(serde_json::json!({ "subject": "URGENT: help" })),
            ..Message::new("gmail", "me@example.com", "c1", "m1", "ext-m1")
        }
    }

    /// Name of the filter that rejects [`mail`], sent in a DM.
    fn rejected_by(filter: &MessageFilter) -> Option<&'static str> {
        let mut conv = make_conversation("c1", "me@example.com", "EXT-C1");
        conv.kind = ConversationKind::Dm;
        filter
            .compile()
            .unwrap()
            .rejection(&mail(), Some(&conv))
            .map(|r| r.filter)
    }

    #[test]
    fn wildcards() {
        for (pattern, text, expected) in [
            ("alice@example.com", "ALICE@example.com", true),
            ("alice@example.com", "xalice@example.com", false),
            ("*@example.org", "bob@example.org", true),
            ("*@example.org", "bob@example.org.evil.com", false),
            ("*@example.org", "bob@notexample.org", false),
            ("alice@*", "alice@anything", true),
            ("a*c*e", "abcde", true),
            ("a*c*e", "aec", false),
            ("ab*ba", "aba", false),
            ("a**b", "ab", true),
            ("*", "", true),
            ("U0*", "u0123", true),
        ] {
            assert_eq!(wildcard_match(pattern, text), expected, "{pattern} {text}");
        }
    }

    #[test]
    fn mentions_me_needs_an_answer() {
        use crate::mentions::{Mention, MentionKind};
        let mention = |is_me| Mention {
            raw: Some("<@U1>".into()),
            kind: MentionKind::User,
            id: "U1".into(),
            name: None,
            is_me,
        };
        let accepts = |wanted, mentions: Option<Vec<Mention>>| {
            let filter = MessageFilter {
                mentions_me: Some(wanted),
                ..Default::default()
            };
            let msg = Message { mentions, ..mail() };
            let rejection = filter.compile().unwrap().rejection(&msg, None);
            assert!(rejection.as_ref().is_none_or(|r| r.filter == "mentions_me"));
            rejection.is_none()
        };
        let mine = vec![mention(None), mention(Some(true))];
        assert!(accepts(true, Some(mine.clone())));
        assert!(!accepts(false, Some(mine)));
        for not_me in [vec![], vec![mention(Some(false))]] {
            assert!(!accepts(true, Some(not_me.clone())));
            assert!(accepts(false, Some(not_me)));
        }
        for unknown in [None, Some(vec![mention(None)])] {
            assert!(!accepts(true, unknown.clone()));
            assert!(!accepts(false, unknown));
        }
    }

    #[test]
    fn no_filter_accepts_everything() {
        assert!(MessageFilter::default().is_empty());
        assert_eq!(rejected_by(&MessageFilter::default()), None);
    }

    #[test]
    fn values_are_ored_and_filters_anded() {
        let mut f = MessageFilter {
            connection: Some("me@example.com".into()),
            from: list(&["carol@example.com", "*@example.com"]),
            conversation: list(&["other", "ext-c1"]),
            kind: Some(vec![ConversationKind::Group, ConversationKind::Dm]),
            pattern: Some("(?i)urgent|outage".into()),
            mentions_me: None,
        };
        assert_eq!(rejected_by(&f), None);
        f.conversation = list(&["c1"]);
        assert_eq!(rejected_by(&f), None, "void's own ID works too");
        f.conversation = list(&["ext-*1"]);
        assert_eq!(rejected_by(&f), None, "a wildcard");

        let bad = |change: fn(&mut MessageFilter)| {
            let mut f = f.clone();
            change(&mut f);
            rejected_by(&f)
        };
        assert_eq!(
            bad(|f| f.connection = Some("work".into())),
            Some("connection")
        );
        assert_eq!(bad(|f| f.from = list(&["carol@*"])), Some("from"));
        assert_eq!(
            bad(|f| f.conversation = list(&["c2"])),
            Some("conversation")
        );
        assert_eq!(
            bad(|f| f.kind = Some(vec![ConversationKind::Channel])),
            Some("kind")
        );
        assert_eq!(bad(|f| f.pattern = Some("outage".into())), Some("match"));
    }

    #[test]
    fn display_name_never_matches() {
        let f = MessageFilter {
            from: list(&["bob@example.org"]),
            ..Default::default()
        };
        assert_eq!(rejected_by(&f), Some("from"));
    }

    #[test]
    fn match_looks_at_the_body_too() {
        let f = MessageFilter {
            pattern: Some("site is down$".into()),
            ..Default::default()
        };
        assert_eq!(rejected_by(&f), None);
    }

    #[test]
    fn unknown_conversation_is_rejected_by_kind() {
        let f = MessageFilter {
            kind: Some(vec![ConversationKind::Dm]),
            ..Default::default()
        };
        let rejection = f.compile().unwrap().rejection(&mail(), None).unwrap();
        assert_eq!(rejection.filter, "kind");
    }

    #[test]
    fn invalid_filters_are_refused() {
        for (toml, expected) in [
            ("match = '('", "invalid regex"),
            ("match = ''", "`match` is empty"),
            ("from = []", "`from` is an empty list"),
            ("from = ['a', ' ']", "`from` contains an empty value"),
            ("conversation = []", "`conversation` is an empty list"),
            ("kind = []", "`kind` is an empty list"),
            ("connection = ''", "`connection` is empty"),
        ] {
            let f: MessageFilter = toml::from_str(toml).unwrap();
            let err = f.validate().unwrap_err();
            assert!(err.contains(expected), "{toml}: {err}");
        }
        assert!(toml::from_str::<MessageFilter>("kind = ['dms']").is_err());
    }
}
