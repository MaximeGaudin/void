use void_core::config::{
    empty_settings, settings_set_string, settings_set_u32, ConnectionConfig, VoidConfig,
};
use void_core::models::ConnectorType;

use super::auth::{begin_setup, finish_setup, prompt_connection_id};
use super::prompt::{confirm_default_yes, prompt_default, prompt_secret};
use crate::ui::{self, say};
use void_circleback::DEFAULT_BACKFILL_DAYS;

pub(crate) async fn setup_circleback(cfg: &mut VoidConfig, add_only: bool) -> anyhow::Result<()> {
    ui::service(void_circleback::CONNECTOR_ID, "🎙️  CIRCLEBACK")?;
    say!();
    say!("Syncs your Circleback meetings (read-only):");
    say!("  • AI notes and action items of every meeting");
    say!("  • The transcript, one message per speaker turn");
    say!();
    say!("Create an API key at https://circleback.ai → Settings → API (keys start with `cb_`).");

    let cb_type = ConnectorType::from_static(void_circleback::CONNECTOR_ID);
    let Some(slot) = begin_setup(cfg, cb_type, "Circleback", add_only)? else {
        return Ok(());
    };

    say!();
    let api_key = prompt_secret("Circleback API key: ")?;
    let api_key = api_key.trim().to_string();
    if api_key.is_empty() {
        say!("  Skipped (no API key provided).");
        return Ok(());
    }

    let client = void_circleback::api::CirclebackClient::new(api_key.clone());
    let page = ui::busy(
        "Checking the key with Circleback…",
        client.list_meetings(None),
    )
    .await?;
    say!(
        "  ✓ Key valid ({} meetings on the first page)",
        page.meetings.len()
    );

    say!();
    say!("How far back to import on the first sync (0 = everything).");
    let backfill_days: u32 = prompt_default("Backfill days", &DEFAULT_BACKFILL_DAYS.to_string())?
        .trim()
        .parse()
        .unwrap_or(DEFAULT_BACKFILL_DAYS);
    let include_transcript =
        confirm_default_yes("Import full transcripts (one message per speaker turn)?")?;

    let connection_id = prompt_connection_id(cfg, &slot, "\nAccount name", "circleback")?;

    let mut settings = empty_settings();
    settings_set_string(&mut settings, "api_key", &api_key);
    settings_set_u32(&mut settings, "backfill_days", backfill_days);
    settings.insert(
        "include_transcript".to_string(),
        toml::Value::Boolean(include_transcript),
    );

    let connection = ConnectionConfig {
        id: connection_id,
        connector_type: cb_type,
        ignore_conversations: vec![],
        settings,
    };

    finish_setup(cfg, slot, connection);
    say!("  ✓ Circleback configured.");
    Ok(())
}
