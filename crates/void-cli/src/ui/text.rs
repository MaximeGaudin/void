//! Text measured in terminal columns, not characters.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Columns `s` takes on screen.
pub(crate) fn width(s: &str) -> usize {
    s.width()
}

/// One line without anything a terminal could act on (escape sequences,
/// control characters, direction overrides): errors quote remote services.
pub(crate) fn sanitize(raw: &str) -> String {
    raw.chars()
        .map(|c| if c == '\t' { ' ' } else { c })
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect()
}

/// `s` cut to `max` columns, with an ellipsis when something was cut.
pub(crate) fn truncate(s: &str, max: usize) -> String {
    if width(s) <= max {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 1;
    for c in s.chars() {
        used += c.width().unwrap_or(0);
        if used > max {
            break;
        }
        out.push(c);
    }
    if max > 0 {
        out.push('…');
    }
    out
}

/// The end of `s` that fits in `max` columns.
pub(crate) fn tail(s: &str, max: usize) -> &str {
    let mut used = 0;
    let mut start = s.len();
    for (i, c) in s.char_indices().rev() {
        used += c.width().unwrap_or(0);
        if used > max {
            break;
        }
        start = i;
    }
    &s[start..]
}

/// Break `text` at spaces into lines of at most `max` columns. A longer word
/// is kept whole, so that an address can still be copied.
pub(crate) fn wrap(text: &str, max: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    for word in text.split_inclusive(' ') {
        let last = lines.last_mut().expect("never empty");
        if !last.is_empty() && width(last) + width(word.trim_end()) > max {
            last.truncate(last.trim_end().len());
            lines.push(word.to_string());
        } else {
            last.push_str(word);
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_cut_by_columns() {
        assert_eq!(truncate("日本語", 5), "日本…");
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(tail("日本語", 4), "本語");
        assert_eq!(tail("abc", 0), "");
        assert_eq!(wrap("aa bb cc", 5), ["aa bb", "cc"]);
        assert_eq!(wrap("a longword b", 4), ["a", "longword", "b"]);
    }

    #[test]
    fn an_error_cannot_drive_the_terminal() {
        assert_eq!(sanitize("a\x1b[2J\u{202e}b\tc"), "a[2Jb c");
    }
}
