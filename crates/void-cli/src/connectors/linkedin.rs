use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use void_core::config::{
    expand_tilde, redact_token, settings_str, settings_string, ConnectionConfig, SyncConfig,
    VoidConfig,
};
use void_core::connector::Connector;

use super::{ConnectorPlugin, ReplyIdStyle, SetupCtx};

/// Setting that selects the read-only connector without Unipile.
const COOKIES_FILE: &str = "cookies_file";

const DEFAULT_POLL_INTERVAL_SECS: u64 = 30 * 60;

inventory::submit! {
    ConnectorPlugin {
        id: void_linkedin::CONNECTOR_ID,
        aliases: &["linkedin", "li"],
        menu_label: "LinkedIn",
        badge: "LI",
        default_poll_interval_secs: Some(DEFAULT_POLL_INTERVAL_SECS),
        reply_id_style: ReplyIdStyle::ConvMsg,
        build,
        setup,
        parse_settings,
        show_config,
        ..ConnectorPlugin::DEFAULTS
    }
}

fn build(
    connection: &ConnectionConfig,
    _store_path: &Path,
    sync: &SyncConfig,
) -> anyhow::Result<Arc<dyn Connector>> {
    if let Some(file) = settings_str(&connection.settings, COOKIES_FILE) {
        return Ok(Arc::new(
            void_linkedin::connector::native::NativeLinkedInConnector::new(
                &connection.id,
                &expand_tilde(file),
                sync.poll_interval_secs(void_linkedin::CONNECTOR_ID, DEFAULT_POLL_INTERVAL_SECS),
                sync.linkedin_backfill_days(),
            ),
        ));
    }
    Ok(Arc::new(build_linkedin(connection, sync)?))
}

/// Say on stderr that an inbox may lack LinkedIn messages because LinkedIn
/// changed its API. Slight changes are only shown by `void doctor`.
pub(crate) fn warn_api_changes(cfg: &VoidConfig) {
    for connection in &cfg.connections {
        if connection.connector_type.as_str() != void_linkedin::CONNECTOR_ID {
            continue;
        }
        let Some(file) = settings_str(&connection.settings, COOKIES_FILE) else {
            continue;
        };
        let report = void_linkedin::voyager::ApiReport::load(&expand_tilde(file));
        if let Some(warning) = report.warning().filter(|_| report.is_breaking()) {
            eprintln!("⚠ {}: {warning}", connection.id);
        }
    }
}

/// The concrete LinkedIn connector (for `void download`).
pub(crate) fn build_linkedin(
    connection: &ConnectionConfig,
    sync: &SyncConfig,
) -> anyhow::Result<void_linkedin::connector::LinkedInConnector> {
    if settings_str(&connection.settings, COOKIES_FILE).is_some() {
        anyhow::bail!(
            "LinkedIn connection '{}' is read-only (cookies_file) and cannot download attachments yet",
            connection.id
        );
    }
    let api_key = settings_string(&connection.settings, "api_key").ok_or_else(|| {
        anyhow::anyhow!(
            "missing api_key for LinkedIn connection '{}'",
            connection.id
        )
    })?;
    let dsn = settings_string(&connection.settings, "dsn").ok_or_else(|| {
        anyhow::anyhow!("missing dsn for LinkedIn connection '{}'", connection.id)
    })?;
    let account_id = settings_string(&connection.settings, "account_id").ok_or_else(|| {
        anyhow::anyhow!(
            "missing account_id for LinkedIn connection '{}'",
            connection.id
        )
    })?;
    Ok(void_linkedin::connector::LinkedInConnector::new(
        &connection.id,
        &api_key,
        &dsn,
        &account_id,
        sync.poll_interval_secs(void_linkedin::CONNECTOR_ID, DEFAULT_POLL_INTERVAL_SECS),
        sync.linkedin_backfill_days(),
    )
    .with_full_comment_walk_hours(sync.linkedin_full_comment_walk_hours()))
}

fn setup(ctx: SetupCtx<'_>) -> Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + '_>> {
    Box::pin(crate::commands::setup::linkedin::setup_linkedin(
        ctx.cfg,
        ctx.store_path,
        ctx.add_only,
    ))
}

fn parse_settings(table: &toml::Table) -> anyhow::Result<()> {
    if let Some(file) = settings_str(table, COOKIES_FILE) {
        if file.trim().is_empty() {
            anyhow::bail!("cookies_file is empty");
        }
        return Ok(());
    }
    if settings_str(table, "api_key").is_none() {
        anyhow::bail!("missing api_key");
    }
    if settings_str(table, "dsn").is_none() {
        anyhow::bail!("missing dsn");
    }
    if settings_str(table, "account_id").is_none() {
        anyhow::bail!("missing account_id");
    }
    Ok(())
}

fn show_config(table: &toml::Table, out: &mut dyn std::fmt::Write) -> std::fmt::Result {
    if let Some(file) = settings_str(table, COOKIES_FILE) {
        writeln!(out, "    cookies_file: {file} (beta, read-only)")?;
    }
    if let Some(key) = settings_str(table, "api_key") {
        writeln!(out, "    api_key:    {}", redact_token(key))?;
    }
    if let Some(dsn) = settings_str(table, "dsn") {
        writeln!(out, "    dsn:        {dsn}")?;
    }
    if let Some(id) = settings_str(table, "account_id") {
        writeln!(out, "    account_id: {id}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cookies_file_replaces_the_unipile_settings() {
        let table = |s: &str| s.parse::<toml::Table>().unwrap();
        assert!(parse_settings(&table("cookies_file = \"~/li.txt\"")).is_ok());
        assert!(parse_settings(&table("cookies_file = \"\"")).is_err());
        assert!(parse_settings(&table("api_key = \"k\"")).is_err());
    }
}
