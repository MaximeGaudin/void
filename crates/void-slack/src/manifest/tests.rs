use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;

// ── Manifest patching ─────────────────────────────────────────────────────

#[test]
fn has_expected_events_detects_complete() {
    let manifest = serde_json::json!({
        "settings": {
            "event_subscriptions": {
                "user_events": [
                    "message.channels",
                    "message.groups",
                    "message.im",
                    "message.mpim"
                ]
            }
        }
    });
    assert!(has_expected_events(&manifest));
}

#[test]
fn has_expected_events_detects_missing() {
    let manifest = serde_json::json!({
        "settings": {
            "event_subscriptions": {
                "user_events": ["message.channels"]
            }
        }
    });
    assert!(!has_expected_events(&manifest));
}

#[test]
fn has_expected_events_detects_empty() {
    let manifest = serde_json::json!({
        "settings": {}
    });
    assert!(!has_expected_events(&manifest));
}

#[test]
fn has_expected_events_detects_null_manifest() {
    let manifest = serde_json::json!({});
    assert!(!has_expected_events(&manifest));
}

#[test]
fn patch_event_subscriptions_adds_events() {
    let mut manifest = serde_json::json!({
        "settings": {}
    });
    patch_event_subscriptions(&mut manifest);
    assert!(has_expected_events(&manifest));
}

#[test]
fn patch_event_subscriptions_replaces_incomplete() {
    let mut manifest = serde_json::json!({
        "settings": {
            "event_subscriptions": {
                "user_events": ["message.channels"]
            }
        }
    });
    patch_event_subscriptions(&mut manifest);
    assert!(has_expected_events(&manifest));
}

/// SLK-17: events the app subscribes to besides void's are kept.
#[test]
fn patch_event_subscriptions_keeps_other_events() {
    let mut manifest = serde_json::json!({
        "settings": {
            "event_subscriptions": {
                "user_events": ["reaction_added", "message.im"]
            }
        }
    });
    patch_event_subscriptions(&mut manifest);
    let events: Vec<&str> = manifest["settings"]["event_subscriptions"]["user_events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e.as_str().unwrap())
        .collect();
    assert!(has_expected_events(&manifest));
    assert!(events.contains(&"reaction_added"));
    assert_eq!(events.len(), 5, "{events:?}");
}

#[test]
fn patch_preserves_other_manifest_fields() {
    let mut manifest = serde_json::json!({
        "display_information": { "name": "Void" },
        "settings": {
            "socket_mode_enabled": true,
            "event_subscriptions": {
                "user_events": []
            }
        }
    });
    patch_event_subscriptions(&mut manifest);
    assert!(has_expected_events(&manifest));
    assert_eq!(
        manifest["display_information"]["name"].as_str(),
        Some("Void")
    );
    assert_eq!(
        manifest["settings"]["socket_mode_enabled"].as_bool(),
        Some(true)
    );
}

// ── API call tests with wiremock ──────────────────────────────────────────

#[tokio::test]
async fn ensure_event_subscriptions_rotates_token_in_place() {
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/tooling.tokens.rotate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "token": "xoxe.xoxp-new-access-token",
            "refresh_token": "xoxe-new-refresh-token"
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/apps.manifest.export"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "manifest": { "settings": {} }
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/apps.manifest.update"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let mut token = Some("xoxe-old-refresh".to_string());
    let mut saved = Vec::new();
    ensure_event_subscriptions_with_url(
        &mut token,
        "A0123456",
        "work-slack",
        &mock_server.uri(),
        &mut |t: &str| saved.push(t.to_string()),
    )
    .await
    .unwrap();

    assert_eq!(token.as_deref(), Some("xoxe-new-refresh-token"));
    assert_eq!(saved, vec!["xoxe-new-refresh-token".to_string()]);
}

#[tokio::test]
async fn rotate_config_token_parses_response() {
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/tooling.tokens.rotate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "token": "xoxe.xoxp-new-access-token",
            "refresh_token": "xoxe-new-refresh-token"
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let http = reqwest::Client::new();
    let result = rotate_config_token_with_url(&http, &mock_server.uri(), "xoxe-old-refresh").await;

    let rotation = result.unwrap();
    assert_eq!(rotation.token, "xoxe.xoxp-new-access-token");
    assert_eq!(rotation.refresh_token, "xoxe-new-refresh-token");
}

#[tokio::test]
async fn rotate_config_token_handles_error() {
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/tooling.tokens.rotate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": false,
            "error": "invalid_refresh_token"
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let http = reqwest::Client::new();
    let result = rotate_config_token_with_url(&http, &mock_server.uri(), "xoxe-bad-token").await;

    let err = result.unwrap_err();
    assert!(err.to_string().contains("invalid_refresh_token"));
}

#[tokio::test]
async fn export_manifest_parses_response() {
    let mock_server = MockServer::start().await;

    let manifest = serde_json::json!({
        "settings": {
            "event_subscriptions": {
                "user_events": ["message.channels"]
            }
        }
    });

    Mock::given(method("POST"))
        .and(path("/apps.manifest.export"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "manifest": manifest
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let http = reqwest::Client::new();
    let result =
        export_manifest_with_url(&http, &mock_server.uri(), "xoxe.xoxp-token", "A0123456").await;

    assert_eq!(result.unwrap(), manifest);
}

#[tokio::test]
async fn update_manifest_sends_request() {
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/apps.manifest.update"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let http = reqwest::Client::new();
    let manifest = serde_json::json!({ "settings": {} });
    let result = update_manifest_with_url(
        &http,
        &mock_server.uri(),
        "xoxe.xoxp-token",
        "A0123456",
        &manifest,
    )
    .await;

    result.unwrap();
}

// ── SLK-12: user directory events ─────────────────────────────────────────

fn manifest_with_user_scopes(scopes: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "oauth_config": { "scopes": { "user": scopes } },
        "settings": { "event_subscriptions": { "user_events": ["message.im"] } }
    })
}

#[test]
fn directory_events_are_added_only_with_users_read() {
    let mut granted = manifest_with_user_scopes(&["channels:history", "users:read"]);
    patch_event_subscriptions(&mut granted);
    assert!(add_optional_events(&mut granted));
    let events = granted
        .pointer("/settings/event_subscriptions/user_events")
        .unwrap()
        .as_array()
        .unwrap();
    for e in ["message.channels", "message.im", "user_change", "team_join"] {
        assert!(events.iter().any(|v| v == e), "{e}");
    }
    assert!(!add_optional_events(&mut granted), "idempotent");

    let mut missing = manifest_with_user_scopes(&["channels:history"]);
    patch_event_subscriptions(&mut missing);
    assert!(!add_optional_events(&mut missing));
    let events = missing
        .pointer("/settings/event_subscriptions/user_events")
        .unwrap()
        .as_array()
        .unwrap();
    assert!(!events.iter().any(|v| v == "user_change"));
}

#[test]
fn reaction_events_are_added_only_with_reactions_read() {
    let mut granted = manifest_with_user_scopes(&["reactions:read", "reactions:write"]);
    assert!(add_optional_events(&mut granted));
    assert_eq!(
        granted.pointer("/settings/event_subscriptions/user_events"),
        Some(&serde_json::json!([
            "message.im",
            "reaction_added",
            "reaction_removed"
        ]))
    );
    assert!(!add_optional_events(&mut granted), "idempotent");
    assert!(!add_optional_events(&mut manifest_with_user_scopes(&[
        "reactions:write"
    ])));
}

#[tokio::test]
async fn refused_directory_events_fall_back_to_the_message_events() {
    use wiremock::matchers::body_string_contains;
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/tooling.tokens.rotate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "token": "xoxe.xoxp-a", "refresh_token": "xoxe-r"
        })))
        .mount(&mock_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/apps.manifest.export"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "manifest": manifest_with_user_scopes(&["users:read"])
        })))
        .mount(&mock_server)
        .await;
    // With the directory events: refused. Without: accepted.
    Mock::given(method("POST"))
        .and(path("/apps.manifest.update"))
        .and(body_string_contains("user_change"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": false, "error": "invalid_manifest"
        })))
        .expect(1)
        .mount(&mock_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/apps.manifest.update"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let mut token = Some("xoxe-old".to_string());
    ensure_event_subscriptions_with_url(
        &mut token,
        "A1",
        "work",
        &mock_server.uri(),
        &mut |_: &str| {},
    )
    .await
    .unwrap();
}

/// A refused `emoji_changed` does not cost the reaction events.
#[tokio::test]
async fn refused_emoji_event_keeps_the_other_optional_events() {
    use wiremock::matchers::body_string_contains;
    let mock_server = MockServer::start().await;
    let ok = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
    Mock::given(path("/tooling.tokens.rotate"))
        .respond_with(ok(serde_json::json!({
            "ok": true, "token": "xoxe.xoxp-a", "refresh_token": "xoxe-r"
        })))
        .mount(&mock_server)
        .await;
    Mock::given(path("/apps.manifest.export"))
        .respond_with(ok(serde_json::json!({
            "ok": true,
            "manifest": manifest_with_user_scopes(&["reactions:read", "emoji:read"])
        })))
        .mount(&mock_server)
        .await;
    Mock::given(path("/apps.manifest.update"))
        .and(body_string_contains("emoji_changed"))
        .respond_with(ok(
            serde_json::json!({ "ok": false, "error": "invalid_manifest" }),
        ))
        .expect(1)
        .mount(&mock_server)
        .await;
    Mock::given(path("/apps.manifest.update"))
        .and(body_string_contains("reaction_added"))
        .respond_with(ok(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let mut token = Some("xoxe-old".to_string());
    let base = mock_server.uri();
    ensure_event_subscriptions_with_url(&mut token, "A1", "work", &base, &mut |_: &str| {})
        .await
        .unwrap();
}
