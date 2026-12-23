//! Scripted runs of each connector setup (no network: authentication and
//! pairing are declined, or the flow stops before any network call).

use std::path::Path;

use void_core::config::{settings_string, settings_string_list, settings_u32, VoidConfig};

use super::prompt::script_input;

fn only(cfg: &VoidConfig) -> &void_core::config::ConnectionConfig {
    assert_eq!(cfg.connections.len(), 1, "{:?}", cfg.connections);
    &cfg.connections[0]
}

fn store() -> &'static Path {
    Path::new("/nonexistent-void-test-store")
}

#[test]
fn hackernews_setup_normalises_keywords() {
    let mut cfg = VoidConfig::default();
    script_input(&["Rust, AI ,", "", ""]);
    super::hackernews::setup_hackernews(&mut cfg, true).unwrap();
    let c = only(&cfg);
    assert_eq!(c.id, "hackernews");
    assert_eq!(
        settings_string_list(&c.settings, "keywords"),
        ["rust", "ai"]
    );
    assert_eq!(settings_u32(&c.settings, "min_score"), Some(100));
}

#[test]
fn googlenews_setup_uses_defaults_and_normalises_edition() {
    let mut cfg = VoidConfig::default();
    script_input(&["rust", "", "", "us", "news"]);
    super::googlenews::setup_googlenews(&mut cfg, true).unwrap();
    let c = only(&cfg);
    assert_eq!(c.id, "news");
    assert_eq!(settings_string(&c.settings, "when").as_deref(), Some("7d"));
    assert_eq!(
        settings_string(&c.settings, "language").as_deref(),
        Some("fr")
    );
    assert_eq!(
        settings_string(&c.settings, "country").as_deref(),
        Some("US")
    );
}

#[tokio::test]
async fn whatsapp_and_telegram_setup_without_pairing() {
    let mut cfg = VoidConfig::default();
    script_input(&["", "n"]);
    super::whatsapp::setup_whatsapp(&mut cfg, store(), true)
        .await
        .unwrap();
    script_input(&["", "n"]);
    super::telegram::setup_telegram(&mut cfg, store(), true)
        .await
        .unwrap();
    let ids: Vec<&str> = cfg.connections.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, ["whatsapp", "telegram"]);
}

#[tokio::test]
async fn gmail_setup_with_builtin_credentials() {
    let mut cfg = VoidConfig::default();
    script_input(&["", "perso", "", "n"]);
    super::gmail::setup_gmail(&mut cfg, store(), true)
        .await
        .unwrap();
    let c = only(&cfg);
    assert_eq!(c.id, "perso");
    assert_eq!(settings_string(&c.settings, "credentials_file"), None);
    // Push stays off unless asked for.
    assert_eq!(settings_string(&c.settings, "push"), None);
}

#[tokio::test]
async fn gmail_setup_can_enable_imap_push() {
    let mut cfg = VoidConfig::default();
    script_input(&["", "perso", "y", "n"]);
    super::gmail::setup_gmail(&mut cfg, store(), true)
        .await
        .unwrap();
    let c = only(&cfg);
    assert_eq!(
        settings_string(&c.settings, "push").as_deref(),
        Some("imap_idle")
    );
}

#[tokio::test]
async fn calendar_setup_parses_calendar_ids() {
    let mut cfg = VoidConfig::default();
    script_input(&["primary, team@example.com,", "", "n"]);
    super::calendar::setup_calendar(&mut cfg, store(), true)
        .await
        .unwrap();
    let c = only(&cfg);
    assert_eq!(c.id, "calendar");
    assert_eq!(
        settings_string_list(&c.settings, "calendar_ids"),
        ["primary", "team@example.com"]
    );
}

#[tokio::test]
async fn slack_setup_stores_tokens_and_optional_auto_repair() {
    let mut cfg = VoidConfig::default();
    script_input(&[
        "user not bot",
        "",
        "",
        "",
        "",
        "xoxp-user",
        "xapp-app",
        "",
        "n", // verify tokens now
        "",  // set up auto-repair
        "A012ABCD0A0",
        "xoxe-refresh",
    ]);
    super::slack::setup_slack(&mut cfg, store(), true)
        .await
        .unwrap();
    let c = only(&cfg);
    assert_eq!(c.id, "slack");
    assert_eq!(
        settings_string(&c.settings, "user_token").as_deref(),
        Some("xoxp-user")
    );
    assert_eq!(
        settings_string(&c.settings, "app_token").as_deref(),
        Some("xapp-app")
    );
    assert_eq!(
        settings_string(&c.settings, "app_id").as_deref(),
        Some("A012ABCD0A0")
    );
    assert_eq!(
        settings_string(&c.settings, "config_refresh_token").as_deref(),
        Some("xoxe-refresh")
    );
}

#[tokio::test]
async fn slack_setup_without_tokens_adds_nothing() {
    let mut cfg = VoidConfig::default();
    script_input(&["user not bot", "", "", "", "", ""]);
    super::slack::setup_slack(&mut cfg, store(), true)
        .await
        .unwrap();
    assert!(cfg.connections.is_empty());
}

#[tokio::test]
async fn reddit_setup_read_only() {
    let mut cfg = VoidConfig::default();
    script_input(&["client", "secret", "r/Rust, programming", "", "", "n", ""]);
    super::reddit::setup_reddit(&mut cfg, true).await.unwrap();
    let c = only(&cfg);
    assert_eq!(
        settings_string_list(&c.settings, "subreddits"),
        ["rust", "programming"]
    );
    assert_eq!(settings_u32(&c.settings, "min_score"), Some(50));
    assert_eq!(settings_string(&c.settings, "refresh_token"), None);
}

#[tokio::test]
async fn token_connectors_skip_on_empty_answer() {
    let mut cfg = VoidConfig::default();
    script_input(&[""]);
    super::github::setup_github(&mut cfg, true).await.unwrap();
    script_input(&[""]);
    super::circleback::setup_circleback(&mut cfg, true)
        .await
        .unwrap();
    // Through Unipile, then no API key.
    script_input(&["2", ""]);
    super::linkedin::setup_linkedin(&mut cfg, store(), true)
        .await
        .unwrap();
    script_input(&[""]);
    super::withings::setup_withings(&mut cfg, store(), true)
        .await
        .unwrap();
    script_input(&["", ""]);
    super::reddit::setup_reddit(&mut cfg, true).await.unwrap();
    assert!(cfg.connections.is_empty());
}

#[tokio::test]
async fn ntfy_setup_generates_a_topic_and_sends_a_test() {
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let json = |body: &str| ResponseTemplate::new(200).set_body_raw(body, "application/json");
    Mock::given(method("GET"))
        .respond_with(json(r#"{"healthy":true}"#))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(json(r#"{"id":"n1"}"#))
        .expect(1)
        .mount(&server)
        .await;
    let mut cfg = VoidConfig::default();
    // Refused addresses, the server, an invalid then an empty topic, no token,
    // the default name, a test notification.
    let uri = server.uri();
    script_input(&[
        "ntfy.sh",
        "http://ntfy.sh",
        "n",
        &uri,
        "a,b",
        "",
        "",
        "",
        "y",
    ]);
    super::ntfy::setup_ntfy(&mut cfg, true).await.unwrap();
    let c = only(&cfg);
    assert_eq!(c.id, "ntfy");
    let topic = settings_string(&c.settings, "topic").unwrap();
    assert!(topic.starts_with("void-") && topic.len() > 30, "{topic}");
    assert_eq!(settings_string(&c.settings, "token"), None);
    assert_eq!(c.settings.get("allow_http"), None);
    assert!(!format!("{c:?}").contains(&topic));
}

#[tokio::test]
async fn keep_existing_connection_changes_nothing() {
    let mut cfg = VoidConfig::default();
    script_input(&["", "n"]);
    super::whatsapp::setup_whatsapp(&mut cfg, store(), true)
        .await
        .unwrap();
    script_input(&["1"]); // Keep the current configuration
    super::whatsapp::setup_whatsapp(&mut cfg, store(), false)
        .await
        .unwrap();
    assert_eq!(only(&cfg).id, "whatsapp");
}

#[test]
fn imessage_setup_on_macos_only() {
    let mut cfg = VoidConfig::default();
    script_input(&["/tmp/void-test-chat.db", ""]);
    super::imessage::setup_imessage(&mut cfg, true).unwrap();
    if cfg!(target_os = "macos") {
        let c = only(&cfg);
        assert_eq!(
            settings_string(&c.settings, "db_path").as_deref(),
            Some("/tmp/void-test-chat.db")
        );
    } else {
        assert!(cfg.connections.is_empty());
    }
}
