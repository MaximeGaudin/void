//! Text side of the search: query terms, comparison of names, attachments
//! and snippets. The functions registered here are called from the SQL of
//! [`super::search`]; none of them writes or reaches outside its arguments.

use super::search_index::{self, words, Word};
use crate::error::DbError;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use rusqlite::functions::{Context, FunctionFlags};
use rusqlite::Connection;
use serde::Serialize;
use serde_json::Value;

/// Make the search functions available on a connection.
pub(super) fn register_functions(conn: &Connection) -> Result<(), DbError> {
    let flags = FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_INNOCUOUS;
    conn.create_scalar_function("void_variants", 1, flags, |ctx| {
        Ok(text(ctx, 0).map(|t| search_index::indexed_variants(&t)))
    })?;
    // The subject and the recipients as they are written.
    conn.create_scalar_function("void_subject_text", 1, flags, |ctx| {
        Ok(subject(&json(text(ctx, 0))).map(str::to_string))
    })?;
    conn.create_scalar_function("void_recipients_text", 1, flags, |ctx| {
        Ok(recipients(&json(text(ctx, 0))))
    })?;
    // void_recipients(metadata): the words of their names.
    conn.create_scalar_function("void_recipients", 1, flags, |ctx| {
        Ok(search_index::indexed(&names_of(&recipients(&json(text(
            ctx, 0,
        ))))))
    })?;
    // void_sent_to(metadata, folded): one of the recipients is this person.
    conn.create_scalar_function("void_sent_to", 2, flags, |ctx| {
        let sent_to = recipients(&json(text(ctx, 0)));
        let wanted = text(ctx, 1).unwrap_or_default();
        Ok(sent_to.lines().any(|one| is_recipient(&fold(one), &wanted)))
    })?;
    // void_people(attendees): the words of the names of the people invited.
    conn.create_scalar_function("void_people", 1, flags, |ctx| {
        Ok(super::search_events::people(&json(text(ctx, 0))))
    })?;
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

/// The recipients of an email, one per line.
pub(super) fn recipients(metadata: &Value) -> String {
    let mut lines: Vec<&str> = Vec::new();
    for key in ["to", "cc", "bcc"] {
        let one_or_many = match metadata.get(key) {
            Some(Value::Array(many)) => many.iter().filter_map(Value::as_str).collect(),
            Some(Value::String(one)) => vec![one.as_str()],
            _ => Vec::new(),
        };
        for list in one_or_many {
            // A comma between quotes is part of a name: `"Martin, Alice" <a@b.c>`.
            let mut quoted = false;
            let split = list.split(|c| {
                quoted ^= c == '"';
                c == ',' && !quoted
            });
            lines.extend(split.map(str::trim).filter(|one| !one.is_empty()));
        }
    }
    lines.join("\n")
}

/// The names in lines such as `Alice Martin <alice@example.com>`, with the
/// first part of the addresses. With its domain, `gmail` would find everyone.
pub(super) fn names_of(lines: &str) -> String {
    let names: Vec<String> = (lines.lines())
        .map(|one| {
            let (name, address) = one.rsplit_once('<').unwrap_or(("", one));
            let user = address.split('@').next().unwrap_or_default();
            format!("{name} {user}")
        })
        .collect();
    names.join("\n")
}

/// Whether `one`, a recipient, has every word of `wanted` in its name, or
/// `wanted` as its address (both folded).
fn is_recipient(one: &str, wanted: &str) -> bool {
    let (name, address) = one.rsplit_once('<').unwrap_or(("", one));
    let mut words = wanted.split_whitespace().peekable();
    (words.peek().is_some() && words.all(|w| name.contains(w)))
        || is_address(address.trim_end_matches('>').trim(), wanted)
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
    /// Neither other forms nor the start of a word: between quotes, or excluded.
    pub phrase: bool,
    /// The last word may be the start of a longer one.
    pub prefix: bool,
    /// Written like an address or an id: also searched in those of the senders.
    /// Any other word is not, or `gmail` would find everyone who has an address
    /// there.
    pub address: bool,
    /// Other forms of the only word: see `search_words::add_forms`.
    pub forms: Vec<String>,
    /// Words and expressions that mean the same: see
    /// `search_words::add_synonyms`.
    pub synonyms: Vec<Vec<String>>,
    /// How texts write those whose name has the term: see
    /// `search_words::add_names`.
    pub ids: Vec<Vec<String>>,
    /// Other spellings of the term: see `search_index::variants`.
    pub variants: Vec<String>,
    /// Between quotes: only these words, spelled so.
    pub quoted: bool,
    /// May be found instead of the term before it.
    pub or: bool,
    /// Says nothing alone: "the", "avec"...
    pub common: bool,
}

/// What FTS5 is asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    /// Everything that answers the query.
    All,
    /// Without the names of the conversations.
    Said,
    /// Without the other forms of the words, nor the synonyms.
    Typed,
    /// Only the names of the senders.
    Sender,
    /// The calendar events, which have an index of their own.
    Event,
    /// The same, without the other forms of the words.
    EventTyped,
}

/// What a query asks for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Query {
    /// All of them must be found, but for those linked by [`Term::or`].
    pub terms: Vec<Term>,
    /// None of them may be found.
    pub excluded: Vec<Term>,
    /// This many are enough, instead of all.
    pub least: Option<usize>,
    /// The FTS5 expression of all the words typed, next to each other.
    pub side_by_side: Option<String>,
}

/// Most words counted when some may be missing.
const MAX_COUNTED: usize = 32;

impl Query {
    /// The terms, with those linked by [`Term::or`] together.
    pub(super) fn groups(&self) -> impl Iterator<Item = &[Term]> {
        self.terms.chunk_by(|_, next| next.or)
    }

    /// Leave out words such as "the" and "de", unless there is nothing else.
    fn drop_common(&mut self) {
        if self.terms.iter().all(|t| t.common) {
            return;
        }
        let kept = self
            .groups()
            .filter(|group| !group.iter().all(|t| t.common));
        self.terms = kept.collect::<Vec<_>>().concat();
    }

    /// The query for when nothing has every word: half of them are enough.
    /// `None` when that is the same query, or leaves nothing to find.
    pub(super) fn loosened(&self) -> Option<Self> {
        let counted: Vec<&[Term]> = (self.groups())
            .filter(|group| !group.iter().all(|t| t.common))
            .take(MAX_COUNTED)
            .collect();
        if counted.is_empty() || self.groups().count() < 2 {
            return None;
        }
        Some(Self {
            least: Some(counted.len().div_ceil(2)),
            terms: counted.concat(),
            excluded: self.excluded.clone(),
            side_by_side: self.side_by_side.clone(),
        })
    }
}

/// Words of these lists that also have a meaning of their own.
const NOT_COMMON: &[&str] = &["été", "avions"];

/// Words that these lists forget.
const ALSO_COMMON: &[&str] = &[
    "quand", "comment", "pourquoi", "où", "quel", "quelle", "quels", "quelles", "ça", "cela", "si",
    "chez", "donc",
];

/// Whether `word` is one of those that say nothing alone, in English or in
/// French: "the", "avec". It may lack its accents (`etait`), but not have
/// others: `thé` is tea.
fn is_common(word: &str) -> bool {
    static WORDS: OnceLock<HashSet<String>> = OnceLock::new();
    let words = WORDS.get_or_init(|| {
        [stop_words::Language::English, stop_words::Language::French]
            .into_iter()
            .flat_map(|language| stop_words::get(language).iter())
            .chain(ALSO_COMMON)
            .filter(|word| !NOT_COMMON.contains(word))
            .flat_map(|word| [word.to_string(), fold(word)])
            .collect()
    });
    let word = word.trim_matches(|c: char| !c.is_alphanumeric());
    words.contains(&word.to_lowercase().replace('\u{2019}', "'"))
}

/// Double quotes that open a phrase, with those that close it.
const QUOTES: &[(char, &[char])] = &[
    ('"', &['"']),
    ('«', &['»']),
    ('“', &['”', '“', '"']),
    ('”', &['”', '"']),
    ('„', &['“', '”', '"']),
];

/// Cut a phrase from the start of `text`: its content, and what follows it.
fn cut_phrase(text: &str) -> Option<(&str, &str)> {
    let open = text.chars().next()?;
    let (_, closing) = QUOTES.iter().find(|(quote, _)| *quote == open)?;
    let (inside, after) = text[open.len_utf8()..].split_once(*closing)?;
    (!inside.trim().is_empty()).then_some((inside, after))
}

/// Where a phone number written with spaces ends, when `text` starts with one:
/// `+33 6 12 34 56 78` is one term.
fn phone_end(text: &str) -> Option<usize> {
    if !text.starts_with(['+', '0']) {
        return None;
    }
    let is_group = |g: &str| {
        let g = g.strip_prefix('+').unwrap_or(g);
        (1..=4).contains(&g.len()) && g.bytes().all(|b| b.is_ascii_digit())
    };
    let mut end = 0;
    for group in text.split(' ') {
        if !is_group(group) {
            break;
        }
        end += group.len() + usize::from(end > 0);
    }
    let digits = text[..end].bytes().filter(u8::is_ascii_digit).count();
    (9..=15).contains(&digits).then_some(end)
}

/// Read a query: words, `"exact phrases"`, `-word` or `-"a phrase"` to leave
/// out, and `OR` in capitals between two terms. A phrase starts at the
/// beginning of a word; any other double quote is an ordinary character. What
/// holds no word, such as a lone dash, is left out. With `prefix`, the last
/// word may be the start of a longer one (a closed phrase stays exact).
/// Words that say nothing are left out, unless there is nothing else.
pub(super) fn parse_query(query: &str, prefix: bool) -> Query {
    let mut parsed = read_query(query, prefix);
    parsed.side_by_side = side_by_side(&parsed.terms);
    parsed.drop_common();
    parsed
}

/// [`parse_query`], with every word.
fn read_query(query: &str, prefix: bool) -> Query {
    let mut parsed = Query::default();
    let mut rest = query.trim_start();
    // An `OR` that waits for its second term.
    let mut or = false;
    while !rest.is_empty() {
        // `--` and a dash before a space exclude nothing.
        let positive = rest.strip_prefix('-').filter(|r| {
            r.starts_with(char::is_alphanumeric) || r.starts_with('@') || cut_phrase(r).is_some()
        });
        let excluded = positive.is_some();
        let from = positive.unwrap_or(rest);
        let (text, phrase, after) = match cut_phrase(from) {
            Some((inside, after)) => (inside, true, after),
            None => {
                let end = phone_end(from)
                    .or_else(|| from.find(char::is_whitespace))
                    .unwrap_or(from.len());
                (&from[..end], false, &from[end..])
            }
        };
        rest = after.trim_start();
        if text == "OR"
            && !phrase
            && !excluded
            && !or
            && !parsed.terms.is_empty()
            && !rest.is_empty()
        {
            or = true;
            continue;
        }
        let Some(mut term) = Term::new(text, phrase || excluded) else {
            continue;
        };
        term.quoted = phrase;
        if !phrase {
            term.variants = search_index::variants(text)
                .into_iter()
                .map(|w| w.text)
                .collect();
        }
        if excluded {
            parsed.excluded.push(term);
            continue;
        }
        term.prefix = prefix && !phrase && rest.is_empty();
        term.or = std::mem::take(&mut or);
        // The start of a longer word may look like one of them, and capitals
        // in a query that has small letters are an acronym: IT.
        let is_acronym = text.len() > 1 && !text.contains(char::is_lowercase);
        if term.prefix || (is_acronym && query.contains(char::is_lowercase)) {
            term.common = false;
        }
        parsed.terms.push(term);
    }
    parsed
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
    /// `None` when `text` holds no word.
    fn new(text: &str, phrase: bool) -> Option<Self> {
        let text = if phrase { text } else { without_elision(text) };
        let words: Vec<String> = words(text).into_iter().map(|w| w.text).collect();
        (!words.is_empty()).then(|| Self {
            words,
            phrase,
            prefix: false,
            address: text.contains('@') || text.contains(|c: char| c.is_ascii_digit()),
            forms: Vec::new(),
            synonyms: Vec::new(),
            ids: Vec::new(),
            variants: Vec::new(),
            quoted: false,
            or: false,
            common: !phrase && is_common(text),
        })
    }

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
        if !matches!(scope, Scope::Typed | Scope::EventTyped) {
            for form in &self.forms {
                accepted.push_str(&format!(" OR \"{form}\""));
            }
            for synonym in &self.synonyms {
                accepted.push_str(&format!(" OR \"{}\"", synonym.join(" ")));
            }
        }
        if matches!(scope, Scope::Event | Scope::EventTyped) {
            let mut found =
                format!("{{title description location people calendar}} : ({accepted})");
            if self.address {
                found.push_str(&format!(" OR address : \"{text}\"{star}"));
            }
            return format!("({found})");
        }
        // Quotes ask for this spelling.
        let variants = if self.quoted { "" } else { " variants" };
        for variant in &self.variants {
            accepted.push_str(&format!(" OR \"{variant}\""));
        }
        let mut places = vec![format!(
            "{{body subject sender files recipients{variants}}} : ({accepted})"
        )];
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
            if scope == Scope::All && !(self.forms.is_empty() && self.synonyms.is_empty()) {
                places.push(format!("conversation : ({accepted})"));
            }
        }
        format!("({})", places.join(" OR "))
    }
}

/// The FTS5 expression of these terms: all of them must be found, each one in
/// any place of `scope`, or one of those linked by [`Term::or`].
pub(super) fn fts5_query(terms: &[Term], scope: Scope) -> String {
    let groups: Vec<String> = terms
        .chunk_by(|_, next| next.or)
        .map(|group| format!("({})", any_of(group, scope)))
        .collect();
    groups.join(" AND ")
}

/// The FTS5 expression that finds all the terms next to each other, in any
/// order, with at most one word more between two of them on average. `None`
/// when that means nothing: a single term, or a choice.
fn side_by_side(terms: &[Term]) -> Option<String> {
    if terms.len() < 2 || terms.iter().any(|t| t.or) {
        return None;
    }
    let phrases: Vec<String> = (terms.iter())
        .map(|t| format!("\"{}\"", t.words.join(" ")))
        .collect();
    Some(format!(
        "{{body subject}} : NEAR({}, {})",
        phrases.join(" "),
        terms.len() - 1
    ))
}

/// The FTS5 expression that finds any of `terms`.
pub(super) fn any_of(terms: &[Term], scope: Scope) -> String {
    let terms: Vec<String> = terms.iter().map(|t| t.fts5(scope)).collect();
    terms.join(" OR ")
}

/// A part of a text where terms were found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Found {
    pub at: Span,
    /// Which terms: their positions in the query.
    pub terms: Vec<usize>,
}

/// Words side by side that a term accepts.
struct Pattern<'a> {
    /// The position of the term in the query.
    term: usize,
    words: &'a [String],
    /// The last word may be the start of a longer one.
    prefix: bool,
    /// Another spelling will do.
    respelled: bool,
}

impl Pattern<'_> {
    fn is_at_start_of(&self, words: &[Word]) -> bool {
        let Some((last, first)) = self.words.split_last() else {
            return false;
        };
        let Some(there) = words.get(..self.words.len()) else {
            return false;
        };
        let end = &there[first.len()].text;
        (end == last || (self.prefix && end.starts_with(last.as_str())))
            && first.iter().zip(there).all(|(a, b)| *a == b.text)
    }
}

/// Finds terms in texts. A person or a channel may stand for hundreds of ids:
/// the patterns are kept by their first word.
pub(super) struct Matcher<'a> {
    by_first: HashMap<&'a str, Vec<Pattern<'a>>>,
    /// Those whose first word may be longer in the text.
    open: Vec<Pattern<'a>>,
}

impl<'a> Matcher<'a> {
    pub(super) fn new(terms: impl IntoIterator<Item = &'a Term>) -> Self {
        let mut matcher = Self {
            by_first: HashMap::new(),
            open: Vec::new(),
        };
        for (term, t) in terms.into_iter().enumerate() {
            let one_word = t.forms.iter().chain(&t.variants).map(std::slice::from_ref);
            let phrases = t.ids.iter().chain(&t.synonyms).map(Vec::as_slice);
            let others = one_word.chain(phrases);
            for (words, prefix) in others.map(|w| (w, false)).chain([(&t.words[..], t.prefix)]) {
                let Some(first) = words.first() else {
                    continue;
                };
                let pattern = Pattern {
                    term,
                    words,
                    prefix,
                    respelled: !t.quoted,
                };
                if prefix && words.len() == 1 {
                    matcher.open.push(pattern);
                } else {
                    matcher.by_first.entry(first).or_default().push(pattern);
                }
            }
        }
        matcher
    }

    /// The patterns that `words` starts with.
    fn at<'b>(&'b self, words: &'b [Word]) -> impl Iterator<Item = &'b Pattern<'a>> {
        let known = words
            .first()
            .and_then(|w| self.by_first.get(w.text.as_str()));
        (known.into_iter().flatten().chain(&self.open)).filter(|p| p.is_at_start_of(words))
    }

    /// Where the terms are in `text`, in order and without overlap.
    pub(super) fn find(&self, text: &str) -> Vec<Found> {
        let words = words(text);
        let mut found: Vec<Found> = Vec::new();
        for i in 0..words.len() {
            let mut covered = 0;
            let mut terms = Vec::new();
            for pattern in self.at(&words[i..]) {
                covered = covered.max(pattern.words.len());
                terms.push(pattern.term);
            }
            if covered == 0 {
                continue;
            }
            let (start, end) = (words[i].at.start, words[i + covered - 1].at.end);
            match found.last_mut() {
                Some(before) if start < before.at.end => {
                    before.at.end = before.at.end.max(end);
                    before.terms.extend(terms);
                }
                _ => found.push(Found {
                    at: Span { start, end },
                    terms,
                }),
            }
        }
        for variant in search_index::variants_of(text, &words) {
            let terms: Vec<usize> = (self.at(std::slice::from_ref(&variant)))
                .filter(|p| p.respelled)
                .map(|p| p.term)
                .collect();
            let overlaps = |f: &Found| f.at.start < variant.at.end && variant.at.start < f.at.end;
            if !terms.is_empty() && !found.iter().any(overlaps) {
                found.push(Found {
                    at: variant.at,
                    terms,
                });
            }
        }
        found.sort_by_key(|f| f.at.start);
        found
    }

    /// Whether a term is somewhere in `text`.
    pub(super) fn is_in(&self, text: &str) -> bool {
        let words = words(text);
        (0..words.len()).any(|i| self.at(&words[i..]).next().is_some())
            || (search_index::variants_of(text, &words).iter())
                .any(|v| self.at(std::slice::from_ref(v)).any(|p| p.respelled))
    }
}

/// The match to show first: the one that starts the part of the text with the
/// most terms, the first of these parts.
fn best_start(found: &[Found]) -> usize {
    let different = |i: usize| {
        let limit = found[i].at.start + SNIPPET_LEN - SNIPPET_LEAD;
        let shown = found[i..].iter().take_while(|f| f.at.end <= limit);
        let mut terms: Vec<usize> = shown.flat_map(|f| f.terms.iter().copied()).collect();
        terms.sort_unstable();
        terms.dedup();
        terms.len()
    };
    // `max_by_key` gives the last of equal ones.
    (0..found.len())
        .rev()
        .max_by_key(|i| different(*i))
        .unwrap_or(0)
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

/// The snippet of `body` around the best part of what was found in it, or its
/// beginning. It is cut between words when possible.
pub(super) fn snippet(body: &str, found: &[Found]) -> Snippet {
    let first = (found.get(best_start(found))).map_or(Span { start: 0, end: 0 }, |f| f.at);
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
        matches: found
            .iter()
            .map(|f| f.at)
            // One that starts before the snippet is not shown in full.
            .filter(|s| s.start >= offset && s.start < limit)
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
        shown(read_query(query, prefix))
    }

    fn shown(query: Query) -> Vec<String> {
        (query.terms.into_iter())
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
    fn operators_are_read_where_they_mean_something() {
        for (input, found, excluded) in [
            ("a -b", vec!["a"], vec!["b"]),
            ("-b a -\"c d\" -“e f”", vec!["a"], vec!["b", "c d", "e f"]),
            ("a - b --c -- d-e", vec!["a", "b", "c", "d e"], vec![]),
            ("-", vec![], vec![]),
            ("a OR b OR c d", vec!["a", "|b", "|c", "d"], vec![]),
            ("a OR \"b c\"", vec!["a", "|b c"], vec![]),
            // Nothing on one side: a word.
            ("OR a", vec!["or", "a"], vec![]),
            ("a OR", vec!["a", "or"], vec![]),
            ("a or b", vec!["a", "or", "b"], vec![]),
            ("a \"OR\" b", vec!["a", "or", "b"], vec![]),
            ("a OR OR b", vec!["a", "|or", "b"], vec![]),
            ("a OR -b c", vec!["a", "|c"], vec!["b"]),
            ("a OR - b", vec!["a", "|b"], vec![]),
            (
                "« a b » “c d” „e f“ «g",
                vec!["a b", "c d", "e f", "g"],
                vec![],
            ),
            ("\"a “b” c\"", vec!["a b c"], vec![]),
        ] {
            let query = read_query(input, false);
            let show = |terms: &[Term]| -> Vec<String> {
                let or = |t: &Term| if t.or { "|" } else { "" };
                (terms.iter())
                    .map(|t| or(t).to_string() + &t.words.join(" "))
                    .collect()
            };
            assert_eq!(show(&query.terms), found, "{input:?}");
            assert_eq!(show(&query.excluded), excluded, "{input:?}");
        }
    }

    #[test]
    fn common_words_are_left_out() {
        for (input, expected) in [
            ("the budget of the kitchen", vec!["budget", "kitchen"]),
            ("quand est la réunion avec Zoé ?", vec!["reunion", "zoe"]),
            ("I don't know, je ne sais pas", vec!["know", "sais"]),
            ("etait là-bas", vec!["la bas"]),
            // Something must be left to find.
            (
                "to be or not to be",
                vec!["to", "be", "or", "not", "to", "be"],
            ),
            ("the", vec!["the"]),
            // Acronyms, words with a meaning, and what is asked for exactly.
            ("IT support", vec!["it", "support"]),
            ("THE BUDGET", vec!["budget"]),
            ("thé vert", vec!["the", "vert"]),
            ("vacances été", vec!["vacances", "ete"]),
            ("\"the budget\" of", vec!["\"the budget\""]),
            ("the OR budget", vec!["the", "budget"]),
        ] {
            assert_eq!(shown(parse_query(input, false)), expected, "{input:?}");
        }
        assert_eq!(shown(parse_query("budget the", true)), ["budget", "the*"]);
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
            Matcher::new(&parse_query(query, true).terms)
                .find(text)
                .iter()
                .map(|f| chars[f.at.start..f.at.end].iter().collect())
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
        let at = |start, end| Found {
            at: Span { start, end },
            terms: vec![0],
        };
        let body = format!("{}éclair {}", "où ".repeat(100), "là ".repeat(100));
        let s = snippet(&body, &[at(300, 306), at(600, 602)]);
        assert!(s.text.chars().count() <= SNIPPET_LEN);
        assert!(s.text.starts_with("où ") && s.text.ends_with("là"), "{s:?}");
        assert_eq!(s.matches.len(), 1);
        let hit = s.matches[0];
        let shown: String = s
            .text
            .chars()
            .skip(hit.start)
            .take(hit.end - hit.start)
            .collect();
        assert_eq!(shown, "éclair");
        assert_eq!(s.offset + hit.start, 300);

        // No word boundary, a match longer than the snippet, no match.
        let long = "x".repeat(500);
        let s = snippet(&long, &[at(100, 450)]);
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
