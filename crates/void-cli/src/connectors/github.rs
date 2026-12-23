use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use void_core::config::{
    redact_token, settings_str, settings_string, ConnectionConfig, SyncConfig,
};
use void_core::connector::Connector;

use super::{ConnectorPlugin, SetupCtx};
use crate::ui::say;

use void_github::reasons::{parse_reasons, DEFAULT_REASONS};

const DEFAULT_POLL_INTERVAL_SECS: u64 = 120;

inventory::submit! {
    ConnectorPlugin {
        id: void_github::CONNECTOR_ID,
        aliases: &["github", "gh"],
        menu_label: "GitHub",
        badge: "GH",
        default_poll_interval_secs: Some(DEFAULT_POLL_INTERVAL_SECS),
        reauth_prompt: Some(reauth_prompt),
        build,
        setup,
        parse_settings,
        show_config,
        ..ConnectorPlugin::DEFAULTS
    }
}

/// GitHub has no OAuth flow in void: ask for the token again. The stored one
/// is kept on an empty answer and never echoed.
fn reauth_prompt(connection: &mut ConnectionConfig) -> anyhow::Result<()> {
    use crate::commands::setup::prompt::prompt_secret_keep;

    say!("  Create a classic token (ghp_...) with the `notifications` scope, plus `repo`");
    say!("  for private repositories: https://github.com/settings/tokens");
    let current = settings_string(&connection.settings, "token").unwrap_or_default();
    let token = prompt_secret_keep("GitHub Personal Access Token", &current)?;
    if !token.trim().is_empty() {
        void_core::config::settings_set_string(&mut connection.settings, "token", token.trim());
    }
    Ok(())
}

fn build(
    connection: &ConnectionConfig,
    _store_path: &Path,
    sync: &SyncConfig,
) -> anyhow::Result<Arc<dyn Connector>> {
    let token = settings_string(&connection.settings, "token").ok_or_else(|| {
        anyhow::anyhow!("missing token for GitHub connection '{}'", connection.id)
    })?;
    let username = settings_string(&connection.settings, "username").ok_or_else(|| {
        anyhow::anyhow!("missing username for GitHub connection '{}'", connection.id)
    })?;
    let poll_secs = sync.poll_interval_secs(void_github::CONNECTOR_ID, DEFAULT_POLL_INTERVAL_SECS);
    let connector =
        void_github::connector::GitHubConnector::new(&connection.id, token, username, poll_secs)
            .with_reasons(reasons(&connection.settings)?)
            .with_archive_marks_done(archive_marks_done(&connection.settings)?);
    Ok(Arc::new(connector))
}

/// The `reasons` setting. Unlike an absent one, an empty list syncs no
/// notification (review requests only).
fn reasons(table: &toml::Table) -> anyhow::Result<Vec<&'static str>> {
    let Some(value) = table.get("reasons") else {
        return Ok(DEFAULT_REASONS.to_vec());
    };
    let values: Option<Vec<&str>> = value
        .as_array()
        .and_then(|list| list.iter().map(|v| v.as_str()).collect());
    parse_reasons(values.ok_or_else(|| anyhow::anyhow!("reasons must be a list of strings"))?)
}

/// The `archive_marks_done` setting, on by default.
fn archive_marks_done(table: &toml::Table) -> anyhow::Result<bool> {
    match table.get("archive_marks_done") {
        None => Ok(true),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| anyhow::anyhow!("archive_marks_done must be true or false")),
    }
}

fn setup(ctx: SetupCtx<'_>) -> Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + '_>> {
    Box::pin(crate::commands::setup::github::setup_github(
        ctx.cfg,
        ctx.add_only,
    ))
}

fn parse_settings(table: &toml::Table) -> anyhow::Result<()> {
    if settings_str(table, "token").is_none() {
        anyhow::bail!("missing token");
    }
    if settings_str(table, "username").is_none() {
        anyhow::bail!("missing username");
    }
    reasons(table)?;
    archive_marks_done(table)?;
    Ok(())
}

fn show_config(table: &toml::Table, out: &mut dyn std::fmt::Write) -> std::fmt::Result {
    if let Some(token) = settings_str(table, "token") {
        writeln!(out, "    token:    {}", redact_token(token))?;
    }
    if let Some(username) = settings_str(table, "username") {
        writeln!(out, "    username: {username}")?;
    }
    if let Ok(reasons) = reasons(table) {
        writeln!(out, "    reasons:  {}", reasons.join(", "))?;
    }
    if let Ok(on) = archive_marks_done(table) {
        writeln!(out, "    archive_marks_done: {on}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(reasons: &str) -> anyhow::Result<()> {
        let toml = format!("token = \"t\"\nusername = \"u\"\n{reasons}");
        parse_settings(&toml::from_str(&toml).unwrap())
    }

    #[test]
    fn bad_settings_are_refused_when_the_config_loads() {
        check("").unwrap();
        check("reasons = []").unwrap();
        check("reasons = [\"assign\"]").unwrap();
        for bad in ["[\"asign\"]", "\"assign\"", "[\"assign\", 1]"] {
            check(&format!("reasons = {bad}")).unwrap_err();
        }
        check("archive_marks_done = false").unwrap();
        check("archive_marks_done = \"no\"").unwrap_err();
    }
}
