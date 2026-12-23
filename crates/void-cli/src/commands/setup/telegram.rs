use std::path::Path;

use void_core::config::{empty_settings, ConnectionConfig, VoidConfig};
use void_core::models::ConnectorType;

use super::auth::{authenticate_connection, begin_setup, finish_setup, prompt_connection_id};
use super::prompt::confirm_default_yes;

pub(crate) async fn setup_telegram(
    cfg: &mut VoidConfig,
    store_path: &Path,
    add_only: bool,
) -> anyhow::Result<()> {
    eprintln!("✈️  TELEGRAM");
    eprintln!();
    eprintln!("Connects Telegram via QR code (like WhatsApp).");
    eprintln!("No credentials or API keys needed.");

    let tg_type = ConnectorType::from_static(void_telegram::CONNECTOR_ID);
    let Some(slot) = begin_setup(cfg, tg_type, "Telegram", add_only)? else {
        return Ok(());
    };

    let connection_id = prompt_connection_id(cfg, &slot, "\nAccount name", "telegram")?;

    let connection = ConnectionConfig {
        id: connection_id.clone(),
        connector_type: tg_type,
        ignore_conversations: vec![],
        settings: empty_settings(),
    };

    eprintln!();
    eprintln!("Telegram authentication requires scanning a QR code.");
    eprintln!("When you proceed, a QR code will appear in this terminal.");
    eprintln!("Open Telegram on your phone > Settings > Devices > Link Desktop Device,");
    eprintln!("then scan the code.");
    eprintln!();

    if confirm_default_yes("Pair now?")? {
        match authenticate_connection(&connection, store_path).await {
            Ok(()) => eprintln!("  ✓ Telegram paired successfully."),
            Err(e) => {
                eprintln!("  ✗ Pairing failed: {e}");
                eprintln!("    You can retry later with: void setup");
            }
        }
    } else {
        eprintln!("  You can pair later with: void setup");
    }

    finish_setup(cfg, slot, connection);
    Ok(())
}
