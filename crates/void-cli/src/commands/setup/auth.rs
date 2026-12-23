use std::path::Path;
use std::sync::Arc;

use void_core::config::{ConnectionConfig, VoidConfig};
use void_core::models::ConnectorType;

use super::connection_ops::validate_connection_id;
use super::prompt::{confirm_default_yes, prompt_default, select};
use crate::commands::connector_factory;
use crate::ui::say;

enum ConnectorAction {
    Skip,
    Keep,
    Replace(usize),
    Add,
}

fn pick_connector_action(
    name: &str,
    existing_indices: &[usize],
    cfg: &VoidConfig,
) -> anyhow::Result<ConnectorAction> {
    Ok(if existing_indices.is_empty() {
        if confirm_default_yes(&format!("Set up {name}?"))? {
            ConnectorAction::Add
        } else {
            ConnectorAction::Skip
        }
    } else if existing_indices.len() == 1 {
        let idx = existing_indices[0];
        let acc = &cfg.connections[idx];
        say!();
        say!("  Existing connection: {} ({})", acc.id, acc.connector_type);
        let choice = select(
            &format!("You already have a {name} connection configured:"),
            &[
                "Keep the current configuration",
                "Replace with new configuration",
                "Add another connection",
                "Skip",
            ],
        )?;
        match choice {
            0 => ConnectorAction::Keep,
            1 => ConnectorAction::Replace(idx),
            2 => ConnectorAction::Add,
            _ => ConnectorAction::Skip,
        }
    } else {
        say!();
        say!("  Existing connections:");
        for &idx in existing_indices {
            say!(
                "    • {} ({})",
                cfg.connections[idx].id,
                cfg.connections[idx].connector_type
            );
        }
        let choice = select(
            &format!(
                "You have {} {name} connections configured:",
                existing_indices.len()
            ),
            &[
                "Keep all current connections",
                "Add another connection",
                "Skip",
            ],
        )?;
        match choice {
            0 => ConnectorAction::Keep,
            1 => ConnectorAction::Add,
            _ => ConnectorAction::Skip,
        }
    })
}

/// Where a connector setup puts the connection it builds.
pub(crate) enum SetupSlot {
    /// Append a new connection.
    New,
    /// Replace the existing connection at this index. The old connection
    /// stays in place until the new one is complete, so a setup that is
    /// skipped or fails half-way keeps it.
    Replace(usize),
}

/// Shared start of every connector setup: unless `add_only`, show the
/// existing connections of `connector_type` and ask what to do. `None` means
/// the user keeps or skips; the setup function then returns without changes.
pub(crate) fn begin_setup(
    cfg: &VoidConfig,
    connector_type: ConnectorType,
    label: &str,
    add_only: bool,
) -> anyhow::Result<Option<SetupSlot>> {
    if add_only {
        return Ok(Some(SetupSlot::New));
    }
    let existing: Vec<usize> = cfg
        .connections
        .iter()
        .enumerate()
        .filter(|(_, a)| a.connector_type == connector_type)
        .map(|(i, _)| i)
        .collect();
    Ok(match pick_connector_action(label, &existing, cfg)? {
        ConnectorAction::Skip | ConnectorAction::Keep => None,
        ConnectorAction::Replace(idx) => Some(SetupSlot::Replace(idx)),
        ConnectorAction::Add => Some(SetupSlot::New),
    })
}

/// Ask for the new connection's id until it is valid and unused (see
/// [`validate_connection_id`]). The proposed default is `default`, or
/// `default-2`, `default-3`, ... when that id is taken, so pressing Enter for
/// a second Gmail account no longer creates a duplicate `gmail`.
pub(crate) fn prompt_connection_id(
    cfg: &VoidConfig,
    slot: &SetupSlot,
    label: &str,
    default: &str,
) -> anyhow::Result<String> {
    let ignore = match slot {
        SetupSlot::Replace(idx) => Some(*idx),
        SetupSlot::New => None,
    };
    let suggested = free_connection_id(cfg, default, ignore);
    loop {
        let id = prompt_default(label, &suggested)?;
        match validate_connection_id(cfg, &id, ignore) {
            Ok(()) => return Ok(id),
            Err(e) => say!("  {e}"),
        }
    }
}

fn free_connection_id(cfg: &VoidConfig, base: &str, ignore: Option<usize>) -> String {
    std::iter::once(base.to_string())
        .chain((2..).map(|n| format!("{base}-{n}")))
        .find(|id| validate_connection_id(cfg, id, ignore).is_ok())
        .unwrap_or_else(|| base.to_string())
}

/// Shared end of every connector setup: store the finished connection.
pub(crate) fn finish_setup(cfg: &mut VoidConfig, slot: SetupSlot, connection: ConnectionConfig) {
    match slot {
        SetupSlot::New => cfg.connections.push(connection),
        SetupSlot::Replace(idx) => cfg.connections[idx] = connection,
    }
}

pub(crate) async fn authenticate_connection(
    connection: &ConnectionConfig,
    store_path: &Path,
) -> anyhow::Result<()> {
    let mut conn = connector_factory::build_connector(connection, store_path)?;
    let conn_mut = Arc::get_mut(&mut conn)
        .ok_or_else(|| anyhow::anyhow!("internal error: could not get mutable connector ref"))?;
    conn_mut.authenticate().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use void_core::config::empty_settings;

    fn cfg_with(ids: &[&str]) -> VoidConfig {
        let mut cfg = VoidConfig::default();
        for id in ids {
            cfg.connections.push(ConnectionConfig {
                id: id.to_string(),
                connector_type: ConnectorType::from_static(void_gmail::CONNECTOR_ID),
                ignore_conversations: vec![],
                settings: empty_settings(),
            });
        }
        cfg
    }

    #[test]
    fn second_account_default_is_not_a_duplicate() {
        let cfg = cfg_with(&["gmail", "gmail-2"]);
        super::super::prompt::script_input(&[""]);
        let id = prompt_connection_id(&cfg, &SetupSlot::New, "Connection name", "gmail").unwrap();
        assert_eq!(id, "gmail-3");
    }

    #[test]
    fn duplicate_and_path_ids_are_asked_again() {
        let cfg = cfg_with(&["work"]);
        super::super::prompt::script_input(&["work", "../x", "perso"]);
        let id = prompt_connection_id(&cfg, &SetupSlot::New, "Connection name", "gmail").unwrap();
        assert_eq!(id, "perso");
    }

    #[test]
    fn replacing_keeps_its_own_id_available() {
        let cfg = cfg_with(&["gmail"]);
        super::super::prompt::script_input(&[""]);
        let id =
            prompt_connection_id(&cfg, &SetupSlot::Replace(0), "Connection name", "gmail").unwrap();
        assert_eq!(id, "gmail");
    }
}
