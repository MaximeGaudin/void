use void_core::config::{
    empty_settings, settings_set_string_list, settings_set_u32, ConnectionConfig, VoidConfig,
};
use void_core::models::ConnectorType;

use super::auth::{begin_setup, finish_setup, prompt_connection_id};
use super::prompt::{prompt, prompt_default};
use crate::ui::{self, say};

pub(crate) fn setup_hackernews(cfg: &mut VoidConfig, add_only: bool) -> anyhow::Result<()> {
    ui::service(void_hackernews::CONNECTOR_ID, "📰  HACKER NEWS")?;
    say!();
    say!("Monitors Hacker News for stories matching your keywords.");
    say!("Matching stories appear in your inbox (read-only, no auth needed).");

    let hn_type = ConnectorType::from_static(void_hackernews::CONNECTOR_ID);
    let Some(slot) = begin_setup(cfg, hn_type, "Hacker News", add_only)? else {
        return Ok(());
    };

    say!();
    say!("Enter keywords to watch (comma-separated).");
    say!("Stories whose title contains any of these keywords will land in your inbox.");
    say!("Leave empty to get all stories above the minimum score.");
    let kw_input = prompt("Keywords: ")?;
    let keywords: Vec<String> = kw_input
        .split(',')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    say!();
    say!("Minimum score for a story to appear in your inbox.");
    let min_score_input = prompt_default("Minimum score", "100")?;
    let min_score: u32 = min_score_input.parse().unwrap_or(100);

    let connection_id = prompt_connection_id(cfg, &slot, "\nAccount name", "hackernews")?;

    let mut settings = empty_settings();
    settings_set_string_list(&mut settings, "keywords", &keywords);
    settings_set_u32(&mut settings, "min_score", min_score);

    let connection = ConnectionConfig {
        id: connection_id,
        connector_type: hn_type,
        ignore_conversations: vec![],
        settings,
    };

    finish_setup(cfg, slot, connection);
    say!("  ✓ Hacker News configured (no authentication needed).");
    Ok(())
}
