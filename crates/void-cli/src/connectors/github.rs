use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use void_core::config::{
    redact_token, settings_str, settings_string, ConnectionConfig, SyncConfig,
};
use void_core::connector::Connector;

use super::{ConnectorPlugin, SetupCtx};
use crate::ui::say;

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
    Ok(Arc::new(void_github::connector::GitHubConnector::new(
        &connection.id,
        token,
        username,
        poll_secs,
    )))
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
    Ok(())
}

fn show_config(table: &toml::Table, out: &mut dyn std::fmt::Write) -> std::fmt::Result {
    if let Some(token) = settings_str(table, "token") {
        writeln!(out, "    token:    {}", redact_token(token))?;
    }
    if let Some(username) = settings_str(table, "username") {
        writeln!(out, "    username: {username}")?;
    }
    Ok(())
}
