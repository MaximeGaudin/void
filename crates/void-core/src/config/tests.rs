use std::path::PathBuf;

use crate::models::ConnectorType;

use super::{
    empty_settings, settings_set_opt_string, settings_set_string, settings_str, settings_string,
    settings_string_list, settings_u32, StoreMode, *,
};
fn test_slack_settings(
    app_token: &str,
    user_token: &str,
    app_id: Option<&str>,
    config_refresh_token: Option<&str>,
) -> toml::Table {
    let mut settings = empty_settings();
    settings_set_string(&mut settings, "app_token", app_token);
    settings_set_string(&mut settings, "user_token", user_token);
    settings_set_opt_string(&mut settings, "app_id", app_id.map(|s| s.to_string()));
    settings_set_opt_string(
        &mut settings,
        "config_refresh_token",
        config_refresh_token.map(|s| s.to_string()),
    );
    settings
}

fn test_gmail_settings(credentials_file: Option<&str>) -> toml::Table {
    let mut settings = empty_settings();
    settings_set_opt_string(
        &mut settings,
        "credentials_file",
        credentials_file.map(|s| s.to_string()),
    );
    settings
}

#[test]
fn parse_valid_config() {
    let toml = r#"
[store]
path = "~/.local/share/void"

[sync]
gmail_poll_interval_secs = 15
calendar_poll_interval_secs = 120

[[connections]]
id = "whatsapp"
type = "whatsapp"

[[connections]]
id = "work-slack"
type = "slack"
app_token = "xapp-1-test"
user_token = "xoxp-test"

[[connections]]
id = "personal-gmail"
type = "gmail"
credentials_file = "~/.config/void/gmail.json"

[[connections]]
id = "my-calendar"
type = "calendar"
credentials_file = "~/.config/void/calendar.json"
calendar_ids = ["primary", "holidays"]
"#;
    let config: VoidConfig = toml::from_str(toml).unwrap();
    assert_eq!(config.connections.len(), 4);
    assert_eq!(config.sync.poll_interval_secs("gmail", 30), 15);
    assert_eq!(config.sync.poll_interval_secs("calendar", 60), 120);
    assert_eq!(
        config.connections[0].connector_type,
        ConnectorType::from_static("whatsapp")
    );
    assert_eq!(
        config.connections[1].connector_type,
        ConnectorType::from_static("slack")
    );
    assert_eq!(
        config.connections[2].connector_type,
        ConnectorType::from_static("gmail")
    );
    assert_eq!(
        config.connections[3].connector_type,
        ConnectorType::from_static("calendar")
    );
}

#[test]
fn parse_empty_config() {
    let config: VoidConfig = toml::from_str("").unwrap();
    assert!(config.connections.is_empty());
    assert_eq!(config.sync.poll_interval_secs("gmail", 30), 30);
    assert_eq!(config.sync.poll_interval_secs("calendar", 60), 60);
    assert_eq!(config.sync.poll_interval_secs("hackernews", 3600), 3600);
    assert_eq!(config.sync.retention_days(), 15);
}

#[test]
fn parse_defaults() {
    let config = VoidConfig::default();
    #[cfg(windows)]
    assert!(!config.store.path.is_empty());
    #[cfg(not(windows))]
    assert!(config.store.path.contains(".local/share/void"));
    assert_eq!(config.sync.poll_interval_secs("gmail", 30), 30);
    assert_eq!(config.sync.poll_interval_secs("hackernews", 3600), 3600);
    assert_eq!(config.sync.retention_days(), 15);
}

#[test]
fn default_config_lists_every_sync_default() {
    let cfg = VoidConfig::parse(&default_config()).unwrap();
    for (key, value) in super::void_config::SYNC_DEFAULTS {
        let got = cfg
            .sync
            .iter_values()
            .find(|(k, _)| k.as_str() == *key)
            .and_then(|(_, v)| v.as_integer());
        assert_eq!(got, Some(*value as i64), "{key}");
    }
    assert_eq!(cfg.sync.retention_days(), 15);
}

#[test]
fn poll_interval_is_never_below_the_minimum() {
    let cfg: VoidConfig = toml::from_str(
        r#"
[sync]
gmail_poll_interval_secs = 0
github_poll_interval_secs = 1
reddit_poll_interval_secs = -5
hackernews_poll_interval_secs = 3600
"#,
    )
    .unwrap();
    assert_eq!(cfg.sync.poll_interval_secs("gmail", 30), 10);
    assert_eq!(cfg.sync.poll_interval_secs("github", 120), 10);
    assert_eq!(
        cfg.sync.poll_interval_secs("reddit", 3600),
        3600,
        "invalid -> default"
    );
    assert_eq!(cfg.sync.poll_interval_secs("hackernews", 3600), 3600);
    assert_eq!(cfg.sync.poll_interval_secs("circleback", 0), 10);
}

#[test]
fn retention_days_reads_toml_and_zero_disables() {
    let disabled: VoidConfig = toml::from_str(
        r#"
[sync]
retention_days = 0
"#,
    )
    .unwrap();
    assert_eq!(disabled.sync.retention_days(), 0);

    let custom: VoidConfig = toml::from_str(
        r#"
[sync]
retention_days = 30
"#,
    )
    .unwrap();
    assert_eq!(custom.sync.retention_days(), 30);
}

#[test]
fn expand_tilde_works() {
    let expanded = expand_tilde("~/foo/bar");
    assert!(expanded.ends_with("foo/bar"));
    assert!(!expanded.to_str().unwrap().starts_with('~'));

    let no_tilde = expand_tilde("/absolute/path");
    assert_eq!(no_tilde, PathBuf::from("/absolute/path"));
}

#[test]
fn expand_tilde_bare_tilde() {
    let expanded = expand_tilde("~");
    assert!(!expanded.to_str().unwrap().starts_with('~'));
    assert!(expanded.is_absolute());
}

#[test]
fn expand_tilde_other_user_prefix_unchanged() {
    // Only "~/..." and exactly "~" expand; "~alice/..." is not POSIX home syntax here.
    assert_eq!(
        expand_tilde("~alice/projects"),
        PathBuf::from("~alice/projects")
    );
}

#[test]
fn find_connection_returns_match() {
    let config = VoidConfig {
        store: StoreConfig::default(),
        sync: SyncConfig::default(),
        hooks: Default::default(),
        mcp: Default::default(),
        loaded_from: Default::default(),
        connections: vec![
            ConnectionConfig {
                id: "work-slack".into(),
                connector_type: ConnectorType::from_static("slack"),
                ignore_conversations: vec![],
                settings: test_slack_settings("xapp", "xoxp", None, None),
            },
            ConnectionConfig {
                id: "personal-gmail".into(),
                connector_type: ConnectorType::from_static("gmail"),
                ignore_conversations: vec![],
                settings: test_gmail_settings(Some("creds.json")),
            },
        ],
    };
    assert!(config.find_connection("work-slack").is_some());
    assert_eq!(
        config.find_connection("work-slack").unwrap().id,
        "work-slack"
    );
    assert!(config.find_connection("nonexistent").is_none());
}

#[test]
fn find_connection_by_connector_returns_match() {
    let config = VoidConfig {
        store: StoreConfig::default(),
        sync: SyncConfig::default(),
        hooks: Default::default(),
        mcp: Default::default(),
        loaded_from: Default::default(),
        connections: vec![ConnectionConfig {
            id: "gmail-1".into(),
            connector_type: ConnectorType::from_static("gmail"),
            ignore_conversations: vec![],
            settings: test_gmail_settings(Some("creds.json")),
        }],
    };
    assert!(config.find_connection_by_connector("gmail").is_some());
    assert_eq!(
        config.find_connection_by_connector("gmail").unwrap().id,
        "gmail-1"
    );
    assert!(config.find_connection_by_connector("unknown").is_none());
}

#[test]
fn redact_token_shows_a_short_prefix_and_the_length() {
    assert_eq!(redact_token("xoxp-1234567890-abcdef"), "xoxp…(22 chars)");
    assert_eq!(redact_token("short"), "***");
    assert_eq!(redact_token(""), "***");
}

#[test]
fn redact_token_masks_short_secrets_entirely() {
    // A 10-character client secret used to show 8 of its 10 characters.
    assert_eq!(redact_token("s3cr3t-pwd"), "***");
    assert_eq!(redact_token("123456789012345"), "***");
}

#[test]
fn redact_token_does_not_panic_on_non_ascii() {
    assert_eq!(redact_token("Société Générale SA"), "Soci…(19 chars)");
    assert_eq!(redact_token("éééééééééééééééééé"), "éééé…(18 chars)");
}

#[test]
fn connection_debug_redacts_secrets_by_key_and_keeps_other_values() {
    let mut settings = empty_settings();
    settings_set_string(&mut settings, "user_token", "xoxp-0123456789-secret");
    settings_set_string(&mut settings, "client_secret", "abc");
    settings_set_string(&mut settings, "display_name", "Société Générale");
    settings.insert("api_hash".into(), toml::Value::Integer(42));
    let conn = ConnectionConfig {
        id: "c".into(),
        connector_type: ConnectorType::from_static("slack"),
        ignore_conversations: vec![],
        settings,
    };
    let debug = format!("{conn:?}");
    assert!(!debug.contains("0123456789"), "{debug}");
    assert!(!debug.contains("\"abc\""), "{debug}");
    assert!(!debug.contains("42"), "{debug}");
    assert!(debug.contains("Société Générale"), "{debug}");
}

#[test]
fn save_and_load_roundtrip() {
    let dir = std::env::temp_dir().join(format!("void-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");

    let config = VoidConfig {
        store: StoreConfig {
            path: "~/test-store".to_string(),
            ..Default::default()
        },
        sync: SyncConfig::default(),
        hooks: Default::default(),
        mcp: Default::default(),
        loaded_from: Default::default(),
        connections: vec![ConnectionConfig {
            id: "wa".to_string(),
            connector_type: ConnectorType::from_static("whatsapp"),
            ignore_conversations: vec![],
            settings: empty_settings(),
        }],
    };

    config.save(&path).unwrap();
    let loaded = VoidConfig::load(&path).unwrap();
    assert_eq!(loaded.connections.len(), 1);
    assert_eq!(loaded.store.path, "~/test-store");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn parse_calendar_not_confused_with_gmail() {
    let toml = r#"
[[connections]]
id = "my-calendar"
type = "calendar"
credentials_file = "~/.config/void/google-creds.json"
calendar_ids = ["primary"]
"#;
    let config: VoidConfig = toml::from_str(toml).unwrap();
    assert_eq!(
        config.connections[0].connector_type,
        ConnectorType::from_static("calendar")
    );
    let settings = &config.connections[0].settings;
    assert_eq!(
        settings_string(settings, "credentials_file"),
        Some("~/.config/void/google-creds.json".to_string())
    );
    assert_eq!(
        settings_string_list(settings, "calendar_ids"),
        vec!["primary".to_string()]
    );
}

#[test]
fn parse_calendar_without_calendar_ids() {
    let toml = r#"
[[connections]]
id = "cal"
type = "calendar"
credentials_file = "creds.json"
"#;
    let config: VoidConfig = toml::from_str(toml).unwrap();
    assert_eq!(
        config.connections[0].connector_type,
        ConnectorType::from_static("calendar")
    );
    assert!(settings_string_list(&config.connections[0].settings, "calendar_ids").is_empty());
}

#[test]
fn parse_slack_with_config_refresh_token() {
    let toml = r#"
[[connections]]
id = "work-slack"
type = "slack"
app_token = "xapp-1-test"
user_token = "xoxp-test"
app_id = "A0123456"
config_refresh_token = "xoxe-test-token"
"#;
    let config: VoidConfig = toml::from_str(toml).unwrap();
    let settings = &config.connections[0].settings;
    assert_eq!(settings_str(settings, "app_id"), Some("A0123456"));
    assert_eq!(
        settings_str(settings, "config_refresh_token"),
        Some("xoxe-test-token")
    );
}

#[test]
fn migrate_slack_sidecar_token_into_config() {
    let dir = std::env::temp_dir().join(format!("void-test-migrate-{}", uuid::Uuid::new_v4()));
    let store_dir = dir.join("store");
    std::fs::create_dir_all(&store_dir).unwrap();
    let config_path = dir.join("config.toml");

    let config = VoidConfig {
        store: StoreConfig {
            path: store_dir.to_string_lossy().into_owned(),
            ..Default::default()
        },
        sync: SyncConfig::default(),
        hooks: Default::default(),
        mcp: Default::default(),
        loaded_from: Default::default(),
        connections: vec![ConnectionConfig {
            id: "work-slack".into(),
            connector_type: ConnectorType::from_static("slack"),
            ignore_conversations: vec![],
            settings: test_slack_settings("xapp", "xoxp", Some("A0123456"), None),
        }],
    };
    config.save(&config_path).unwrap();

    std::fs::write(
        store_dir.join("slack-config-token-work-slack.json"),
        r#"{"refresh_token":"xoxe-from-sidecar"}"#,
    )
    .unwrap();

    let loaded = VoidConfig::load(&config_path).unwrap();
    assert_eq!(
        settings_str(&loaded.connections[0].settings, "config_refresh_token"),
        Some("xoxe-from-sidecar")
    );
    assert!(!store_dir
        .join("slack-config-token-work-slack.json")
        .exists());

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn parse_slack_config() {
    let toml = r#"
[[connections]]
id = "work-slack"
type = "slack"
app_token = "xapp-1-test"
user_token = "xoxp-test"
"#;
    let config: VoidConfig = toml::from_str(toml).unwrap();
    assert_eq!(config.connections.len(), 1);
    assert!(settings_str(&config.connections[0].settings, "app_token").is_some());
}

#[test]
fn parse_slack_with_legacy_exclude_channels_is_accepted() {
    let toml = r#"
[[connections]]
id = "work-slack"
type = "slack"
app_token = "xapp-1-test"
user_token = "xoxp-test"
exclude_channels = ["random", "social", "C07ABC123"]
"#;
    let config: VoidConfig = toml::from_str(toml).unwrap();
    assert!(settings_str(&config.connections[0].settings, "app_token").is_some());
}

#[test]
fn parse_hackernews_config() {
    let toml = r#"
[[connections]]
id = "hackernews"
type = "hackernews"
keywords = ["rust", "ai", "startup"]
min_score = 50
"#;
    let config: VoidConfig = toml::from_str(toml).unwrap();
    assert_eq!(
        config.connections[0].connector_type,
        ConnectorType::from_static("hackernews")
    );
    let settings = &config.connections[0].settings;
    assert_eq!(
        settings_string_list(settings, "keywords"),
        vec!["rust".to_string(), "ai".to_string(), "startup".to_string()]
    );
    assert_eq!(settings_u32(settings, "min_score"), Some(50));
}

#[test]
fn sync_config_linkedin_defaults() {
    let sync = SyncConfig::default();
    assert_eq!(sync.poll_interval_secs("linkedin", 1800), 30 * 60);
    assert_eq!(sync.linkedin_backfill_days(), 15);
    assert_eq!(sync.linkedin_full_comment_walk_hours(), 6);
}

#[test]
fn parse_linkedin_config() {
    let toml = r#"
[[connections]]
id = "linkedin"
type = "linkedin"
api_key = "test-api-key"
dsn = "https://api1.unipile.com:13111"
account_id = "acc-123"
"#;
    let config: VoidConfig = toml::from_str(toml).unwrap();
    assert_eq!(
        config.connections[0].connector_type,
        ConnectorType::from_static("linkedin")
    );
    let settings = &config.connections[0].settings;
    assert_eq!(settings_str(settings, "api_key"), Some("test-api-key"));
    assert_eq!(
        settings_str(settings, "dsn"),
        Some("https://api1.unipile.com:13111")
    );
    assert_eq!(settings_str(settings, "account_id"), Some("acc-123"));
}

#[test]
fn parse_hackernews_without_optional_fields() {
    let toml = r#"
[[connections]]
id = "hn"
type = "hackernews"
"#;
    let config: VoidConfig = toml::from_str(toml).unwrap();
    assert_eq!(
        config.connections[0].connector_type,
        ConnectorType::from_static("hackernews")
    );
    let settings = &config.connections[0].settings;
    assert!(settings_string_list(settings, "keywords").is_empty());
    assert_eq!(settings_u32(settings, "min_score"), None);
}

#[test]
fn sync_config_reddit_default() {
    let sync = SyncConfig::default();
    assert_eq!(sync.poll_interval_secs("reddit", 3600), 3600);
}

#[test]
fn parse_reddit_config() {
    let toml = r#"
[[connections]]
id = "reddit"
type = "reddit"
client_id = "my-client-id"
client_secret = "my-client-secret"
refresh_token = "refresh-token"
subreddits = ["rust", "programming"]
keywords = ["ai", "llm"]
min_score = 50
"#;
    let config: VoidConfig = toml::from_str(toml).unwrap();
    assert_eq!(
        config.connections[0].connector_type,
        ConnectorType::from_static("reddit")
    );
    let settings = &config.connections[0].settings;
    assert_eq!(settings_str(settings, "client_id"), Some("my-client-id"));
    assert_eq!(
        settings_str(settings, "client_secret"),
        Some("my-client-secret")
    );
    assert_eq!(
        settings_str(settings, "refresh_token"),
        Some("refresh-token")
    );
    assert_eq!(
        settings_string_list(settings, "subreddits"),
        vec!["rust".to_string(), "programming".to_string()]
    );
    assert_eq!(
        settings_string_list(settings, "keywords"),
        vec!["ai".to_string(), "llm".to_string()]
    );
    assert_eq!(settings_u32(settings, "min_score"), Some(50));
}

#[test]
fn parse_reddit_without_optional_fields() {
    let toml = r#"
[[connections]]
id = "reddit"
type = "reddit"
client_id = "id"
client_secret = "secret"
"#;
    let config: VoidConfig = toml::from_str(toml).unwrap();
    let settings = &config.connections[0].settings;
    assert!(settings_string_list(settings, "subreddits").is_empty());
    assert!(settings_string_list(settings, "keywords").is_empty());
    assert_eq!(settings_u32(settings, "min_score"), None);
    assert!(settings_str(settings, "refresh_token").is_none());
}

#[test]
fn reddit_settings_debug_redacts_secrets() {
    let mut settings = empty_settings();
    settings_set_string(&mut settings, "client_id", "super-secret-client-id");
    settings_set_string(&mut settings, "client_secret", "super-secret-client-secret");
    settings_set_opt_string(
        &mut settings,
        "refresh_token",
        Some("super-secret-refresh-token".to_string()),
    );
    let config = ConnectionConfig {
        id: "reddit".into(),
        connector_type: ConnectorType::from_static("reddit"),
        ignore_conversations: vec![],
        settings,
    };
    let debug = format!("{config:?}");
    assert!(!debug.contains("super-secret-client-secret"));
    assert!(!debug.contains("super-secret-refresh-token"));
    assert!(!debug.contains("super-secret-client-id"));
    assert!(debug.contains("\"***\""));
}

#[test]
fn parse_reddit_config_with_refresh_token() {
    let toml = r#"
[[connections]]
id = "reddit"
type = "reddit"
client_id = "id"
client_secret = "secret"
refresh_token = "rt-123"
"#;
    let config: VoidConfig = toml::from_str(toml).unwrap();
    assert_eq!(
        settings_str(&config.connections[0].settings, "refresh_token"),
        Some("rt-123")
    );
}

#[test]
fn resolve_config_path_expands_tilde() {
    let path = super::resolve_config_path(Some(std::path::Path::new("~/.config/void/config.toml")));
    assert!(path.exists() || !path.to_string_lossy().contains('~'));
    assert!(
        path.ends_with("void/config.toml"),
        "unexpected path: {}",
        path.display()
    );
}

#[test]
fn default_config_path_returns_config_toml_under_void_dir() {
    let path = default_config_path();
    assert_eq!(
        path.file_name().and_then(|n| n.to_str()),
        Some("config.toml")
    );
    assert!(
        path.parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            == Some("void")
    );
}

#[test]
fn default_config_contains_store_section() {
    let config_str = default_config();
    assert!(config_str.contains("[store]"));
    assert!(config_str.contains("path"));
    assert!(config_str.contains("[sync]"));
}

#[test]
fn add_and_remove_ignore_conversation() {
    let mut cfg = VoidConfig {
        store: StoreConfig::default(),
        sync: SyncConfig::default(),
        hooks: Default::default(),
        mcp: Default::default(),
        loaded_from: Default::default(),
        connections: vec![ConnectionConfig {
            id: "work-slack".into(),
            connector_type: ConnectorType::from_static("slack"),
            ignore_conversations: vec!["random".into()],
            settings: test_slack_settings("xapp", "xoxp", None, None),
        }],
    };

    assert!(!cfg.add_ignore_conversation("work-slack", "random".into()));
    assert!(cfg.add_ignore_conversation("work-slack", "C123".into()));
    assert_eq!(
        cfg.connections[0].ignore_conversations,
        vec!["random", "C123"]
    );

    assert!(cfg.remove_ignore_conversation("work-slack", "C123", None));
    assert_eq!(cfg.connections[0].ignore_conversations, vec!["random"]);
}

#[test]
fn conversation_matches_ignore_patterns() {
    assert!(conversation_matches_ignore(
        Some("Random Chat"),
        "C123",
        &["random".into()]
    ));
    assert!(conversation_matches_ignore(
        None,
        "noisy-group@g.us",
        &["noisy".into()]
    ));
    assert!(!conversation_matches_ignore(
        Some("Work Updates"),
        "C456",
        &["random".into()]
    ));
}

#[test]
fn blank_ignore_pattern_does_not_mute_everything() {
    let patterns = vec!["".to_string(), "  ".to_string()];
    assert!(!conversation_matches_ignore(
        Some("general"),
        "C123",
        &patterns
    ));
}

#[test]
fn conversation_matches_ignore_empty_patterns_returns_false() {
    assert!(!conversation_matches_ignore(
        Some("Random Chat"),
        "C123",
        &[]
    ));
}

#[test]
fn conversation_matches_ignore_case_insensitive_name() {
    assert!(conversation_matches_ignore(
        Some("RANDOM Chat"),
        "C123",
        &["random".into()]
    ));
    assert!(conversation_matches_ignore(
        Some("Work Updates"),
        "C456",
        &["WORK".into()]
    ));
}

#[test]
fn parse_ignore_conversations() {
    let toml = r#"
[[connections]]
id = "my-whatsapp"
type = "whatsapp"
ignore_conversations = ["noisy-group@g.us", "spam"]
"#;
    let config: VoidConfig = toml::from_str(toml).unwrap();
    assert_eq!(
        config.connections[0].ignore_conversations,
        vec!["noisy-group@g.us", "spam"]
    );
}

#[test]
fn parse_ignore_conversations_absent_defaults_empty() {
    let toml = r#"
[[connections]]
id = "my-whatsapp"
type = "whatsapp"
"#;
    let config: VoidConfig = toml::from_str(toml).unwrap();
    assert!(config.connections[0].ignore_conversations.is_empty());
}

#[test]
fn parse_remote_store_config() {
    let toml = r#"
[store]
mode = "remote"

[store.remote]
host = "homeserver"
user = "alice"
remote_config_path = "~/.config/void/config.toml"

[store.remote.cache]
database_ttl_secs = 15
"#;
    let config: VoidConfig = toml::from_str(toml).unwrap();
    assert_eq!(config.store.mode, StoreMode::Remote);
    let remote = config.store.remote.as_ref().unwrap();
    assert_eq!(remote.host, "homeserver");
    assert_eq!(remote.user.as_deref(), Some("alice"));
    assert_eq!(remote.remote_config_path, "~/.config/void/config.toml");
    assert_eq!(remote.cache.database_ttl_secs, 15);
    assert!(remote.proxy_writes);
    assert!(config.is_remote_client_profile());
}

#[test]
fn server_config_with_connections_is_not_remote_client_profile() {
    let toml = r#"
[store]
path = "~/.local/share/void"

[[connections]]
id = "work-gmail"
type = "gmail"
"#;
    let config: VoidConfig = toml::from_str(toml).unwrap();
    assert!(!config.is_remote_client_profile());
}

#[test]
fn void_config_parse_readonly_does_not_touch_disk() {
    let toml = r#"
[[connections]]
id = "wa"
type = "whatsapp"
"#;
    let config = VoidConfig::parse(toml).unwrap();
    assert_eq!(config.connections.len(), 1);
}

#[test]
fn parse_ignore_conversations_works_for_any_connector() {
    let toml = r#"
[[connections]]
id = "work-slack"
type = "slack"
app_token = "xapp-1-test"
user_token = "xoxp-test"
ignore_conversations = ["random", "social"]
"#;
    let config: VoidConfig = toml::from_str(toml).unwrap();
    assert_eq!(
        config.connections[0].ignore_conversations,
        vec!["random", "social"]
    );
}

// ---- Area F: legacy [[accounts]] -> [[connections]] migration ----

#[test]
fn parse_migrates_legacy_accounts_table_to_connections() {
    // Old configs used [[accounts]]; parse() rewrites it to [[connections]].
    let toml = r#"
[[accounts]]
id = "work-slack"
type = "slack"
app_token = "xapp-1-test"
user_token = "xoxp-test"

[[accounts]]
id = "wa"
type = "whatsapp"
"#;
    let config = VoidConfig::parse(toml).unwrap();
    assert_eq!(
        config.connections.len(),
        2,
        "accounts surfaced as connections"
    );
    assert_eq!(config.connections[0].id, "work-slack");
    assert_eq!(
        config.connections[0].connector_type,
        ConnectorType::from_static("slack")
    );
    assert_eq!(
        config.connections[1].connector_type,
        ConnectorType::from_static("whatsapp")
    );
}

#[test]
fn load_migrates_accounts_table_and_rewrites_file_on_disk() {
    let dir = std::env::temp_dir().join(format!("void-cfg-accounts-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        r#"
[store]
path = "/tmp/void-test-store"

[[accounts]]
id = "wa"
type = "whatsapp"
"#,
    )
    .unwrap();

    let config = VoidConfig::load(&path).unwrap();
    assert_eq!(config.connections.len(), 1);
    assert_eq!(
        config.connections[0].connector_type,
        ConnectorType::from_static("whatsapp")
    );

    // The on-disk file is migrated in place to the new table name.
    let rewritten = std::fs::read_to_string(&path).unwrap();
    assert!(
        rewritten.contains("[[connections]]"),
        "file rewritten to [[connections]]: {rewritten}"
    );
    assert!(
        !rewritten.contains("[[accounts]]"),
        "legacy table name removed: {rewritten}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

// ---- Area F: unknown connector type parses (validated at runtime via registry) ----

#[test]
fn parse_unknown_connector_type_is_accepted_at_load() {
    let toml = r#"
[[connections]]
id = "mystery"
type = "myspace"
"#;
    let config = VoidConfig::parse(toml).expect("unknown types are stored as strings");
    assert_eq!(config.connections[0].connector_type.as_str(), "myspace");
}

#[test]
fn raw_toml_unknown_connector_type_deserializes() {
    let toml = r#"
[[connections]]
id = "x"
type = "definitely-not-a-connector"
"#;
    let config: VoidConfig = toml::from_str(toml).expect("deserialize");
    assert_eq!(
        config.connections[0].connector_type.as_str(),
        "definitely-not-a-connector"
    );
}

// --- Format-preserving, locked writes (SURF-01 / CMD-14 / CORE-16) ---

fn hn_config_with_comments() -> String {
    format!(
        "{}\n# My HN feed\n[[connections]]\nid = \"hn\"\ntype = \"hackernews\"\nkeywords = [\"rust\"]   # languages\n\n[future_section]\nsome_key = \"kept\"\n",
        default_config()
    )
}

#[test]
fn save_keeps_comments_unknown_sections_and_unchanged_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let original = hn_config_with_comments();
    std::fs::write(&path, &original).unwrap();

    let mut cfg = VoidConfig::load(&path).unwrap();
    assert!(cfg.add_ignore_conversation("hn", "C123".into()));
    cfg.save(&path).unwrap();

    let after = std::fs::read_to_string(&path).unwrap();
    assert!(after.contains("# Example connections (uncomment and fill in):"));
    assert!(after.contains("# My HN feed"));
    assert!(after.contains("keywords = [\"rust\"]   # languages"));
    assert!(after.contains("[future_section]\nsome_key = \"kept\""));
    assert!(after.contains("ignore_conversations = [\"C123\"]"));
    // Nothing but the one change: removing that line gives the original back.
    assert_eq!(
        after.replace("ignore_conversations = [\"C123\"]\n", ""),
        original
    );
}

#[test]
fn save_does_not_revert_a_change_made_by_another_writer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "[[connections]]\nid = \"s\"\ntype = \"slack\"\nconfig_refresh_token = \"old\"\n",
    )
    .unwrap();

    // `void mute` loads ...
    let mut cli = VoidConfig::load(&path).unwrap();
    // ... the daemon rotates the Slack token meanwhile ...
    VoidConfig::update(&path, |cfg| {
        cfg.set_slack_config_refresh_token("s", Some("new".into()));
        Ok(())
    })
    .unwrap();
    // ... and `void mute` saves its own change.
    cli.add_ignore_conversation("s", "C1".into());
    cli.save(&path).unwrap();

    let got = VoidConfig::load(&path).unwrap();
    let conn = got.find_connection("s").unwrap();
    assert_eq!(
        settings_str(&conn.settings, "config_refresh_token"),
        Some("new")
    );
    assert_eq!(conn.ignore_conversations, ["C1"]);
}

#[test]
fn concurrent_updates_lose_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "# shared\n[[connections]]\nid = \"a\"\ntype = \"x\"\n\n[[connections]]\nid = \"b\"\ntype = \"x\"\n",
    )
    .unwrap();

    let workers: Vec<_> = ["a", "b"]
        .into_iter()
        .map(|id| {
            let path = path.clone();
            std::thread::spawn(move || {
                for i in 0..100 {
                    VoidConfig::update(&path, |cfg| {
                        Ok(cfg.add_ignore_conversation(id, format!("{id}-{i}")))
                    })
                    .unwrap();
                }
            })
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }

    let cfg = VoidConfig::load(&path).unwrap();
    for id in ["a", "b"] {
        assert_eq!(
            cfg.find_connection(id).unwrap().ignore_conversations.len(),
            100
        );
    }
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .starts_with("# shared\n"));
}

#[test]
fn save_refuses_to_overwrite_an_unparseable_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[[connections]\nbroken = ").unwrap();
    let cfg = VoidConfig::default();
    assert!(cfg.save(&path).is_err());
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "[[connections]\nbroken = "
    );
}

#[test]
fn update_creates_a_missing_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sub").join("config.toml");
    VoidConfig::update(&path, |cfg| {
        cfg.store.path = "/srv/void".into();
        Ok(())
    })
    .unwrap();
    assert_eq!(VoidConfig::load(&path).unwrap().store.path, "/srv/void");
}

#[cfg(unix)]
#[test]
fn write_secure_ignores_a_stale_tmp_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(dir.path().join("config.toml.tmp"), b"stale").unwrap();
    write_secure(&path, b"fresh").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"fresh");
}

#[test]
fn hook_log_retention_follows_messages_unless_set() {
    let hooks = |days| HooksConfig {
        log_retention_days: days,
        ..Default::default()
    };
    assert_eq!(hooks(0).log_retention(0), None);
    assert_eq!(hooks(0).log_retention(15), Some((15, 15)));
    assert_eq!(hooks(7).log_retention(15), Some((7, 28)));
    assert_eq!(hooks(7).log_retention(0), Some((7, 28)));
}
