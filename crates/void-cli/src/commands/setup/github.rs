use void_core::config::{empty_settings, settings_set_string, ConnectionConfig, VoidConfig};
use void_core::models::ConnectorType;

use super::auth::{begin_setup, finish_setup, prompt_connection_id};
use super::prompt::{prompt_default, prompt_secret};
use crate::ui::{self, say};

pub(crate) async fn setup_github(cfg: &mut VoidConfig, add_only: bool) -> anyhow::Result<()> {
    ui::service(void_github::CONNECTOR_ID, "🐙  GITHUB")?;
    say!();
    say!("Syncs GitHub activity into your inbox:");
    say!("  • Open PRs requesting your review");
    say!("  • Issues and pull requests assigned to you");
    say!("  • Updates on the ones you opened or commented on");
    say!("  • @mentions of you and your teams");
    say!("To choose which ones: void config set <account name> reasons mention assign ...");
    say!();
    say!("Create a classic Personal Access Token (ghp_...) with the `notifications` scope:");
    say!("  https://github.com/settings/tokens");
    say!("For private repositories, also grant `repo`. Fine-grained tokens (github_pat_...)");
    say!("do not work: GitHub's notifications API does not accept them.");
    say!("If an organization uses SSO, authorize the token for it: Configure SSO > Authorize.");

    let gh_type = ConnectorType::from_static(void_github::CONNECTOR_ID);
    let Some(slot) = begin_setup(cfg, gh_type, "GitHub", add_only)? else {
        return Ok(());
    };

    say!();
    let token = prompt_secret("GitHub Personal Access Token: ")?;
    if token.trim().is_empty() {
        say!("  Skipped (no token provided).");
        return Ok(());
    }

    let client = void_github::api::GitHubClient::new(token.trim());
    let (user, warning) = ui::busy("Checking the token with GitHub…", async {
        let user = client.current_user().await?;
        let warning = client.check_notifications_access().await?;
        anyhow::Ok((user, warning))
    })
    .await?;
    say!("  ✓ Token valid for @{}", user.login);
    if let Some(warning) = warning {
        say!("  ⚠️  {warning}");
    }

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
    say!("  ✓ GitHub configured.");
    say!("  Mute repositories with: void mute <owner/repo>");
    Ok(())
}
