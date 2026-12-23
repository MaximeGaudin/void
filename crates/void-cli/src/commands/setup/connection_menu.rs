use std::path::Path;

use void_core::config::VoidConfig;

use crate::connectors::{self, SetupCtx};

use super::auth::authenticate_connection;
use super::prompt::{confirm_default_yes, confirm_typed, prompt, select_items, separator};
use crate::ui::ask::Item;
use crate::ui::{self, say};

fn connection_items(cfg: &VoidConfig) -> Vec<Item> {
    cfg.connections
        .iter()
        .map(|c| Item {
            text: c.id.clone(),
            hint: if ui::interactive() {
                ui::label_of(c.connector_type.as_str()).into()
            } else {
                c.connector_type.to_string()
            },
            connector: Some(c.connector_type.to_string()),
        })
        .collect()
}

pub(crate) async fn add_connection(cfg: &mut VoidConfig, store_path: &Path) -> anyhow::Result<()> {
    let mut plugins = connectors::all();
    // The registry has no order of its own.
    plugins.sort_by_key(|p| p.menu_label.to_lowercase());
    let items = plugins
        .iter()
        .map(|p| Item {
            text: p.menu_label.into(),
            connector: Some(p.id.into()),
            ..Item::default()
        })
        .collect();
    let choice = select_items("Which service?", items)?;

    separator();
    let plugin = plugins[choice];
    let ctx = SetupCtx {
        cfg,
        store_path,
        add_only: true,
    };
    (plugin.setup)(ctx).await?;
    Ok(())
}

/// Returns whether a connection was removed (the caller then saves).
pub(crate) fn remove_connection(cfg: &mut VoidConfig, store_path: &Path) -> anyhow::Result<bool> {
    if cfg.connections.is_empty() {
        say!("No connections to remove.");
        return Ok(false);
    }

    let choice = select_items(
        "Which connection would you like to remove?",
        connection_items(cfg),
    )?;
    let id = cfg.connections[choice].id.clone();
    if !confirm_typed(&format!("Remove connection '{id}'?"), &id)? {
        say!("  Nothing removed.");
        return Ok(false);
    }
    let delete_data = confirm_default_yes(
        "Also delete its stored credentials/session files and synced messages?",
    )?;
    if let Err(e) =
        super::connection_ops::remove_connection_in(cfg, store_path, choice, delete_data)
    {
        say!("  ✗ {e}");
        return Ok(false);
    }
    if delete_data {
        say!("  To revoke access completely, also remove void from the account's");
        say!("  authorised apps (Google/Slack/...) or unlink the device on your phone.");
    } else {
        say!(
            "  Credentials and synced messages were kept in {}.",
            store_path.display()
        );
    }
    Ok(true)
}

pub(crate) fn rename_connection(
    cfg: &mut VoidConfig,
    store_path: &std::path::Path,
) -> anyhow::Result<bool> {
    if cfg.connections.is_empty() {
        say!("No connections to rename.");
        return Ok(false);
    }

    let choice = select_items(
        "Which connection would you like to rename?",
        connection_items(cfg),
    )?;
    let new_name = prompt("New connection name: ")?;
    if new_name.is_empty() {
        return Ok(false);
    }

    if let Err(e) = super::connection_ops::rename_connection_in(cfg, store_path, choice, &new_name)
    {
        say!("  ✗ Rename failed: {e}");
        return Ok(false);
    }
    Ok(true)
}

pub(crate) async fn reauthenticate_connection(
    cfg: &mut VoidConfig,
    config_path: &Path,
    store_path: &Path,
) -> anyhow::Result<()> {
    if cfg.connections.is_empty() {
        say!("No connections to re-authenticate.");
        return Ok(());
    }

    let choice = select_items(
        "Which connection would you like to re-authenticate?",
        connection_items(cfg),
    )?;

    reauthenticate_specific_connection(cfg, config_path, store_path, choice).await
}

pub(crate) async fn reauthenticate_specific_connection(
    cfg: &mut VoidConfig,
    config_path: &Path,
    store_path: &Path,
    choice: usize,
) -> anyhow::Result<()> {
    let connection = cfg.connections[choice].clone();
    let plugin = connectors::by_id(connection.connector_type.as_str());

    if let Some(reauth) = plugin.and_then(|p| p.reauth) {
        if reauth(&connection, store_path).await? {
            return Ok(());
        }
    }

    if let Some(reauth_prompt) = plugin.and_then(|p| p.reauth_prompt) {
        // Checked before it is saved: a refused token must not replace one
        // that works.
        let mut updated = connection;
        reauth_prompt(&mut updated)?;
        match authenticate_connection(&updated, store_path).await {
            Ok(()) => {
                cfg.connections[choice] = updated;
                cfg.save(config_path)?;
                say!("  ✓ Re-authentication successful. Configuration saved.");
            }
            Err(e) => say!("  ✗ Verification failed: {e:#}. The configuration is unchanged."),
        }
    } else {
        match authenticate_connection(&connection, store_path).await {
            Ok(()) => say!("  ✓ Re-authentication successful."),
            Err(e) => say!("  ✗ Re-authentication failed: {e}"),
        }
    }
    Ok(())
}
