use thiserror::Error;

/// Database errors
#[derive(Debug, Error)]
pub enum DbError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Database lock poisoned")]
    LockPoisoned,
    #[error("{0}")]
    Other(String),
}

/// Configuration errors
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Where and why, never the text: see [`describe_toml_error`].
    #[error("{0}")]
    TomlParse(String),
    #[error("TOML serialize error: {0}")]
    TomlSerialize(#[from] toml::ser::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Other(String),
    #[error("Remote store error: {0}")]
    Remote(String),
}

impl From<toml::de::Error> for ConfigError {
    fn from(e: toml::de::Error) -> Self {
        Self::TomlParse(describe_toml_error(&e.to_string(), e.message()))
    }
}

/// The position and the reason of a TOML parse error, without the lines it
/// quotes: the faulty line of `config.toml` can hold a token. Nor the value of
/// a wrong type, which the reason quotes.
pub(crate) fn describe_toml_error(displayed: &str, message: &str) -> String {
    let message = match (message.find("string \""), message.rfind("\", expected ")) {
        (Some(start), Some(end)) if start < end => {
            let (before, after) = (&message[..start], &message[end + 1..]);
            &format!("{before}string{after}")
        }
        _ => message,
    };
    match displayed.lines().next() {
        Some(position) if position.contains(" at line ") => format!("{position}: {message}"),
        _ => format!("TOML parse error: {message}"),
    }
}

/// Hook errors
#[derive(Debug, Error)]
pub enum HookError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("Hook not found: {0}")]
    NotFound(String),
    #[error("{0}")]
    Other(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_of_the_wrong_type_is_not_quoted() {
        for toml in [
            "[mcp]\nallowed_recipients = \"secret-topic\"",
            "[mcp]\nallowed_recipients = \"secret\\\", expected topic\"",
        ] {
            let e = toml::from_str::<crate::config::VoidConfig>(toml).unwrap_err();
            assert!(e.message().contains("secret"));
            let text = ConfigError::from(e).to_string();
            assert!(
                !text.contains("secret") && !text.contains("topic"),
                "{text}"
            );
            assert!(text.contains("invalid type: string, expected"), "{text}");
        }
    }

    #[test]
    fn a_toml_error_does_not_quote_the_file() {
        let e =
            toml::from_str::<toml::Table>("a = 1\napp_token = \"xapp-secret\nb = 2").unwrap_err();
        assert!(e.to_string().contains("xapp-secret"));
        let e = anyhow::Error::from(ConfigError::from(e));
        for text in [format!("{e:#}"), format!("{e:?}")] {
            assert!(!text.contains("xapp-secret"), "{text}");
            assert!(
                text.contains("TOML parse error at line 2, column "),
                "{text}"
            );
        }
    }
}
