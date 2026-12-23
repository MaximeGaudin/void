//! Text side of the search: query terms, comparison of names, attachments
//! and snippets. The functions registered here are called from the SQL of
//! [`super::search`]; none of them writes or reaches outside its arguments.

use std::collections::HashSet;

use rusqlite::functions::{Context, FunctionFlags};
use rusqlite::Connection;
use serde::Serialize;
use serde_json::Value;
use unicode_normalization::UnicodeNormalization;

use crate::error::DbError;

/// Make the search functions available on a connection.
pub(super) fn register_functions(conn: &Connection) -> Result<(), DbError> {
    let flags = FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_INNOCUOUS;
    // void_fold(text): `text` without case and accents.
    conn.create_scalar_function("void_fold", 1, flags, |ctx| {
        Ok(text(ctx, 0).map(|t| fold(&t)))
    })?;
    // void_is_address(sender, folded): see `is_address`.
    conn.create_scalar_function("void_is_address", 2, flags, |ctx| {
        Ok(match (text(ctx, 0), text(ctx, 1)) {
            (Some(sender), Some(wanted)) => is_address(&fold(&sender), &wanted),
            _ => false,
        })
    })?;
    // void_has_file(media_type, metadata, image_only)
    conn.create_scalar_function("void_has_file", 3, flags, |ctx| {
        let image_only: bool = ctx.get(2)?;
        let (media, metadata) = (text(ctx, 0), text(ctx, 1));
        Ok(has_file(media.as_deref(), &json(metadata), image_only))
    })?;
    // void_file_named(media_type, metadata, folded)
    conn.create_scalar_function("void_file_named", 3, flags, |ctx| {
        let (media, metadata) = (text(ctx, 0), text(ctx, 1));
        let wanted = text(ctx, 2).unwrap_or_default();
        Ok(file_names(media.as_deref(), &json(metadata))
            .iter()
            .any(|name| fold(name).contains(&wanted)))
    })?;
    Ok(())
}

/// A text argument; NULL and values that are not UTF-8 text are `None`.
fn text(ctx: &Context<'_>, index: usize) -> Option<String> {
    ctx.get::<Option<String>>(index).ok().flatten()
}

fn json(metadata: Option<String>) -> Value {
    metadata
        .and_then(|m| serde_json::from_str(&m).ok())
        .unwrap_or_default()
}

/// `text` in lower case, without accents, for comparisons: `Éloïse` and
/// `eloise` give the same result. Only the marks of Latin, Greek and Cyrillic
/// letters are removed; those of other scripts change the word.
pub(super) fn fold(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    text.nfkd()
        .flat_map(char::to_lowercase)
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .collect()
}

/// Whether `sender` is, or has as a whole part, the address or id `wanted`
/// (both folded). `33612345678` finds `33612345678@s.whatsapp.net` and not
/// `336123456789@…`. A complete address (`alice@example.com`) must be the
/// whole sender: `big.alice@example.com` is someone else.
fn is_address(sender: &str, wanted: &str) -> bool {
    if wanted.is_empty() {
        return false;
    }
    let trimmed = wanted.trim_matches('@');
    if trimmed.contains('@') {
        return sender == wanted;
    }
    let (first, last) = (wanted.chars().next(), wanted.chars().next_back());
    let joins = |a: Option<char>, b: Option<char>| {
        a.is_some_and(char::is_alphanumeric) && b.is_some_and(char::is_alphanumeric)
    };
    sender.match_indices(wanted).any(|(at, _)| {
        let before = sender[..at].chars().next_back();
        let after = sender[at + wanted.len()..].chars().next();
        !joins(before, first) && !joins(last, after)
    })
}

/// The objects of a message's metadata that describe an attached file:
/// `files[]` (Slack), `attachments[]` (Gmail, iMessage, LinkedIn), or the
/// metadata itself (WhatsApp, Telegram, LinkedIn through Unipile).
fn files<'a>(media_type: Option<&str>, metadata: &'a Value) -> Vec<&'a Value> {
    let mut found: Vec<&Value> = ["files", "attachments"]
        .iter()
        .filter_map(|key| metadata.get(key)?.as_array())
        .flatten()
        .collect();
    if found.is_empty() && is_file_type(media_type) && metadata.is_object() {
        found.push(metadata);
    }
    found
}

/// Media types that are a file. Stickers, polls, places, calls... are not.
fn is_file_type(media_type: Option<&str>) -> bool {
    matches!(
        media_type,
        Some("image" | "video" | "audio" | "document" | "file")
    )
}

fn has_file(media_type: Option<&str>, metadata: &Value, image_only: bool) -> bool {
    if !image_only {
        return is_file_type(media_type) || !files(media_type, metadata).is_empty();
    }
    let is_image = |file: &Value| {
        ["mimetype", "mime_type"]
            .iter()
            .filter_map(|key| file.get(key)?.as_str())
            .any(|mime| mime.to_ascii_lowercase().starts_with("image/"))
            || file.get("type").and_then(Value::as_str) == Some("image")
    };
    media_type == Some("image") || files(media_type, metadata).into_iter().any(is_image)
}

/// The names of the attached files, as each connector stores them.
fn file_names<'a>(media_type: Option<&str>, metadata: &'a Value) -> Vec<&'a str> {
    files(media_type, metadata)
        .into_iter()
        .flat_map(|file| {
            ["name", "title", "file_name", "transfer_name", "filename"]
                .iter()
                .filter_map(|key| file.get(key)?.as_str())
        })
        // iMessage stores the path on disk: its directories are not a name.
        .map(|name| match name.rsplit_once('/') {
            Some((_, last)) if name.starts_with(['/', '~']) => last,
            _ => name,
        })
        .collect()
}

/// One term of a query: a word, or the content of a pair of double quotes.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Term {
    pub text: String,
    pub phrase: bool,
}

/// Split a query into words and `"exact phrases"`. A phrase starts at the
/// beginning of a word; any other double quote is an ordinary character.
pub(super) fn parse_query(query: &str) -> Vec<Term> {
    // SQLite ends an FTS5 expression at the first NUL.
    let query = query.replace('\0', " ");
    let mut terms = Vec::new();
    let mut rest = query.trim_start();
    while !rest.is_empty() {
        let phrase = rest
            .strip_prefix('"')
            .and_then(|r| r.split_once('"'))
            .filter(|(inside, _)| !inside.trim().is_empty());
        let (text, phrase, after) = match phrase {
            Some((inside, after)) => (inside, true, after),
            None => {
                let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                (&rest[..end], false, &rest[end..])
            }
        };
        terms.push(Term {
            text: text.to_string(),
            phrase,
        });
        rest = after.trim_start();
    }
    terms
}

/// The FTS5 expression of these terms: all of them must be found. Each one is
/// an FTS5 string, so nothing in it is read as an operator, a column or a
/// wildcard. With `prefix`, the last word may be the start of a longer one (a
/// closed phrase stays exact).
pub(super) fn fts5_query(terms: &[Term], prefix: bool) -> String {
    if terms.is_empty() {
        return "\"\"".to_string();
    }
    let mut query = terms
        .iter()
        .map(|t| format!("\"{}\"", t.text.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ");
    if prefix && terms.last().is_some_and(|t| !t.phrase) {
        query.push('*');
    }
    query
}

/// A range of characters (Unicode code points, not bytes); `end` is exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

/// A part of a message's body around the first match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Snippet {
    /// Copied from the body as it is.
    pub text: String,
    /// Where `text` starts in the body, in characters.
    pub offset: usize,
    /// The matches, in characters from the start of `text`.
    pub matches: Vec<Span>,
}

/// Longest snippet, in characters.
const SNIPPET_LEN: usize = 160;
/// Characters kept before the first match.
const SNIPPET_LEAD: usize = 40;

/// A character that none of `bodies` contains, to mark the matches in them.
pub(super) fn unused_marker<'a>(bodies: impl Iterator<Item = &'a &'a str>) -> Option<char> {
    let private = '\u{e000}'..='\u{f8ff}';
    let used: HashSet<char> = bodies
        .flat_map(|body| body.chars())
        .filter(|c| private.contains(c))
        .collect();
    private.clone().find(|c| !used.contains(c))
}

/// Positions of the matches in `body`, from a copy of it with `marker` before
/// and after each one. Stops where the copy differs from the body: FTS5 cuts
/// it at the first NUL.
pub(super) fn spans(body: &str, marked: &str, marker: char) -> Vec<Span> {
    let mut spans = Vec::new();
    let mut open = None;
    let mut position = 0;
    let mut original = body.chars();
    for c in marked.chars() {
        if c == marker {
            match open.take() {
                Some(start) => spans.push(Span {
                    start,
                    end: position,
                }),
                None => open = Some(position),
            }
        } else if original.next() == Some(c) {
            position += 1;
        } else {
            break;
        }
    }
    spans
}

/// The snippet of `body` around the first of `spans`, or its beginning. It is
/// cut between words when possible.
pub(super) fn snippet(body: &str, spans: &[Span]) -> Snippet {
    let first = spans.first().copied().unwrap_or(Span { start: 0, end: 0 });
    let from = first.start.saturating_sub(SNIPPET_LEAD);
    // From `from` on, with one character more than the snippet can hold.
    let window: Vec<char> = body.chars().skip(from).take(SNIPPET_LEN + 1).collect();
    let mut start = 0;
    if from > 0 {
        let lead = &window[..first.start - from];
        start = lead
            .iter()
            .position(|c| c.is_whitespace())
            .map_or(0, |i| i + 1);
    }
    let mut end = window.len();
    if end > SNIPPET_LEN {
        let min = (first.end - from).clamp(start + 1, SNIPPET_LEN);
        end = window[min..=SNIPPET_LEN]
            .iter()
            .rposition(|c| c.is_whitespace())
            .map_or(SNIPPET_LEN, |i| min + i);
    }
    let (offset, limit) = (from + start, from + end);
    Snippet {
        text: window[start..end].iter().collect(),
        offset,
        matches: spans
            .iter()
            .filter(|s| s.start < limit)
            .map(|s| Span {
                start: s.start - offset,
                end: s.end.min(limit) - offset,
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn query(q: &str) -> String {
        fts5_query(&parse_query(q), false)
    }

    #[test]
    fn terms_are_quoted_so_that_no_operator_is_left() {
        for (input, expected) in [
            ("hello", r#""hello""#),
            ("hello    world", r#""hello" "world""#),
            ("@MadMax hello", r#""@MadMax" "hello""#),
            ("test*", r#""test*""#),
            ("-excluded +required", r#""-excluded" "+required""#),
            ("this AND that", r#""this" "AND" "that""#),
            ("NOT", r#""NOT""#),
            ("NEAR(a b, 5)", r#""NEAR(a" "b," "5)""#),
            ("(hello OR world)", r#""(hello" "OR" "world)""#),
            ("body:secret", r#""body:secret""#),
            ("{hello} ^prefix", r#""{hello}" "^prefix""#),
            ("", r#""""#),
            ("   ", r#""""#),
            ("café 会議 📄", r#""café" "会議" "📄""#),
            (
                "'; DROP TABLE messages; --",
                r#""';" "DROP" "TABLE" "messages;" "--""#,
            ),
            ("hello\0world", r#""hello" "world""#),
        ] {
            assert_eq!(query(input), expected, "{input:?}");
        }
    }

    #[test]
    fn double_quotes_make_phrases() {
        for (input, expected) in [
            (r#"say "hi""#, r#""say" "hi""#),
            (r#""weekly report" bob"#, r#""weekly report" "bob""#),
            (r#""a b""c d"e"#, r#""a b" "c d" "e""#),
            // A quote that opens nothing is an ordinary character.
            (r#""weekly report"#, r#""""weekly" "report""#),
            (r#"5"x7" print"#, r#""5""x7""" "print""#),
            (r#"" OR body:*"#, r#""""" "OR" "body:*""#),
            (r#""" x"#, r#""""""" "x""#),
        ] {
            assert_eq!(query(input), expected, "{input:?}");
        }
    }

    #[test]
    fn prefix_applies_to_the_last_word_only() {
        let q = |s| fts5_query(&parse_query(s), true);
        assert_eq!(q("weekly rep"), r#""weekly" "rep"*"#);
        assert_eq!(q(r#""weekly rep""#), r#""weekly rep""#);
        assert_eq!(q("a* b*"), r#""a*" "b*"*"#);
        assert_eq!(q(""), r#""""#);
    }

    #[test]
    fn fold_removes_case_and_accents() {
        assert_eq!(fold("Éloïse MÜLLER"), "eloise muller");
        assert_eq!(fold("E\u{301}loi\u{308}se"), "eloise");
        // A dakuten makes another letter: not an accent.
        assert_ne!(fold("ば"), fold("は"));
    }

    #[test]
    fn addresses_match_whole_parts() {
        for (sender, wanted, expected) in [
            ("alice@example.com", "alice@example.com", true),
            ("big.alice@example.com", "alice@example.com", false),
            ("malice@example.com", "alice", false),
            ("alice.b@example.com", "alice", true),
            ("alice@example.com", "@example.com", true),
            ("alice@example.com", "alice@", true),
            ("33612345678@s.whatsapp.net", "33612345678", true),
            ("336123456789@s.whatsapp.net", "33612345678", false),
            ("+33612345678", "33612345678", true),
            ("u123", "u12", false),
            ("u123", "", false),
        ] {
            assert_eq!(is_address(sender, wanted), expected, "{sender} {wanted}");
        }
    }

    /// The metadata each connector stores.
    #[test]
    fn files_of_every_connector() {
        let slack = json!({"channel_name": "budget.pdf",
            "files": [{"name": "plan.pdf", "title": "The plan", "mimetype": "application/pdf"},
                      {"name": "b.png", "mimetype": "image/png"}]});
        let gmail = json!({"subject": "x",
            "attachments": [{"filename": "cv.pdf", "mime_type": "application/pdf"}]});
        let imessage = json!({"attachments": [{"guid": "g", "transfer_name": "IMG_1.HEIC",
            "filename": "~/Library/Messages/Attachments/ab/IMG_1.HEIC", "mime_type": "image/heic"}]});
        let whatsapp = json!({"media_type": "document", "file_name": "bill.pdf",
            "mimetype": "application/pdf"});
        let telegram = json!({"type": "document", "file_name": "p.jpg", "mime_type": "image/jpeg"});
        let sticker = json!({"mimetype": "image/webp"});
        let meeting = json!({"title": "Weekly", "url": "https://x"});
        for (media, metadata, file, image, names) in [
            (
                Some("document"),
                &slack,
                true,
                true,
                vec!["plan.pdf", "The plan", "b.png"],
            ),
            (None, &gmail, true, false, vec!["cv.pdf"]),
            (
                Some("image"),
                &imessage,
                true,
                true,
                vec!["IMG_1.HEIC", "IMG_1.HEIC"],
            ),
            (Some("document"), &whatsapp, true, false, vec!["bill.pdf"]),
            (Some("document"), &telegram, true, true, vec!["p.jpg"]),
            (Some("sticker"), &sticker, false, false, vec![]),
            (None, &meeting, false, false, vec![]),
            (Some("image"), &Value::Null, true, true, vec![]),
        ] {
            assert_eq!(has_file(media, metadata, false), file, "{metadata}");
            assert_eq!(has_file(media, metadata, true), image, "{metadata}");
            assert_eq!(file_names(media, metadata), names, "{metadata}");
        }
    }

    #[test]
    fn spans_count_characters() {
        let body = "Élodie 👩‍👩‍👧 a payé la café-crème";
        let marked = "Élodie 👩‍👩‍👧 a \u{e000}payé\u{e000} la café-\u{e000}crème\u{e000}";
        let found = spans(body, marked, '\u{e000}');
        let chars: Vec<char> = body.chars().collect();
        let texts: Vec<String> = found
            .iter()
            .map(|s| chars[s.start..s.end].iter().collect())
            .collect();
        assert_eq!(texts, ["payé", "crème"]);
        // The copy was cut at a NUL: the matches before it are kept.
        assert_eq!(spans("a b\0 c", "|a| |b", '|'), [Span { start: 0, end: 1 }]);
    }

    #[test]
    fn markers_in_the_body_are_not_used() {
        assert_eq!(unused_marker(["x"].iter()), Some('\u{e000}'));
        let taken = ["\u{e000}", "a\u{e001}"];
        assert_eq!(unused_marker(taken.iter()), Some('\u{e002}'));
    }

    #[test]
    fn long_bodies_are_cut_between_words_around_the_first_match() {
        let body = format!("{}éclair {}", "où ".repeat(100), "là ".repeat(100));
        let s = snippet(
            &body,
            &[
                Span {
                    start: 300,
                    end: 306,
                },
                Span {
                    start: 600,
                    end: 602,
                },
            ],
        );
        assert!(s.text.chars().count() <= SNIPPET_LEN);
        assert!(s.text.starts_with("où ") && s.text.ends_with("là"), "{s:?}");
        assert_eq!(s.matches.len(), 1);
        let at = s.matches[0];
        let hit: String = s
            .text
            .chars()
            .skip(at.start)
            .take(at.end - at.start)
            .collect();
        assert_eq!(hit, "éclair");
        assert_eq!(s.offset + at.start, 300);

        // No word boundary, a match longer than the snippet, no match.
        let long = "x".repeat(500);
        let s = snippet(
            &long,
            &[Span {
                start: 100,
                end: 450,
            }],
        );
        assert_eq!((s.offset, s.text.len()), (60, SNIPPET_LEN));
        assert_eq!(
            s.matches,
            [Span {
                start: 40,
                end: 160
            }]
        );
        assert_eq!(snippet(&long, &[]).text.len(), SNIPPET_LEN);
        assert_eq!(snippet("", &[]).text, "");
    }
}
