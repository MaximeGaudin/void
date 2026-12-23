//! A small text field: one or several lines, with a cursor.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::text::sanitize;

#[derive(Debug, Default, Clone)]
pub struct Editor {
    chars: Vec<char>,
    cursor: usize,
    multiline: bool,
}

impl Editor {
    pub fn line() -> Self {
        Self::default()
    }

    pub fn multiline(text: &str) -> Self {
        let chars: Vec<char> = text.chars().collect();
        Self {
            cursor: chars.len(),
            chars,
            multiline: true,
        }
    }

    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }

    pub fn is_blank(&self) -> bool {
        self.chars.iter().all(|c| c.is_whitespace())
    }

    /// The text before and after the cursor.
    pub fn split(&self) -> (String, String) {
        let (a, b) = self.chars.split_at(self.cursor);
        (a.iter().collect(), b.iter().collect())
    }

    pub fn insert(&mut self, text: &str) {
        for c in sanitize(text).chars() {
            let c = if c == '\n' && !self.multiline { ' ' } else { c };
            self.chars.insert(self.cursor, c);
            self.cursor += 1;
        }
    }

    fn line_start(&self, from: usize) -> usize {
        self.chars[..from]
            .iter()
            .rposition(|c| *c == '\n')
            .map_or(0, |i| i + 1)
    }

    fn line_end(&self, from: usize) -> usize {
        self.chars[from..]
            .iter()
            .position(|c| *c == '\n')
            .map_or(self.chars.len(), |i| from + i)
    }

    fn word_start(&self) -> usize {
        let before = &self.chars[..self.cursor];
        let end = before
            .iter()
            .rposition(|c| !c.is_whitespace())
            .map_or(0, |i| i + 1);
        before[..end]
            .iter()
            .rposition(|c| c.is_whitespace())
            .map_or(0, |i| i + 1)
    }

    /// Handle an editing key; `false` when the key means nothing here.
    pub fn on_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('a') if ctrl => self.cursor = self.line_start(self.cursor),
            KeyCode::Char('e') if ctrl => self.cursor = self.line_end(self.cursor),
            KeyCode::Char('u') if ctrl => {
                let start = self.line_start(self.cursor);
                self.chars.drain(start..self.cursor);
                self.cursor = start;
            }
            KeyCode::Char('w') if ctrl => self.delete_word(),
            KeyCode::Backspace if alt => self.delete_word(),
            KeyCode::Char('j') if ctrl && self.multiline => self.insert("\n"),
            KeyCode::Enter if self.multiline && !key.modifiers.is_empty() => self.insert("\n"),
            KeyCode::Char(c) if !ctrl && !alt => self.insert(c.encode_utf8(&mut [0; 4])),
            // Composed characters of some layouts arrive with Alt set.
            KeyCode::Char(c) if alt && !c.is_ascii() => self.insert(c.encode_utf8(&mut [0; 4])),
            KeyCode::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.chars.remove(self.cursor);
            }
            KeyCode::Delete if self.cursor < self.chars.len() => {
                self.chars.remove(self.cursor);
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.chars.len()),
            KeyCode::Home => self.cursor = self.line_start(self.cursor),
            KeyCode::End => self.cursor = self.line_end(self.cursor),
            KeyCode::Up if self.multiline => {
                let start = self.line_start(self.cursor);
                if start > 0 {
                    let above = self.line_start(start - 1);
                    self.cursor = (above + self.cursor - start).min(start - 1);
                }
            }
            KeyCode::Down if self.multiline => {
                let start = self.line_start(self.cursor);
                let end = self.line_end(self.cursor);
                if end < self.chars.len() {
                    let below_end = self.line_end(end + 1);
                    self.cursor = (end + 1 + self.cursor - start).min(below_end);
                }
            }
            _ => return false,
        }
        true
    }

    fn delete_word(&mut self) {
        let start = self.word_start();
        self.chars.drain(start..self.cursor);
        self.cursor = start;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(e: &mut Editor, code: KeyCode, modifiers: KeyModifiers) {
        e.on_key(KeyEvent::new(code, modifiers));
    }

    #[test]
    fn editing_and_moving() {
        let mut e = Editor::multiline("héllo wörld");
        press(&mut e, KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert_eq!(e.text(), "héllo ");
        press(&mut e, KeyCode::Enter, KeyModifiers::ALT);
        e.insert("two\r\nthree");
        assert_eq!(e.text(), "héllo \ntwo\nthree");
        press(&mut e, KeyCode::Up, KeyModifiers::NONE);
        press(&mut e, KeyCode::Char('!'), KeyModifiers::NONE);
        assert_eq!(e.text(), "héllo \ntwo!\nthree");
        press(&mut e, KeyCode::Home, KeyModifiers::NONE);
        press(&mut e, KeyCode::Backspace, KeyModifiers::NONE);
        assert_eq!(e.text(), "héllo two!\nthree");
        assert_eq!(e.split().0, "héllo ");
    }

    #[test]
    fn a_single_line_stays_one() {
        let mut e = Editor::line();
        e.insert("a\nb\x1b[0m");
        assert_eq!(e.text(), "a b[0m");
        assert!(!e.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    }
}
