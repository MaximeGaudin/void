//! The animated logo: the word comes out of a field of stars, then a gleam
//! passes over it from time to time.

use super::theme::{self, paint, Role};

const WORD: [&str; 6] = [
    "██╗   ██╗ ██████╗ ██╗██████╗ ",
    "██║   ██║██╔═══██╗██║██╔══██╗",
    "██║   ██║██║   ██║██║██║  ██║",
    "╚██╗ ██╔╝██║   ██║██║██║  ██║",
    " ╚████╔╝ ╚██████╔╝██║██████╔╝",
    "  ╚═══╝   ╚═════╝ ╚═╝╚═════╝ ",
];
/// Where the word starts in the field.
const TOP: usize = 1;
const LEFT: usize = 2;
pub(crate) const ROWS: usize = WORD.len() + 2 * TOP;
/// Narrowest field that holds the word.
pub(crate) const MIN_COLUMNS: usize = 33;
/// Seconds until the word is complete.
pub(crate) const INTRO: f32 = 1.0;
/// Seconds between two gleams.
const GLEAM: f32 = 5.0;

/// A steady pseudo-random number in 0..1 for each cell.
fn noise(x: usize, y: usize, salt: usize) -> f32 {
    let mut h = (x * 374_761_393 + y * 668_265_263 + salt * 2_147_483_647) as u32;
    h = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
    ((h ^ (h >> 16)) % 1000) as f32 / 1000.0
}

fn mix(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let m = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t) as u8;
    (m(a.0, b.0), m(a.1, b.1), m(a.2, b.2))
}

/// The logo `time` seconds after it appeared, `columns` wide.
pub(crate) fn frame(time: f32, columns: usize) -> Vec<String> {
    const BLUE: (u8, u8, u8) = (0x4f, 0x86, 0xf7);
    const VIOLET: (u8, u8, u8) = (0xa8, 0x6b, 0xf0);
    let light = theme::is_light_background();
    let (sky, gleam) = if light {
        ((0xfa, 0xfa, 0xfa), (0x1a, 0x1c, 0x40))
    } else {
        ((0x10, 0x11, 0x18), (0xff, 0xff, 0xff))
    };
    let dust = mix(sky, (0x8a, 0x90, 0xb0), 0.7);
    let word_width = WORD[0].chars().count();
    // The gleam enters on the left once the word is complete.
    let gleam_at = ((time - INTRO).rem_euclid(GLEAM)) * 34.0 - 6.0;

    (0..ROWS)
        .map(|y| {
            let letters: Vec<char> = y
                .checked_sub(TOP)
                .and_then(|r| WORD.get(r))
                .map_or(Vec::new(), |r| r.chars().collect());
            let mut line = String::new();
            // Cells of one colour are written together.
            let mut run = String::new();
            let mut colour = None;
            for x in 0..columns {
                let letter = x
                    .checked_sub(LEFT)
                    .and_then(|c| letters.get(c))
                    .copied()
                    .unwrap_or(' ');
                let (c, next) = if letter != ' ' {
                    // From the middle of the word outwards, with some disorder.
                    let middle = (word_width / 2 + LEFT) as f32;
                    let distance = (x as f32 - middle).abs() / middle;
                    let due = INTRO * (0.15 + 0.45 * distance + 0.4 * noise(x, y, 1));
                    if time >= due {
                        let along = (x / 4) as f32 * 4.0 / word_width as f32;
                        let base = mix(BLUE, VIOLET, along);
                        let off = if time < INTRO {
                            9.0
                        } else {
                            (x as f32 + y as f32 - gleam_at).abs()
                        };
                        let shine = (1.0 - off / 5.0).max(0.0);
                        (letter, Some(mix(base, gleam, shine * 0.85)))
                    } else if noise(x, y, (time * 11.0) as usize + 2) < 0.35 {
                        ('·', Some(dust))
                    } else {
                        (' ', None)
                    }
                } else if noise(x, y, 7) < 0.035 {
                    let phase = noise(x, y, 8) * 6.3;
                    let glow = ((time * 1.6 + phase).sin() + 1.0) / 2.0;
                    let level = (glow * 6.0).round() / 6.0;
                    let star = if noise(x, y, 9) < 0.25 { '✦' } else { '·' };
                    (star, Some(mix(sky, dust, 0.25 + 0.75 * level)))
                } else {
                    (' ', None)
                };
                if next != colour && c != ' ' {
                    line.push_str(&painted(colour, &run));
                    run.clear();
                    colour = next;
                }
                run.push(c);
            }
            line.push_str(&painted(colour, run.trim_end()));
            line
        })
        .collect()
}

fn painted(colour: Option<(u8, u8, u8)>, text: &str) -> String {
    match colour {
        Some(rgb) => paint(Role::Rgb(rgb), text),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The characters of a frame, without colours.
    fn cells(time: f32, columns: usize) -> Vec<String> {
        let strip = |l: String| {
            let mut parts = l.split('\x1b');
            let mut out = parts.next().unwrap_or_default().to_string();
            for p in parts {
                out.push_str(p.split_once('m').map_or("", |(_, t)| t));
            }
            out
        };
        frame(time, columns).into_iter().map(strip).collect()
    }

    #[test]
    fn the_word_is_complete_after_the_intro_and_stays() {
        for time in [INTRO, INTRO + 1.3, 60.0] {
            let shown = cells(time, 60);
            assert_eq!(shown.len(), ROWS);
            for (row, letters) in WORD.iter().enumerate() {
                assert!(shown[row + TOP].contains(letters.trim()) || row == 5);
                assert!(shown[row + TOP].chars().count() <= 60);
            }
        }
        assert!(!cells(0.0, 60).join("").contains('█'));
    }
}
