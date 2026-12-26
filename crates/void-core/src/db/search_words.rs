//! Other words that a query accepts in place of those typed, taken from the
//! words of the index.

use rusqlite::{params, Connection};
use std::ops::Range;
use std::sync::OnceLock;

use rust_stemmers::{Algorithm, Stemmer};

use super::mentions::KnownName;
use super::search::Correction;
use super::search_index;
use super::search_text::{parse_query, Matcher, Scope, Term};
use crate::error::DbError;

/// Shortest word that may have other forms.
const MIN_FORM: usize = 4;
/// Forms of a word start with the same letters.
const SAME_START: usize = 3;

/// The words of both indexes, as a table; one that is in both comes twice. It belongs to the handle: a read-only
/// store has it too.
fn open_vocabulary(conn: &Connection) -> Result<(), DbError> {
    conn.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS temp.search_message_words
         USING fts5vocab(main, search_index, row);
         CREATE VIRTUAL TABLE IF NOT EXISTS temp.search_message_places
         USING fts5vocab(main, search_index, col);
         CREATE VIRTUAL TABLE IF NOT EXISTS temp.search_event_words
         USING fts5vocab(main, search_events_index, row);
         CREATE TEMP VIEW IF NOT EXISTS search_vocabulary AS
         SELECT term, doc FROM temp.search_message_words
         UNION ALL SELECT term, doc FROM temp.search_event_words",
    )?;
    Ok(())
}

/// Give each term the other forms of its word that the index has: plurals and
/// conjugations, in English and in French.
///
/// Asked at search time rather than stored: the index keeps the words as they
/// are written, for exact phrases and to put them first.
pub(super) fn add_forms(conn: &Connection, terms: &mut [Term]) -> Result<(), DbError> {
    for term in terms {
        let mut forms = Vec::new();
        for word in inflected(term).into_iter().chain(joined(term)) {
            forms.extend(forms_of(conn, word)?);
        }
        forms.sort();
        forms.dedup();
        term.forms = forms;
    }
    Ok(())
}

fn stemmers() -> &'static [Stemmer; 2] {
    static STEMMERS: OnceLock<[Stemmer; 2]> = OnceLock::new();
    STEMMERS.get_or_init(|| [Algorithm::English, Algorithm::French].map(Stemmer::create))
}

/// The other forms of `word` that the index has.
fn forms_of(conn: &Connection, word: &str) -> Result<Vec<String>, DbError> {
    open_vocabulary(conn)?;
    let start: String = word.chars().take(SAME_START).collect();
    let stems = stemmers().each_ref().map(|s| s.stem(word).into_owned());
    let mut stmt = conn
        .prepare_cached("SELECT term FROM temp.search_vocabulary WHERE term >= ?1 AND term < ?2")?;
    let words = stmt.query_map(params![start, format!("{start}\u{10ffff}")], |row| {
        row.get::<_, String>(0)
    })?;
    let mut forms = Vec::new();
    for other in words {
        let other = other?;
        let same = (stemmers().iter().zip(&stems)).any(|(s, stem)| s.stem(&other) == *stem);
        if same && other != word && other.chars().all(char::is_alphabetic) {
            forms.push(other);
        }
    }
    Ok(forms)
}

/// An expression of a group of synonyms.
struct Expression {
    /// All its words, as the index has them: `carte d identite`.
    written: Vec<String>,
    /// As it is read in a query, without the words that say nothing.
    typed: Vec<Term>,
}

/// The groups of `search_synonyms.txt`.
fn synonyms() -> &'static [Vec<Expression>] {
    static GROUPS: OnceLock<Vec<Vec<Expression>>> = OnceLock::new();
    GROUPS.get_or_init(|| {
        let lines = include_str!("search_synonyms.txt").lines();
        let groups = lines.filter(|line| !line.starts_with('#') && !line.trim().is_empty());
        groups
            .map(|line| {
                let expressions = line.split(',').map(|text| Expression {
                    written: (search_index::words(text).into_iter())
                        .map(|w| w.text)
                        .collect(),
                    typed: parse_query(text, false).terms,
                });
                expressions.collect()
            })
            .collect()
    })
}

/// Most forms of one synonym: `carte d identite`, `cartes d identite`...
const MAX_WRITTEN: usize = 12;

/// Give the terms the synonyms of the words and expressions they make.
///
/// An expression takes several terms: each one of `ressources humaines` may be
/// found as `rh` instead, so either both words are there, or `rh` is.
pub(super) fn add_synonyms(conn: &Connection, terms: &mut [Term]) -> Result<(), DbError> {
    let mut found: Vec<(Range<usize>, &[String])> = Vec::new();
    for group in synonyms() {
        for (n, typed) in group.iter().enumerate() {
            let len = typed.typed.len();
            for start in 0..(terms.len() + 1).saturating_sub(len.max(1)) {
                let place = start..start + len;
                if !is_expression(&terms[place.clone()], &typed.typed)
                    // `a OR b c`: "b c" is no expression.
                    || (len > 1 && terms[start..].iter().take(len + 1).any(|t| t.or))
                {
                    continue;
                }
                let others = group.iter().enumerate().filter(|(other, _)| *other != n);
                found.extend(others.map(|(_, e)| (place.clone(), e.written.as_slice())));
            }
        }
    }
    for (place, expression) in found {
        let written = forms_of_expression(conn, expression)?;
        for term in &mut terms[place] {
            term.synonyms.extend(written.iter().cloned());
        }
    }
    for term in terms {
        term.synonyms.sort();
        term.synonyms.dedup();
    }
    Ok(())
}

/// Whether the terms of a query are this expression, plurals included.
fn is_expression(terms: &[Term], expression: &[Term]) -> bool {
    terms.iter().zip(expression).all(|(term, wanted)| {
        if term.phrase {
            return false;
        }
        if term.words == wanted.words {
            return true;
        }
        match (inflected(term), wanted.words.as_slice()) {
            (Some(word), [wanted]) if wanted.chars().count() >= MIN_FORM => {
                stemmers().iter().any(|s| s.stem(word) == s.stem(wanted))
            }
            _ => false,
        }
    })
}

/// The expression and its other forms, among the words of the index. None when
/// the index lacks one of its words.
fn forms_of_expression(
    conn: &Connection,
    expression: &[String],
) -> Result<Vec<Vec<String>>, DbError> {
    let mut written: Vec<Vec<String>> = vec![Vec::new()];
    for word in expression {
        let mut choices = Vec::new();
        if is_known(conn, word)? {
            choices.push(word.clone());
        }
        if word.chars().count() >= MIN_FORM && word.chars().all(char::is_alphabetic) {
            choices.extend(forms_of(conn, word)?);
        }
        written = (written.iter())
            .flat_map(|start| {
                choices.iter().map(|word| {
                    let mut longer = start.clone();
                    longer.push(word.clone());
                    longer
                })
            })
            .take(MAX_WRITTEN)
            .collect();
    }
    Ok(written)
}

/// Whether some message or event has this word.
fn is_known(conn: &Connection, word: &str) -> Result<bool, DbError> {
    open_vocabulary(conn)?;
    let mut stmt = conn
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM temp.search_vocabulary WHERE term = ?1)")?;
    Ok(stmt.query_row([word], |row| row.get(0))?)
}

/// The compounds of the term written in one word, `email` for `e-mail`: they
/// have other forms too.
fn joined(term: &Term) -> impl Iterator<Item = &String> {
    let exact = term.phrase || term.prefix;
    (term.variants.iter()).filter(move |v| {
        !exact && v.chars().count() >= MIN_FORM && v.chars().all(char::is_alphabetic)
    })
}

/// Most people, groups and channels looked for under one word.
const MAX_NAMED: usize = 200;

/// Give each term the ids of those whose name has it, as the texts write them:
/// Slack stores `@Alice` as `<@U012AB3CD>`, WhatsApp as `@33612345678`. The
/// names are those of [`Database::fill_mentions`](super::Database::fill_mentions).
pub(super) fn add_names(conn: &Connection, terms: &mut [Term]) -> Result<(), DbError> {
    if terms.is_empty() {
        return Ok(());
    }
    let named = known_names(conn)?;
    for term in terms {
        let matcher = Matcher::new([&*term]);
        let mut ids: Vec<String> = (named.iter())
            .filter(|(name, _)| matcher.is_in(name))
            .map(|(_, id)| id.clone())
            .collect();
        ids.extend(senders(conn, term)?);
        ids.sort();
        ids.dedup();
        ids.truncate(MAX_NAMED);
        for id in ids.clone() {
            ids.extend(other_addresses(conn, &id)?);
        }
        let mut written: Vec<Vec<String>> = ids.iter().filter_map(|id| as_written(id)).collect();
        written.sort();
        written.dedup();
        // Most channels are never named in a text.
        let mut known = Vec::new();
        for id in written {
            if is_written(conn, &id)? {
                known.push(id);
            }
        }
        term.ids = known;
    }
    Ok(())
}

/// Whether some text has the first word of `id`.
fn is_written(conn: &Connection, id: &[String]) -> Result<bool, DbError> {
    open_vocabulary(conn)?;
    let mut stmt = conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM temp.search_message_places
                        WHERE term = ?1 AND col = 'body')",
    )?;
    Ok(stmt.query_row([id.first()], |row| row.get(0))?)
}

/// `(name, id)` of what connectors learnt, and of the conversations that a
/// text can name: channels, and people one talks to.
fn known_names(conn: &Connection) -> Result<Vec<(String, String)>, DbError> {
    let mut named = Vec::new();
    let mut stmt =
        conn.prepare_cached("SELECT key, value FROM sync_state WHERE key GLOB 'name/*/*'")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (key, value) = row?;
        let known: KnownName = serde_json::from_str(&value).unwrap_or_default();
        let Some(id) = key.splitn(3, '/').nth(2) else {
            continue;
        };
        for name in [known.name, known.handle].into_iter().flatten() {
            named.push((name, id.to_string()));
        }
    }
    let mut stmt = conn.prepare_cached(
        "SELECT name, external_id FROM conversations
         WHERE connector IN ('slack', 'whatsapp') AND name IS NOT NULL",
    )?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    for row in rows {
        named.push(row?);
    }
    Ok(named)
}

/// Latest messages read for the ids of those who wrote them.
const SENDERS_READ: usize = 2_000;

/// Ids of the people who wrote lately under a name that has the term.
fn senders(conn: &Connection, term: &Term) -> Result<Vec<String>, DbError> {
    let mut stmt = conn.prepare_cached(
        "SELECT DISTINCT sender FROM messages
         WHERE connector IN ('slack', 'whatsapp', 'telegram')
           AND rowid IN (SELECT rowid FROM search_index WHERE search_index MATCH ?1
                         ORDER BY rowid DESC LIMIT ?2)",
    )?;
    let found = stmt.query_map(
        params![term.fts5(Scope::Sender), SENDERS_READ as i64],
        |row| row.get(0),
    )?;
    Ok(found.collect::<Result<_, _>>()?)
}

/// The other WhatsApp address (phone number or LID) of the same person.
fn other_addresses(conn: &Connection, id: &str) -> Result<Vec<String>, DbError> {
    if !id.contains('@') {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare_cached(
        "SELECT value FROM sync_state WHERE connection_id LIKE '%/jid-alias' AND key = ?1
         UNION SELECT key FROM sync_state
         WHERE connection_id LIKE '%/jid-alias' AND value = ?1",
    )?;
    let found = stmt.query_map([id], |row| row.get(0))?;
    Ok(found.collect::<Result<_, _>>()?)
}

/// The words that stand for `id` in a text. `None` for what is not clearly an
/// id: `me` would find everything.
fn as_written(id: &str) -> Option<Vec<String>> {
    let written = match id.strip_prefix('@') {
        // A Telegram username.
        Some(username) => username,
        None => {
            let id = id.split_once('@').map_or(id, |(user, _)| user);
            let is_id = id.len() >= 5 && id.contains(|c: char| c.is_ascii_digit());
            is_id.then_some(id)?
        }
    };
    let words: Vec<String> = (search_index::words(written).into_iter())
        .map(|w| w.text)
        .collect();
    (!words.is_empty()).then_some(words)
}

/// From this length on, a word may have two mistakes instead of one.
const TWO_MISTAKES: usize = 8;
/// Most words used in place of one that is in no message.
const MAX_CORRECTIONS: usize = 3;
/// Closest words tried, when the messages that have them are not visible.
const MAX_TRIED: usize = 20;

/// Replace each word that no message nor event has by the closest ones that some have.
/// A word is never replaced when it exists, whatever the filters keep.
pub(super) fn correct(conn: &Connection, terms: &mut [Term]) -> Result<Vec<Correction>, DbError> {
    let mut corrections = Vec::new();
    for term in terms {
        let Some(typed) = inflected(term).cloned() else {
            continue;
        };
        if is_visible(conn, term)? {
            continue;
        }
        let mut found: Vec<Term> = Vec::new();
        for word in close_words(conn, &typed)? {
            let mut other = [Term {
                words: vec![word],
                ..term.clone()
            }];
            // A word that a limited handle cannot read must not be told.
            if !is_visible(conn, &other[0])? {
                continue;
            }
            add_names(conn, &mut other)?;
            add_forms(conn, &mut other)?;
            found.extend(other);
            if found.len() == MAX_CORRECTIONS {
                break;
            }
        }
        let used: Vec<String> = found.iter().flat_map(|t| t.words.clone()).collect();
        let mut found = found.into_iter();
        let Some(mut best) = found.next() else {
            continue;
        };
        for other in found {
            best.forms.extend(other.words);
            best.forms.extend(other.forms);
            best.ids.extend(other.ids);
        }
        *term = best;
        corrections.push(Correction { typed, used });
    }
    Ok(corrections)
}

/// Whether the term finds a message or an event that this handle may read.
fn is_visible(conn: &Connection, term: &Term) -> Result<bool, DbError> {
    let mut stmt = conn.prepare_cached(
        // The index first: the first message found is enough.
        "SELECT EXISTS (SELECT 1 FROM search_index f CROSS JOIN messages m ON m.rowid = f.rowid
                        WHERE f.search_index MATCH ?1)
         OR EXISTS (SELECT 1 FROM search_events_index f CROSS JOIN events e ON e.rowid = f.rowid
                    WHERE f.search_events_index MATCH ?2)",
    )?;
    let queries = [term.fts5(Scope::All), term.fts5(Scope::Event)];
    Ok(stmt.query_row(queries, |row| row.get(0))?)
}

/// The words of the index with the fewest letters added, removed, replaced or
/// swapped, the most common first. Those with the same first letter are tried
/// before the others: it is seldom the wrong one, and they are far fewer.
fn close_words(conn: &Connection, typed: &str) -> Result<Vec<String>, DbError> {
    let first: String = typed.chars().take(1).collect();
    let close = close_words_from(conn, typed, &first, &format!("{first}\u{10ffff}"))?;
    if close.is_empty() {
        return close_words_from(conn, typed, "", "\u{10ffff}");
    }
    Ok(close)
}

/// [`close_words`], among the words of the index from `start` up to `end`.
fn close_words_from(
    conn: &Connection,
    typed: &str,
    start: &str,
    end: &str,
) -> Result<Vec<String>, DbError> {
    open_vocabulary(conn)?;
    let length = typed.chars().count();
    let most = if length < TWO_MISTAKES { 1 } else { 2 };
    let mut stmt = conn.prepare_cached(
        "SELECT term, doc FROM temp.search_vocabulary WHERE term >= ?1 AND term < ?2",
    )?;
    let mut rows = stmt.query([start, end])?;
    let mut close: Vec<(usize, i64, String)> = Vec::new();
    while let Some(row) = rows.next()? {
        // Read in place: most words are discarded by their length.
        let Ok(word) = row.get_ref(0)?.as_str() else {
            continue;
        };
        let letters = word.chars().count();
        if letters < MIN_FORM || letters.abs_diff(length) > most {
            continue;
        }
        let distance = strsim::osa_distance(typed, word);
        if distance <= most && word.chars().all(char::is_alphabetic) {
            close.push((distance, -row.get::<_, i64>(1)?, word.to_string()));
        }
    }
    close.sort();
    let least = close.first().map_or(0, |c| c.0);
    let mut words: Vec<String> = Vec::new();
    for (_, _, word) in close.into_iter().take_while(|c| c.0 == least) {
        if words.len() < MAX_TRIED && !words.contains(&word) {
            words.push(word);
        }
    }
    Ok(words)
}

/// The word of the term, when it may have other forms: neither a phrase, a
/// number nor the start of a word.
fn inflected(term: &Term) -> Option<&String> {
    match term.words.as_slice() {
        [word]
            if !term.phrase
                && !term.prefix
                && word.chars().count() >= MIN_FORM
                && word.chars().all(char::is_alphabetic) =>
        {
            Some(word)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every line of the list can be used, and says something once.
    #[test]
    fn the_list_of_synonyms_is_sound() {
        let groups = synonyms();
        assert!(groups.len() > 100);
        for group in groups {
            let written: Vec<String> = group.iter().map(|e| e.written.join(" ")).collect();
            assert!(group.len() > 1, "alone: {written:?}");
            for expression in group {
                assert!(!expression.written.is_empty(), "empty: {written:?}");
                assert!(
                    expression.typed.iter().any(|t| !t.common),
                    "says nothing: {written:?}"
                );
            }
            let mut once = written.clone();
            once.sort();
            once.dedup();
            assert_eq!(once.len(), written.len(), "twice: {written:?}");
        }
    }
}
