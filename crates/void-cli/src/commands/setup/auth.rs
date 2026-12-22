use std::path::Path;
use std::sync::Arc;

use void_core::config::{ConnectionConfig, VoidConfig};
use void_core::models::ConnectorType;

use super::prompt::{confirm_default_yes, select};
use crate::commands::connector_factory;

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
        eprintln!();
        eprintln!("  Existing connection: {} ({})", acc.id, acc.connector_type);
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
        eprintln!();
        eprintln!("  Existing connections:");
        for &idx in existing_indices {
            eprintln!(
                "    • {} ({})",
                cfg.connections[idx].id, cfg.connections[idx].connector_type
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
