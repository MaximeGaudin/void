use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use void_core::config::{
    expand_tilde, settings_str, settings_string, settings_string_list, ConnectionConfig, SyncConfig,
};
use void_core::connector::Connector;

use super::{ConnectorPlugin, SetupCtx};

const DEFAULT_POLL_INTERVAL_SECS: u64 = 60;

inventory::submit! {
    ConnectorPlugin {
        id: void_calendar::CONNECTOR_ID,
        aliases: &["calendar", "cal", "ca"],
        menu_label: "Google Calendar",
        badge: "CA",
        default_poll_interval_secs: Some(DEFAULT_POLL_INTERVAL_SECS),
        session_files,
        build,
        setup,
        parse_settings,
        show_config,
        ..ConnectorPlugin::DEFAULTS
    }
}

fn session_files(store: &Path, connection_id: &str) -> Vec<PathBuf> {
    vec![void_calendar::connector::calendar_token_path(
        store,
        connection_id,
    )]
}

fn build(
    connection: &ConnectionConfig,
    store_path: &Path,
    sync: &SyncConfig,
) -> anyhow::Result<Arc<dyn Connector>> {
    Ok(Arc::new(build_calendar(connection, store_path, sync)?))
}

pub(crate) fn build_calendar(
    connection: &ConnectionConfig,
    store_path: &Path,
    sync: &SyncConfig,
) -> anyhow::Result<void_calendar::connector::CalendarConnector> {
    let credentials_file = settings_string(&connection.settings, "credentials_file");
    let calendar_ids = settings_string_list(&connection.settings, "calendar_ids");
    let cred_path = credentials_file.as_ref().map(|f| expand_tilde(f));
    let poll_secs =
        sync.poll_interval_secs(void_calendar::CONNECTOR_ID, DEFAULT_POLL_INTERVAL_SECS);
    Ok(void_calendar::connector::CalendarConnector::new(
        &connection.id,
        cred_path.as_deref().and_then(|p| p.to_str()),
        calendar_ids,
        store_path,
        poll_secs,
    )
    .with_push(push_config(&connection.settings)?))
}

/// Opt-in push notifications: `push_url` (public HTTPS URL Google calls)
/// and `push_listen` (local address the reverse proxy forwards to).
fn push_config(
    settings: &toml::Table,
) -> anyhow::Result<Option<void_calendar::connector::PushConfig>> {
    void_calendar::connector::PushConfig::from_settings(
        settings_str(settings, "push_url"),
        settings_str(settings, "push_listen"),
    )
}

fn parse_settings(settings: &toml::Table) -> anyhow::Result<()> {
    push_config(settings).map(|_| ())
}

fn setup(ctx: SetupCtx<'_>) -> Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + '_>> {
    Box::pin(crate::commands::setup::calendar::setup_calendar(
        ctx.cfg,
        ctx.store_path,
        ctx.add_only,
    ))
}

fn show_config(table: &toml::Table, out: &mut dyn std::fmt::Write) -> std::fmt::Result {
    let label = settings_str(table, "credentials_file").unwrap_or("(built-in)");
    writeln!(out, "    credentials:  {label}")?;
    let calendar_ids = settings_string_list(table, "calendar_ids");
    writeln!(out, "    calendar_ids: {calendar_ids:?}")?;
    if let Some(url) = settings_str(table, "push_url") {
        let listen = settings_str(table, "push_listen").unwrap_or("(unset)");
        writeln!(out, "    push:         {url} -> {listen}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(pairs: &[(&str, &str)]) -> toml::Table {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), toml::Value::String(v.to_string())))
            .collect()
    }

    // CAL-09: push is opt-in and its settings are checked up front.
    #[test]
    fn push_settings_are_optional_and_validated() {
        assert!(push_config(&table(&[])).unwrap().is_none());
        let push = push_config(&table(&[
            ("push_url", "https://void.example.com/calendar"),
            ("push_listen", "127.0.0.1:8787"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(push.listen.port(), 8787);
        // push_listen alone is push off, so the two can be set one at a time.
        assert!(push_config(&table(&[("push_listen", "127.0.0.1:8787")]))
            .unwrap()
            .is_none());
        for bad in [
            table(&[("push_url", "https://void.example.com/calendar")]),
            table(&[("push_listen", "localhost")]),
            table(&[
                ("push_url", "http://void.example.com/calendar"),
                ("push_listen", "127.0.0.1:8787"),
            ]),
            table(&[
                ("push_url", "https://void.example.com/calendar"),
                ("push_listen", "localhost"),
            ]),
        ] {
            assert!(parse_settings(&bad).is_err(), "{bad:?}");
        }
    }
}
