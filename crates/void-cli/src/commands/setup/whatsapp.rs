use std::path::Path;

use void_core::config::{empty_settings, ConnectionConfig, VoidConfig};
use void_core::models::ConnectorType;

use super::auth::{authenticate_connection, begin_setup, finish_setup, prompt_connection_id};
use super::prompt::confirm_default_yes;
use crate::ui::{self, say};

pub(crate) async fn setup_whatsapp(
    cfg: &mut VoidConfig,
    store_path: &Path,
    add_only: bool,
) -> anyhow::Result<()> {
    ui::service(void_whatsapp::CONNECTOR_ID, "📱  WHATSAPP")?;
    say!();
    say!("Connects WhatsApp via QR code (like WhatsApp Web).");
    say!("No credentials or API keys needed.");

    let wa_type = ConnectorType::from_static(void_whatsapp::CONNECTOR_ID);
    let Some(slot) = begin_setup(cfg, wa_type, "WhatsApp", add_only)? else {
        return Ok(());
    };

    let connection_id = prompt_connection_id(cfg, &slot, "\nAccount name", "whatsapp")?;

    let connection = ConnectionConfig {
        id: connection_id.clone(),
        connector_type: wa_type,
        ignore_conversations: vec![],
        settings: empty_settings(),
    };

    say!();
    say!("WhatsApp authentication requires scanning a QR code.");
    say!("When you proceed, a QR code will appear in this terminal.");
    say!("Open WhatsApp on your phone > Settings > Linked Devices > Link a Device,");
    say!("then scan the code.");
    say!();

    if confirm_default_yes("Pair now?")? {
        match authenticate_connection(&connection, store_path).await {
            Ok(()) => say!("  ✓ WhatsApp paired successfully."),
            Err(e) => {
                say!("  ✗ Pairing failed: {e}");
                say!("    You can retry later with: void setup");
            }
        }
    } else {
        say!("  You can pair later with: void setup");
    }

    finish_setup(cfg, slot, connection);
    Ok(())
}
