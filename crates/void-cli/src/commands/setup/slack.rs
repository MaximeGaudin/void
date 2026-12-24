use std::path::Path;

use void_core::config::{
    empty_settings, settings_set_opt_string, settings_set_string, ConnectionConfig, VoidConfig,
};
use void_core::models::ConnectorType;

use super::auth::{authenticate_connection, begin_setup, finish_setup, prompt_connection_id};
use super::prompt::{confirm_default_yes, confirm_typed, prompt, prompt_secret, separator, Back};
use crate::ui::{self, say};

pub(crate) async fn setup_slack(
    cfg: &mut VoidConfig,
    store_path: &Path,
    add_only: bool,
) -> anyhow::Result<()> {
    ui::service(void_slack::CONNECTOR_ID, "💬  SLACK")?;
    say!();
    say!("Connects a Slack workspace. Void syncs your channels, DMs,");
    say!("and lets you search and reply from the CLI.");

    let slack_type = ConnectorType::from_static(void_slack::CONNECTOR_ID);
    let Some(slot) = begin_setup(cfg, slack_type, "Slack", add_only)? else {
        return Ok(());
    };

    // ── Critical warning: User mode, not Bot mode ───────────────────────
    ui::note(
        "Important: user tokens, not bot tokens",
        &[
            "Everything in the Slack app must be set for USER tokens:",
            "• add scopes under \"User Token Scopes\", not \"Bot Token Scopes\"",
            "• subscribe to events \"on behalf of users\", not \"bot events\"",
            "",
            "Void acts as you: it reads and sends messages with your identity, and sees",
            "everything you see, without a bot to invite to every channel.",
        ],
    );

    if !confirm_typed("Please confirm you understand the above.", "user not bot")? {
        say!("  Slack setup skipped.");
        return Ok(());
    }

    // ── Step 1: Create the Slack App ────────────────────────────────────
    separator();
    ui::step(1, 6, "Create a Slack App", "STEP 1 — Create a Slack App");
    say!();
    say!("  1. Go to https://api.slack.com/apps");
    say!("  2. Click \"Create New App\" > \"From scratch\"");
    say!("  3. Pick a name (e.g. \"Void\") and select your workspace");
    say!();
    if !confirm_default_yes("Done? Continue to next step")? {
        say!("  Slack setup skipped.");
        return Ok(());
    }

    // ── Step 2: User Token Scopes ───────────────────────────────────────
    separator();
    ui::step(
        2,
        6,
        "Add User Token Scopes",
        "STEP 2 — Add User Token Scopes",
    );
    say!();
    say!("  Go to \"OAuth & Permissions\" in your app settings.");
    say!("  Scroll down to \"User Token Scopes\" (NOT Bot Token Scopes!).");
    say!("  Add ALL of the following scopes:");
    say!();
    say!("    channels:history    — View messages in public channels");
    say!("    channels:read       — View basic channel info");
    say!("    channels:write      — Mark public channels as read or unread");
    say!("    chat:write          — Send messages as you");
    say!("    emoji:read          — List the workspace's own emoji");
    say!("    files:read          — Download shared files");
    say!("    files:write         — Upload and share files");
    say!("    groups:history      — View messages in private channels");
    say!("    groups:read         — View basic info about private channels");
    say!("    groups:write        — Mark private channels as read or unread");
    say!("    im:history          — View messages in DMs");
    say!("    im:read             — View basic info about DMs");
    say!("    im:write            — Mark DMs as read or unread");
    say!("    mpim:history        — View messages in group DMs");
    say!("    mpim:read           — View basic info about group DMs");
    say!("    mpim:write          — Mark group DMs as read or unread");
    say!("    reactions:read      — View emoji reactions");
    say!("    reactions:write     — Add and remove emoji reactions");
    say!("    search:read         — Search workspace content (Saved for Later)");
    say!("    usergroups:read     — Read the names of user groups (@backend)");
    say!("    users:read          — View people in the workspace");
    say!();
    if !confirm_default_yes("Done? Continue to next step")? {
        say!("  Slack setup skipped.");
        return Ok(());
    }

    // ── Step 3: Enable Socket Mode ──────────────────────────────────────
    separator();
    ui::step(3, 6, "Enable Socket Mode", "STEP 3 — Enable Socket Mode");
    say!();
    say!("  Go to \"Socket Mode\" in the left sidebar.");
    say!("  Toggle \"Enable Socket Mode\" ON.");
    say!("  When prompted, create an app-level token:");
    say!("    • Name it anything (e.g. \"void-socket\")");
    say!("    • Add the scope: connections:write");
    say!("    • Click \"Generate\"");
    say!("  Save this token — it starts with xapp-");
    say!();
    if !confirm_default_yes("Done? Continue to next step")? {
        say!("  Slack setup skipped.");
        return Ok(());
    }

    // ── Step 4: Event Subscriptions ─────────────────────────────────────
    separator();
    ui::step(
        4,
        6,
        "Subscribe to Events (on behalf of users)",
        "STEP 4 — Subscribe to Events (on behalf of users)",
    );
    say!();
    say!("  Go to \"Event Subscriptions\" in the left sidebar.");
    say!("  Toggle \"Enable Events\" ON.");
    say!("  Expand \"Subscribe to events on behalf of users\"");
    say!("  (NOT \"Subscribe to bot events\"!)");
    say!("  Add these events:");
    say!();
    say!("    message.channels    — Messages in public channels");
    say!("    message.groups      — Messages in private channels");
    say!("    message.im          — Messages in DMs");
    say!("    message.mpim        — Messages in group DMs");
    say!("    reaction_added      — Emoji reactions added");
    say!("    reaction_removed    — Emoji reactions removed");
    say!("    emoji_changed       — Workspace emoji added or removed");
    say!();
    say!("  Click \"Save Changes\" at the bottom.");
    say!();
    if !confirm_default_yes("Done? Continue to next step")? {
        say!("  Slack setup skipped.");
        return Ok(());
    }

    // ── Step 5: Install & collect tokens ────────────────────────────────
    separator();
    ui::step(
        5,
        6,
        "Install the App & Collect Tokens",
        "STEP 5 — Install the App & Collect Tokens",
    );
    say!();
    say!("  Go to \"Install App\" in the left sidebar and install to your workspace.");
    say!("  (If already installed, click \"Reinstall to Workspace\" to apply scope changes,");
    say!("   including search:read for Saved for Later sync.)");
    say!();
    say!("  You need two tokens:");
    say!("  • User OAuth Token (xoxp-...)  →  found under \"OAuth & Permissions\"");
    say!("  • App-Level Token   (xapp-...)  →  found under \"Basic Information\"");
    say!("                                      > \"App-Level Tokens\"");
    say!();

    let user_token = prompt_secret("User OAuth Token (xoxp-...): ")?;
    if user_token.is_empty() {
        say!("  Skipped (no token provided).");
        return Ok(());
    }

    let app_token = prompt_secret("App-Level Token  (xapp-...): ")?;
    if app_token.is_empty() {
        say!("  Skipped (no token provided).");
        return Ok(());
    }

    let connection_id = prompt_connection_id(cfg, &slot, "Connection name", "slack")?;

    let mut settings = empty_settings();
    settings_set_string(&mut settings, "app_token", &app_token);
    settings_set_string(&mut settings, "user_token", &user_token);

    let mut connection = ConnectionConfig {
        id: connection_id.clone(),
        connector_type: slack_type,
        ignore_conversations: vec![],
        settings,
    };

    if confirm_default_yes("Verify tokens now?")? {
        match ui::busy(
            "Checking the tokens with Slack…",
            authenticate_connection(&connection, store_path),
        )
        .await
        {
            Ok(()) => say!("  ✓ Slack tokens verified successfully."),
            Err(e) => {
                say!("  ✗ Verification failed: {e}");
                say!("    Check your tokens and retry with: void setup");
            }
        }
    } else {
        say!("  You can verify later with: void setup");
    }

    // ── Step 6 (optional): Auto-repair Event Subscriptions ───────────
    separator();
    ui::step(
        6,
        6,
        "Auto-repair Event Subscriptions (optional)",
        "STEP 6 (optional) — Auto-repair Event Subscriptions",
    );
    say!();
    say!("  Slack may disable your event subscriptions if void is not");
    say!("  running for a while. To let void auto-repair them on each");
    say!("  sync, provide your App ID and a Config Refresh Token.");
    say!();
    say!("  1. Your App ID is shown above (from \"Basic Information\" >");
    say!("     \"App Credentials\"). It looks like A0123ABC456.");
    say!("  2. Go to https://api.slack.com/apps (the main apps list).");
    say!("     Scroll DOWN past your list of apps — below the app list");
    say!("     you'll find a section called \"Your App Configuration Tokens\".");
    say!("     Click \"Generate Token\" and select your workspace.");
    say!("     Copy the Refresh Token (starts with xoxe-).");
    say!();

    match ask_auto_repair() {
        Ok(Some((app_id, refresh_token))) => {
            settings_set_opt_string(&mut connection.settings, "app_id", Some(app_id));
            settings_set_opt_string(
                &mut connection.settings,
                "config_refresh_token",
                Some(refresh_token),
            );
            say!("  ✓ Auto-repair configured. Event subscriptions will be");
            say!("    checked and restored automatically on each `void sync`.");
        }
        Ok(None) => say!("  Skipped. You can configure this later in config.toml."),
        // The tokens given above must not be lost with this optional step.
        Err(e) if e.is::<Back>() => {
            say!("  Skipped. You can configure this later in config.toml.");
        }
        Err(e) => return Err(e),
    }

    finish_setup(cfg, slot, connection);
    Ok(())
}

/// App ID and config refresh token, or `None` without both.
fn ask_auto_repair() -> anyhow::Result<Option<(String, String)>> {
    if !confirm_default_yes("Set up auto-repair?")? {
        return Ok(None);
    }
    let app_id = prompt("App ID (e.g. A012ABCD0A0): ")?;
    if app_id.is_empty() {
        return Ok(None);
    }
    let refresh_token = prompt_secret("Config Refresh Token (xoxe-...): ")?;
    Ok((!refresh_token.is_empty()).then_some((app_id, refresh_token)))
}
