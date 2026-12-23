//! Emoji characters and their short names (`👍` is `+1`, or `thumbsup`).

/// One emoji per line: the character, then its names. `# ` starts a comment.
const TABLE: &str = include_str!("emoji.txt");

/// Makes a character an emoji image; often left out when typed.
const VARIATION_SELECTOR: char = '\u{FE0F}';
/// `skin-tone-2` to `skin-tone-6`.
const SKIN_TONES: [char; 5] = [
    '\u{1F3FB}',
    '\u{1F3FC}',
    '\u{1F3FD}',
    '\u{1F3FE}',
    '\u{1F3FF}',
];
const TONE_SEPARATOR: &str = "::skin-tone-";

struct Emoji {
    character: &'static str,
    name: &'static str,
}

fn find(matches: impl Fn(&str, &str) -> bool) -> Option<Emoji> {
    TABLE
        .lines()
        .filter(|line| !line.starts_with("# "))
        .find_map(|line| {
            let (character, names) = line.split_once(' ')?;
            let name = names.split(' ').next()?;
            matches(character, names).then_some(Emoji { character, name })
        })
}

fn by_name(name: &str) -> Option<Emoji> {
    find(|_, names| names.split(' ').any(|n| n == name))
}

/// The emoji of a character, and the skin tones it was given.
fn by_character(input: &str) -> Option<(Emoji, Vec<usize>)> {
    let bare = |text: &str| text.replace(VARIATION_SELECTOR, "").replace(SKIN_TONES, "");
    let wanted = bare(input);
    if wanted.is_empty() {
        return None;
    }
    let emoji = find(|character, _| bare(character) == wanted)?;
    let mut tones: Vec<usize> = input
        .chars()
        .filter_map(|c| SKIN_TONES.iter().position(|tone| *tone == c))
        .map(|index| index + 2)
        .collect();
    tones.dedup();
    Some((emoji, tones))
}

/// The Slack name of an emoji given as a character or as a short name, with or
/// without colons: `👍`, `:thumbsup:` and `+1` are all `+1`. A name missing
/// from the table is returned as it is: it can be a workspace's own emoji.
pub fn to_name(input: &str) -> anyhow::Result<String> {
    let input = input.trim();
    if let Some((emoji, tones)) = by_character(input) {
        let mut name = emoji.name.to_string();
        if !tones.is_empty() {
            let tones: Vec<String> = tones.iter().map(usize::to_string).collect();
            name.push_str(TONE_SEPARATOR);
            name.push_str(&tones.join("-"));
        }
        return Ok(name);
    }
    let name = input.trim_matches(':').to_lowercase();
    let (base, tone) = split_tone(&name);
    if base.is_empty()
        || !base
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '+' | '\''))
    {
        anyhow::bail!("\"{input}\" is not an emoji: give a character (👍) or a name (thumbsup)");
    }
    let base = by_name(base).map_or(base, |emoji| emoji.name);
    Ok(match tone {
        Some(tone) => format!("{base}{TONE_SEPARATOR}{tone}"),
        None => base.to_string(),
    })
}

/// The character of an emoji given as a character or as a short name.
pub fn to_character(input: &str) -> anyhow::Result<String> {
    let input = input.trim();
    if let Some((emoji, tones)) = by_character(input) {
        return Ok(if tones.is_empty() {
            emoji.character.to_string()
        } else {
            input.to_string()
        });
    }
    let name = input.trim_matches(':').to_lowercase();
    let (base, tone) = split_tone(&name);
    if let Some(emoji) = by_name(base) {
        let tone = tone.and_then(|t| t.parse::<usize>().ok()?.checked_sub(2));
        return Ok(match tone.and_then(|t| SKIN_TONES.get(t)) {
            // The tone follows the first character, which then needs no selector.
            Some(tone) => {
                let first = emoji.character.chars().take(1);
                let rest = emoji.character.chars().skip(1);
                let rest = rest.skip_while(|c| *c == VARIATION_SELECTOR);
                first.chain([*tone]).chain(rest).collect()
            }
            None => emoji.character.to_string(),
        });
    }
    // An emoji newer than the table.
    if !input.is_empty() && input.chars().all(|c| !c.is_ascii() && !c.is_alphanumeric()) {
        return Ok(input.to_string());
    }
    anyhow::bail!("\"{input}\" is not an emoji: give a character (👍) or a name (thumbsup)")
}

/// Every standard emoji by name: the character, the name, and for another name
/// of the same emoji (`thumbsup`) the one Slack uses (`+1`).
pub fn standard() -> impl Iterator<Item = (&'static str, &'static str, Option<&'static str>)> {
    TABLE
        .lines()
        .filter(|line| !line.starts_with("# "))
        .filter_map(|line| line.split_once(' '))
        .flat_map(|(character, names)| {
            let main = names.split(' ').next();
            names
                .split(' ')
                .map(move |name| (character, name, main.filter(|m| *m != name)))
        })
}

fn split_tone(name: &str) -> (&str, Option<&str>) {
    match name.split_once(TONE_SEPARATOR) {
        Some((base, tone)) => (base, Some(tone)),
        None => (name, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_found_from_every_form() {
        for (input, name) in [
            ("👍", "+1"),
            ("thumbsup", "+1"),
            (":+1:", "+1"),
            ("❤️", "heart"),
            ("❤", "heart"),
            ("#️⃣", "hash"),
            ("👍🏽", "+1::skin-tone-4"),
            (":thumbsup::skin-tone-4:", "+1::skin-tone-4"),
            ("🕵🏻‍♂️", "male-detective::skin-tone-2"),
            // The workspace's own emoji.
            (":party_parrot:", "party_parrot"),
            ("Shipit", "shipit"),
        ] {
            assert_eq!(to_name(input).unwrap(), name, "{input}");
        }
        for input in ["", " ", "::", "two words", "🫥🫥🫥", "a.b"] {
            assert!(to_name(input).is_err(), "{input:?}");
        }
    }

    #[test]
    fn a_character_is_found_from_every_form() {
        for (input, character) in [
            ("👍", "👍"),
            ("thumbsup", "👍"),
            (":heart:", "❤️"),
            ("❤", "❤️"),
            ("+1::skin-tone-4", "👍🏽"),
            ("👍🏽", "👍🏽"),
            ("male-detective::skin-tone-2", "🕵🏻‍♂️"),
            // Not in the table: sent as it is.
            ("\u{1FAFF}", "\u{1FAFF}"),
        ] {
            assert_eq!(to_character(input).unwrap(), character, "{input}");
        }
        for input in ["", "party_parrot", "okay", "é", "1"] {
            assert!(to_character(input).is_err(), "{input:?}");
        }
    }

    #[test]
    fn standard_names_say_what_they_are_an_alias_of() {
        let find = |name| standard().find(|(_, n, _)| *n == name);
        assert_eq!(find("+1"), Some(("👍", "+1", None)));
        assert_eq!(find("thumbsup"), Some(("👍", "thumbsup", Some("+1"))));
        for (_, name, _) in standard() {
            assert!(to_character(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn names_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for line in TABLE.lines().filter(|l| !l.starts_with("# ")) {
            for name in line.split(' ').skip(1) {
                assert!(seen.insert(name), "{name}");
            }
        }
        assert!(seen.len() > 1900);
    }
}
