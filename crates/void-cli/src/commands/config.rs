//! `void config`: read and change the settings of one connection.
//!
//! One command for every connector, driven by the [`SETTINGS`] table. It
//! replaces the per-connector `void hn` / `void gn` / `void reddit` trees,
//! which remain as hidden aliases built on the same functions.

use clap::{Args, Subcommand};
use serde_json::{json, Value};
use void_core::config::{redact_token, ConnectionConfig, VoidConfig};
use void_core::error::ConfigError;

use crate::connectors;

#[derive(Debug, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub command: ConfigCommand,
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Show a connection's settings, or one of them
    Get(GetArgs),
    /// Set a setting (a list is replaced by the values given)
    Set(EditArgs),
    /// Add values to a list setting
    Add(EditArgs),
    /// Remove values from a list setting (case-insensitive)
    Remove(EditArgs),
    /// Empty a list setting, or reset a value to its default
    Clear(KeyArgs),
}

#[derive(Debug, Args)]
pub struct GetArgs {
    /// Connection id, or a connector name when it has exactly one connection
    pub connection: String,
    /// Setting to show (default: all)
    pub key: Option<String>,
}

#[derive(Debug, Args)]
pub struct EditArgs {
    /// Connection id, or a connector name when it has exactly one connection
    pub connection: String,
    /// Setting to change
    pub key: String,
    /// Values (several arguments and/or comma-separated)
    #[arg(required = true, num_args = 1..)]
    pub values: Vec<String>,
}

#[derive(Debug, Args)]
pub struct KeyArgs {
    /// Connection id, or a connector name when it has exactly one connection
    pub connection: String,
    /// Setting to clear
    pub key: String,
}

/// A change to one setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    Set(Vec<String>),
    Add(Vec<String>),
    Remove(Vec<String>),
    Clear,
}

enum Kind {
    /// A list of strings, each normalised by the function (empty = dropped).
    List(fn(&str) -> String),
    /// An integer, with the default the connector applies and its minimum.
    Number(Option<u32>, u32),
    /// A string, normalised or rejected by the function.
    Text(fn(&str) -> Result<String, String>),
}

/// A setting `void config` may change.
struct Setting {
    connector: &'static str,
    key: &'static str,
    kind: Kind,
    /// Values the connector uses while the list is not set.
    default_list: &'static [&'static str],
    /// The list may not be emptied (the connector needs one entry).
    non_empty: bool,
    /// Only from a terminal: an agent (MCP, hook) may not change it. Push
    /// settings open a listener or reach for a broader permission.
    terminal_only: bool,
}

const fn list(connector: &'static str, key: &'static str, f: fn(&str) -> String) -> Setting {
    Setting {
        connector,
        key,
        kind: Kind::List(f),
        default_list: &[],
        non_empty: false,
        terminal_only: false,
    }
}

const fn number(connector: &'static str, key: &'static str, default: Option<u32>) -> Setting {
    Setting {
        connector,
        key,
        kind: Kind::Number(default, 0),
        default_list: &[],
        non_empty: false,
        terminal_only: false,
    }
}

const fn text(
    connector: &'static str,
    key: &'static str,
    f: fn(&str) -> Result<String, String>,
) -> Setting {
    Setting {
        connector,
        key,
        kind: Kind::Text(f),
        default_list: &[],
        non_empty: false,
        terminal_only: false,
    }
}

const SETTINGS: &[Setting] = &[
    list("hackernews", "keywords", lowercase),
    number(
        "hackernews",
        "min_score",
        Some(crate::connectors::hackernews::DEFAULT_MIN_SCORE),
    ),
    list("googlenews", "keywords", lowercase),
    text("googlenews", "when", recency_window),
    text("googlenews", "language", |s| Ok(s.trim().to_lowercase())),
    text("googlenews", "country", |s| Ok(s.trim().to_uppercase())),
    Setting {
        non_empty: true,
        ..list("reddit", "subreddits", subreddit)
    },
    list("reddit", "keywords", lowercase),
    number("reddit", "min_score", Some(0)),
    text("github", "username", non_empty_text),
    Setting {
        default_list: void_github::reasons::DEFAULT_REASONS,
        ..list("github", "reasons", lowercase)
    },
    number("circleback", "backfill_days", None),
    list("withings", "streams", lowercase),
    number("withings", "backfill_days", None),
    // Not `server`, `topic` or `token`: they decide where notifications go.
    text("ntfy", "default_priority", |s| {
        let s = s.trim().to_lowercase();
        void_ntfy::Priority::parse(&s).map_err(|e| e.to_string())?;
        Ok(s)
    }),
    list("calendar", "calendar_ids", |s| s.trim().to_string()),
    // Opt-in push (CAL-09): checked as a pair by the connector's own
    // validation, which runs after every change.
    // `push_listen` alone is push off, so set it first.
    Setting {
        terminal_only: true,
        ..text("calendar", "push_url", non_empty_text)
    },
    Setting {
        terminal_only: true,
        ..text("calendar", "push_listen", non_empty_text)
    },
    // Opt-in IMAP IDLE push (GML-09), checked by the connector too.
    Setting {
        terminal_only: true,
        ..text("gmail", "push", gmail_push_mode)
    },
    Setting {
        kind: Kind::Number(
            Some(void_gmail::connector::DEFAULT_PUSH_POLL_SECS as u32),
            1,
        ),
        ..number("gmail", "push_poll_interval_secs", None)
    },
];

fn lowercase(s: &str) -> String {
    s.trim().to_lowercase()
}

fn subreddit(s: &str) -> String {
    void_reddit::api::sanitize_subreddit(s)
}

fn non_empty_text(s: &str) -> Result<String, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("value may not be empty".into());
    }
    Ok(s.to_string())
}

/// Gmail `push`: `imap_idle` or `off`.
fn gmail_push_mode(s: &str) -> Result<String, String> {
    let s = s.trim().to_lowercase();
    void_gmail::connector::PushSettings::from_setting(Some(&s), None)?;
    Ok(s)
}

/// Google News `when:` window: a number followed by h, d, m or y (`24h`,
/// `7d`), or empty for no limit.
fn recency_window(s: &str) -> Result<String, String> {
    let s = s.trim().to_lowercase();
    if s.is_empty() {
        return Ok(s);
    }
    let (number, unit) = s.split_at(s.len() - 1);
    let valid = !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit())
        && matches!(unit, "h" | "d" | "m" | "y");
    if !valid {
        return Err(format!(
            "'{s}' is not a recency window: use a number followed by h, d, m or y (24h, 7d), or clear it"
        ));
    }
    Ok(s)
}

fn settings_of(connector: &str) -> impl Iterator<Item = &'static Setting> + '_ {
    SETTINGS.iter().filter(move |s| s.connector == connector)
}

fn setting(connector: &str, key: &str) -> anyhow::Result<&'static Setting> {
    settings_of(connector)
        .find(|s| s.key == key)
        .ok_or_else(|| {
            let keys: Vec<&str> = settings_of(connector).map(|s| s.key).collect();
            if keys.is_empty() {
                anyhow::anyhow!("{connector} connections have no setting `void config` can change")
            } else {
                anyhow::anyhow!(
                    "Unknown {connector} setting \"{key}\". Settings: {}",
                    keys.join(", ")
                )
            }
        })
}

/// Find the connection named by `spec`: a connection id, or a connector
/// name (or alias) that has exactly one connection.
pub fn find_connection<'a>(
    cfg: &'a VoidConfig,
    spec: &str,
) -> anyhow::Result<&'a ConnectionConfig> {
    if let Some(conn) = cfg.connections.iter().find(|c| c.id == spec) {
        return Ok(conn);
    }
    let Some(plugin) = connectors::by_alias_or_id(spec) else {
        let ids: Vec<&str> = cfg.connections.iter().map(|c| c.id.as_str()).collect();
        anyhow::bail!(
            "No connection \"{spec}\". Connections: {}",
            if ids.is_empty() {
                "none (run `void setup`)".to_string()
            } else {
                ids.join(", ")
            }
        );
    };
    let matching: Vec<&ConnectionConfig> = cfg
        .connections
        .iter()
        .filter(|c| c.connector_type.as_str() == plugin.id)
        .collect();
    match matching.as_slice() {
        [one] => Ok(one),
        [] => anyhow::bail!(
            "No {} connection found in config. Run `void setup` to add one.",
            plugin.menu_label
        ),
        many => {
            let ids: Vec<&str> = many.iter().map(|c| c.id.as_str()).collect();
            anyhow::bail!(
                "Several {} connections ({}): name one with its connection id",
                plugin.id,
                ids.join(", ")
            )
        }
    }
}

/// The items of a list setting, or its defaults while it is not set.
fn list_items(conn: &ConnectionConfig, setting: &Setting) -> Vec<String> {
    match conn.settings.get(setting.key).and_then(|v| v.as_array()) {
        Some(items) => items
            .iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect(),
        None => setting.default_list.iter().map(|s| s.to_string()).collect(),
    }
}

fn current_value(conn: &ConnectionConfig, setting: &Setting) -> Value {
    match (&setting.kind, conn.settings.get(setting.key)) {
        (Kind::List(_), _) => json!(list_items(conn, setting)),
        (Kind::Number(default, _), v) => match v.and_then(|v| v.as_integer()) {
            Some(n) => json!(n),
            None => json!(default),
        },
        (Kind::Text(_), v) => json!(v.and_then(|v| v.as_str()).unwrap_or_default()),
    }
}

/// Whether a settings key holds a credential (shown redacted). An ntfy topic
/// is one: whoever knows it can read the notifications.
fn is_secret_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key == "client_id"
        || key == "topic"
        || ["token", "secret", "key", "hash", "password"]
            .iter()
            .any(|w| key.contains(w))
}

/// The settings of `spec` (see [`find_connection`]): every changeable
/// setting, plus credentials in redacted form; or the value of one key.
pub fn get(cfg: &VoidConfig, spec: &str, key: Option<&str>) -> anyhow::Result<Value> {
    let conn = find_connection(cfg, spec)?;
    let connector = conn.connector_type.as_str();
    if let Some(key) = key {
        return Ok(current_value(conn, setting(connector, key)?));
    }
    let mut out = serde_json::Map::new();
    for (key, value) in &conn.settings {
        if is_secret_key(key) {
            if let Some(s) = value.as_str() {
                out.insert(key.clone(), json!(redact_token(s)));
            }
        }
    }
    for s in settings_of(connector) {
        out.insert(s.key.to_string(), current_value(conn, s));
    }
    Ok(Value::Object(out))
}

/// Split values given as several arguments and/or comma-separated.
fn split_values(values: &[String]) -> impl Iterator<Item = &str> {
    values.iter().flat_map(|v| v.split(',')).map(str::trim)
}

/// Apply `edit` to `key` of the connection; returns the new value.
fn apply(conn: &mut ConnectionConfig, key: &str, edit: &Edit) -> anyhow::Result<Value> {
    let connector = conn.connector_type.as_str().to_string();
    let s = setting(&connector, key)?;
    let new: toml::Value = match (&s.kind, edit) {
        (Kind::List(_), Edit::Clear) if !s.default_list.is_empty() => {
            conn.settings.remove(key);
            return Ok(current_value(conn, s));
        }
        (Kind::List(normalise), _) => {
            let mut items = list_items(conn, s);
            let given = |values: &[String]| -> Vec<String> {
                split_values(values)
                    .map(normalise)
                    .filter(|v| !v.is_empty())
                    .collect()
            };
            let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
            match edit {
                Edit::Set(values) => {
                    items.clear();
                    for v in given(values) {
                        if !items.iter().any(|i| same(i, &v)) {
                            items.push(v);
                        }
                    }
                }
                Edit::Add(values) => {
                    for v in given(values) {
                        if !items.iter().any(|i| same(i, &v)) {
                            items.push(v);
                        }
                    }
                }
                Edit::Remove(values) => {
                    let remove = given(values);
                    items.retain(|i| !remove.iter().any(|r| same(i, r)));
                }
                Edit::Clear => items.clear(),
            }
            if s.non_empty && items.is_empty() {
                anyhow::bail!("At least one entry is required in {key}");
            }
            toml::Value::Array(items.into_iter().map(toml::Value::String).collect())
        }
        (Kind::Number(_, min), Edit::Set(values)) => {
            let raw = single(values, key)?;
            let n: u32 = raw.parse().ok().filter(|n| n >= min).ok_or_else(|| {
                anyhow::anyhow!("{key} must be a whole number >= {min}, got \"{raw}\"")
            })?;
            toml::Value::Integer(n.into())
        }
        (Kind::Text(normalise), Edit::Set(values)) => {
            let raw = single(values, key)?;
            toml::Value::String(normalise(raw).map_err(|e| anyhow::anyhow!("{key}: {e}"))?)
        }
        (Kind::Number(..) | Kind::Text(_), Edit::Clear) => {
            conn.settings.remove(key);
            validate(conn)?;
            return Ok(current_value(conn, s));
        }
        (Kind::Number(..) | Kind::Text(_), Edit::Add(_) | Edit::Remove(_)) => {
            anyhow::bail!("{key} is a single value: use `void config set`")
        }
    };
    conn.settings.insert(key.to_string(), new);
    validate(conn)?;
    Ok(current_value(conn, s))
}

fn single<'a>(values: &'a [String], key: &str) -> anyhow::Result<&'a str> {
    match values {
        [one] => Ok(one.trim()),
        _ => anyhow::bail!("{key} takes a single value"),
    }
}

fn validate(conn: &ConnectionConfig) -> anyhow::Result<()> {
    connectors::validate_connection_settings(conn)
}

/// Change one setting in `config_path` (under the config lock, comments
/// and layout kept) and return its new value.
pub fn edit(
    config_path: &std::path::Path,
    spec: &str,
    key: &str,
    edit: Edit,
) -> anyhow::Result<Value> {
    if !config_path.exists() {
        anyhow::bail!(
            "No config at {}. Run `void setup` first.",
            config_path.display()
        );
    }
    VoidConfig::update(config_path, |cfg| {
        let id = find_connection(cfg, spec)
            .map_err(|e| ConfigError::Other(e.to_string()))?
            .id
            .clone();
        let conn = cfg
            .connections
            .iter_mut()
            .find(|c| c.id == id)
            .ok_or_else(|| ConfigError::Other(format!("connection {id} vanished")))?;
        apply(conn, key, &edit).map_err(|e| ConfigError::Other(e.to_string()))
    })
    .map_err(|e| anyhow::anyhow!("{e}"))
}

pub(crate) fn print(value: Value) -> anyhow::Result<()> {
    crate::output::emit(value)
}

/// Print the new value of a changed setting. A running sync daemon picks
/// the change up by itself (it follows config.toml), so no restart hint.
pub(crate) fn print_changed(value: Value) -> anyhow::Result<()> {
    print(value)
}

/// `void config get`, reading the effective config (the remote snapshot in
/// remote store mode).
/// One `void config` operation, whatever its spelling (`void config …`
/// or the hidden `void hn|gn|reddit …` aliases).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub connection: String,
    pub key: Option<String>,
    /// `None` reads; `Some` changes `key`.
    pub edit: Option<Edit>,
}

impl Request {
    pub(crate) fn get(connection: &str, key: Option<&str>) -> Self {
        Self {
            connection: connection.to_string(),
            key: key.map(String::from),
            edit: None,
        }
    }

    pub(crate) fn edit(connection: &str, key: &str, edit: Edit) -> Self {
        Self {
            connection: connection.to_string(),
            key: Some(key.to_string()),
            edit: Some(edit),
        }
    }

    /// Reads run on the local snapshot in remote store mode.
    pub fn is_read_only(&self) -> bool {
        self.edit.is_none()
    }
}

impl ConfigArgs {
    pub fn request(&self) -> Request {
        match &self.command {
            ConfigCommand::Get(a) => Request::get(&a.connection, a.key.as_deref()),
            ConfigCommand::Set(a) => {
                Request::edit(&a.connection, &a.key, Edit::Set(a.values.clone()))
            }
            ConfigCommand::Add(a) => {
                Request::edit(&a.connection, &a.key, Edit::Add(a.values.clone()))
            }
            ConfigCommand::Remove(a) => {
                Request::edit(&a.connection, &a.key, Edit::Remove(a.values.clone()))
            }
            ConfigCommand::Clear(a) => Request::edit(&a.connection, &a.key, Edit::Clear),
        }
    }
}

/// Refuse an agent's change to a terminal-only setting.
fn check_agent_may_change(
    cfg: &VoidConfig,
    spec: &str,
    key: &str,
    agent: &crate::service::guard::AgentContext,
) -> anyhow::Result<()> {
    if agent.hook.is_none() && !agent.mcp {
        return Ok(());
    }
    let Ok(conn) = find_connection(cfg, spec) else {
        return Ok(()); // `edit` reports the unknown connection
    };
    let terminal_only = setting(conn.connector_type.as_str(), key).is_ok_and(|s| s.terminal_only);
    if terminal_only {
        crate::service::guard::refuse!(
            "{key} can only be changed from a terminal, not by an agent"
        );
    }
    Ok(())
}

/// Run a request: reads use the effective config (the remote snapshot in
/// remote store mode), changes the client config file (on the remote host
/// the command is proxied to).
pub fn run_request(req: &Request) -> anyhow::Result<()> {
    match (&req.edit, &req.key) {
        (None, key) => print(get(
            crate::context::config(),
            &req.connection,
            key.as_deref(),
        )?),
        (Some(change), Some(key)) => {
            check_agent_may_change(
                crate::context::config(),
                &req.connection,
                key,
                &crate::service::guard::AgentContext::detect(),
            )?;
            let config_path = crate::context::client_config_path();
            print_changed(edit(&config_path, &req.connection, key, change.clone())?)
        }
        (Some(_), None) => anyhow::bail!("a setting name is required"),
    }
}

pub fn run(args: &ConfigArgs) -> anyhow::Result<()> {
    run_request(&args.request())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = r#"# my notes about void
[store]
path = "/tmp/void-config-test"

# Hacker News, tuned by hand
[[connections]]
id = "hn"
type = "hackernews"
keywords = ["Rust", "ai"] # keep these
min_score = 7

[[connections]]
id = "hn2"
type = "hackernews"
keywords = []

[[connections]]
id = "news"
type = "googlenews"
keywords = []

[[connections]]
id = "rd"
type = "reddit"
client_id = "abcdefghijklmnopqrstuvwxyz"
client_secret = "abcdefghijklmnopqrstuvwxyz0123"
subreddits = ["rust"]
"#;

    fn config_file() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, CONFIG).unwrap();
        (dir, path)
    }

    fn load(path: &std::path::Path) -> VoidConfig {
        VoidConfig::load(path).unwrap()
    }

    #[test]
    fn edits_the_named_connection_and_keeps_comments() {
        let (_dir, path) = config_file();
        let v = edit(&path, "hn2", "keywords", Edit::Add(vec!["Go, zig".into()])).unwrap();
        assert_eq!(v, json!(["go", "zig"]));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# my notes about void"), "{text}");
        assert!(text.contains("# keep these"), "{text}");
        let cfg = load(&path);
        assert_eq!(
            get(&cfg, "hn", Some("keywords")).unwrap(),
            json!(["Rust", "ai"])
        );
    }

    /// #170: a list with defaults is edited from them, and cleared to them.
    #[test]
    fn github_reasons_start_from_the_defaults() {
        let (_dir, path) = config_file();
        let github =
            "\n[[connections]]\nid = \"gh\"\ntype = \"github\"\ntoken = \"t\"\nusername = \"u\"\n";
        std::fs::write(&path, format!("{CONFIG}{github}")).unwrap();
        let change = |e| edit(&path, "gh", "reasons", e);
        let defaults = json!(void_github::reasons::DEFAULT_REASONS);

        let removed = change(Edit::Remove(vec!["comment".into()])).unwrap();
        assert_eq!(
            removed,
            json!(["mention", "team_mention", "assign", "author"])
        );
        change(Edit::Add(vec!["nope".into()])).unwrap_err();
        assert_eq!(get(&load(&path), "gh", Some("reasons")).unwrap(), removed);
        assert_eq!(change(Edit::Clear).unwrap(), defaults);
        assert_eq!(get(&load(&path), "gh", Some("reasons")).unwrap(), defaults);
    }

    #[test]
    fn a_connector_name_needs_a_single_connection() {
        let (_dir, path) = config_file();
        let cfg = load(&path);
        let err = get(&cfg, "hackernews", None).unwrap_err().to_string();
        assert!(err.contains("hn, hn2"), "{err}");
        assert_eq!(
            get(&cfg, "gn", Some("keywords")).unwrap(),
            json!([]),
            "alias of a connector with one connection"
        );
        assert!(get(&cfg, "nope", None).is_err());
    }

    #[test]
    fn remove_and_add_ignore_case() {
        let (_dir, path) = config_file();
        assert_eq!(
            edit(&path, "hn", "keywords", Edit::Add(vec!["rust".into()])).unwrap(),
            json!(["Rust", "ai"])
        );
        assert_eq!(
            edit(&path, "hn", "keywords", Edit::Remove(vec!["RUST".into()])).unwrap(),
            json!(["ai"])
        );
    }

    #[test]
    fn scalars_are_typed_and_validated() {
        let (_dir, path) = config_file();
        assert_eq!(
            edit(&path, "hn", "min_score", Edit::Set(vec!["42".into()])).unwrap(),
            json!(42)
        );
        assert!(edit(&path, "hn", "min_score", Edit::Set(vec!["-1".into()])).is_err());
        assert!(edit(&path, "hn", "min_score", Edit::Add(vec!["1".into()])).is_err());
        assert!(edit(&path, "news", "when", Edit::Set(vec!["7days".into()])).is_err());
        assert_eq!(
            edit(&path, "news", "when", Edit::Set(vec!["7D".into()])).unwrap(),
            json!("7d")
        );
        assert_eq!(edit(&path, "news", "when", Edit::Clear).unwrap(), json!(""));
        assert_eq!(
            edit(&path, "news", "country", Edit::Set(vec!["fr".into()])).unwrap(),
            json!("FR")
        );
        assert_eq!(
            edit(&path, "hn", "min_score", Edit::Clear).unwrap(),
            json!(crate::connectors::hackernews::DEFAULT_MIN_SCORE)
        );
    }

    #[test]
    fn unknown_keys_and_last_subreddit_are_refused() {
        let (_dir, path) = config_file();
        let err = edit(&path, "hn", "client_secret", Edit::Set(vec!["x".into()]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("keywords, min_score"), "{err}");
        assert!(edit(&path, "rd", "subreddits", Edit::Clear).is_err());
        assert_eq!(
            edit(
                &path,
                "rd",
                "subreddits",
                Edit::Set(vec!["r/Rust".into(), "programming".into()])
            )
            .unwrap(),
            json!(["rust", "programming"])
        );
    }

    const PUSH_CONFIG: &str = r#"
[[connections]]
id = "cal"
type = "calendar"

[[connections]]
id = "mail"
type = "gmail"
"#;

    // G1/G2 follow-up: the push settings are settable and checked like the
    // connectors check them.
    #[test]
    fn push_settings_are_settable_and_validated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, PUSH_CONFIG).unwrap();
        let set =
            |conn: &str, key: &str, v: &str| edit(&path, conn, key, Edit::Set(vec![v.into()]));

        // Calendar: push_url needs push_listen, which may be set alone.
        let err = set("cal", "push_url", "https://void.example.com/cal").unwrap_err();
        assert!(err.to_string().contains("push_listen"), "{err}");
        assert!(set("cal", "push_listen", "localhost").is_err());
        assert_eq!(
            set("cal", "push_listen", "127.0.0.1:8787").unwrap(),
            json!("127.0.0.1:8787")
        );
        assert!(set("cal", "push_url", "http://void.example.com/cal").is_err());
        assert_eq!(
            set("cal", "push_url", "https://void.example.com/cal").unwrap(),
            json!("https://void.example.com/cal")
        );
        // Clearing push_listen under a push_url would break the connection.
        assert!(edit(&path, "cal", "push_listen", Edit::Clear).is_err());
        assert_eq!(
            edit(&path, "cal", "push_url", Edit::Clear).unwrap(),
            json!("")
        );
        let cal = get(&load(&path), "cal", None).unwrap();
        assert_eq!(cal["push_listen"], json!("127.0.0.1:8787"));
        assert_eq!(cal["push_url"], json!(""));

        // Gmail: imap_idle or off; the safety-net poll is a number >= 1.
        assert_eq!(get(&load(&path), "mail", Some("push")).unwrap(), json!(""));
        assert_eq!(
            get(&load(&path), "mail", Some("push_poll_interval_secs")).unwrap(),
            json!(300)
        );
        assert!(set("mail", "push", "webhook").is_err());
        assert_eq!(
            set("mail", "push", " IMAP_IDLE ").unwrap(),
            json!("imap_idle")
        );
        assert_eq!(set("mail", "push", "off").unwrap(), json!("off"));
        assert!(set("mail", "push_poll_interval_secs", "0").is_err());
        assert_eq!(
            set("mail", "push_poll_interval_secs", "900").unwrap(),
            json!(900)
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("push_poll_interval_secs = 900"), "{text}");
    }

    #[test]
    fn agents_cannot_change_push_settings() {
        use crate::service::guard::AgentContext;
        let cfg: VoidConfig = toml::from_str(PUSH_CONFIG).unwrap();
        let mcp = AgentContext {
            hook: None,
            mcp: true,
        };
        let hook = AgentContext {
            hook: Some(
                (&void_core::hooks::Hook::new(
                    "triage",
                    void_core::hooks::Trigger::new_message(None),
                    "p",
                ))
                    .into(),
            ),
            mcp: false,
        };
        let user = AgentContext {
            hook: None,
            mcp: false,
        };
        for (conn, key) in [
            ("cal", "push_url"),
            ("cal", "push_listen"),
            ("mail", "push"),
        ] {
            assert!(
                check_agent_may_change(&cfg, conn, key, &mcp).is_err(),
                "{key}"
            );
            assert!(
                check_agent_may_change(&cfg, conn, key, &hook).is_err(),
                "{key}"
            );
            assert!(
                check_agent_may_change(&cfg, conn, key, &user).is_ok(),
                "{key}"
            );
        }
        assert!(check_agent_may_change(&cfg, "mail", "push_poll_interval_secs", &mcp).is_ok());
        assert!(check_agent_may_change(&cfg, "cal", "calendar_ids", &mcp).is_ok());
    }

    #[test]
    fn get_redacts_credentials() {
        let (_dir, path) = config_file();
        let v = get(&load(&path), "rd", None).unwrap();
        let secret = v["client_secret"].as_str().unwrap();
        assert!(
            !secret.contains("abcdefghijklmnopqrstuvwxyz0123"),
            "{secret}"
        );
        assert_eq!(v["subreddits"], json!(["rust"]));
        assert_eq!(v["min_score"], json!(0));
    }

    #[test]
    fn every_setting_names_a_registered_connector() {
        for s in SETTINGS {
            assert!(connectors::by_id(s.connector).is_some(), "{}", s.connector);
        }
    }
}
