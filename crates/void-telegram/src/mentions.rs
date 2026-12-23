//! People mentioned in messages, received and sent.
//!
//! Telegram marks a part of the text: `@username`, or, for someone without a
//! username, any words, usually their name. Its servers turn every
//! `@username` of a message into a mention by themselves.

use grammers_tl_types as tl;

use void_core::mentions::{contains_mention, place_mentions, placeholder, Mentioned};

/// Between the `@` and the name of a username that must stay plain text: it
/// has no width and Telegram does not read the name through it.
const WORD_JOINER: char = '\u{2060}';
const USERNAME_LENGTH: std::ops::RangeInclusive<usize> = 4..=32;

/// The mentions of a received message. Only its text and its entities are
/// needed: a short update carries neither the chat nor the sender.
pub(crate) fn read(text: &str, entities: &[tl::enums::MessageEntity]) -> Vec<Mentioned> {
    use tl::enums::MessageEntity;
    let mut found: Vec<Mentioned> = Vec::new();
    for entity in entities {
        let mention = match entity {
            MessageEntity::Mention(e) => utf16_slice(text, e.offset, e.length)
                .filter(|raw| raw.starts_with('@'))
                .map(|raw| Mentioned::user(raw, raw.to_lowercase())),
            MessageEntity::MentionName(e) => utf16_slice(text, e.offset, e.length)
                .map(|raw| Mentioned::user(raw, e.user_id.to_string())),
            _ => None,
        };
        if let Some(mention) = mention.filter(|m| !found.contains(m)) {
            found.push(mention);
        }
    }
    found
}

/// Part of `text` given in UTF-16 units, as Telegram counts.
fn utf16_slice(text: &str, offset: i32, length: i32) -> Option<&str> {
    let start = usize::try_from(offset).ok()?;
    let end = start.checked_add(usize::try_from(length).ok()?)?;
    let mut units = 0;
    let (mut from, mut to) = (None, None);
    for (at, c) in text.char_indices().chain([(text.len(), '\0')]) {
        if units == start {
            from = Some(at);
        }
        if units == end {
            to = Some(at);
        }
        units += c.len_utf16();
    }
    text.get(from?..to?).filter(|part| !part.is_empty())
}

fn utf16_len(text: &str) -> i32 {
    text.encode_utf16().count() as i32
}

/// Someone to mention.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Person {
    /// `@username`: written in the text, it is enough.
    Username(String),
    /// A numeric id: needs an entity.
    Id(i64),
}

/// Read the id of someone to mention: `@username`, `username` or a numeric id.
pub fn parse_person(input: &str) -> anyhow::Result<Person> {
    let input = input.trim();
    if let Ok(id) = input.parse::<i64>() {
        anyhow::ensure!(id > 0, "cannot mention '{input}' on Telegram: it is a chat");
        return Ok(Person::Id(id));
    }
    let name = input.strip_prefix('@').unwrap_or(input);
    anyhow::ensure!(
        username_at(name) == Some(name),
        "'{input}' is not a Telegram username or numeric ID to mention"
    );
    Ok(Person::Username(format!("@{name}")))
}

/// The username `text` starts with.
fn username_at(text: &str) -> Option<&str> {
    let end = text
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .unwrap_or(text.len());
    let name = &text[..end];
    let letter = name.starts_with(|c: char| c.is_ascii_alphabetic());
    (letter && USERNAME_LENGTH.contains(&name.len())).then_some(name)
}

/// `text` in which only the usernames asked for notify someone, and those it
/// made plain. `@{<id>}` marks the place of a mention; a username without one
/// goes first. The places of numeric ids are left for [`with_entities`].
pub fn render_mentions(text: &str, mentions: &[(String, Person)]) -> (String, Vec<String>) {
    let asked: Vec<&str> = mentions
        .iter()
        .filter_map(|(_, person)| match person {
            Person::Username(name) => Some(name.as_str()),
            Person::Id(_) => None,
        })
        .collect();
    let mut plain: Vec<String> = Vec::new();
    let mut out = String::with_capacity(text.len());
    let mut before = None;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        // `me@example.com` and `t.me/@x` are not mentions.
        let starts = c == '@' && !before.is_some_and(|b: char| b.is_alphanumeric() || b == '_');
        out.push(c);
        rest = &rest[c.len_utf8()..];
        before = Some(c);
        let Some(name) = username_at(rest).filter(|_| starts) else {
            continue;
        };
        let username = format!("@{name}");
        if !asked.iter().any(|a| a.eq_ignore_ascii_case(&username)) {
            out.push(WORD_JOINER);
            if !plain.contains(&username) {
                plain.push(username);
            }
        }
    }
    let names: Vec<(String, String)> = mentions
        .iter()
        .filter_map(|(id, person)| match person {
            // Already written where it must be.
            Person::Username(name)
                if !out.contains(&placeholder(id))
                    && contains_mention(&out.to_lowercase(), &name.to_lowercase()) =>
            {
                None
            }
            Person::Username(name) => Some((id.clone(), name.clone())),
            Person::Id(_) => None,
        })
        .collect();
    (place_mentions(&out, &names).0, plain)
}

/// Put the names of people given by numeric id in `text`, with the entities
/// that notify them. `people`: id as asked for, name to show, user.
pub(crate) fn with_entities(
    text: &str,
    people: &[(String, String, tl::enums::InputUser)],
) -> (String, Vec<tl::enums::MessageEntity>) {
    let shown: Vec<(String, String)> = people
        .iter()
        .map(|(id, name, _)| (id.clone(), name.clone()))
        .collect();
    let (text, places) = place_mentions(text, &shown);
    let entities = places
        .into_iter()
        .map(|(index, range)| {
            tl::types::InputMessageEntityMentionName {
                offset: utf16_len(&text[..range.start]),
                length: utf16_len(&text[range]),
                user_id: people[index].2.clone(),
            }
            .into()
        })
        .collect();
    (text, entities)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mention(offset: i32, length: i32) -> tl::enums::MessageEntity {
        tl::types::MessageEntityMention { offset, length }.into()
    }

    #[test]
    fn mentions_are_read_from_the_entities() {
        // The emoji is two UTF-16 units.
        let text = "\u{1f600} @Bob_1 and Jean P. hi";
        let named = tl::types::MessageEntityMentionName {
            offset: 14,
            length: 7,
            user_id: 77,
        };
        let bold = tl::types::MessageEntityBold {
            offset: 0,
            length: 5,
        };
        let entities = [bold.into(), mention(3, 6), named.into(), mention(3, 6)];
        assert_eq!(
            read(text, &entities),
            [
                Mentioned::user("@Bob_1", "@bob_1"),
                Mentioned::user("Jean P.", "77"),
            ]
        );
        // Out of the text, or in the middle of a character.
        for (offset, length) in [(1, 3), (-1, 3), (3, 400), (3, 0), (i32::MAX, 2)] {
            assert_eq!(read(text, &[mention(offset, length)]), []);
        }
    }

    #[test]
    fn a_person_is_a_username_or_a_number() {
        assert_eq!(
            parse_person("bobby").unwrap(),
            Person::Username("@bobby".into())
        );
        assert_eq!(
            parse_person("@bobby").unwrap(),
            Person::Username("@bobby".into())
        );
        assert_eq!(parse_person(" 42 ").unwrap(), Person::Id(42));
        for wrong in ["-100123", "@a", "bob by", "all!", ""] {
            assert!(parse_person(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn only_the_usernames_asked_for_stay() {
        let bob = |id: &str| vec![(id.to_string(), parse_person(id).unwrap())];
        let (text, plain) = render_mentions("@Bobby and @alice, me@example.com", &bob("@bobby"));
        assert_eq!(text, "@Bobby and @\u{2060}alice, me@example.com");
        assert_eq!(plain, ["@alice"]);
        assert_eq!(
            render_mentions("hi @{bobby}!", &bob("bobby")).0,
            "hi @bobby!"
        );
        assert_eq!(render_mentions("hi", &bob("bobby")).0, "@bobby hi");
        assert_eq!(render_mentions("(@alice)", &[]).0, "(@\u{2060}alice)");
        assert_eq!(
            render_mentions("@ab 5@home", &[]),
            ("@ab 5@home".into(), vec![])
        );
        // A numeric id is placed by the connector.
        assert_eq!(render_mentions("hi @{42}", &bob("42")).0, "hi @{42}");
    }

    #[test]
    fn a_numeric_id_is_sent_as_an_entity() {
        let user: tl::enums::InputUser = tl::types::InputUser {
            user_id: 42,
            access_hash: 1,
        }
        .into();
        let people = [("42".to_string(), "Zo\u{e9}".to_string(), user.clone())];
        let (text, entities) = with_entities("\u{1f600} @{42}!", &people);
        assert_eq!(text, "\u{1f600} Zo\u{e9}!");
        let expected = tl::types::InputMessageEntityMentionName {
            offset: 3,
            length: 3,
            user_id: user,
        };
        assert_eq!(entities, [expected.into()]);
    }
}
