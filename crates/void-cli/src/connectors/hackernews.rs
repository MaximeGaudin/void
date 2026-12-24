use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use void_core::config::{settings_string_list, settings_u32, ConnectionConfig, SyncConfig};
use void_core::connector::Connector;

use super::{ConnectorPlugin, SetupCtx};

const DEFAULT_POLL_INTERVAL_SECS: u64 = 3600;

inventory::submit! {
    ConnectorPlugin {
        id: void_hackernews::CONNECTOR_ID,
        aliases: &["hackernews", "hn"],
        menu_label: "Hacker News",
        badge: "HN",
        default_poll_interval_secs: Some(DEFAULT_POLL_INTERVAL_SECS),
        build,
        setup,
        show_config,
        ..ConnectorPlugin::DEFAULTS
    }
}

/// Score a story needs while `min_score` is not set. (`void setup` suggests
/// 100 and writes what it is given.)
pub(crate) const DEFAULT_MIN_SCORE: u32 = 0;

fn build(
    connection: &ConnectionConfig,
    _store_path: &Path,
    sync: &SyncConfig,
) -> anyhow::Result<Arc<dyn Connector>> {
    let keywords = settings_string_list(&connection.settings, "keywords");
    let min_score = settings_u32(&connection.settings, "min_score").unwrap_or(DEFAULT_MIN_SCORE);
    let poll_secs =
        sync.poll_interval_secs(void_hackernews::CONNECTOR_ID, DEFAULT_POLL_INTERVAL_SECS);
    Ok(Arc::new(
        void_hackernews::connector::HackerNewsConnector::new(
            &connection.id,
            keywords,
            min_score,
            poll_secs,
        ),
    ))
}

fn setup(ctx: SetupCtx<'_>) -> Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + '_>> {
    Box::pin(async move {
        crate::commands::setup::hackernews::setup_hackernews(ctx.cfg, ctx.add_only)?;
        Ok(())
    })
}

fn show_config(table: &toml::Table, out: &mut dyn std::fmt::Write) -> std::fmt::Result {
    let keywords = settings_string_list(table, "keywords");
    if keywords.is_empty() {
        writeln!(out, "    keywords:  (none — all stories)")?;
    } else {
        writeln!(out, "    keywords:  {}", keywords.join(", "))?;
    }
    let min_score = settings_u32(table, "min_score").unwrap_or(DEFAULT_MIN_SCORE);
    writeln!(out, "    min_score: {min_score}")?;
    Ok(())
}
