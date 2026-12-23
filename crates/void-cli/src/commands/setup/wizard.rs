use std::path::Path;

use void_core::config::VoidConfig;

use super::prompt::{back_is_no, confirm_default_yes, separator, Back, StdinClosed};
use crate::commands::sync;
use crate::connectors::{self, ConnectorPlugin, SetupCtx};
use crate::ui::{self, say};

pub(crate) async fn run_full_wizard(
    cfg: &mut VoidConfig,
    store_path: &Path,
    config_path: &Path,
) -> anyhow::Result<()> {
    let plugins = connectors::all();
    ui::page("setup › Every service")?;
    say!();
    say!("This wizard will guide you through connecting your");
    say!("communication services to Void:");
    for plugin in &plugins {
        say!("  • {}", plugin.menu_label);
    }
    say!();

    run_setup_steps(cfg, store_path, config_path, &plugins).await?;
    separator();
    say!("Configuration saved to {}", config_path.display());
    Ok(())
}

/// Run each connector setup in turn. The config is saved after every step
/// that changed it, so finished steps survive a later failure, and a failing
/// connector (network error, rejected token) is reported and skipped instead
/// of aborting the wizard. Only a closed stdin stops the loop.
async fn run_setup_steps(
    cfg: &mut VoidConfig,
    store_path: &Path,
    config_path: &Path,
    plugins: &[&'static ConnectorPlugin],
) -> anyhow::Result<()> {
    for plugin in plugins {
        separator();
        let before = snapshot(cfg);
        let ctx = SetupCtx {
            cfg,
            store_path,
            add_only: false,
        };
        let result = (plugin.setup)(ctx).await;
        if snapshot(cfg) != before {
            cfg.save(config_path)?;
        }
        if let Err(e) = result {
            if e.is::<StdinClosed>() {
                return Err(e);
            }
            if e.is::<Back>() {
                continue;
            }
            say!("  ✗ {} setup failed: {e:#}", plugin.menu_label);
            say!("    Skipping it; run `void setup` again to retry.");
        }
    }
    cfg.save(config_path)?;
    Ok(())
}

fn snapshot(cfg: &VoidConfig) -> String {
    toml::to_string(cfg).unwrap_or_default()
}

pub(crate) async fn exit_setup(cfg: &VoidConfig) -> anyhow::Result<()> {
    ui::page("setup")?;
    say!("Setup complete.");

    if cfg.connections.is_empty() {
        say!("No connectors configured. Run `void setup` again when ready.");
    } else {
        say!();
        say!("Configured connections:");
        super::list_connections(cfg);
        say!();
        let start = confirm_default_yes("Start syncing now? (`void sync start --daemon`)");
        if back_is_no(start)? {
            say!();
            let args = sync::SyncArgs {
                connectors: None,
                daemon: true,
                restart: false,
                clear: false,
                clear_connector: None,
                allow_broken: false,
                stop: false,
                status: false,
                daemon_inner: false,
            };
            sync::daemonize(&args, false)?;
        } else {
            say!();
            say!("You can start syncing later with: void sync start --daemon");
        }
    }

    say!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::Pin;
    use void_core::config::{empty_settings, ConnectionConfig};
    use void_core::models::ConnectorType;

    fn push_conn(id: &str, cfg: &mut VoidConfig) {
        cfg.connections.push(ConnectionConfig {
            id: id.into(),
            connector_type: ConnectorType::from_static(void_hackernews::CONNECTOR_ID),
            ignore_conversations: vec![],
            settings: empty_settings(),
        });
    }

    fn setup_a(ctx: SetupCtx<'_>) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + '_>> {
        Box::pin(async move {
            push_conn("first", ctx.cfg);
            Ok(())
        })
    }

    fn setup_fail(_ctx: SetupCtx<'_>) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + '_>> {
        Box::pin(async move { anyhow::bail!("Reddit client ID is required") })
    }

    fn setup_c(ctx: SetupCtx<'_>) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + '_>> {
        Box::pin(async move {
            push_conn("third", ctx.cfg);
            Ok(())
        })
    }

    fn plugin(setup: crate::connectors::SetupFn) -> &'static ConnectorPlugin {
        let base = connectors::by_id(void_hackernews::CONNECTOR_ID).unwrap();
        Box::leak(Box::new(ConnectorPlugin {
            id: base.id,
            aliases: base.aliases,
            menu_label: base.menu_label,
            badge: base.badge,
            default_poll_interval_secs: base.default_poll_interval_secs,
            reply_id_style: base.reply_id_style,
            supports_scheduling: base.supports_scheduling,
            files: base.files,
            supports_reactions: base.supports_reactions,
            supports_read: base.supports_read,
            supports_unread: base.supports_unread,
            message_changes: ConnectorPlugin::DEFAULTS.message_changes,
            writes_from_store: base.writes_from_store,
            reauth_prompt: base.reauth_prompt,
            reauth: base.reauth,
            session_files: base.session_files,
            build: base.build,
            setup,
            parse_settings: base.parse_settings,
            show_config: base.show_config,
        }))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn failing_connector_keeps_earlier_and_later_steps_saved() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let mut cfg = VoidConfig::default();
        let plugins = [plugin(setup_a), plugin(setup_fail), plugin(setup_c)];

        run_setup_steps(&mut cfg, dir.path(), &config_path, &plugins)
            .await
            .unwrap();

        let saved = VoidConfig::load(&config_path).unwrap();
        let ids: Vec<&str> = saved.connections.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["first", "third"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn replace_then_skip_keeps_the_original_connection() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = VoidConfig::default();
        cfg.connections.push(ConnectionConfig {
            id: "slack".into(),
            connector_type: ConnectorType::from_static(void_slack::CONNECTOR_ID),
            ignore_conversations: vec![],
            settings: empty_settings(),
        });
        // "Replace with new configuration", then Enter at the typed
        // confirmation, which skips Slack setup.
        super::super::prompt::script_input(&["2", ""]);

        super::super::slack::setup_slack(&mut cfg, dir.path(), false)
            .await
            .unwrap();

        assert_eq!(cfg.connections.len(), 1);
        assert_eq!(cfg.connections[0].id, "slack");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn replace_swaps_in_place_when_completed() {
        let mut cfg = VoidConfig::default();
        push_conn("hackernews", &mut cfg);
        // Replace, keywords, minimum score, default name.
        super::super::prompt::script_input(&["2", "rust", "50", ""]);

        super::super::hackernews::setup_hackernews(&mut cfg, false).unwrap();

        assert_eq!(cfg.connections.len(), 1);
        let kw = cfg.connections[0].settings.get("keywords").unwrap();
        assert_eq!(kw.as_array().unwrap()[0].as_str(), Some("rust"));
    }
}
