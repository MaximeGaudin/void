use std::path::Path;

use void_core::config::{empty_settings, settings_set_string, ConnectionConfig, VoidConfig};
use void_core::models::ConnectorType;
use void_linkedin::error::LinkedInError;
use void_linkedin::voyager::{is_complete_request, Session, VoyagerClient};

use super::auth::{authenticate_connection, begin_setup, finish_setup, prompt_connection_id};
use super::prompt::{
    confirm, confirm_default_yes, prompt, prompt_default, prompt_paste, prompt_secret, select,
};
use crate::connectors::linkedin;
use crate::ui::{self, say};

const MESSAGING_URL: &str = "https://www.linkedin.com/messaging/";

pub(crate) async fn setup_linkedin(
    cfg: &mut VoidConfig,
    store_path: &Path,
    add_only: bool,
) -> anyhow::Result<()> {
    ui::service(void_linkedin::CONNECTOR_ID, "💼  LINKEDIN")?;
    let choice = select(
        "How should void use LinkedIn?",
        &[
            "With your browser session (beta): free, but against LinkedIn's rules",
            "Through Unipile: a paid service",
        ],
    )?;
    if choice == 0 {
        setup_browser(cfg, store_path, add_only).await
    } else {
        setup_unipile(cfg, store_path, add_only).await
    }
}

async fn setup_browser(
    cfg: &mut VoidConfig,
    store_path: &Path,
    add_only: bool,
) -> anyhow::Result<()> {
    say!();
    say!("void will read and send messages as your browser does. LinkedIn does not allow it");
    say!("and may restrict your account. void makes few, spaced requests to lower the");
    say!("risk, but cannot remove it.");
    if !confirm("Continue?")? {
        say!("  Skipped.");
        return Ok(());
    }

    let li_type = ConnectorType::from_static(void_linkedin::CONNECTOR_ID);
    let Some(slot) = begin_setup(cfg, li_type, "LinkedIn", add_only)? else {
        return Ok(());
    };
    let id = prompt_connection_id(cfg, &slot, "\nConnection name", "linkedin")?;
    if !ask_browser_session(&linkedin::cookies_file(store_path, &id)).await? {
        say!("  Skipped: the connection was not added.");
        return Ok(());
    }
    let mut settings = empty_settings();
    linkedin::set_browser_mode(&mut settings);
    finish_setup(
        cfg,
        slot,
        ConnectionConfig {
            id,
            connector_type: li_type,
            ignore_conversations: vec![],
            settings,
        },
    );
    say!("  The first sync reads the last days slowly; it may take a few hours.");
    Ok(())
}

/// Guide the user to copy a request of their browser, check it with LinkedIn
/// and save its cookies. Returns whether `cookies_file` was written.
pub(crate) async fn ask_browser_session(cookies_file: &Path) -> anyhow::Result<bool> {
    say!();
    ui::step(
        1,
        3,
        "Open your LinkedIn messages, logged in",
        "Step 1/3 - Open your LinkedIn messages, logged in:",
    );
    say!("  {MESSAGING_URL}");
    // Over SSH the browser is on the other machine.
    if std::env::var_os("SSH_CONNECTION").is_none()
        && confirm_default_yes("  Open it in your browser now?")?
    {
        if let Err(e) = open::that(MESSAGING_URL) {
            say!("  Could not open the browser ({e}): open the address above.");
        }
    }
    say!();
    ui::step(2, 3, "Copy a request", "Step 2/3 - Copy a request:");
    say!("  1. Open the developer tools: Cmd+Option+I on macOS, F12 elsewhere.");
    say!("  2. Go to the Network tab, type `graphql` in its filter, reload the page.");
    say!("  3. Right-click any line of the list > Copy > Copy as cURL");
    say!("     (`Copy as cURL (bash)` on Windows, `(POSIX)` in Firefox).");
    say!();
    ui::step(
        3,
        3,
        "Paste it here (nothing is shown: it gives access to your account)",
        "Step 3/3 - Paste it here. Nothing is shown: it gives access to your account.",
    );
    say!("  Only its cookies and browser version are kept, in a file only you can read.");
    loop {
        let text = prompt_paste("  Paste, or press Enter to cancel: ", is_complete_request)?;
        if text.trim().is_empty() {
            return Ok(false);
        }
        let session = match Session::parse(&text) {
            Ok(session) => session,
            Err(_) => {
                say!("  ✗ {}", paste_problem(&text));
                continue;
            }
        };
        say!("  ✓ Request read. Checking it with LinkedIn...");
        let sign_in = VoyagerClient::sign_in(session, cookies_file);
        match ui::busy("Waiting for LinkedIn…", sign_in).await {
            Ok(name) => {
                say!("  ✓ Connected as {name}.");
                return Ok(true);
            }
            Err(e @ LinkedInError::Auth(_)) => {
                tracing::debug!(error = %e, "LinkedIn refused the pasted cookies");
                say!("  ✗ LinkedIn refused this session. Reload the page, check that you are");
                say!("    still logged in, then copy a new request.");
            }
            Err(LinkedInError::OtherAccount(name)) => {
                say!("  ✗ This is the session of {name}, but this connection already holds the");
                say!(
                    "    messages of another LinkedIn account. Nothing was changed. Log in to the"
                );
                say!(
                    "    first account and copy a new request, or press Enter to cancel, then add"
                );
                say!("    a connection with another name for this one.");
            }
            // Trying again now would only make it worse.
            Err(e) => {
                say!("  ✗ {e}");
                return Ok(false);
            }
        }
    }
}

/// What to do about a pasted text that is not a usable request.
fn paste_problem(text: &str) -> &'static str {
    let text = text.trim_start();
    if text.starts_with("curl") && text.contains("^\"") {
        "This is the Windows (cmd) format: choose `Copy as cURL (bash)`."
    } else if text.starts_with("fetch(") || text.starts_with("await fetch(") {
        "This is `Copy as fetch`: choose `Copy as cURL`."
    } else if text.starts_with("http") {
        "This is only an address: choose `Copy as cURL`, not `Copy URL`."
    } else if text.starts_with("curl") {
        "This request has no LinkedIn session: log in, then copy a `graphql` request of linkedin.com."
    } else {
        "This is not a copied request: choose `Copy as cURL` in the Network tab."
    }
}

async fn setup_unipile(
    cfg: &mut VoidConfig,
    _store_path: &Path,
    add_only: bool,
) -> anyhow::Result<()> {
    say!();
    say!("Syncs LinkedIn messages through the Unipile API.");
    say!("You need a Unipile account with a connected LinkedIn profile.");
    say!("Find your API key, DSN, and account ID in the Unipile dashboard:");
    say!("  https://dashboard.unipile.com");
    say!();

    let li_type = ConnectorType::from_static(void_linkedin::CONNECTOR_ID);
    let Some(slot) = begin_setup(cfg, li_type, "LinkedIn", add_only)? else {
        return Ok(());
    };

    say!();
    let api_key = prompt_secret("Unipile API key: ")?;
    if api_key.trim().is_empty() {
        say!("  Skipped (no API key provided).");
        return Ok(());
    }

    say!();
    say!("DSN is your Unipile API host (from the dashboard).");
    say!("  Examples: api45.unipile.com:17560  or  https://api1.unipile.com:13111");
    let dsn = prompt_default("Unipile DSN", "api1.unipile.com:13111")?;

    say!();
    say!("Account ID is the Unipile id of your connected LinkedIn account.");
    let account_id = prompt("Unipile account ID: ")?;
    if account_id.trim().is_empty() {
        say!("  Skipped (no account ID provided).");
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

    say!();
    match authenticate_connection(&connection, _store_path).await {
        Ok(()) => say!("  ✓ LinkedIn (Unipile) verified."),
        Err(e) => say!("  ✗ Verification failed: {e}"),
    }

    finish_setup(cfg, slot, connection);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::setup::prompt::{script_input, StdinClosed};

    #[tokio::test]
    async fn declining_the_risk_or_the_paste_adds_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = VoidConfig::default();
        script_input(&["1", "n"]);
        setup_linkedin(&mut cfg, dir.path(), true).await.unwrap();
        // Risk accepted, default name, browser not opened, then: a wrong
        // paste, an address, and Enter to cancel.
        script_input(&[
            "1",
            "y",
            "",
            "n",
            "hello",
            "",
            "https://www.linkedin.com",
            "",
            "",
        ]);
        setup_linkedin(&mut cfg, dir.path(), true).await.unwrap();
        assert!(cfg.connections.is_empty());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_closed_input_stops_the_setup() {
        let dir = tempfile::tempdir().unwrap();
        script_input(&["n"]);
        let err = ask_browser_session(&dir.path().join("c"))
            .await
            .unwrap_err();
        assert!(err.is::<StdinClosed>());
    }

    #[test]
    fn a_wrong_copy_is_explained() {
        for (text, hint) in [
            ("curl ^\"https://www.linkedin.com^\" ^", "(bash)"),
            ("fetch(\"https://www.linkedin.com\")", "fetch"),
            ("https://www.linkedin.com/voyager", "address"),
            ("curl 'https://example.com'", "no LinkedIn session"),
            ("hello", "not a copied request"),
        ] {
            assert!(Session::parse(text).is_err());
            assert!(paste_problem(text).contains(hint), "{text}");
        }
    }
}
