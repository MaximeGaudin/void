use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use void_core::config::{
    expand_tilde, settings_i64, settings_str, settings_string, ConnectionConfig, SyncConfig,
};
use void_core::connector::Connector;

use super::{ConnectorPlugin, SetupCtx};

const DEFAULT_POLL_INTERVAL_SECS: u64 = 30;

inventory::submit! {
    ConnectorPlugin {
        id: void_gmail::CONNECTOR_ID,
        aliases: &["gmail", "gm", "email"],
        menu_label: "Gmail",
        badge: "GM",
        scheduling: super::Scheduling::Void,
        files: Some(super::FileLimits {
            per_message: usize::MAX,
            max_bytes: Some(void_gmail::connector::MAX_ATTACHMENTS_BYTES),
            total: true,
        }),
        default_poll_interval_secs: Some(DEFAULT_POLL_INTERVAL_SECS),
        supports_read: true,
        supports_unread: true,
        session_files,
        build,
        setup,
        parse_settings,
        show_config,
        message_changes: Err("a sent email cannot be changed or taken back"),
        ..ConnectorPlugin::DEFAULTS
    }
}

fn session_files(store: &Path, connection_id: &str) -> Vec<PathBuf> {
    vec![store.join(format!("{connection_id}-token.json"))]
}

fn build(
    connection: &ConnectionConfig,
    store_path: &Path,
    sync: &SyncConfig,
) -> anyhow::Result<Arc<dyn Connector>> {
    Ok(Arc::new(build_gmail(connection, store_path, sync)?))
}

pub(crate) fn build_gmail(
    connection: &ConnectionConfig,
    store_path: &Path,
    sync: &SyncConfig,
) -> anyhow::Result<void_gmail::connector::GmailConnector> {
    let credentials_file = settings_string(&connection.settings, "credentials_file");
    let cred_path = credentials_file.as_ref().map(|f| expand_tilde(f));
    let poll_secs = sync.poll_interval_secs(void_gmail::CONNECTOR_ID, DEFAULT_POLL_INTERVAL_SECS);
    let push = push_settings(&connection.settings)?;
    Ok(void_gmail::connector::GmailConnector::new(
        &connection.id,
        cred_path.as_deref().and_then(|p| p.to_str()),
        store_path,
        poll_secs,
    )
    .with_push(push))
}

/// The opt-in IMAP IDLE push trigger: `push = "imap_idle"`, with the API
/// poll slowed to `push_poll_interval_secs` (default 300) while connected.
fn push_settings(
    settings: &toml::Table,
) -> anyhow::Result<Option<void_gmail::connector::PushSettings>> {
    let fallback =
        settings_i64(settings, "push_poll_interval_secs").and_then(|secs| u64::try_from(secs).ok());
    void_gmail::connector::PushSettings::from_setting(settings_str(settings, "push"), fallback)
        .map_err(anyhow::Error::msg)
}

/// Settings the connector would refuse at build time (an unknown `push`
/// mode), checked up front by `void config`, `void doctor` and the daemon.
fn parse_settings(settings: &toml::Table) -> anyhow::Result<()> {
    push_settings(settings).map(|_| ())
}

fn setup(ctx: SetupCtx<'_>) -> Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + '_>> {
    Box::pin(crate::commands::setup::gmail::setup_gmail(
        ctx.cfg,
        ctx.store_path,
        ctx.add_only,
    ))
}

fn show_config(table: &toml::Table, out: &mut dyn std::fmt::Write) -> std::fmt::Result {
    let label = settings_str(table, "credentials_file").unwrap_or("(built-in)");
    writeln!(out, "    credentials: {label}")?;
    if let Some(push) = settings_str(table, "push") {
        writeln!(out, "    push: {push}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(extra: &str) -> ConnectionConfig {
        toml::from_str(&format!("id = \"g\"\ntype = \"gmail\"\n{extra}")).unwrap()
    }

    #[test]
    fn push_is_off_by_default_and_opt_in() {
        assert!(push_settings(&connection("").settings).unwrap().is_none());
        let push = push_settings(&connection("push = \"imap_idle\"").settings)
            .unwrap()
            .expect("push enabled");
        assert_eq!(
            push.fallback_poll.as_secs(),
            void_gmail::connector::DEFAULT_PUSH_POLL_SECS
        );
        let push = push_settings(
            &connection("push = \"imap_idle\"\npush_poll_interval_secs = 900").settings,
        )
        .unwrap()
        .unwrap();
        assert_eq!(push.fallback_poll.as_secs(), 900);
        let err = push_settings(&connection("push = \"webhook\"").settings).unwrap_err();
        assert!(err.to_string().contains("imap_idle"), "{err}");
    }
}
