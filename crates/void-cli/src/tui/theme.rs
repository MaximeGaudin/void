//! Colours. The terminal's own background and text colour are kept, so the
//! interface fits light and dark themes; colour only carries meaning.

use ratatui::style::{Color, Modifier, Style};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    None,
    Indexed,
    True,
}

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    depth: Depth,
    light: bool,
}

impl Theme {
    #[cfg(test)]
    pub fn new(depth: Depth) -> Self {
        Self {
            depth,
            light: false,
        }
    }

    pub fn detect() -> Self {
        let var = |name: &str| std::env::var(name).unwrap_or_default();
        let depth = if !var("NO_COLOR").is_empty() {
            Depth::None
        } else if matches!(var("COLORTERM").as_str(), "truecolor" | "24bit") {
            Depth::True
        } else {
            Depth::Indexed
        };
        Self {
            depth,
            light: is_light(&var("VOID_THEME"), &var("COLORFGBG")),
        }
    }

    /// `dark` or `light`, after the terminal's background.
    fn grey(&self, dark: u8, light: u8) -> Color {
        let v = if self.light { light } else { dark };
        self.color((v, v.saturating_add(3), v.saturating_add(14)))
    }

    fn color(&self, (r, g, b): (u8, u8, u8)) -> Color {
        match self.depth {
            Depth::None => Color::Reset,
            Depth::True => Color::Rgb(r, g, b),
            Depth::Indexed => {
                // Nearest colour of the 6x6x6 cube of 256-colour terminals.
                let step = |v: u8| match v {
                    0..=47 => 0,
                    48..=114 => 1,
                    _ => (v - 35) / 40,
                };
                Color::Indexed(16 + 36 * step(r) + 6 * step(g) + step(b))
            }
        }
    }

    pub fn accent(&self) -> Style {
        Style::new().fg(self.color((0x5b, 0x8d, 0xef)))
    }

    pub fn dim(&self) -> Style {
        match self.depth {
            Depth::None => Style::new().add_modifier(Modifier::DIM),
            _ => Style::new().fg(self.grey(0x84, 0x70)),
        }
    }

    /// Rules and other lines that only separate.
    pub fn faint(&self) -> Style {
        match self.depth {
            Depth::None => Style::new().add_modifier(Modifier::DIM),
            _ => Style::new().fg(self.grey(0x55, 0xb4)),
        }
    }

    pub fn bold(&self) -> Style {
        Style::new().add_modifier(Modifier::BOLD)
    }

    pub fn error(&self) -> Style {
        Style::new().fg(self.color((0xe5, 0x5b, 0x5b)))
    }

    pub fn success(&self) -> Style {
        Style::new().fg(self.color((0x3f, 0xb9, 0x6b)))
    }

    /// The colour people know each service by, lightened where it would not
    /// show on a dark background.
    pub fn connector(&self, connector: &str) -> Style {
        Style::new().fg(self.color(match connector {
            "whatsapp" => (0x25, 0xd3, 0x66),
            "imessage" => (0x34, 0xc7, 0x9a),
            "telegram" => (0x2a, 0xab, 0xee),
            "slack" => (0xd0, 0x6b, 0xc8),
            "gmail" => (0xea, 0x5a, 0x4c),
            "calendar" => (0x4f, 0x8f, 0xf7),
            "linkedin" => (0x3b, 0x8f, 0xd6),
            "github" => (0x9a, 0x7f, 0xe8),
            "hackernews" => (0xff, 0x7a, 0x1a),
            "googlenews" => (0x5f, 0xa8, 0xd3),
            "reddit" => (0xff, 0x5c, 0x26),
            "circleback" => (0xe0, 0xa0, 0x3c),
            "withings" => (0x2b, 0xb5, 0xa8),
            _ => (0x80, 0x84, 0x90),
        }))
    }

    /// A steady colour per person.
    pub fn person(&self, name: &str) -> Style {
        const COLORS: [(u8, u8, u8); 7] = [
            (0x5f, 0xa8, 0xd3),
            (0xd0, 0x8c, 0x60),
            (0x7f, 0xb0, 0x69),
            (0xb8, 0x8a, 0xd8),
            (0xd0, 0x7a, 0x92),
            (0x4f, 0xb3, 0xa5),
            (0xc9, 0xa2, 0x4a),
        ];
        let hash = name
            .bytes()
            .fold(0usize, |h, b| h.wrapping_mul(31).wrapping_add(b.into()));
        Style::new().fg(self.color(COLORS[hash % COLORS.len()]))
    }
}

/// Whether the background is light: `VOID_THEME` (`light` or `dark`) decides,
/// else `COLORFGBG` (`<text>;<background>`), which some terminals set.
fn is_light(choice: &str, fg_bg: &str) -> bool {
    match choice {
        "light" => true,
        "dark" => false,
        _ => matches!(fg_bg.rsplit(';').next(), Some("7" | "15")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_follow_what_the_terminal_supports() {
        let rgb = (0xff, 0x00, 0x00);
        assert_eq!(Theme::new(Depth::True).color(rgb), Color::Rgb(255, 0, 0));
        assert_eq!(Theme::new(Depth::Indexed).color(rgb), Color::Indexed(196));
        assert_eq!(Theme::new(Depth::None).color(rgb), Color::Reset);
    }

    #[test]
    fn the_background_is_told_by_the_terminal_or_the_user() {
        assert!(is_light("", "0;15") && is_light("light", "15;0"));
        assert!(!is_light("", "15;0") && !is_light("dark", "0;15") && !is_light("", ""));
    }
}
