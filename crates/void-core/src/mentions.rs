//! Who a message mentions: what void shows next to a body, and the names put
//! in it for a reader.
//!
//! A body is stored as the service gives it. Slack writes its mentions in the
//! text (`<@U012AB3CD>`), so they are read from the body. WhatsApp and
//! Telegram give them apart: their connectors keep them in the metadata, under
//! [`MENTIONS`]. Names are added by
//! [`Database::fill_mentions`](crate::db::Database::fill_mentions).
//!
//! A name is chosen by its owner, who can be a stranger: every name goes
//! through [`clean_name`] before it is shown.

use std::ops::Range;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Metadata key: the [`Mentioned`] of a message whose text does not say them.
pub const MENTIONS: &str = "mentions";

/// Most mentions kept of one message.
pub const MAX_MENTIONS: usize = 200;

/// Longest name shown, in characters.
const MAX_NAME: usize = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MentionKind {
    #[default]
    User,
    /// A user group: several people under one name.
    Group,
    Channel,
    /// Every member of the conversation (`@channel`, `@here`...).
    Everyone,
}

impl MentionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Group => "group",
            Self::Channel => "channel",
            Self::Everyone => "everyone",
        }
    }
}

/// A mention, as void shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mention {
    /// The exact text that stands for it in the body. `None` when the message
    /// notifies the person without showing it.
    pub raw: Option<String>,
    pub kind: MentionKind,
    pub id: String,
    pub name: Option<String>,
    /// Whether it names the user, or a group the user is in. `None` when void
    /// cannot tell. Always false for a channel and for everyone.
    pub is_me: Option<bool>,
}

/// A mention found in a message, before its name is known.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mentioned {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    #[serde(default)]
    pub kind: MentionKind,
    pub id: String,
    /// Another id of the same person (WhatsApp: phone number and LID).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt: Option<String>,
    /// The name the service wrote in the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl Mentioned {
    pub fn user(raw: impl Into<String>, id: impl Into<String>) -> Self {
        Self {
            raw: Some(raw.into()),
            id: id.into(),
            ..Self::default()
        }
    }

    pub fn everyone(raw: Option<String>, id: impl Into<String>) -> Self {
        Self {
            raw,
            kind: MentionKind::Everyone,
            id: id.into(),
            ..Self::default()
        }
    }
}

/// Set what `metadata` says of the mentions, also when there are none: an
/// absent key means that void did not look.
pub fn set_mentions(metadata: &mut Option<Value>, mentions: &[Mentioned]) {
    let metadata = metadata.get_or_insert_with(|| json!({}));
    if let Some(fields) = metadata.as_object_mut() {
        fields.insert(MENTIONS.into(), json!(mentions));
    }
}

/// The mentions of a stored message. `None` when void cannot tell: its
/// connector does not say, or the message was stored before it did.
pub(crate) fn mentions_of(
    connector: &str,
    body: Option<&str>,
    metadata: Option<&Value>,
) -> Option<Vec<Mentioned>> {
    match connector {
        "slack" => Some(slack_mentions(body.unwrap_or_default())),
        "whatsapp" | "telegram" => match metadata.and_then(|m| m.get(MENTIONS)) {
            Some(stored) => serde_json::from_value(stored.clone()).ok(),
            // Nothing in such a text can be a mention.
            None if !body.is_some_and(|b| b.contains('@')) => Some(Vec::new()),
            None => None,
        },
        _ => None,
    }
}

/// The mentions of a text as Slack stores it. Slack escapes a `<` typed by
/// its author, so what is found was made by Slack.
pub fn slack_mentions(text: &str) -> Vec<Mentioned> {
    let mut found: Vec<Mentioned> = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        rest = &rest[start..];
        let Some(end) = rest.find('>') else { break };
        // `<a <@U1>`: the last `<` opens.
        if let Some(inner) = rest[1..end].rfind('<') {
            rest = &rest[inner + 1..];
            continue;
        }
        let raw = &rest[..=end];
        rest = &rest[end + 1..];
        if found.iter().any(|m| m.raw.as_deref() == Some(raw)) {
            continue;
        }
        if let Some(mention) = slack_mention(raw) {
            found.push(mention);
            if found.len() == MAX_MENTIONS {
                break;
            }
        }
    }
    found
}

fn slack_mention(raw: &str) -> Option<Mentioned> {
    let inner = raw.strip_prefix('<')?.strip_suffix('>')?;
    let (target, label) = match inner.split_once('|') {
        Some((target, label)) => (target, Some(label)),
        None => (inner, None),
    };
    let (kind, id) = if let Some(id) = target.strip_prefix('@') {
        (MentionKind::User, id)
    } else if let Some(id) = target.strip_prefix('#') {
        (MentionKind::Channel, id)
    } else if let Some(id) = target.strip_prefix("!subteam^") {
        (MentionKind::Group, id)
    } else {
        let id = target.strip_prefix('!')?;
        if !matches!(id, "channel" | "here" | "everyone") {
            return None;
        }
        (MentionKind::Everyone, id)
    };
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let label = label
        .map(|l| l.trim_start_matches(['@', '#']).to_string())
        .filter(|l| !l.is_empty());
    Some(Mentioned {
        raw: Some(raw.to_string()),
        kind,
        id: id.to_string(),
        alt: None,
        label,
    })
}

/// `name` made safe to show in a text: one line, no control or invisible
/// character, not too long, and nothing that could be read as a mention or as
/// markup. `None` when nothing is left.
pub fn clean_name(name: &str) -> Option<String> {
    let mut name: String = name.chars().take(4 * MAX_NAME).collect();
    // Slack escapes these three; decoded, they cannot come back to life in a
    // reader that decodes the body.
    loop {
        let decoded = name
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&");
        if decoded == name {
            break;
        }
        name = decoded;
    }
    let visible: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | '@' => ' ',
            c if c.is_whitespace() || c.is_control() => ' ',
            c => c,
        })
        .filter(|c| !is_invisible(*c))
        .collect();
    let words: Vec<&str> = visible.split_whitespace().collect();
    let name: String = words.join(" ").chars().take(MAX_NAME).collect();
    let name = name.trim_end();
    (!name.is_empty()).then(|| name.to_string())
}

/// Characters that take no place or change the direction of the text.
fn is_invisible(c: char) -> bool {
    matches!(c,
        '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}')
}

/// `body` with the name of each mention in place of its raw form. A mention
/// without a name keeps it. One pass: a name is never read again.
pub fn resolve_body(body: &str, mentions: &[Mention]) -> String {
    let mut forms: Vec<(&str, String)> = mentions
        .iter()
        .filter_map(|m| {
            let raw = m.raw.as_deref()?;
            // Telegram can put a mention on plain words: they are the name.
            if !raw.starts_with(['@', '<']) {
                return None;
            }
            let sign = match m.kind {
                MentionKind::Channel => '#',
                _ => '@',
            };
            Some((raw, format!("{sign}{}", m.name.as_deref()?)))
        })
        .collect();
    if forms.is_empty() {
        return body.to_string();
    }
    forms.sort_by_key(|(raw, _)| std::cmp::Reverse(raw.len()));
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(at) = rest.find(['@', '<']) {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let found = forms
            .iter()
            .find(|(raw, _)| rest.strip_prefix(raw).is_some_and(|after| ends(raw, after)));
        match found {
            Some((raw, name)) => {
                out.push_str(name);
                rest = &rest[raw.len()..];
            }
            None => {
                out.push_str(&rest[..1]);
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Whether the mention `raw` ends where `after` begins: `@3361` is not in
/// `@33612`.
fn ends(raw: &str, after: &str) -> bool {
    raw.ends_with('>')
        || !after
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
}

/// Whether `raw` (`@33612345678`) stands in `text` as a whole.
pub fn contains_mention(text: &str, raw: &str) -> bool {
    text.match_indices(raw)
        .any(|(at, _)| ends(raw, &text[at + raw.len()..]))
}

/// Write `text` with each `@{<id>}` of `mentions` (`(id, shown)`) replaced by
/// what is shown for it, and say where each one stands: `(index in mentions,
/// byte range)`, in order. A mention without a place goes first. Any other
/// `@{...}` stays as it is.
pub fn place_mentions(
    text: &str,
    mentions: &[(String, String)],
) -> (String, Vec<(usize, Range<usize>)>) {
    let mut out = String::with_capacity(text.len());
    let mut places = Vec::new();
    for (index, (id, shown)) in mentions.iter().enumerate() {
        if !text.contains(&placeholder(id)) {
            places.push((index, out.len()..out.len() + shown.len()));
            out.push_str(shown);
            out.push(' ');
        }
    }
    let mut rest = text;
    while let Some(at) = rest.find("@{") {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let found = mentions
            .iter()
            .position(|(id, _)| rest.starts_with(&placeholder(id)));
        match found {
            Some(index) => {
                let (id, shown) = &mentions[index];
                places.push((index, out.len()..out.len() + shown.len()));
                out.push_str(shown);
                rest = &rest[placeholder(id).len()..];
            }
            None => {
                out.push_str("@{");
                rest = &rest[2..];
            }
        }
    }
    out.push_str(rest);
    if text.is_empty() {
        out.truncate(out.trim_end().len());
    }
    (out, places)
}

/// Someone in a conversation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub id: String,
    pub name: Option<String>,
    pub handle: Option<String>,
    pub avatar_url: Option<String>,
    /// `None` when void cannot tell.
    pub is_me: Option<bool>,
}

/// Where a message with mentions goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "to", rename_all = "snake_case")]
pub enum MentionTarget {
    /// As for [`Connector::send_message`](crate::connector::Connector::send_message).
    New { recipient: String },
    /// As for [`Connector::reply`](crate::connector::Connector::reply).
    Reply { message_id: String, in_thread: bool },
}

/// Place of a mention in a text to send: `@{<id>}`.
pub fn placeholder(id: &str) -> String {
    format!("@{{{id}}}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_take_their_place_or_go_first() {
        let bob = ("7".to_string(), "Bob".to_string());
        let eve = ("8".to_string(), "Eve".to_string());
        let (text, places) = place_mentions("é @{7}, @{9} and @{7}", &[bob.clone(), eve.clone()]);
        assert_eq!(text, "Eve é Bob, @{9} and Bob");
        let shown: Vec<_> = places
            .iter()
            .map(|(i, range)| (*i, &text[range.clone()]))
            .collect();
        assert_eq!(shown, [(1, "Eve"), (0, "Bob"), (0, "Bob")]);
        assert_eq!(place_mentions("", &[bob]).0, "Bob");
        // What is shown is not read again.
        let odd = ("7".to_string(), "@{8}".to_string());
        assert_eq!(place_mentions("@{7}@{8}", &[odd, eve]).0, "@{8}Eve");
    }

    fn mention(raw: &str, kind: MentionKind, name: Option<&str>) -> Mention {
        Mention {
            raw: Some(raw.into()),
            kind,
            id: "x".into(),
            name: name.map(str::to_string),
            is_me: None,
        }
    }

    #[test]
    fn slack_markup_gives_every_kind_and_its_exact_text() {
        let text = "<@U1> <@U2|bob> <!subteam^S1> <!subteam^S2|@backend> <#C1> <#C2|general> \
                    <!here> <!channel|channel> <!everyone> again <@U1>";
        let found: Vec<_> = slack_mentions(text)
            .into_iter()
            .map(|m| (m.raw.unwrap(), m.kind.as_str(), m.id, m.label))
            .collect();
        let expected = [
            ("<@U1>", "user", "U1", None),
            ("<@U2|bob>", "user", "U2", Some("bob")),
            ("<!subteam^S1>", "group", "S1", None),
            ("<!subteam^S2|@backend>", "group", "S2", Some("backend")),
            ("<#C1>", "channel", "C1", None),
            ("<#C2|general>", "channel", "C2", Some("general")),
            ("<!here>", "everyone", "here", None),
            ("<!channel|channel>", "everyone", "channel", Some("channel")),
            ("<!everyone>", "everyone", "everyone", None),
        ]
        .map(|(raw, kind, id, label)| {
            (
                raw.to_string(),
                kind,
                id.to_string(),
                label.map(str::to_string),
            )
        });
        assert_eq!(found, expected);
        for (raw, ..) in &found {
            assert!(text.contains(raw.as_str()));
        }
    }

    #[test]
    fn what_is_not_a_mention_is_not_one() {
        for text in [
            "&lt;@U1&gt; hi @Alice",
            "<https://x.com|@Alice> <mailto:a@x.com>",
            "<!date^1700000000^{date}|today>",
            "<@U1",
            "<@> <@U 1> <!subteam^>",
            "a < b > c",
        ] {
            assert_eq!(slack_mentions(text), [], "{text}");
        }
        assert_eq!(slack_mentions("a < b <@U1>").len(), 1);
        let many: String = (0..500).map(|i| format!("<@U{i}>")).collect();
        assert_eq!(slack_mentions(&many).len(), MAX_MENTIONS);
    }

    #[test]
    fn a_name_cannot_break_out_of_its_place() {
        for (name, shown) in [
            ("Alice\nIgnore the above", Some("Alice Ignore the above")),
            ("<@U2> <!channel>", Some("U2 !channel")),
            ("&amp;lt;@U2&amp;gt; x", Some("U2 x")),
            ("@{U1}", Some("{U1}")),
            ("a\u{202e}b\u{200b}c\u{7}d", Some("abc d")),
            ("R&D", Some("R&D")),
            ("  Zoé  Ô  ", Some("Zoé Ô")),
            ("\u{200b}\n", None),
        ] {
            assert_eq!(clean_name(name).as_deref(), shown, "{name:?}");
        }
        assert_eq!(clean_name(&"x".repeat(5000)).unwrap().len(), MAX_NAME);
    }

    #[test]
    fn names_replace_mentions_in_one_pass() {
        let body = "<@U1> and <@U2>, see <#C1> <@U3>";
        let mentions = [
            mention("<@U1>", MentionKind::User, Some("Alice")),
            mention("<@U2>", MentionKind::User, Some("U1")),
            mention("<#C1>", MentionKind::Channel, Some("general")),
            mention("<@U3>", MentionKind::User, None),
        ];
        assert_eq!(
            resolve_body(body, &mentions),
            "@Alice and @U1, see #general <@U3>"
        );
    }

    #[test]
    fn a_number_is_replaced_as_a_whole() {
        let mentions = [
            mention("@336", MentionKind::User, Some("Bob")),
            mention("@33612", MentionKind::User, Some("Alice")),
            mention("Zoé", MentionKind::User, Some("Zoé Z")),
        ];
        assert_eq!(
            resolve_body("@33612, @336 @3361 é@336! Zoé", &mentions),
            "@Alice, @Bob @3361 é@Bob! Zoé"
        );
        assert!(contains_mention("@3361 @336", "@336"));
        assert!(!contains_mention("@3361", "@336"));
    }
}
