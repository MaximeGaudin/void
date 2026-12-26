//! Other words that a query accepts in place of those typed, taken from the
//! words of the index.

use rusqlite::{params, Connection};
use rust_stemmers::{Algorithm, Stemmer};

use super::search_text::Term;
use crate::error::DbError;

/// Shortest word that may have other forms.
const MIN_FORM: usize = 4;
/// Forms of a word start with the same letters.
const SAME_START: usize = 3;

/// The words of the index, as a table. It belongs to the handle: a read-only
/// store has it too.
fn open_vocabulary(conn: &Connection) -> Result<(), DbError> {
    conn.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS temp.search_vocabulary
         USING fts5vocab(main, search_index, row)",
    )?;
    Ok(())
}

/// Give each term the other forms of its word that the index has: plurals and
/// conjugations, in English and in French.
///
/// Asked at search time rather than stored: the index keeps the words as they
/// are written, for exact phrases and to put them first.
pub(super) fn add_forms(conn: &Connection, terms: &mut [Term]) -> Result<(), DbError> {
    let stemmers = [Algorithm::English, Algorithm::French].map(Stemmer::create);
    for term in terms {
        let Some(word) = inflected(term) else {
            continue;
        };
        open_vocabulary(conn)?;
        let start: String = word.chars().take(SAME_START).collect();
        let stems = stemmers.each_ref().map(|s| s.stem(word).into_owned());
        let mut stmt = conn.prepare_cached(
            "SELECT term FROM temp.search_vocabulary WHERE term >= ?1 AND term < ?2",
        )?;
        let words = stmt.query_map(params![start, format!("{start}\u{10ffff}")], |row| {
            row.get::<_, String>(0)
        })?;
        let mut forms = Vec::new();
        for other in words {
            let other = other?;
            let same = (stemmers.iter().zip(&stems)).any(|(s, stem)| s.stem(&other) == *stem);
            if same && other != *word && other.chars().all(char::is_alphabetic) {
                forms.push(other);
            }
        }
        term.forms = forms;
    }
    Ok(())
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
