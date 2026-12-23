use void_core::config::{
    empty_settings, settings_set_string, settings_set_string_list, ConnectionConfig, VoidConfig,
};
use void_core::models::ConnectorType;

use super::auth::{begin_setup, finish_setup, prompt_connection_id};
use super::prompt::{prompt, prompt_default};
use crate::ui::{self, say};

pub(crate) fn setup_googlenews(cfg: &mut VoidConfig, add_only: bool) -> anyhow::Result<()> {
    ui::service(void_googlenews::CONNECTOR_ID, "📰  GOOGLE NEWS")?;
    say!();
    say!("Monitors Google News for articles matching your keywords.");
    say!("Matching articles appear in your inbox (read-only, no auth needed).");

    let gn_type = ConnectorType::from_static(void_googlenews::CONNECTOR_ID);
    let Some(slot) = begin_setup(cfg, gn_type, "Google News", add_only)? else {
        return Ok(());
    };

    say!();
    say!("Enter keywords to watch (comma-separated).");
    say!("Each keyword triggers its own Google News search; matching articles land in your inbox.");
    let kw_input = prompt("Keywords: ")?;
    let keywords: Vec<String> = kw_input
        .split(',')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    say!();
    say!("Recency window — only ingest articles published within this window.");
    say!("Examples: 24h, 7d. Leave empty for no limit.");
    let when = prompt_default("Recency", "7d")?.trim().to_lowercase();

    say!();
    say!("Edition — UI language (hl) and country (gl), e.g. fr/FR or en/US.");
    let language = prompt_default("Language", "fr")?.trim().to_lowercase();
    let country = prompt_default("Country", "FR")?.trim().to_uppercase();

    let connection_id = prompt_connection_id(cfg, &slot, "\nAccount name", "googlenews")?;

    let mut settings = empty_settings();
    settings_set_string_list(&mut settings, "keywords", &keywords);
    settings_set_string(&mut settings, "when", &when);
    settings_set_string(&mut settings, "language", &language);
    settings_set_string(&mut settings, "country", &country);

    let connection = ConnectionConfig {
        id: connection_id,
        connector_type: gn_type,
        ignore_conversations: vec![],
        settings,
    };

    finish_setup(cfg, slot, connection);
    say!("  ✓ Google News configured (no authentication needed).");
    Ok(())
}
