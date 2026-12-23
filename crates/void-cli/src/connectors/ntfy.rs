use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use void_core::config::{
    redact_token, settings_str, settings_string, ConnectionConfig, SyncConfig,
};
use void_core::connector::Connector;
use void_ntfy::{NtfyConnector, Priority, DEFAULT_SERVER};

use super::{ConnectorPlugin, SetupCtx};
use crate::ui::say;

inventory::submit! {
    ConnectorPlugin {
        id: void_ntfy::CONNECTOR_ID,
        aliases: &["ntfy", "nt"],
        menu_label: "ntfy",
        badge: "NT",
        reauth_prompt: Some(reauth_prompt),
        build: |connection, _: &Path, _: &SyncConfig| {
            Ok(Arc::new(build_ntfy(connection)?) as Arc<dyn Connector>)
        },
        setup,
        parse_settings: |table| from_settings("", table).map(drop),
        show_config,
        ..ConnectorPlugin::DEFAULTS
    }
}

pub(crate) fn build_ntfy(connection: &ConnectionConfig) -> anyhow::Result<NtfyConnector> {
    from_settings(&connection.id, &connection.settings)
        .map_err(|e| anyhow::anyhow!("ntfy connection '{}': {e}", connection.id))
}

/// A setting of the wrong type is an error rather than its default: with a
/// mistyped `server`, the topic and the token would go to ntfy.sh.
fn from_settings(connection_id: &str, table: &toml::Table) -> anyhow::Result<NtfyConnector> {
    let text = |key: &str| match table.get(key) {
        None => Ok(None),
        Some(v) => v
            .as_str()
            .map(Some)
            .ok_or_else(|| anyhow::anyhow!("{key} must be a string")),
    };
    let allow_http = match table.get("allow_http") {
        None => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| anyhow::anyhow!("allow_http must be true or false"))?,
    };
    NtfyConnector::new(
        connection_id,
        text("server")?.unwrap_or(DEFAULT_SERVER),
        allow_http,
        text("topic")?.ok_or_else(|| anyhow::anyhow!("missing topic"))?,
        text("token")?,
        text("default_priority")?.map_or(Ok(Priority::Default), Priority::parse)?,
    )
}

fn setup(ctx: SetupCtx<'_>) -> Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + '_>> {
    Box::pin(crate::commands::setup::ntfy::setup_ntfy(
        ctx.cfg,
        ctx.add_only,
    ))
}

fn reauth_prompt(connection: &mut ConnectionConfig) -> anyhow::Result<()> {
    use crate::commands::setup::prompt::prompt_secret_keep;

    say!("  Create an access token in the ntfy web app (Account), or with `ntfy token add`.");
    let current = settings_string(&connection.settings, "token").unwrap_or_default();
    let token = prompt_secret_keep("ntfy access token", &current)?;
    if !token.trim().is_empty() {
        void_core::config::settings_set_string(&mut connection.settings, "token", token.trim());
    }
    Ok(())
}

fn show_config(table: &toml::Table, out: &mut dyn std::fmt::Write) -> std::fmt::Result {
    let server = settings_str(table, "server").unwrap_or(DEFAULT_SERVER);
    // An address that is refused may hold a password or a topic.
    let shown = void_ntfy::validate_server(server, true).map_or("(invalid)", |_| server);
    writeln!(out, "    server:   {shown}")?;
    if let Some(topic) = settings_str(table, "topic") {
        writeln!(out, "    topic:    {}", redact_token(topic))?;
    }
    if let Some(token) = settings_str(table, "token") {
        writeln!(out, "    token:    {}", redact_token(token))?;
    }
    if let Some(priority) = settings_str(table, "default_priority") {
        writeln!(out, "    default priority: {priority}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(toml: &str) -> toml::Table {
        toml.parse().unwrap()
    }

    #[test]
    fn settings_are_checked() {
        let error = |toml: &str| {
            from_settings("a", &table(toml))
                .err()
                .map(|e| e.to_string())
        };
        assert_eq!(error("topic = \"t\""), None);
        assert_eq!(
            error("topic = \"t\"\nserver = \"http://10.0.0.2\"\nallow_http = true"),
            None
        );
        for (toml, expected) in [
            ("", "missing topic"),
            ("topic = \"a b\"", "invalid ntfy topic"),
            ("topic = \"t\"\nserver = 1", "server must be a string"),
            ("topic = \"t\"\nserver = \"http://10.0.0.2\"", "https"),
            ("topic = \"t\"\nallow_http = \"yes\"", "allow_http must be"),
            ("topic = \"t\"\ndefault_priority = 5", "must be a string"),
            ("topic = \"t\"\ndefault_priority = \"loud\"", "min, low"),
        ] {
            let err = error(toml).unwrap_or_default();
            assert!(err.contains(expected), "{toml}: {err}");
        }
    }

    #[test]
    fn shown_configuration_hides_topic_and_token() {
        let mut out = String::new();
        let settings =
            table("topic = \"alerts-0123456789abcdef\"\ntoken = \"tk_0123456789abcdef\"");
        show_config(&settings, &mut out).unwrap();
        assert!(out.contains("https://ntfy.sh"), "{out}");
        assert!(!out.contains("0123456789"), "{out}");
    }
}
