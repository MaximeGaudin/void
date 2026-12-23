//! Auto-repair Slack Event Subscriptions via the App Manifest API.
//!
//! Slack disables event subscriptions when the app fails to acknowledge
//! events for too long (i.e. the Socket Mode client was not running).
//! This module detects that situation at sync startup and patches the
//! manifest back to the expected state.

use serde::Deserialize;
use tracing::{debug, info};

pub(crate) const SLACK_API_BASE: &str = "https://slack.com/api";

const EXPECTED_USER_EVENTS: &[&str] = &[
    "message.channels",
    "message.groups",
    "message.im",
    "message.mpim",
];

/// Events that are useful but not required, by the user scope Slack demands
/// for them: they keep the live user directory (SLK-12), the reactions of
/// stored messages and the list of custom emoji current. `void setup` asks
/// for these scopes; the events are added only when the exported manifest
/// shows the scope, and dropped again if Slack still refuses the update, so
/// they can never block the message-event repair.
const OPTIONAL_USER_EVENTS: &[(&str, &[&str])] = &[
    ("users:read", &["user_change", "team_join"]),
    ("reactions:read", &["reaction_added", "reaction_removed"]),
    // Last: the first to be given up when Slack refuses the update.
    ("emoji:read", &["emoji_changed"]),
];

// ---------------------------------------------------------------------------
// Low-level Slack API calls
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct ConfigTokenRotation {
    pub token: String,
    pub refresh_token: String,
}

// Manual `Debug` so the tokens are never dumped by `{:?}`.
impl std::fmt::Debug for ConfigTokenRotation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigTokenRotation")
            .field("token", &void_core::config::redact_token(&self.token))
            .field(
                "refresh_token",
                &void_core::config::redact_token(&self.refresh_token),
            )
            .finish()
    }
}

pub(crate) async fn rotate_config_token_with_url(
    http: &reqwest::Client,
    base_url: &str,
    refresh_token: &str,
) -> anyhow::Result<ConfigTokenRotation> {
    #[derive(Deserialize)]
    struct Resp {
        ok: bool,
        error: Option<String>,
        token: Option<String>,
        refresh_token: Option<String>,
    }

    let resp: Resp = http
        .post(format!("{base_url}/tooling.tokens.rotate"))
        .form(&[("refresh_token", refresh_token)])
        .send()
        .await?
        .json()
        .await?;

    if !resp.ok {
        anyhow::bail!(
            "tooling.tokens.rotate failed: {}",
            resp.error.as_deref().unwrap_or("unknown error")
        );
    }

    Ok(ConfigTokenRotation {
        token: resp
            .token
            .ok_or_else(|| anyhow::anyhow!("tooling.tokens.rotate: missing token in response"))?,
        refresh_token: resp.refresh_token.ok_or_else(|| {
            anyhow::anyhow!("tooling.tokens.rotate: missing refresh_token in response")
        })?,
    })
}

pub(crate) async fn export_manifest_with_url(
    http: &reqwest::Client,
    base_url: &str,
    config_token: &str,
    app_id: &str,
) -> anyhow::Result<serde_json::Value> {
    let resp: serde_json::Value = http
        .post(format!("{base_url}/apps.manifest.export"))
        .form(&[("token", config_token), ("app_id", app_id)])
        .send()
        .await?
        .json()
        .await?;

    if resp.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let err = resp
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown error");
        anyhow::bail!("apps.manifest.export failed: {err}");
    }

    resp.get("manifest")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("apps.manifest.export: missing manifest in response"))
}

pub(crate) async fn update_manifest_with_url(
    http: &reqwest::Client,
    base_url: &str,
    config_token: &str,
    app_id: &str,
    manifest: &serde_json::Value,
) -> anyhow::Result<()> {
    let manifest_str = serde_json::to_string(manifest)?;

    let resp: serde_json::Value = http
        .post(format!("{base_url}/apps.manifest.update"))
        .form(&[
            ("token", config_token),
            ("app_id", app_id),
            ("manifest", &manifest_str),
        ])
        .send()
        .await?
        .json()
        .await?;

    if resp.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let err = resp
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown error");
        anyhow::bail!("apps.manifest.update failed: {err}");
    }

    Ok(())
}

/// HTTP client for the tooling / manifest API, with the same kind of limits
/// as the Web API client: a stalled call must fail, not hang sync startup.
fn manifest_http_client() -> anyhow::Result<reqwest::Client> {
    Ok(void_core::http::client_builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()?)
}

// ---------------------------------------------------------------------------
// Manifest patching
// ---------------------------------------------------------------------------

/// Returns `true` if the manifest already has the expected user events.
///
/// **Note:** This only checks the manifest JSON. Slack can report events in
/// the manifest while the "Enable Events" UI toggle is OFF. Use this for
/// diagnostics, not as the sole gate for skipping updates.
pub(crate) fn has_expected_events(manifest: &serde_json::Value) -> bool {
    let events = manifest
        .pointer("/settings/event_subscriptions/user_events")
        .and_then(|v| v.as_array());

    let Some(events) = events else {
        return false;
    };

    EXPECTED_USER_EVENTS
        .iter()
        .all(|expected| events.iter().any(|e| e.as_str() == Some(expected)))
}

/// Patch the manifest in-place to include the expected user events, keeping
/// any other subscribed event.
pub(crate) fn patch_event_subscriptions(manifest: &mut serde_json::Value) {
    let settings = manifest.as_object_mut().and_then(|m| {
        m.entry("settings")
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
    });

    let Some(settings) = settings else { return };

    let event_subs = settings
        .entry("event_subscriptions")
        .or_insert_with(|| serde_json::json!({}));

    if let Some(obj) = event_subs.as_object_mut() {
        // Add the events void needs to whatever the app already subscribes
        // to; never drop the others.
        let mut events: Vec<serde_json::Value> = obj
            .get("user_events")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        for expected in EXPECTED_USER_EVENTS {
            if !events.iter().any(|e| e.as_str() == Some(expected)) {
                events.push(serde_json::Value::String(expected.to_string()));
            }
        }
        obj.insert("user_events".to_string(), serde_json::Value::Array(events));
    }
}

/// Whether the manifest grants `scope` to user tokens
/// (`oauth_config.scopes.user`).
pub(crate) fn grants_user_scope(manifest: &serde_json::Value, scope: &str) -> bool {
    manifest
        .pointer("/oauth_config/scopes/user")
        .and_then(|v| v.as_array())
        .is_some_and(|scopes| scopes.iter().any(|s| s.as_str() == Some(scope)))
}

/// Add the [`OPTIONAL_USER_EVENTS`] whose scope the app holds to the user
/// events. Returns whether the manifest changed.
pub(crate) fn add_optional_events(manifest: &mut serde_json::Value) -> bool {
    add_events(manifest, OPTIONAL_USER_EVENTS)
}

fn add_events(manifest: &mut serde_json::Value, optional: &[(&str, &[&str])]) -> bool {
    let wanted: Vec<&str> = optional
        .iter()
        .filter(|(scope, _)| grants_user_scope(manifest, scope))
        .flat_map(|(_, events)| events.iter().copied())
        .collect();
    let Some(events) = manifest
        .pointer_mut("/settings/event_subscriptions/user_events")
        .and_then(|v| v.as_array_mut())
    else {
        return false;
    };
    let before = events.len();
    for event in wanted {
        if !events.iter().any(|e| e.as_str() == Some(event)) {
            events.push(serde_json::Value::String(event.to_string()));
        }
    }
    events.len() > before
}

// ---------------------------------------------------------------------------
// High-level orchestrator
// ---------------------------------------------------------------------------

/// Ensure event subscriptions are enabled by always writing the manifest.
///
/// Slack can keep `user_events` listed in the exported manifest while the
/// "Enable Events" toggle is actually OFF. Checking the manifest alone is
/// not reliable, so we always patch and push an update. The operation is
/// idempotent — if events are already enabled it's a no-op on Slack's side.
///
/// This is designed to be **non-fatal**: callers should log errors and
/// continue with sync even if this fails.
///
/// `config_refresh_token` is updated as soon as Slack rotates the token, and
/// `on_rotated` is called with the new refresh token **before** any other
/// call: rotation invalidates the old token, so the new one must be saved
/// even if the manifest export or update fails afterwards.
/// On `invalid_refresh_token`, callers should reload from config and retry —
/// the token is not cleared here because another process may have rotated it.
pub async fn ensure_event_subscriptions(
    config_refresh_token: &mut Option<String>,
    app_id: &str,
    connection_id: &str,
    on_rotated: &mut (dyn FnMut(&str) + Send),
) -> anyhow::Result<()> {
    ensure_event_subscriptions_with_url(
        config_refresh_token,
        app_id,
        connection_id,
        SLACK_API_BASE,
        on_rotated,
    )
    .await
}

pub(crate) async fn ensure_event_subscriptions_with_url(
    config_refresh_token: &mut Option<String>,
    app_id: &str,
    connection_id: &str,
    base_url: &str,
    on_rotated: &mut (dyn FnMut(&str) + Send),
) -> anyhow::Result<()> {
    let Some(refresh_token) = config_refresh_token.clone() else {
        return Ok(());
    };

    let http = manifest_http_client()?;

    debug!(connection_id, "rotating Slack config token");
    let rotated = match rotate_config_token_with_url(&http, base_url, &refresh_token).await {
        Ok(r) => r,
        Err(e) => {
            if e.to_string().contains("invalid_refresh_token") {
                anyhow::bail!(
                    "Slack config token is invalid (invalid_refresh_token). \
                     Reload config_refresh_token from config.toml or run `void setup` \
                     if the token was revoked."
                );
            }
            return Err(e);
        }
    };

    *config_refresh_token = Some(rotated.refresh_token.clone());
    on_rotated(&rotated.refresh_token);
    debug!(connection_id, "saved rotated refresh token");

    debug!(connection_id, app_id, "exporting Slack app manifest");
    let mut manifest = export_manifest_with_url(&http, base_url, &rotated.token, app_id).await?;

    let events_present = has_expected_events(&manifest);
    patch_event_subscriptions(&mut manifest);
    let required_only = manifest.clone();
    let mut without_emoji = manifest.clone();
    add_events(
        &mut without_emoji,
        &OPTIONAL_USER_EVENTS[..OPTIONAL_USER_EVENTS.len() - 1],
    );
    add_optional_events(&mut manifest);
    // With every optional event, then fewer: one that Slack refuses must not
    // cost the others.
    let mut attempts = vec![manifest, without_emoji, required_only];
    attempts.dedup();
    let mut result = Ok(());
    for attempt in &attempts {
        result = update_manifest_with_url(&http, base_url, &rotated.token, app_id, attempt).await;
        match &result {
            Ok(()) => break,
            Err(e) => info!(connection_id, "manifest update refused ({e:#})"),
        }
    }
    result?;

    if events_present {
        void_core::status!(
            "[slack:{connection_id}] Event subscriptions enforced (were present in manifest)"
        );
        info!(
            connection_id,
            "event subscriptions enforced via manifest update"
        );
    } else {
        void_core::status!(
            "[slack:{connection_id}] Event subscriptions restored (were missing from manifest)"
        );
        info!(
            connection_id,
            "event subscriptions restored via manifest update"
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests;
