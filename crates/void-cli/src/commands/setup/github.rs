use void_core::config::{empty_settings, settings_set_string, ConnectionConfig, VoidConfig};
use void_core::models::ConnectorType;

use super::auth::{begin_setup, finish_setup, prompt_connection_id};
use super::prompt::{prompt_default, prompt_secret};

pub(crate) async fn setup_github(cfg: &mut VoidConfig, add_only: bool) -> anyhow::Result<()> {
    eprintln!("🐙  GITHUB");
    eprintln!();
    eprintln!("Syncs GitHub activity into your inbox:");
    eprintln!("  • Open PRs requesting your review");
    eprintln!("  • Comments on your pull requests");
    eprintln!("  • @mentions of your handle");
    eprintln!();
    eprintln!("Create a classic Personal Access Token (ghp_...) with the `notifications` scope:");
    eprintln!("  https://github.com/settings/tokens");
    eprintln!("For private repositories, also grant `repo`. Fine-grained tokens (github_pat_...)");
    eprintln!("do not work: GitHub's notifications API does not accept them.");

    let gh_type = ConnectorType::from_static(void_github::CONNECTOR_ID);
    let Some(slot) = begin_setup(cfg, gh_type, "GitHub", add_only)? else {
        return Ok(());
    };

    eprintln!();
    let token = prompt_secret("GitHub Personal Access Token: ")?;
    if token.trim().is_empty() {
        eprintln!("  Skipped (no token provided).");
        return Ok(());
    }

    let client = void_github::api::GitHubClient::new(token.trim());
    let user = client.current_user().await?;
    client.check_notifications_access().await?;
    eprintln!("  ✓ Token valid for @{}", user.login);

    let username = prompt_default("GitHub username", &user.login)?;

    let connection_id = prompt_connection_id(cfg, &slot, "\nAccount name", "github")?;

    let mut settings = empty_settings();
    settings_set_string(&mut settings, "token", token.trim());
    settings_set_string(&mut settings, "username", &username);

    let connection = ConnectionConfig {
        id: connection_id,
        connector_type: gh_type,
        ignore_conversations: vec![],
        settings,
    };

    finish_setup(cfg, slot, connection);
    eprintln!("  ✓ GitHub configured.");
    eprintln!("  Mute repositories with: void mute <owner/repo>");
    Ok(())
}
