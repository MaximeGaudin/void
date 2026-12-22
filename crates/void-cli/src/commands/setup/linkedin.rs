use std::path::Path;

use void_core::config::{empty_settings, settings_set_string, ConnectionConfig, VoidConfig};
use void_core::models::ConnectorType;

use super::auth::{authenticate_connection, begin_setup, finish_setup, prompt_connection_id};
use super::prompt::{prompt, prompt_default, prompt_secret};

pub(crate) async fn setup_linkedin(
    cfg: &mut VoidConfig,
    _store_path: &Path,
    add_only: bool,
) -> anyhow::Result<()> {
    eprintln!("💼  LINKEDIN (via Unipile)");
    eprintln!();
    eprintln!("Syncs LinkedIn messages through the Unipile API.");
    eprintln!("You need a Unipile account with a connected LinkedIn profile.");
    eprintln!("Find your API key, DSN, and account ID in the Unipile dashboard:");
    eprintln!("  https://dashboard.unipile.com");
    eprintln!();

    let li_type = ConnectorType::from_static(void_linkedin::CONNECTOR_ID);
    let Some(slot) = begin_setup(cfg, li_type, "LinkedIn", add_only)? else {
        return Ok(());
    };

    eprintln!();
    let api_key = prompt_secret("Unipile API key: ")?;
    if api_key.trim().is_empty() {
        eprintln!("  Skipped (no API key provided).");
        return Ok(());
    }

    eprintln!();
    eprintln!("DSN is your Unipile API host (from the dashboard).");
    eprintln!("  Examples: api45.unipile.com:17560  or  https://api1.unipile.com:13111");
    let dsn = prompt_default("Unipile DSN", "api1.unipile.com:13111")?;

    eprintln!();
    eprintln!("Account ID is the Unipile id of your connected LinkedIn account.");
    let account_id = prompt("Unipile account ID: ")?;
    if account_id.trim().is_empty() {
        eprintln!("  Skipped (no account ID provided).");
        return Ok(());
    }

    let connection_id = prompt_connection_id(cfg, &slot, "\nConnection name", "linkedin")?;

    let mut settings = empty_settings();
    settings_set_string(&mut settings, "api_key", api_key.trim());
    settings_set_string(&mut settings, "dsn", dsn.trim());
    settings_set_string(&mut settings, "account_id", account_id.trim());

    let connection = ConnectionConfig {
        id: connection_id,
        connector_type: li_type,
        ignore_conversations: vec![],
        settings,
    };

    eprintln!();
    match authenticate_connection(&connection, _store_path).await {
        Ok(()) => eprintln!("  ✓ LinkedIn (Unipile) verified."),
        Err(e) => eprintln!("  ✗ Verification failed: {e}"),
    }

    finish_setup(cfg, slot, connection);
    Ok(())
}
