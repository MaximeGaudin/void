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

/// Length in bytes and in characters of the entity that `text` starts with.
fn entity(text: &str) -> Option<(usize, usize)> {
    if !text.starts_with('&') {
        return None;
    }
    let end = text.bytes().take(MAX_ENTITY + 2).position(|b| b == b';')?;
    let source = &text[..=end];
    let is_entity = source.is_ascii() && html_escape::decode_html_entities(source) != source;
    is_entity.then_some((end + 1, end + 1))
}

/// The words of `text`, in order. HTML entities are decoded: Slack sends `R&D`
/// as `R&amp;D`.
pub(super) fn words(text: &str) -> Vec<Word> {
    let bytes = text.as_bytes();
    let mut words: Vec<Word> = Vec::new();
    // What the text just before is, when it is in the last word.
    let mut before = Class::Separator;
    // The same place, in bytes and in characters.
    let (mut i, mut position) = (0, 0);
    while i < bytes.len() {
        // Most of a text is ASCII: read a word at a time.
        let run = bytes[i..]
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric())
            .count();
        if run > 0 {
            let part = &text[i..i + run];
            let at = Span {
                start: position,
                end: position + run,
            };
            match words.last_mut().filter(|_| before == Class::Letter) {
                Some(word) => {
                    word.text
                        .extend(part.chars().map(|c| c.to_ascii_lowercase()));
                    word.at.end = at.end;
                }
                None => words.push(Word {
                    text: part.to_ascii_lowercase(),
                    at,
                }),
            }
            before = Class::Letter;
            i += run;
            position += run;
            continue;
        }
        if bytes[i].is_ascii() && bytes[i] != b'&' {
            before = Class::Separator;
            i += 1;
            position += 1;
            continue;
        }
        let rest = &text[i..];
        let entity = entity(rest);
        let (len, chars) = entity.unwrap_or((rest.chars().next().map_or(1, char::len_utf8), 1));
        let source = &rest[..len];
        let at = Span {
            start: position,
            end: position + chars,
        };
        if entity.is_some() {
            for c in html_escape::decode_html_entities(source).chars() {
                add_character(&mut words, &mut before, c, at);
            }
        } else if let Some(c) = source.chars().next() {
            add_character(&mut words, &mut before, c, at);
        }
        i += len;
        position += chars;
    }
    words
}

/// Add a character to the last word, or start one with it.
fn add_character(words: &mut Vec<Word>, before: &mut Class, c: char, at: Span) {
    let class = classify(c);
    // An accent or a vowel sign belongs to the letter it follows.
    let joins = *before != Class::Separator
        && ((class, *before) == (Class::Letter, Class::Letter) || is_combining_mark(c));
    match class {
        Class::Invisible => {}
        Class::Separator => *before = class,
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
                *before = class;
            }
        }
    }
}

/// The words of `text` as the index stores them.
pub(super) fn indexed(text: &str) -> String {
    join(&words(text))
}

fn join(words: &[Word]) -> String {
    let mut joined = String::with_capacity(words.iter().map(|w| w.text.len() + 1).sum());
    for (i, word) in words.iter().enumerate() {
        if i > 0 {
            joined.push(' ');
        }
        joined.push_str(&word.text);
    }
    joined
}

/// Digits of a phone number that do not depend on how it is dialled:
/// `+33 6 12 34 56 78` and `0612345678` end alike.
const PHONE_END: usize = 9;

/// Other spellings that a text holds, as words of the index: `email` for
/// `e-mail`, and one form for all those of a phone number.
pub(super) fn variants(text: &str) -> Vec<Word> {
    variants_of(text, &words(text))
}

/// [`variants`], from the words of the text.
pub(super) fn variants_of(text: &str, words: &[Word]) -> Vec<Word> {
    // Most texts have none, and are not read again.
    let some = |b: &u8| *b == b'-' || b.is_ascii_digit();
    if !text.as_bytes().iter().any(some) && !text.contains(['\u{2010}', '\u{2011}']) {
        return Vec::new();
    }
    let chars: Vec<char> = text.chars().collect();
    // What is between two words that follow each other.
    let between = |i: usize| {
        chars
            .get(words[i].at.end..words[i + 1].at.start)
            .unwrap_or(&[])
    };
    let mut found = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let is_number = |w: &Word| w.text.bytes().all(|b| b.is_ascii_digit());
        let number = is_number(&words[i]);
        let mut last = i;
        while last + 1 < words.len()
            && is_number(&words[last + 1]) == number
            && match between(last) {
                ['-' | '\u{2010}' | '\u{2011}'] => true,
                [' ' | '.' | '\u{a0}' | '\u{202f}' | '/'] => number,
                _ => false,
            }
        {
            last += 1;
        }
        let run = &words[i..=last];
        let joined: String = run.iter().map(|w| w.text.as_str()).collect();
        let at = Span {
            start: run[0].at.start,
            end: words[last].at.end,
        };
        if number {
            let plus = at.start > 0 && chars.get(at.start - 1) == Some(&'+');
            let dialled = plus || joined.starts_with('0') || (run.len() == 1 && joined.len() > 10);
            if dialled && (PHONE_END..=15).contains(&joined.len()) {
                let text = format!("tel{}", &joined[joined.len() - PHONE_END..]);
                found.push(Word { text, at });
            }
        } else if (2..=3).contains(&run.len())
            && run.iter().all(|w| w.text.chars().all(char::is_alphabetic))
        {
            found.push(Word { text: joined, at });
        }
        i = last + 1;
    }
    found
}

/// [`variants`] as the index stores them.
pub(super) fn indexed_variants(text: &str) -> String {
    join(&variants(text))
}

/// The columns of the index: the words of `m`, a row of `messages`.
fn columns(m: &str) -> String {
    // Recipients of the messages the user sent only: their own address is on
    // every email they receive.
    let sent_to = format!(
        "CASE WHEN {m}.is_from_me = 1
              THEN char(10) || void_recipients_text({m}.metadata) ELSE '' END"
    );
    format!(
        "void_words({m}.body), void_subject({m}.metadata), void_words({m}.sender_name),
         void_words({m}.sender || {sent_to}),
         void_words((SELECT name FROM conversations WHERE id = {m}.conversation_id)),
         void_files({m}.media_type, {m}.metadata),
         CASE WHEN {m}.is_from_me = 1 THEN void_recipients({m}.metadata) END,
         void_variants(ifnull({m}.body, '') || char(10)
                       || ifnull(void_subject_text({m}.metadata), '') || char(10) || {m}.sender)"
    )
}

const INSERT: &str = "INSERT INTO search_index(
        rowid, body, subject, sender, address, conversation, files, recipients, variants)";

/// Create the index, fill it, and keep it in step with the messages.
///
/// It holds no copy of the texts (`content=''`). The words are separated by
/// spaces and only `ascii` leaves every other character alone: `unicode61`
/// knows the letters of an old version of Unicode.
fn create(conn: &Connection) -> Result<(), DbError> {
    conn.execute_batch(&format!(
        "
        CREATE VIRTUAL TABLE search_index USING fts5(
            body, subject, sender, address, conversation, files, recipients, variants,
            content='', contentless_delete=1, tokenize='ascii'
        );
        {INSERT} SELECT m.rowid, {all} FROM messages m;
        INSERT INTO search_index(search_index) VALUES('optimize');

        CREATE TRIGGER search_message_insert AFTER INSERT ON messages BEGIN
            {INSERT} SELECT new.rowid, {new};
        END;
        CREATE TRIGGER search_message_delete AFTER DELETE ON messages BEGIN
            DELETE FROM search_index WHERE rowid = old.rowid;
        END;
        -- Archiving, reading or reacting changes nothing here.
        CREATE TRIGGER search_message_update
        AFTER UPDATE OF body, sender_name, sender, conversation_id, media_type, metadata,
                        is_from_me
        ON messages
        WHEN new.body IS NOT old.body
            OR new.sender_name IS NOT old.sender_name
            OR new.sender IS NOT old.sender
            OR new.conversation_id IS NOT old.conversation_id
            OR new.is_from_me IS NOT old.is_from_me
            OR ((new.metadata IS NOT old.metadata OR new.media_type IS NOT old.media_type)
                AND (void_subject_text(new.metadata) IS NOT void_subject_text(old.metadata)
                     OR void_recipients_text(new.metadata)
                        IS NOT void_recipients_text(old.metadata)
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

/// Build the index, in place of a former one if there is.
pub(super) fn create_again(conn: &Connection) -> Result<(), DbError> {
    conn.execute_batch(
        "
        DROP TRIGGER IF EXISTS search_message_insert;
        DROP TRIGGER IF EXISTS search_message_delete;
        DROP TRIGGER IF EXISTS search_message_update;
        DROP TRIGGER IF EXISTS search_conversation_name;
        DROP TABLE IF EXISTS search_index;
        ",
    )?;
    create(conn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn other_spellings_of_compounds_and_phone_numbers() {
        for (text, expected) in [
            ("an e-mail, a Follow-Up", "email followup"),
            ("a - b, one-two-three-four, x-2", ""),
            ("+33 6 12 34 56 78", "tel612345678"),
            ("06.12.34.56.78 or 0612345678", "tel612345678 tel612345678"),
            ("33612345678@s.whatsapp.net", "tel612345678"),
            ("on 2026-12-25 10 20, 1234567890, 42", ""),
            ("0123456789012345678", ""),
        ] {
            assert_eq!(indexed_variants(text), expected, "{text:?}");
        }
        let phone = &variants("call +33 6 12 34 56 78!")[0];
        assert_eq!((phone.at.start, phone.at.end), (6, 22));
    }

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
