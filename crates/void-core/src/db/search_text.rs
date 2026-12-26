//! Text side of the search: query terms, comparison of names, attachments
//! and snippets. The functions registered here are called from the SQL of
//! [`super::search`]; none of them writes or reaches outside its arguments.

use super::search_index::{self, words, Word};
use crate::error::DbError;
use rusqlite::functions::{Context, FunctionFlags};
use rusqlite::Connection;
use serde::Serialize;
use serde_json::Value;

/// Make the search functions available on a connection.
pub(super) fn register_functions(conn: &Connection) -> Result<(), DbError> {
    let flags = FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_INNOCUOUS;
    // void_fold(text): `text` without case and accents.
    conn.create_scalar_function("void_fold", 1, flags, |ctx| {
        Ok(text(ctx, 0).map(|t| fold(&t)))
    })?;
    // void_words(text), void_subject(metadata), void_files(media_type, metadata):
    // the words the index holds for a text, the subject and the attached files.
    conn.create_scalar_function("void_words", 1, flags, |ctx| {
        Ok(text(ctx, 0).map(|t| search_index::indexed(&t)))
    })?;
    conn.create_scalar_function("void_subject", 1, flags, |ctx| {
        Ok(subject(&json(text(ctx, 0))).map(search_index::indexed))
    })?;
    conn.create_scalar_function("void_files", 2, flags, |ctx| {
        let (media, metadata) = (text(ctx, 0), json(text(ctx, 1)));
        let names = file_names(media.as_deref(), &metadata);
        Ok((!names.is_empty()).then(|| search_index::indexed(&names.join("\n"))))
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

/// `text` in its plain form, for comparisons: `Éloïse` and `eloise` give the
/// same result. See [`search_index::fold_char`].
pub(super) fn fold(text: &str) -> String {
    let mut folded = String::with_capacity(text.len());
    for c in text.chars() {
        search_index::fold_char(c, &mut folded);
    }
    folded
}

/// The subject of an email.
pub(super) fn subject(metadata: &Value) -> Option<&str> {
    metadata.get("subject")?.as_str()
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
pub(super) fn file_names<'a>(media_type: Option<&str>, metadata: &'a Value) -> Vec<&'a str> {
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Term {
    /// The words to find side by side: `void-cli` is two.
    pub words: Vec<String>,
    /// Between quotes.
    pub phrase: bool,
    /// The last word may be the start of a longer one.
    pub prefix: bool,
    /// Written like an address or an id: also searched in those of the senders.
    /// Any other word is not, or `gmail` would find everyone who has an address
    /// there.
    pub address: bool,
    /// Other forms of the only word: see `search_words::add_forms`.
    pub forms: Vec<String>,
    /// How texts write those whose name has the term: see
    /// `search_words::add_names`.
    pub ids: Vec<Vec<String>>,
}

/// What FTS5 is asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    /// Everything that answers the query.
    All,
    /// Without the names of the conversations.
    Said,
    /// Without the other forms of the words.
    Typed,
    /// Only the names of the senders.
    Sender,
}

/// Split a query into words and `"exact phrases"`. A phrase starts at the
/// beginning of a word; any other double quote is an ordinary character. What
/// holds no word, such as a lone dash, is left out. With `prefix`, the last
/// word may be the start of a longer one (a closed phrase stays exact).
pub(super) fn parse_query(query: &str, prefix: bool) -> Vec<Term> {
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
        rest = after.trim_start();
        let text = if phrase { text } else { without_elision(text) };
        let words: Vec<String> = words(text).into_iter().map(|w| w.text).collect();
        if !words.is_empty() {
            terms.push(Term {
                words,
                phrase,
                prefix: prefix && !phrase && rest.is_empty(),
                address: text.contains('@') || text.contains(|c: char| c.is_ascii_digit()),
                forms: Vec::new(),
                ids: Vec::new(),
            });
        }
    }
    terms
}

/// `l'équipe` without its article: `équipe`.
fn without_elision(word: &str) -> &str {
    const ELIDED: &[&str] = &[
        "l", "d", "j", "m", "t", "s", "n", "c", "qu", "jusqu", "lorsqu", "puisqu",
    ];
    match word.split_once(['\'', '\u{2019}', '\u{2bc}']) {
        Some((article, rest))
            if rest.starts_with(char::is_alphabetic)
                && ELIDED.iter().any(|e| article.eq_ignore_ascii_case(e)) =>
        {
            rest
        }
        _ => word,
    }
}

/// Shortest word searched as the start of a word in the names of conversations.
const MIN_NAME_PREFIX: usize = 3;

impl Term {
    /// The FTS5 expression of the term. Its words only hold letters and digits
    /// (see [`words`]), so nothing in it is read as an operator.
    ///
    /// The name of a conversation may start with the word: `gen` finds
    /// `general`.
    pub(super) fn fts5(&self, scope: Scope) -> String {
        let text = self.words.join(" ");
        let star = if self.prefix { " *" } else { "" };
        let mut accepted = format!("\"{text}\"{star}");
        if scope == Scope::Sender {
            return format!("sender : ({accepted})");
        }
        if scope != Scope::Typed {
            for form in &self.forms {
                accepted.push_str(&format!(" OR \"{form}\""));
            }
        }
        let mut places = vec![format!("{{body subject sender files}} : ({accepted})")];
        if !self.ids.is_empty() {
            let ids: Vec<String> = (self.ids.iter())
                .map(|id| format!("\"{}\"", id.join(" ")))
                .collect();
            places.push(format!("body : ({})", ids.join(" OR ")));
        }
        if self.address {
            places.push(format!("address : \"{text}\"{star}"));
        }
        if scope != Scope::Said {
            let long = self.words.last().map_or(0, |w| w.chars().count()) >= MIN_NAME_PREFIX;
            let star = if self.prefix || (long && !self.phrase) {
                " *"
            } else {
                ""
            };
            places.push(format!("conversation : \"{text}\"{star}"));
            if scope == Scope::All && !self.forms.is_empty() {
                places.push(format!("conversation : ({accepted})"));
            }
        }
        format!("({})", places.join(" OR "))
    }

    /// How many of `words` the term covers from the first one: 0 when it is not
    /// there.
    fn covers(&self, words: &[Word]) -> usize {
        let Some((last, first)) = self.words.split_last() else {
            return 0;
        };
        if words.first().is_some_and(|w| self.forms.contains(&w.text)) {
            return 1;
        }
        let is_there = |id: &&Vec<String>| {
            words.len() >= id.len() && id.iter().zip(words).all(|(a, b)| *a == b.text)
        };
        if let Some(id) = self.ids.iter().find(is_there) {
            return id.len();
        }
        let Some(there) = words.get(..self.words.len()) else {
            return 0;
        };
        let same = first.iter().zip(there).all(|(a, b)| *a == b.text);
        let end = &there[first.len()].text;
        let found = same && (end == last || (self.prefix && end.starts_with(last)));
        if found {
            self.words.len()
        } else {
            0
        }
    }
}

impl Term {
    /// Whether the term is somewhere in `text`.
    pub(super) fn is_in(&self, text: &str) -> bool {
        let words = words(text);
        (0..words.len()).any(|i| self.covers(&words[i..]) > 0)
    }
}

/// The FTS5 expression of these terms: all of them must be found, each one in
/// any place of `scope`.
pub(super) fn fts5_query(terms: &[Term], scope: Scope) -> String {
    let terms: Vec<String> = terms.iter().map(|t| t.fts5(scope)).collect();
    terms.join(" AND ")
}

/// Where the terms are in `text`, in order and without overlap.
pub(super) fn find(terms: &[Term], text: &str) -> Vec<Span> {
    let words = words(text);
    let mut spans: Vec<Span> = Vec::new();
    for i in 0..words.len() {
        let covered = terms.iter().map(|t| t.covers(&words[i..])).max();
        let Some(last) = covered.filter(|n| *n > 0).map(|n| i + n - 1) else {
            continue;
        };
        let (start, end) = (words[i].at.start, words[last].at.end);
        match spans.last_mut() {
            Some(before) if start < before.end => before.end = before.end.max(end),
            _ => spans.push(Span { start, end }),
        }
    }
    spans
}

/// Whether a term written like an address or an id is in that of the sender.
pub(super) fn names_address(terms: &[Term], sender: &str) -> bool {
    terms.iter().any(|t| t.address && t.is_in(sender))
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

    /// The words of each term, `"…"` for a phrase, `*` for a prefix.
    fn terms(query: &str, prefix: bool) -> Vec<String> {
        parse_query(query, prefix)
            .into_iter()
            .map(|t| {
                let quote = if t.phrase { "\"" } else { "" };
                let star = if t.prefix { "*" } else { "" };
                format!("{quote}{}{quote}{star}", t.words.join(" "))
            })
            .collect()
    }

    #[test]
    fn a_query_is_cut_into_terms() {
        for (input, expected) in [
            ("hello    world", vec!["hello", "world"]),
            ("@MadMax hello", vec!["madmax", "hello"]),
            ("test* +required", vec!["test", "required"]),
            ("this AND that", vec!["this", "and", "that"]),
            ("NEAR(a b, 5)", vec!["near a", "b", "5"]),
            ("body:secret", vec!["body secret"]),
            ("", vec![]),
            (" - ", vec![]),
            ("café 会議 📄", vec!["cafe", "会 議", "📄"]),
            ("hello\0world", vec!["hello world"]),
            (r#"say "Hi there""#, vec!["say", "\"hi there\""]),
            (r#""a b""c d"e"#, vec!["\"a b\"", "\"c d\"", "e"]),
            // A quote that opens nothing is an ordinary character.
            (r#""weekly report"#, vec!["weekly", "report"]),
            (r#"5"x7" print"#, vec!["5 x7", "print"]),
            (r#""" x"#, vec!["x"]),
        ] {
            assert_eq!(terms(input, false), expected, "{input:?}");
        }
    }

    #[test]
    fn articles_are_cut_from_words_only() {
        for (input, expected) in [
            ("l'équipe d’Alice", vec!["equipe", "alice"]),
            ("QU'elle", vec!["elle"]),
            (r#""l'équipe""#, vec!["\"l equipe\""]),
            ("o'brien it's l' 'l", vec!["o brien", "it s", "l", "l"]),
        ] {
            assert_eq!(terms(input, false), expected, "{input:?}");
        }
    }

    #[test]
    fn prefix_applies_to_the_last_word_only() {
        assert_eq!(terms("weekly rep", true), ["weekly", "rep*"]);
        assert_eq!(terms(r#""weekly rep""#, true), [r#""weekly rep""#]);
        assert_eq!(terms("a* b*", true), ["a", "b*"]);
        assert!(terms("", true).is_empty());
    }

    #[test]
    fn terms_are_found_where_they_are() {
        let at = |query: &str, text: &str| -> Vec<String> {
            let chars: Vec<char> = text.chars().collect();
            find(&parse_query(query, true), text)
                .iter()
                .map(|s| chars[s.start..s.end].iter().collect())
                .collect()
        };
        let body = "Élodie 👩\u{200d}👧 a payé la café-crème, puis payée";
        assert_eq!(at("creme paye", body), ["payé", "crème", "payée"]);
        assert_eq!(at("\"cafe creme\"", body), ["café-crème"]);
        assert_eq!(at("\"b c\" \"a b\"", "a b c"), ["a b c"]);
        assert!(at("\"creme cafe\"", body).is_empty());
        assert!(at("", body).is_empty());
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
