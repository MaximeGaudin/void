//! Colours. The terminal's own background and text colour are kept, so the
//! output fits light and dark themes; colour only carries meaning.

use std::sync::OnceLock;

#[derive(Debug, Clone, Copy)]
pub(crate) enum Role<'a> {
    /// The name `void`.
    Brand,
    Accent,
    Link,
    Bold,
    Dim,
    /// Rules and other marks that only separate.
    Faint,
    Success,
    Warning,
    Error,
    /// The text cursor of a field.
    Cursor,
    Rgb((u8, u8, u8)),
    /// The colour people know a service by.
    Connector(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Depth {
    None,
    Indexed,
    True,
}

#[derive(Debug, Clone, Copy)]
struct Theme {
    depth: Depth,
    light: bool,
}

fn theme() -> &'static Theme {
    static THEME: OnceLock<Theme> = OnceLock::new();
    THEME.get_or_init(Theme::detect)
}

pub(crate) fn paint(role: Role, text: &str) -> String {
    theme().paint(role, text)
}

pub(crate) fn has_colours() -> bool {
    theme().depth != Depth::None
}

pub(crate) fn is_light_background() -> bool {
    theme().light
}

impl Theme {
    fn detect() -> Self {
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

    fn paint(&self, role: Role, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let grey = |dark: u8, light: u8| {
            let v = if self.light { light } else { dark };
            (v, v.saturating_add(3), v.saturating_add(14))
        };
        const ACCENT: (u8, u8, u8) = (0x5b, 0x8d, 0xef);
        let (attributes, rgb) = match role {
            Role::Brand => ("1", Some(ACCENT)),
            Role::Accent => ("", Some(ACCENT)),
            Role::Link => ("4", Some(ACCENT)),
            Role::Bold => ("1", None),
            Role::Cursor => ("7", None),
            Role::Dim | Role::Faint if self.depth == Depth::None => ("2", None),
            Role::Dim => ("", Some(grey(0x8c, 0x68))),
            Role::Faint => ("", Some(grey(0x55, 0xb4))),
            Role::Success => ("", Some((0x3f, 0xb9, 0x6b))),
            Role::Warning if self.light => ("", Some((0xa8, 0x72, 0x00))),
            Role::Warning => ("", Some((0xe0, 0xa0, 0x3c))),
            Role::Error => ("", Some((0xe5, 0x5b, 0x5b))),
            Role::Rgb(rgb) => ("", Some(rgb)),
            Role::Connector(id) => ("", Some(connector_colour(id))),
        };
        let mut codes: Vec<String> = Vec::new();
        if !attributes.is_empty() {
            codes.push(attributes.into());
        }
        codes.extend(rgb.and_then(|c| self.colour(c)));
        if codes.is_empty() {
            return text.to_string();
        }
        format!("\x1b[{}m{text}\x1b[0m", codes.join(";"))
    }

    fn colour(&self, (r, g, b): (u8, u8, u8)) -> Option<String> {
        match self.depth {
            Depth::None => None,
            Depth::True => Some(format!("38;2;{r};{g};{b}")),
            Depth::Indexed => {
                // Nearest colour of the 6x6x6 cube of 256-colour terminals.
                let step = |v: u8| match v {
                    0..=47 => 0u8,
                    48..=114 => 1,
                    _ => (v - 35) / 40,
                };
                let index = 16 + 36 * step(r) + 6 * step(g) + step(b);
                Some(format!("38;5;{index}"))
            }
        }
    }
}

fn connector_colour(connector: &str) -> (u8, u8, u8) {
    match connector {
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
        "ntfy" => (0x3d, 0xa8, 0x8a),
        _ => (0x80, 0x84, 0x90),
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
        let paint = |depth, role| {
            Theme {
                depth,
                light: false,
            }
            .paint(role, "x")
        };
        assert_eq!(
            paint(Depth::True, Role::Accent),
            "\x1b[38;2;91;141;239mx\x1b[0m"
        );
        assert_eq!(paint(Depth::Indexed, Role::Accent), "\x1b[38;5;69mx\x1b[0m");
        assert_eq!(paint(Depth::None, Role::Accent), "x");
        assert_eq!(paint(Depth::None, Role::Link), "\x1b[4mx\x1b[0m");
    }

    #[test]
    fn the_background_is_told_by_the_terminal_or_the_user() {
        assert!(is_light("", "0;15") && is_light("light", "15;0"));
        assert!(!is_light("", "15;0") && !is_light("dark", "0;15") && !is_light("", ""));
    }
}
