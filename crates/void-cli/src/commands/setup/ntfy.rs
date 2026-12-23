use void_core::config::{
    empty_settings, settings_set_opt_string, settings_set_string, ConnectionConfig, VoidConfig,
};
use void_core::connector::Connector;
use void_core::models::ConnectorType;
use void_ntfy::Notification;

use super::auth::{begin_setup, finish_setup, prompt_connection_id};
use super::prompt::{confirm, prompt_default, prompt_secret};
use crate::ui::{self, say};

pub(crate) async fn setup_ntfy(cfg: &mut VoidConfig, add_only: bool) -> anyhow::Result<()> {
    ui::service(void_ntfy::CONNECTOR_ID, "🔔  NTFY")?;
    say!();
    say!("Sends push notifications to your phone through ntfy (https://ntfy.sh).");
    say!("Send only: nothing is synced into your inbox.");

    let ntfy_type = ConnectorType::from_static(void_ntfy::CONNECTOR_ID);
    let Some(slot) = begin_setup(cfg, ntfy_type, "ntfy", add_only)? else {
        return Ok(());
    };

    let mut settings = empty_settings();
    say!();
    loop {
        let server = prompt_default("ntfy server", void_ntfy::DEFAULT_SERVER)?;
        if let Err(e) = void_ntfy::validate_server(&server, false) {
            let only_https_missing = void_ntfy::validate_server(&server, true).is_ok();
            if !only_https_missing {
                say!("  ✗ {e}");
                continue;
            }
            say!("  Without https, anyone on the way can read the topic and the token.");
            if !confirm("Is this a server on your own network, to be used over http?")? {
                continue;
            }
            settings.insert("allow_http".into(), true.into());
        }
        settings_set_string(&mut settings, "server", server);
        break;
    }

    say!();
    say!("Anyone who knows the topic can read your notifications, unless the server");
    say!("restricts it: it works like a password.");
    let (topic, generated) = loop {
        let topic = prompt_secret("Topic (Enter generates a random one): ")?;
        if topic.is_empty() {
            break (format!("void-{}", uuid::Uuid::new_v4().simple()), true);
        }
        match void_ntfy::validate_topic(&topic) {
            Ok(_) => break (topic, false),
            Err(e) => say!("  ✗ {e}"),
        }
    };
    settings_set_string(&mut settings, "topic", topic.as_str());

    let token = prompt_secret("Access token (Enter for none): ")?;
    settings_set_opt_string(
        &mut settings,
        "token",
        Some(token).filter(|t| !t.is_empty()),
    );

    let mut connection = ConnectionConfig {
        id: String::new(),
        connector_type: ntfy_type,
        ignore_conversations: vec![],
        settings,
    };
    let ntfy = crate::connectors::build_ntfy(&connection)?;
    let status = ui::busy("Checking the ntfy server…", ntfy.health_check()).await?;
    if !status.ok {
        anyhow::bail!(status.message);
    }
    say!("  ✓ {}", status.message);

    connection.id = prompt_connection_id(cfg, &slot, "\nAccount name", "ntfy")?;

    say!();
    if generated {
        say!("Subscribe to this topic in the ntfy app (it is hidden from now on; config.toml has it):");
        say!("  {topic}");
    }
    if confirm("Send a test notification now?")? {
        let test = Notification {
            message: "Notifications from void work.",
            title: Some("void"),
            ..Default::default()
        };
        match ntfy.publish(&topic, &test).await {
            Ok(_) => say!("  ✓ Test notification sent."),
            Err(e) => say!("  ✗ {e}"),
        }
    }

    let id = connection.id.clone();
    finish_setup(cfg, slot, connection);
    say!("  ✓ ntfy configured.");
    say!("  Try: void send --via ntfy --connection {id} --message \"Hello\"");
    Ok(())
}
