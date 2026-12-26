//! The full-text index: how a text is cut into words, and the table that
//! holds them.
//!
//! The words of the messages, of the queries and of the snippets all come from
//! [`words`], so they always agree. SQLite's FTS5 only stores and ranks them:
//! its own tokenizer finds them already separated by spaces.

use rusqlite::Connection;
use unicode_normalization::char::is_combining_mark;
use unicode_normalization::UnicodeNormalization;

use super::search_text::Span;
use crate::error::DbError;

/// Longest HTML entity name read: `&CounterClockwiseContourIntegral;`.
const MAX_ENTITY: usize = 33;

/// A word of a text, in its plain form, and where it is in the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Word {
    pub text: String,
    pub at: Span,
}

/// What a character is to the search.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    /// Part of a word.
    Letter,
    /// A word of its own: an emoji, or a character of a script written without
    /// spaces, whose words are then found as phrases.
    Alone,
    /// Not seen by the reader: neither in a word nor the end of one.
    Invisible,
    Separator,
}

fn classify(c: char) -> Class {
    match c {
        // Soft hyphen, zero width characters, direction and variation marks,
        // skin tones.
        '\u{ad}'
        | '\u{34f}'
        | '\u{200b}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{2064}'
        | '\u{fe00}'..='\u{fe0f}'
        | '\u{feff}'
        | '\u{1f3fb}'..='\u{1f3ff}' => Class::Invisible,
        '\u{231a}'..='\u{231b}'
        | '\u{23e9}'..='\u{23fa}'
        | '\u{2600}'..='\u{27bf}'
        | '\u{2b50}'
        | '\u{2b55}'
        | '\u{1f000}'..='\u{1faff}' => Class::Alone,
        _ if is_unspaced(c) => Class::Alone,
        _ if c.is_alphanumeric() || is_combining_mark(c) => Class::Letter,
        _ => Class::Separator,
    }
}

/// Letters of the scripts written without spaces between words. Korean has
/// spaces, but glues endings to its words.
fn is_unspaced(c: char) -> bool {
    matches!(c,
        '\u{e00}'..='\u{eff}'       // Thai, Lao
        | '\u{1000}'..='\u{109f}'   // Myanmar
        | '\u{1780}'..='\u{17ff}'   // Khmer
        | '\u{3005}'..='\u{3007}' | '\u{3041}'..='\u{30ff}' | '\u{31f0}'..='\u{31ff}'
        | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}'
        | '\u{ac00}'..='\u{d7a3}'   // Hangul syllables
        | '\u{f900}'..='\u{faff}' | '\u{ff66}'..='\u{ff9f}'
        | '\u{20000}'..='\u{3ffff}')
        && (c.is_alphanumeric() || is_combining_mark(c))
}

/// Add the plain form of `c` to `out`: lower case, without accents, ligatures
/// in full. Only the marks of Latin, Greek and Cyrillic letters are removed;
/// those of other scripts change the word.
pub(super) fn fold_char(c: char, out: &mut String) {
    if c.is_ascii() {
        out.push(c.to_ascii_lowercase());
        return;
    }
    if ('\u{ac00}'..='\u{d7a3}').contains(&c) {
        out.push(c);
        return;
    }
    for c in c.nfkd().flat_map(char::to_lowercase) {
        match c {
            '\u{300}'..='\u{36f}' => {}
            'æ' => out.push_str("ae"),
            'œ' => out.push_str("oe"),
            'ß' => out.push_str("ss"),
            'þ' => out.push_str("th"),
            'ø' => out.push('o'),
            'đ' | 'ð' => out.push('d'),
            'ħ' => out.push('h'),
            'ı' => out.push('i'),
            'ł' => out.push('l'),
            'ς' => out.push('σ'),
            c => out.push(c),
        }
    }
}

/// The characters of `text` with their position, HTML entities decoded:
/// Slack sends `R&D` as `R&amp;D`.
fn characters(text: &str) -> impl Iterator<Item = (char, Span)> + '_ {
    let mut rest = text;
    let mut position = 0;
    let mut decoded: Vec<char> = Vec::new();
    let mut at = Span { start: 0, end: 0 };
    std::iter::from_fn(move || {
        if let Some(c) = decoded.pop() {
            return Some((c, at));
        }
        let first = rest.chars().next()?;
        let entity = (first == '&').then(|| entity(rest)).flatten();
        let (len, chars) = match entity {
            Some((len, chars)) => (len, chars),
            None => (first.len_utf8(), 1),
        };
        at = Span {
            start: position,
            end: position + chars,
        };
        position += chars;
        let (source, after) = rest.split_at(len);
        rest = after;
        if entity.is_none() {
            return Some((first, at));
        }
        decoded = html_escape::decode_html_entities(source)
            .chars()
            .rev()
            .collect();
        decoded.pop().map(|c| (c, at))
    })
}

/// Length in bytes and in characters of the entity that `text` starts with.
fn entity(text: &str) -> Option<(usize, usize)> {
    let end = text.bytes().take(MAX_ENTITY + 2).position(|b| b == b';')?;
    let source = &text[..=end];
    let is_entity = source.is_ascii() && html_escape::decode_html_entities(source) != source;
    is_entity.then_some((end + 1, end + 1))
}

/// The words of `text`, in order.
pub(super) fn words(text: &str) -> Vec<Word> {
    let mut words: Vec<Word> = Vec::new();
    // What the text just before is, when it is in the last word.
    let mut before = Class::Separator;
    for (c, at) in characters(text) {
        let class = classify(c);
        // An accent or a vowel sign belongs to the letter it follows.
        let joins = before != Class::Separator
            && (is_combining_mark(c) || (class, before) == (Class::Letter, Class::Letter));
        match class {
            Class::Invisible => {}
            Class::Separator => before = class,
            _ if joins => {
                if let Some(word) = words.last_mut() {
                    fold_char(c, &mut word.text);
                    word.at.end = at.end;
                }
            }
            _ => {
                let mut text = String::new();
                fold_char(c, &mut text);
                // An accent that follows nothing leaves no text.
                if !text.is_empty() {
                    words.push(Word { text, at });
                    before = class;
                }
            }
        }
    }
    words
}

/// The words of `text` as the index stores them.
pub(super) fn indexed(text: &str) -> String {
    let words: Vec<String> = words(text).into_iter().map(|w| w.text).collect();
    words.join(" ")
}

/// The columns of the index: the words of `m`, a row of `messages`.
fn columns(m: &str) -> String {
    format!(
        "void_words({m}.body), void_subject({m}.metadata), void_words({m}.sender_name),
         void_words({m}.sender),
         void_words((SELECT name FROM conversations WHERE id = {m}.conversation_id)),
         void_files({m}.media_type, {m}.metadata)"
    )
}

const INSERT: &str =
    "INSERT INTO search_index(rowid, body, subject, sender, address, conversation, files)";

/// Create the index, fill it, and keep it in step with the messages.
///
/// It holds no copy of the texts (`content=''`). The words are separated by
/// spaces and only `ascii` leaves every other character alone: `unicode61`
/// knows the letters of an old version of Unicode.
pub(super) fn create(conn: &Connection) -> Result<(), DbError> {
    conn.execute_batch(&format!(
        "
        CREATE VIRTUAL TABLE search_index USING fts5(
            body, subject, sender, address, conversation, files,
            content='', contentless_delete=1, tokenize='ascii'
        );
        {INSERT} SELECT m.rowid, {all} FROM messages m;

        CREATE TRIGGER search_message_insert AFTER INSERT ON messages BEGIN
            {INSERT} SELECT new.rowid, {new};
        END;
        CREATE TRIGGER search_message_delete AFTER DELETE ON messages BEGIN
            DELETE FROM search_index WHERE rowid = old.rowid;
        END;
        -- Archiving, reading or reacting changes nothing here.
        CREATE TRIGGER search_message_update
        AFTER UPDATE OF body, sender_name, sender, conversation_id, media_type, metadata
        ON messages
        WHEN new.body IS NOT old.body
            OR new.sender_name IS NOT old.sender_name
            OR new.sender IS NOT old.sender
            OR new.conversation_id IS NOT old.conversation_id
            OR ((new.metadata IS NOT old.metadata OR new.media_type IS NOT old.media_type)
                AND (void_subject(new.metadata) IS NOT void_subject(old.metadata)
                     OR void_files(new.media_type, new.metadata)
                        IS NOT void_files(old.media_type, old.metadata)))
        BEGIN
            DELETE FROM search_index WHERE rowid = old.rowid;
            {INSERT} SELECT new.rowid, {new};
        END;
        CREATE TRIGGER search_conversation_name AFTER UPDATE OF name ON conversations
        WHEN void_words(new.name) IS NOT void_words(old.name)
        BEGIN
            DELETE FROM search_index
             WHERE rowid IN (SELECT rowid FROM messages WHERE conversation_id = new.id);
            {INSERT} SELECT m.rowid, {all} FROM messages m WHERE m.conversation_id = new.id;
        END;
        ",
        all = columns("m"),
        new = columns("new"),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_are_cut_into_plain_words() {
        for (text, expected) in [
            ("Hello, World!", "hello world"),
            ("", ""),
            (" -- ", ""),
            ("snake_case v1.7", "snake case v1 7"),
            ("ÉTÉ e\u{301}te\u{301} Œuvre ẞ", "ete ete oeuvre ss"),
            ("R&amp;D &#233;t&eacute; &nbsp;x", "r d ete x"),
            ("AT&T; &unknown; & &;", "at t unknown"),
            ("会議です ok", "会 議 て\u{3099} す ok"),
            ("は\u{3099} e\u{301}", "は\u{3099} e"),
            ("회의실", "회 의 실"),
            ("go🎉🎉 👍🏽", "go 🎉 🎉 👍"),
            ("in\u{ad}voice\u{200b}s", "invoices"),
            ("Void™ m² ½", "void m2 1⁄2"),
            ("ΟΔΟΣ", "οδοσ"),
            ("\u{301}", ""),
            ("a\0b", "a b"),
            ("हिन्दी", "हिन्दी"),
        ] {
            assert_eq!(indexed(text), expected, "{text:?}");
        }
    }

    #[test]
    fn positions_count_the_characters_of_the_source() {
        let text = "été R&amp;Dx 🎉 e\u{301}";
        let chars: Vec<char> = text.chars().collect();
        let found: Vec<String> = words(text)
            .iter()
            .map(|w| chars[w.at.start..w.at.end].iter().collect())
            .collect();
        assert_eq!(found, ["été", "R", "Dx", "🎉", "e\u{301}"]);
    }

    proptest::proptest! {
        /// A word never holds what separates words in the index, and reading an
        /// indexed text again changes nothing.
        #[test]
        fn indexed_words_are_stable(text in "[ -~éßŒ会ばか회ภา🎉👍🏽&;\u{ad}\u{0}\u{301}]{0,60}") {
            for word in words(&text) {
                proptest::prop_assert!(!word.text.is_empty());
                proptest::prop_assert!(
                    word.text.chars().all(|c| !c.is_ascii() || c.is_ascii_alphanumeric()),
                    "{word:?}"
                );
                proptest::prop_assert!(word.at.end <= text.chars().count());
            }
            let once = indexed(&text);
            proptest::prop_assert_eq!(indexed(&once), once);
        }
    }
}
