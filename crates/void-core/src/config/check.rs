//! Validation of `config.toml` beyond "it parses".
//!
//! Loading is lenient on purpose (an unknown key must not stop the daemon),
//! so a typo such as `gmail_poll_intervall_secs = 5` or `retention_days = -3`
//! used to be ignored silently and the default used instead. [`check_config`]
//! lists every such problem; `void doctor` and the sync daemon print them.

use crate::error::ConfigError;

/// One problem found in `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigDiagnostic {
    /// Dotted location of the key, e.g. `sync.retention_days` or `bogus`.
    pub path: String,
    /// What is wrong and what void does instead.
    pub message: String,
}

impl std::fmt::Display for ConfigDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

/// Check the text of a `config.toml`.
///
/// Returns an error only when the file is not valid TOML. Otherwise every
/// unknown section or key, wrong type and out-of-range value is listed.
/// `known_connectors` are the connector ids that may appear in
/// `[sync] <id>_poll_interval_secs` keys; pass an empty slice to accept any.
pub fn check_config(
    content: &str,
    known_connectors: &[&str],
) -> Result<Vec<ConfigDiagnostic>, ConfigError> {
    let normalized = super::edit::normalize_legacy(content);
    let table: toml::Table = toml::from_str(&normalized)?;
    let mut out = Vec::new();
    for (key, value) in &table {
        match key.as_str() {
            "store" => check_store(value, &mut out),
            "sync" => check_sync(value, known_connectors, &mut out),
            "hooks" => check_fields(
                "hooks",
                value,
                &[
                    ("allow_send", Kind::Bool),
                    ("allowed_recipients", Kind::StringList),
                    ("log_retention_days", Kind::Int(0)),
                ],
                &mut out,
            ),
            "mcp" => check_fields(
                "mcp",
                value,
                &[("allowed_recipients", Kind::StringList)],
                &mut out,
            ),
            "connections" => check_connections(value, &mut out),
            other => push(&mut out, other, "unknown section, ignored"),
        }
    }
    Ok(out)
}

/// Read and check the file at `path` (see [`check_config`]).
pub fn check_config_file(
    path: &std::path::Path,
    known_connectors: &[&str],
) -> Result<Vec<ConfigDiagnostic>, ConfigError> {
    check_config(&std::fs::read_to_string(path)?, known_connectors)
}

#[derive(Clone, Copy)]
enum Kind {
    Bool,
    String,
    StringList,
    /// Integer `>= min`.
    Int(i64),
    Table,
}

impl Kind {
    fn describe(self) -> String {
        match self {
            Kind::Bool => "true or false".into(),
            Kind::String => "a string".into(),
            Kind::StringList => "a list of strings".into(),
            Kind::Int(min) => format!("an integer >= {min}"),
            Kind::Table => "a table".into(),
        }
    }

    fn accepts(self, value: &toml::Value) -> bool {
        match self {
            Kind::Bool => value.is_bool(),
            Kind::String => value.is_str(),
            Kind::StringList => value
                .as_array()
                .is_some_and(|a| a.iter().all(toml::Value::is_str)),
            Kind::Int(min) => value.as_integer().is_some_and(|i| i >= min),
            Kind::Table => value.is_table(),
        }
    }
}

fn push(out: &mut Vec<ConfigDiagnostic>, path: &str, message: impl Into<String>) {
    out.push(ConfigDiagnostic {
        path: path.to_string(),
        message: message.into(),
    });
}

fn check_value(out: &mut Vec<ConfigDiagnostic>, path: &str, value: &toml::Value, kind: Kind) {
    if !kind.accepts(value) {
        push(
            out,
            path,
            format!(
                "expected {}, found `{value}`; the default is used",
                kind.describe()
            ),
        );
    }
}

/// Check a table whose keys are all listed in `fields`.
fn check_fields(
    prefix: &str,
    value: &toml::Value,
    fields: &[(&str, Kind)],
    out: &mut Vec<ConfigDiagnostic>,
) {
    let Some(table) = value.as_table() else {
        return push(out, prefix, "expected a table");
    };
    for (key, v) in table {
        let path = format!("{prefix}.{key}");
        match fields.iter().find(|(name, _)| name == key) {
            Some((_, kind)) => check_value(out, &path, v, *kind),
            None => push(out, &path, "unknown key, ignored"),
        }
    }
}

fn check_store(value: &toml::Value, out: &mut Vec<ConfigDiagnostic>) {
    check_fields(
        "store",
        value,
        &[
            ("path", Kind::String),
            ("mode", Kind::String),
            ("remote", Kind::Table),
        ],
        out,
    );
    let Some(table) = value.as_table() else {
        return;
    };
    if let Some(mode) = table.get("mode").and_then(|m| m.as_str()) {
        if mode != "local" && mode != "remote" {
            push(out, "store.mode", "expected \"local\" or \"remote\"");
        }
    }
    if let Some(remote) = table.get("remote").filter(|r| r.is_table()) {
        check_fields(
            "store.remote",
            remote,
            &[
                ("host", Kind::String),
                ("user", Kind::String),
                ("remote_config_path", Kind::String),
                ("remote_store_path", Kind::String),
                ("proxy_writes", Kind::Bool),
                ("ssh", Kind::Table),
                ("cache", Kind::Table),
            ],
            out,
        );
        if let Some(ssh) = remote.get("ssh").filter(|v| v.is_table()) {
            check_fields(
                "store.remote.ssh",
                ssh,
                &[("port", Kind::Int(1)), ("identity_file", Kind::String)],
                out,
            );
        }
        if let Some(cache) = remote.get("cache").filter(|v| v.is_table()) {
            check_fields(
                "store.remote.cache",
                cache,
                &[
                    ("path", Kind::String),
                    ("config_ttl_secs", Kind::Int(0)),
                    ("database_ttl_secs", Kind::Int(0)),
                ],
                out,
            );
        }
    }
}

fn check_sync(value: &toml::Value, known_connectors: &[&str], out: &mut Vec<ConfigDiagnostic>) {
    let Some(table) = value.as_table() else {
        return push(out, "sync", "expected a table");
    };
    let min_poll = crate::poll::MIN_POLL_INTERVAL.as_secs() as i64;
    for (key, v) in table {
        let path = format!("sync.{key}");
        if matches!(
            key.as_str(),
            "retention_days"
                | "linkedin_backfill_days"
                | "linkedin_full_comment_walk_hours"
                | "scheduled_max_late_minutes"
        ) {
            check_value(out, &path, v, Kind::Int(0));
            continue;
        }
        let Some(connector) = key.strip_suffix("_poll_interval_secs") else {
            push(out, &path, "unknown key, ignored");
            continue;
        };
        if !known_connectors.is_empty() && !known_connectors.contains(&connector) {
            push(
                out,
                &path,
                format!("no connector named `{connector}`, ignored"),
            );
            continue;
        }
        match v.as_integer() {
            Some(i) if (0..min_poll).contains(&i) => push(
                out,
                &path,
                format!("{i} is below the minimum of {min_poll} seconds; {min_poll} is used"),
            ),
            _ => check_value(out, &path, v, Kind::Int(0)),
        }
    }
}

fn check_connections(value: &toml::Value, out: &mut Vec<ConfigDiagnostic>) {
    let Some(list) = value.as_array() else {
        return push(out, "connections", "expected [[connections]] tables");
    };
    let mut seen = std::collections::HashSet::new();
    for (i, conn) in list.iter().enumerate() {
        let path = format!("connections[{i}]");
        let Some(table) = conn.as_table() else {
            push(out, &path, "expected a table");
            continue;
        };
        match table.get("id").and_then(|v| v.as_str()) {
            Some(id) if !seen.insert(id.to_string()) => {
                push(out, &format!("{path}.id"), format!("duplicate id `{id}`"))
            }
            Some(_) => {}
            None => push(out, &format!("{path}.id"), "missing (a string is required)"),
        }
        if !table.get("type").is_some_and(toml::Value::is_str) {
            push(
                out,
                &format!("{path}.type"),
                "missing (a string is required)",
            );
        }
        if let Some(ignore) = table.get("ignore_conversations") {
            check_value(
                out,
                &format!("{path}.ignore_conversations"),
                ignore,
                Kind::StringList,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(content: &str, known: &[&str]) -> Vec<String> {
        check_config(content, known)
            .unwrap()
            .into_iter()
            .map(|d| d.path)
            .collect()
    }

    #[test]
    fn the_audit_example_gives_one_diagnostic_per_bad_key() {
        let content = r#"
[sync]
gmail_poll_intervall_secs = 5
calendar_poll_interval_secs = "fast"
retention_days = -3
totally_unknown_key = true
[hooks]
alow_send = true
[bogus_section]
x = 1
"#;
        let mut got = paths(content, &[]);
        got.sort();
        assert_eq!(
            got,
            [
                "bogus_section",
                "hooks.alow_send",
                "sync.calendar_poll_interval_secs",
                "sync.gmail_poll_intervall_secs",
                "sync.retention_days",
                "sync.totally_unknown_key",
            ]
        );
    }

    #[test]
    fn the_default_config_is_clean() {
        assert!(check_config(&super::super::default_config(), &[])
            .unwrap()
            .is_empty());
    }

    #[test]
    fn poll_intervals_below_the_minimum_and_unknown_connectors() {
        let content = "[sync]\ngmail_poll_interval_secs = 0\nfoo_poll_interval_secs = 60\n";
        let diags = check_config(content, &["gmail", "calendar"]).unwrap();
        assert_eq!(diags.len(), 2, "{diags:?}");
        let gmail = diags
            .iter()
            .find(|d| d.path.starts_with("sync.gmail"))
            .unwrap();
        assert!(gmail.message.contains("below the minimum"), "{gmail}");
        let foo = diags
            .iter()
            .find(|d| d.path.starts_with("sync.foo"))
            .unwrap();
        assert!(foo.message.contains("no connector named `foo`"), "{foo}");
    }

    #[test]
    fn connections_need_unique_ids_and_a_type() {
        let content =
            "[[connections]]\nid = \"a\"\ntype = \"slack\"\n[[connections]]\nid = \"a\"\n";
        assert_eq!(
            paths(content, &[]),
            ["connections[1].id", "connections[1].type"]
        );
    }

    #[test]
    fn remote_store_fields_are_checked() {
        let content = "[store]\nmode = \"remot\"\n[store.remote]\nhost = \"h\"\nprot = 22\n[store.remote.ssh]\nport = 0\n";
        let mut got = paths(content, &[]);
        got.sort();
        assert_eq!(
            got,
            ["store.mode", "store.remote.prot", "store.remote.ssh.port"]
        );
    }

    #[test]
    fn invalid_toml_is_an_error() {
        assert!(check_config("[sync\n", &[]).is_err());
    }
}
