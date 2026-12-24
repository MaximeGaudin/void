//! Compile-time connector plugin registry (`inventory`).

mod calendar;
mod circleback;
mod github;
mod gmail;
mod googlenews;
pub(crate) mod hackernews;
pub(crate) mod imessage;
pub(crate) mod linkedin;
mod ntfy;
mod reddit;
mod slack;
mod telegram;
mod whatsapp;
mod withings;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use void_core::config::{ConnectionConfig, SyncConfig, VoidConfig};
use void_core::connector::Connector;
use void_core::models::ConnectorType;

#[derive(Clone, Copy)]
pub enum ReplyIdStyle {
    ConvMsg,
    MsgOnly,
}

pub struct SetupCtx<'a> {
    pub cfg: &'a mut VoidConfig,
    pub store_path: &'a Path,
    pub add_only: bool,
}

/// See [`ConnectorPlugin::files`].
#[derive(Debug, Clone, Copy)]
pub struct FileLimits {
    /// Most files in one message. More are sent in several messages.
    pub per_message: usize,
    /// Largest file, or `None` when the service does not say.
    pub max_bytes: Option<u64>,
    /// `max_bytes` is for all the files of a message together.
    pub total: bool,
}

impl FileLimits {
    pub const fn one_per_message(max_bytes: Option<u64>) -> Self {
        Self {
            per_message: 1,
            max_bytes,
            total: false,
        }
    }
}

/// Who keeps a message sent with `--at`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheduling {
    /// The connector sends nothing, or schedules in its own way (ntfy).
    No,
    /// Void: `void sync` sends it.
    Void,
    /// The service, for a plain text that leaves in `min_secs` to `max_secs`.
    /// Void keeps the others.
    Service { min_secs: i64, max_secs: i64 },
}

/// See [`ConnectorPlugin::reauth_prompt`].
pub type ReauthPromptFn = fn(&mut ConnectionConfig) -> anyhow::Result<()>;

/// See [`ConnectorPlugin::reauth`].
pub type ReauthFuture<'a> = Pin<Box<dyn Future<Output = anyhow::Result<bool>> + 'a>>;
pub type ReauthFn = for<'a> fn(&'a ConnectionConfig, &'a Path) -> ReauthFuture<'a>;

pub type SetupFn = fn(SetupCtx<'_>) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + '_>>;

pub struct ConnectorPlugin {
    pub id: &'static str,
    pub aliases: &'static [&'static str],
    pub menu_label: &'static str,
    pub badge: &'static str,
    pub default_poll_interval_secs: Option<u64>,
    pub reply_id_style: ReplyIdStyle,
    pub scheduling: Scheduling,
    /// What files `send` and `reply` may attach; `None`: none.
    pub files: Option<FileLimits>,
    /// The connector implements `Connector::react`, or `deferred_reactions`.
    pub supports_reactions: bool,
    /// The connector implements `Connector::mark_read`, or `deferred_read`.
    pub supports_read: bool,
    /// The connector implements `Connector::mark_unread`.
    pub supports_unread: bool,
    /// Whether the connector implements `Connector::edit` and
    /// `Connector::delete`; `Err` says in a sentence why it cannot.
    pub message_changes: Result<(), &'static str>,
    /// Reactions and read marks go through `Connector::deferred_reactions` and
    /// `Connector::deferred_read`, and quoted replies
    /// through `Connector::reply_quoting`. They need the store, so the command
    /// makes them itself instead of asking the daemon.
    pub writes_from_store: bool,
    /// Asks the user for new credentials during "Re-authenticate a
    /// connection" and stores them in the connection's settings. `None`:
    /// the generic flow (OAuth, pairing) re-runs authentication.
    pub reauth_prompt: Option<ReauthPromptFn>,
    /// Runs the whole re-authentication of a connection whose credentials
    /// are not in its settings. Resolves to `false` to use the generic flow.
    pub reauth: Option<ReauthFn>,
    pub session_files: fn(store: &Path, connection_id: &str) -> Vec<PathBuf>,
    pub build: fn(&ConnectionConfig, &Path, &SyncConfig) -> anyhow::Result<Arc<dyn Connector>>,
    pub setup: SetupFn,
    pub parse_settings: fn(&toml::Table) -> anyhow::Result<()>,
    pub show_config: fn(&toml::Table, &mut dyn std::fmt::Write) -> std::fmt::Result,
}

impl ConnectorPlugin {
    /// Defaults for the optional parts of a plugin, for struct-update syntax
    /// in `inventory::submit!` (`..ConnectorPlugin::DEFAULTS`): no session
    /// files, no settings to validate, nothing extra to show, no scheduling, reactions or changes to sent messages,
    /// no daemon RPC, generic re-authentication. `id`, `aliases`,
    /// `menu_label`, `badge`, `build` and `setup` must always be given.
    pub const DEFAULTS: ConnectorPlugin = ConnectorPlugin {
        id: "",
        aliases: &[],
        menu_label: "",
        badge: "",
        default_poll_interval_secs: None,
        reply_id_style: ReplyIdStyle::MsgOnly,
        scheduling: Scheduling::No,
        files: None,
        supports_reactions: false,
        supports_read: false,
        supports_unread: false,
        message_changes: Err("void has no way to do it on this service"),
        writes_from_store: false,
        reauth_prompt: None,
        reauth: None,
        session_files: |_, _| Vec::new(),
        build: |connection, _, _| {
            anyhow::bail!("connector {} cannot be built", connection.connector_type)
        },
        setup: |_| Box::pin(async { anyhow::bail!("this connector has no setup") }),
        parse_settings: |_| Ok(()),
        show_config: |_, _| Ok(()),
    };
}

inventory::collect!(ConnectorPlugin);

pub fn all() -> Vec<&'static ConnectorPlugin> {
    inventory::iter::<ConnectorPlugin>().collect()
}

pub fn by_id(id: &str) -> Option<&'static ConnectorPlugin> {
    inventory::iter::<ConnectorPlugin>().find(|p| p.id == id)
}

pub fn by_alias_or_id(s: &str) -> Option<&'static ConnectorPlugin> {
    let lower = s.to_lowercase();
    inventory::iter::<ConnectorPlugin>()
        .find(|p| p.id == lower || p.aliases.iter().any(|a| *a == lower))
}

pub fn connector_type_from_alias(s: &str) -> Option<ConnectorType> {
    by_alias_or_id(s).map(|p| ConnectorType::from_static(p.id))
}

/// Unknown sections and keys, typos, wrong types and out-of-range values in
/// the config file at `path` (the file parses; void falls back to defaults
/// for these). Connector ids come from this registry.
pub fn config_diagnostics(
    path: &std::path::Path,
) -> Result<Vec<void_core::config::ConfigDiagnostic>, void_core::error::ConfigError> {
    let ids: Vec<&str> = inventory::iter::<ConnectorPlugin>().map(|p| p.id).collect();
    void_core::config::check_config_file(path, &ids)
}

/// Write [`config_diagnostics`] to the log (sync daemon start and reload).
pub fn log_config_diagnostics(path: &std::path::Path) {
    match config_diagnostics(path) {
        Ok(diagnostics) => {
            for d in diagnostics {
                tracing::warn!(path = %path.display(), "config: {d}");
                void_core::status!("[config] {d}");
            }
        }
        Err(e) => tracing::warn!(path = %path.display(), error = %e, "cannot check config.toml"),
    }
}

pub fn known_ids_csv() -> String {
    let mut ids: Vec<&str> = inventory::iter::<ConnectorPlugin>().map(|p| p.id).collect();
    ids.sort();
    ids.join(", ")
}

pub fn badge_for(connector_type: ConnectorType) -> &'static str {
    by_id(connector_type.as_str())
        .map(|p| p.badge)
        .unwrap_or("??")
}

pub fn build_reply_id(
    connector_type: ConnectorType,
    conv_external_id: &str,
    msg_external_id: &str,
) -> String {
    let plugin = by_id(connector_type.as_str());
    match plugin.map(|p| p.reply_id_style) {
        Some(ReplyIdStyle::ConvMsg) => format!("{conv_external_id}:{msg_external_id}"),
        Some(ReplyIdStyle::MsgOnly) | None => msg_external_id.to_string(),
    }
}

pub fn validate_connection_settings(conn: &ConnectionConfig) -> anyhow::Result<()> {
    let plugin = by_id(conn.connector_type.as_str())
        .ok_or_else(|| anyhow::anyhow!("unknown connector type: {}", conn.connector_type))?;
    (plugin.parse_settings)(&conn.settings)?;
    Ok(())
}

pub fn validate_all_connections(cfg: &VoidConfig) -> anyhow::Result<()> {
    for conn in &cfg.connections {
        validate_connection_settings(conn)?;
    }
    Ok(())
}

pub(crate) use calendar::build_calendar;
pub(crate) use gmail::build_gmail;
pub(crate) use ntfy::build_ntfy;
pub(crate) use slack::build_slack;
pub(crate) use telegram::build_telegram;
pub(crate) use whatsapp::{build_whatsapp, build_whatsapp_owned};

#[cfg(test)]
mod tests {
    use super::*;

    /// Connector-specific re-auth prompts live with their plugin (CMD-21):
    /// only token-based connectors without an OAuth flow declare one.
    #[test]
    fn reauth_prompts_are_declared_by_plugins() {
        let mut with_prompt: Vec<&str> = all()
            .into_iter()
            .filter(|p| p.reauth_prompt.is_some())
            .map(|p| p.id)
            .collect();
        with_prompt.sort_unstable();
        assert_eq!(
            with_prompt,
            [
                void_github::CONNECTOR_ID,
                void_ntfy::CONNECTOR_ID,
                void_slack::CONNECTOR_ID
            ]
        );
    }

    #[test]
    fn every_plugin_has_unique_id() {
        let plugins = all();
        assert!(plugins.len() >= 10);
        let mut ids = std::collections::HashSet::new();
        for p in &plugins {
            assert!(ids.insert(p.id), "duplicate connector id: {}", p.id);
        }
    }

    #[test]
    fn every_plugin_has_unique_badge() {
        let plugins = all();
        let mut badges = std::collections::HashSet::new();
        for p in plugins {
            assert!(badges.insert(p.badge), "duplicate badge: {}", p.badge);
        }
    }

    #[test]
    fn by_alias_or_id_resolves_all_aliases() {
        for p in all() {
            assert_eq!(by_alias_or_id(p.id).map(|x| x.id), Some(p.id));
            for alias in p.aliases {
                assert_eq!(
                    by_alias_or_id(alias).map(|x| x.id),
                    Some(p.id),
                    "alias {alias} for {id}",
                    id = p.id
                );
            }
        }
    }

    #[test]
    fn every_plugin_has_unique_aliases() {
        let mut seen = std::collections::HashSet::new();
        for p in all() {
            for alias in p.aliases {
                assert!(
                    seen.insert(*alias),
                    "duplicate connector alias: {alias} (plugin {id})",
                    id = p.id
                );
            }
        }
    }

    #[test]
    fn known_ids_csv_includes_all_plugins() {
        let csv = known_ids_csv();
        for p in all() {
            assert!(
                csv.contains(p.id),
                "known_ids_csv missing plugin id: {}",
                p.id
            );
        }
    }

    #[test]
    fn validate_all_connections_unknown_type_fails() {
        let conn = ConnectionConfig {
            id: "bad".into(),
            connector_type: ConnectorType::from_static("twitter"),
            ignore_conversations: vec![],
            settings: toml::Table::new(),
        };
        let mut cfg = VoidConfig::default();
        cfg.connections.push(conn);
        let err = validate_all_connections(&cfg).unwrap_err();
        assert!(err.to_string().contains("unknown connector type"));
    }

    #[test]
    fn validate_all_connections_slack_missing_app_token_fails() {
        let mut settings = toml::Table::new();
        settings.insert("user_token".into(), toml::Value::String("xoxp".into()));
        let conn = ConnectionConfig {
            id: "work".into(),
            connector_type: ConnectorType::from_static("slack"),
            ignore_conversations: vec![],
            settings,
        };
        let mut cfg = VoidConfig::default();
        cfg.connections.push(conn);
        let err = validate_all_connections(&cfg).unwrap_err();
        assert!(err.to_string().contains("missing app_token"));
    }

    #[test]
    fn validate_all_connections_hackernews_empty_settings_ok() {
        let conn = ConnectionConfig {
            id: "hn".into(),
            connector_type: ConnectorType::from_static("hackernews"),
            ignore_conversations: vec![],
            settings: toml::Table::new(),
        };
        let mut cfg = VoidConfig::default();
        cfg.connections.push(conn);
        validate_all_connections(&cfg).unwrap();
    }

    #[test]
    fn build_hackernews_connector_via_registry() {
        let mut settings = toml::Table::new();
        settings.insert(
            "keywords".into(),
            toml::Value::Array(vec![toml::Value::String("rust".into())]),
        );
        let conn = ConnectionConfig {
            id: "test-hn".into(),
            connector_type: ConnectorType::from_static("hackernews"),
            ignore_conversations: vec![],
            settings,
        };
        let sync = SyncConfig::default();
        let plugin = by_id("hackernews").unwrap();
        let store = tempfile::tempdir().unwrap();
        let connector = (plugin.build)(&conn, store.path(), &sync).unwrap();
        assert_eq!(connector.connector_type().as_str(), "hackernews");
        assert_eq!(connector.connection_id(), "test-hn");
    }

    #[test]
    fn connection_config_debug_redacts_slack_tokens() {
        let mut settings = toml::Table::new();
        settings.insert(
            "app_token".into(),
            toml::Value::String("xapp-1-super-secret-token".into()),
        );
        settings.insert(
            "user_token".into(),
            toml::Value::String("xoxp-super-secret-user-token".into()),
        );
        let config = ConnectionConfig {
            id: "work".into(),
            connector_type: ConnectorType::from_static("slack"),
            ignore_conversations: vec![],
            settings,
        };
        let debug = format!("{config:?}");
        assert!(!debug.contains("xapp-1-super-secret-token"));
        assert!(!debug.contains("xoxp-super-secret-user-token"));
    }

    #[test]
    fn validate_all_connections_reddit_missing_client_secret_fails() {
        let mut settings = toml::Table::new();
        settings.insert("client_id".into(), toml::Value::String("id".into()));
        let conn = ConnectionConfig {
            id: "reddit".into(),
            connector_type: ConnectorType::from_static("reddit"),
            ignore_conversations: vec![],
            settings,
        };
        let mut cfg = VoidConfig::default();
        cfg.connections.push(conn);
        let err = validate_all_connections(&cfg).unwrap_err();
        assert!(err.to_string().contains("missing client_secret"));
    }

    #[test]
    fn build_reddit_connector_via_registry() {
        let mut settings = toml::Table::new();
        settings.insert("client_id".into(), toml::Value::String("id".into()));
        settings.insert("client_secret".into(), toml::Value::String("secret".into()));
        settings.insert(
            "subreddits".into(),
            toml::Value::Array(vec![toml::Value::String("rust".into())]),
        );
        let conn = ConnectionConfig {
            id: "test-reddit".into(),
            connector_type: ConnectorType::from_static("reddit"),
            ignore_conversations: vec![],
            settings,
        };
        let sync = SyncConfig::default();
        let plugin = by_id("reddit").unwrap();
        let store = tempfile::tempdir().unwrap();
        let connector = (plugin.build)(&conn, store.path(), &sync).unwrap();
        assert_eq!(connector.connector_type().as_str(), "reddit");
        assert_eq!(connector.connection_id(), "test-reddit");
    }

    #[test]
    fn validate_all_connections_withings_missing_client_secret_fails() {
        let mut settings = toml::Table::new();
        settings.insert("client_id".into(), toml::Value::String("id".into()));
        let conn = ConnectionConfig {
            id: "withings".into(),
            connector_type: ConnectorType::from_static("withings"),
            ignore_conversations: vec![],
            settings,
        };
        let mut cfg = VoidConfig::default();
        cfg.connections.push(conn);
        let err = validate_all_connections(&cfg).unwrap_err();
        assert!(err.to_string().contains("missing client_secret"));
    }

    #[test]
    fn build_withings_connector_via_registry() {
        let mut settings = toml::Table::new();
        settings.insert("client_id".into(), toml::Value::String("id".into()));
        settings.insert("client_secret".into(), toml::Value::String("secret".into()));
        settings.insert(
            "streams".into(),
            toml::Value::Array(vec![toml::Value::String("sleep".into())]),
        );
        let conn = ConnectionConfig {
            id: "test-withings".into(),
            connector_type: ConnectorType::from_static("withings"),
            ignore_conversations: vec![],
            settings,
        };
        let sync = SyncConfig::default();
        let plugin = by_id("withings").unwrap();
        let store = tempfile::tempdir().unwrap();
        let connector = (plugin.build)(&conn, store.path(), &sync).unwrap();
        assert_eq!(connector.connector_type().as_str(), "withings");
        assert_eq!(connector.connection_id(), "test-withings");
    }

    #[test]
    fn sync_default_poll_intervals_match_plugin_defaults() {
        let sync = SyncConfig::default();
        assert_eq!(
            sync.poll_interval_secs("gmail", 30),
            by_id("gmail").unwrap().default_poll_interval_secs.unwrap()
        );
        assert_eq!(sync.poll_interval_secs("github", 120), 120);
        assert_eq!(sync.poll_interval_secs("googlenews", 3600), 3600);
    }

    #[test]
    fn connector_type_slack_toml_round_trip() {
        let toml_str = r#"
id = "work"
type = "slack"
app_token = "xapp"
user_token = "xoxp"
"#;
        let conn: ConnectionConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(conn.connector_type.as_str(), "slack");
        assert_eq!(conn.id, "work");
        let serialized = toml::to_string(&conn).unwrap();
        let reparsed: ConnectionConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(reparsed.connector_type.as_str(), "slack");
    }

    #[test]
    fn badge_for_all_connectors() {
        let expected = [
            ("gmail", "GM"),
            ("slack", "SL"),
            ("whatsapp", "WA"),
            ("telegram", "TG"),
            ("calendar", "CA"),
            ("hackernews", "HN"),
            ("googlenews", "GN"),
            ("linkedin", "LI"),
            ("github", "GH"),
            ("reddit", "RD"),
        ];
        for (id, badge) in expected {
            assert_eq!(
                badge_for(ConnectorType::from_static(id)),
                badge,
                "badge for {id}"
            );
        }
        assert_eq!(badge_for(ConnectorType::from_static("unknown")), "??");
    }

    #[test]
    fn badge_for_known_connectors() {
        assert_eq!(badge_for(ConnectorType::from_static("slack")), "SL");
        assert_eq!(badge_for(ConnectorType::from_static("github")), "GH");
    }

    #[test]
    fn slack_parse_settings_requires_tokens() {
        let plugin = by_id("slack").unwrap();
        assert!((plugin.parse_settings)(&toml::Table::new()).is_err());
        let mut table = toml::Table::new();
        table.insert("app_token".into(), toml::Value::String("xapp".into()));
        table.insert("user_token".into(), toml::Value::String("xoxp".into()));
        assert!((plugin.parse_settings)(&table).is_ok());
    }
}
