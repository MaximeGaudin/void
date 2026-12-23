//! Text helpers: message bodies come from anyone, so nothing in them may
//! reach the terminal as a control sequence, and they are wrapped by display
//! width, not by characters.

use ratatui::text::Span;

/// Columns `s` takes on screen.
pub fn width(s: &str) -> usize {
    Span::raw(s).width()
}

/// `raw` without anything a terminal could act on (escape sequences, control
/// characters, direction overrides); tabs become spaces, newlines are kept.
pub fn sanitize(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.replace("\r\n", "\n").chars() {
        match c {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            '\u{ad}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{feff}' => {}
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// One line for a list row: whitespace collapsed.
pub fn one_line(raw: &str) -> String {
    let clean = sanitize(raw);
    clean.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `s` cut to `max` columns, with an ellipsis when something was cut.
pub fn truncate(s: &str, max: usize) -> String {
    if width(s) <= max {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = width(c.encode_utf8(&mut [0; 4]));
        if used + w + 1 > max {
            break;
        }
        used += w;
        out.push(c);
    }
    if max > 0 {
        out.push('…');
    }
    out
}

/// Break `text` into lines of at most `max` columns, at spaces when possible.
/// Several blank lines in a row are reduced to one.
pub fn wrap(text: &str, max: usize) -> Vec<String> {
    let max = max.max(1);
    let mut lines: Vec<String> = Vec::new();
    for paragraph in text.trim_end().split('\n') {
        let paragraph = paragraph.trim_end();
        if paragraph.is_empty() {
            if lines.last().is_some_and(|l| !l.is_empty()) {
                lines.push(String::new());
            }
            continue;
        }
        let mut line = String::new();
        let mut used = 0;
        for word in paragraph.split_inclusive(' ') {
            let w = width(word.trim_end());
            if used > 0 && used + w > max {
                lines.push(std::mem::take(&mut line).trim_end().to_string());
                used = 0;
            }
            if w > max {
                for c in word.chars() {
                    let cw = width(c.encode_utf8(&mut [0; 4]));
                    if used + cw > max {
                        lines.push(std::mem::take(&mut line));
                        used = 0;
                    }
                    line.push(c);
                    used += cw;
                }
            } else {
                line.push_str(word);
                used += width(word);
            }
        }
        lines.push(line.trim_end().to_string());
    }
    lines
}

/// Split a command line the way a shell would, for quotes and backslashes.
pub fn split_command(line: &str) -> Result<Vec<String>, &'static str> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote: Option<char> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('\''), c) => word.get_or_insert_default().push(c),
            (_, '\\') => match chars.next() {
                Some(next) => word.get_or_insert_default().push(next),
                None => return Err("nothing after the last backslash"),
            },
            (Some(_), c) => word.get_or_insert_default().push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, c) if c.is_whitespace() => words.extend(word.take()),
            (None, c) => word.get_or_insert_default().push(c),
        }
    }
    if quote.is_some() {
        return Err("a quote is not closed");
    }
    words.extend(word);
    Ok(words)
}

/// The first web address in `text`.
pub fn first_link(text: &str) -> Option<&str> {
    let start = ["https://", "http://"]
        .iter()
        .filter_map(|p| text.find(p))
        .min()?;
    let rest = &text[start..];
    let end = rest
        .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '|' | ')' | ']'))
        .unwrap_or(rest.len());
    Some(rest[..end].trim_end_matches(['.', ',', ';', ':', '!', '?']))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_cannot_drive_the_terminal() {
        let evil = "hi\x1b]52;c;ZXZpbA==\x07\x1b[2J\u{202e}there\u{9b}31m";
        let clean = sanitize(evil);
        assert!(clean.chars().all(|c| !c.is_control()), "{clean:?}");
        assert!(!clean.contains('\u{202e}'));
        assert_eq!(sanitize("a\r\nb\tc"), "a\nb    c");
        assert_eq!(one_line("  a\n\n b  c "), "a b c");
    }

    #[test]
    fn wrapping_counts_columns() {
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap("abcdefgh", 3), ["abc", "def", "gh"]);
        assert_eq!(wrap("a\n\n\n\nb\n", 5), ["a", "", "b"]);
        // Wide characters take two columns.
        assert_eq!(wrap("日本語", 4), ["日本", "語"]);
        for line in wrap("mot très-long-et-insécable 日本語テキスト fin", 9) {
            assert!(width(&line) <= 9, "{line}");
        }
    }

    #[test]
    fn truncation_fits_the_column() {
        assert_eq!(truncate("hello", 5), "hello");
        assert_eq!(truncate("hello!", 5), "hell…");
        assert!(width(&truncate("日本語テキスト", 6)) <= 6);
        assert_eq!(truncate("x", 0), "");
    }

    #[test]
    fn commands_are_split_like_a_shell() {
        let split = |s| split_command(s).unwrap();
        assert_eq!(
            split(r##"send --to "#a b" x"##),
            ["send", "--to", "#a b", "x"]
        );
        assert_eq!(split(r"a 'b \ c' d\ e ''"), ["a", r"b \ c", "d e", ""]);
        assert!(split_command("a \"b").is_err());
    }

    #[test]
    fn links_are_found_in_text() {
        assert_eq!(
            first_link("see (https://a.b/c?d=1)."),
            Some("https://a.b/c?d=1")
        );
        assert_eq!(first_link("<https://x.y|label>"), Some("https://x.y"));
        assert_eq!(first_link("Go to http://a.b, now"), Some("http://a.b"));
        assert_eq!(first_link("nothing"), None);
    }
}
