use std::path::Path;

use void_core::config::{
    self, empty_settings, settings_set_opt_string, settings_set_string, ConnectionConfig,
    VoidConfig,
};
use void_core::models::ConnectorType;

use super::auth::{authenticate_connection, begin_setup, finish_setup, prompt_connection_id};
use super::prompt::{confirm, confirm_default_yes, prompt};
use crate::ui::{self, say};

pub(crate) async fn setup_gmail(
    cfg: &mut VoidConfig,
    store_path: &Path,
    add_only: bool,
) -> anyhow::Result<()> {
    ui::service(void_gmail::CONNECTOR_ID, "📧  GMAIL")?;
    say!();
    say!("Connects your Gmail inbox. Void syncs your recent emails and");
    say!("lets you search, read, reply, and archive from the CLI.");

    let gmail_type = ConnectorType::from_static(void_gmail::CONNECTOR_ID);
    let Some(slot) = begin_setup(cfg, gmail_type, "Gmail", add_only)? else {
        return Ok(());
    };

    say!();
    say!("Void includes built-in Google OAuth credentials.");
    say!("You can use your own credentials file, or use the built-in ones.");
    say!();

    let custom_creds = if confirm_default_yes("Use built-in credentials? (recommended)")? {
        None
    } else {
        let path = prompt("Path to Google Cloud credentials JSON: ")?;
        if path.is_empty() {
            say!("  Skipped (no path provided).");
            return Ok(());
        }
        let expanded = config::expand_tilde(&path);
        if !expanded.exists() {
            say!("  Warning: file not found at {}", expanded.display());
            if !confirm("  Continue anyway?")? {
                return Ok(());
            }
        }
        Some(path)
    };

    let connection_id = prompt_connection_id(cfg, &slot, "Connection name", "gmail")?;

    let mut settings = empty_settings();
    settings_set_opt_string(&mut settings, "credentials_file", custom_creds);
    if ask_push()? {
        settings_set_string(&mut settings, "push", void_gmail::connector::PUSH_IMAP_IDLE);
    }

    let connection = ConnectionConfig {
        id: connection_id.clone(),
        connector_type: gmail_type,
        ignore_conversations: vec![],
        settings,
    };

    if confirm_default_yes("Authenticate now? (opens browser for Google sign-in)")? {
        match authenticate_connection(&connection, store_path).await {
            Ok(()) => say!("  ✓ Gmail authenticated successfully."),
            Err(e) => {
                say!("  ✗ Authentication failed: {e}");
                say!("    You can retry later with: void setup");
            }
        }
    } else {
        say!("  You can authenticate later with: void setup");
    }

    finish_setup(cfg, slot, connection);
    Ok(())
}

/// Offer the opt-in IMAP IDLE push. Off by default: it needs Google's
/// broadest Gmail permission, which only this choice requests.
fn ask_push() -> anyhow::Result<bool> {
    say!();
    say!("Optional: instant new mail (IMAP IDLE push).");
    say!("Void normally checks Gmail every 30 s. With push, the sync daemon keeps");
    say!("an IMAP connection to Gmail open and syncs as soon as mail arrives.");
    say!("It needs the extra Google permission \"Read, compose, send and permanently");
    say!("delete all your email from Gmail\" (https://mail.google.com/), because");
    say!("Gmail's IMAP server accepts no narrower one. Void still reads mail through");
    say!("the Gmail API; IMAP only says when to look.");
    confirm("Enable instant push?")
}
