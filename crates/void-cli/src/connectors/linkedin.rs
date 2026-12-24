use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use void_core::config::{
    redact_token, settings_set_string, settings_str, settings_string, ConnectionConfig, SyncConfig,
    VoidConfig,
};
use void_core::connector::Connector;
use void_core::db::Database;
use void_linkedin::connector::native::NativeLinkedInConnector;

use super::{ConnectorPlugin, ReauthFuture, ReplyIdStyle, SetupCtx};

/// `mode = "browser"`: the connector without Unipile.
const MODE: &str = "mode";
const BROWSER_MODE: &str = "browser";

const DEFAULT_POLL_INTERVAL_SECS: u64 = 30 * 60;

inventory::submit! {
    ConnectorPlugin {
        id: void_linkedin::CONNECTOR_ID,
        aliases: &["linkedin", "li"],
        menu_label: "LinkedIn",
        badge: "LI",
        scheduling: super::Scheduling::Void,
        files: Some(super::FileLimits::one_per_message(Some(
            void_linkedin::voyager::MAX_UPLOAD_BYTES as u64,
        ))),
        default_poll_interval_secs: Some(DEFAULT_POLL_INTERVAL_SECS),
        reply_id_style: ReplyIdStyle::ConvMsg,
        supports_reactions: true,
        supports_read: true,
        writes_from_store: true,
        reauth: Some(reauth),
        session_files,
        build,
        setup,
        parse_settings,
        show_config,
        message_changes: Err("LinkedIn gives void no safe way to do it: use its website or app"),
        ..ConnectorPlugin::DEFAULTS
    }
}

pub(crate) fn is_browser_mode(settings: &toml::Table) -> bool {
    settings_str(settings, MODE) == Some(BROWSER_MODE)
}

pub(crate) fn set_browser_mode(settings: &mut toml::Table) {
    settings_set_string(settings, MODE, BROWSER_MODE);
}

/// Where the browser session of a connection is kept.
pub(crate) fn cookies_file(store_path: &Path, connection_id: &str) -> PathBuf {
    store_path.join(format!("linkedin-{connection_id}.cookies"))
}

fn session_files(store_path: &Path, connection_id: &str) -> Vec<PathBuf> {
    let cookies = cookies_file(store_path, connection_id);
    let mut files = void_linkedin::voyager::sidecar_files(&cookies);
    files.insert(0, cookies);
    files
}

/// Ask for new cookies. A Unipile connection has none: `Ok(false)`.
fn reauth<'a>(connection: &'a ConnectionConfig, store_path: &'a Path) -> ReauthFuture<'a> {
    Box::pin(async move {
        if !is_browser_mode(&connection.settings) {
            return Ok(false);
        }
        let file = cookies_file(store_path, &connection.id);
        crate::commands::setup::linkedin::ask_browser_session(&file).await?;
        Ok(true)
    })
}

fn build(
    connection: &ConnectionConfig,
    store_path: &Path,
    sync: &SyncConfig,
) -> anyhow::Result<Arc<dyn Connector>> {
    if is_browser_mode(&connection.settings) {
        return Ok(Arc::new(build_native(connection, store_path, sync)));
    }
    Ok(Arc::new(build_linkedin(connection, sync)?))
}

/// Say on stderr that an inbox may lack LinkedIn messages because LinkedIn
/// changed its API. The sync writes it in the database, so a client of a
/// remote store sees it too. Slight changes are only shown by `void doctor`.
pub(crate) fn warn_api_changes(cfg: &VoidConfig, db: &Database) {
    for connection in &cfg.connections {
        if connection.connector_type.as_str() != void_linkedin::CONNECTOR_ID {
            continue;
        }
        let key = void_linkedin::connector::native::API_WARNING_KEY;
        if let Ok(Some(warning)) = db.get_sync_state(&connection.id, key) {
            if !warning.is_empty() {
                eprintln!("⚠ {}: {warning}", connection.id);
            }
        }
    }
}

/// The connector of a connection in browser mode.
pub(crate) fn build_native(
    connection: &ConnectionConfig,
    store_path: &Path,
    sync: &SyncConfig,
) -> NativeLinkedInConnector {
    NativeLinkedInConnector::new(
        &connection.id,
        &cookies_file(store_path, &connection.id),
        sync.poll_interval_secs(void_linkedin::CONNECTOR_ID, DEFAULT_POLL_INTERVAL_SECS),
        sync.linkedin_backfill_days(),
    )
}

/// The concrete Unipile connector (for `void download`).
pub(crate) fn build_linkedin(
    connection: &ConnectionConfig,
    sync: &SyncConfig,
) -> anyhow::Result<void_linkedin::connector::LinkedInConnector> {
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
    match settings_str(table, MODE) {
        Some(BROWSER_MODE) => return Ok(()),
        Some(_) => anyhow::bail!("unknown mode, expected \"{BROWSER_MODE}\" or none for Unipile"),
        None => {}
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
    if is_browser_mode(table) {
        writeln!(out, "    mode:       browser session (beta)")?;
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
    fn browser_mode_replaces_the_unipile_settings() {
        let table = |s: &str| s.parse::<toml::Table>().unwrap();
        assert!(parse_settings(&table("mode = \"browser\"")).is_ok());
        assert!(parse_settings(&table("mode = \"other\"")).is_err());
        assert!(parse_settings(&table("api_key = \"k\"")).is_err());
    }

    /// Renaming pairs the files of both ids by position.
    #[test]
    fn session_files_follow_the_connection_id() {
        let (a, b) = (
            session_files(Path::new("/s"), "a"),
            session_files(Path::new("/s"), "b"),
        );
        assert_eq!(a[0], Path::new("/s/linkedin-a.cookies"));
        assert_eq!(a.len(), b.len());
        for (a, b) in a.iter().zip(&b) {
            let renamed = a.to_str().unwrap().replace("linkedin-a.", "linkedin-b.");
            assert_eq!(renamed, b.to_str().unwrap());
        }
    }
}
