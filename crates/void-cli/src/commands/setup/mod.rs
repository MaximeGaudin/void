//! Interactive setup wizard: per-connector flows, config inspection, and connection management.

pub(crate) mod auth;
pub(crate) mod calendar;
pub(crate) mod circleback;
mod config_ui;
pub(crate) mod connection_menu;
pub(crate) mod connection_ops;
pub(crate) mod github;
pub(crate) mod gmail;
pub(crate) mod googlenews;
pub(crate) mod hackernews;
pub(crate) mod imessage;
pub(crate) mod linkedin;
pub(crate) mod prompt;
pub(crate) mod reddit;
pub(crate) mod slack;
pub(crate) mod telegram;
pub(crate) mod whatsapp;
pub(crate) mod withings;
mod wizard;

#[cfg(test)]
mod tests;

use void_core::config::VoidConfig;

use crate::connectors;

use self::config_ui::{edit_config_file, show_configuration};
use self::connection_menu::{
    add_connection, reauthenticate_connection, remove_connection, rename_connection,
};
use self::prompt::select;
use self::wizard::{exit_setup, run_full_wizard};

pub async fn run() -> anyhow::Result<()> {
    crate::context::ensure_local_setup_allowed()?;
    let config_path = crate::context::client_config_path();

    // `context::init` has already created a default config if none existed,
    // so a load error here is a real parse error: report it, never replace
    // the file with defaults.
    let mut cfg = VoidConfig::load(&config_path)?;
    warn_invalid_connections(&cfg);
    let store_path = crate::context::store_path();
    std::fs::create_dir_all(&store_path)?;

    loop {
        show_menu_header(&cfg);

        let options = if cfg.connections.is_empty() {
            vec![
                "Run full setup wizard",
                "Add a connection",
                "Show configuration",
                "Edit config file",
                "Done",
            ]
        } else {
            vec![
                "Add a connection",
                "Remove a connection",
                "Rename a connection",
                "Re-authenticate a connection",
                "Show configuration",
                "Edit config file",
                "Run full setup wizard",
                "Done",
            ]
        };

        if cfg.connections.is_empty() {
            eprintln!("No connections configured yet. Run the full setup wizard to get started.");
            eprintln!();
        }

        let choice = select("What would you like to do?", &options)?;

        let action_idx = if cfg.connections.is_empty() {
            match choice {
                0 => 7, // Wizard
                1 => 1, // Add
                2 => 5, // Show
                3 => 6, // Edit
                4 => 8, // Done
                _ => continue,
            }
        } else {
            choice + 1
        };

        match action_idx {
            1 => {
                let result = add_connection(&mut cfg, &store_path).await;
                cfg.save(&config_path)?;
                match result {
                    Ok(()) => eprintln!("\nConfiguration saved."),
                    Err(e) if e.is::<prompt::StdinClosed>() => return Err(e),
                    Err(e) => eprintln!("\n  ✗ Setup failed: {e:#}"),
                }
            }
            2 => {
                if remove_connection(&mut cfg, &store_path)? {
                    cfg.save(&config_path)?;
                    eprintln!("\nConnection removed. Configuration saved.");
                }
            }
            3 => {
                if rename_connection(&mut cfg, &store_path)? {
                    cfg.save(&config_path)?;
                    eprintln!("\nConnection renamed. Configuration saved.");
                }
            }
            4 => {
                reauthenticate_connection(&mut cfg, &config_path, &store_path).await?;
            }
            5 => {
                show_configuration(&config_path, &cfg);
            }
            6 => {
                cfg = edit_config_file(&config_path, &cfg)?;
                warn_invalid_connections(&cfg);
            }
            7 => {
                run_full_wizard(&mut cfg, &store_path, &config_path).await?;
                // Wizard saves and may prompt for sync; loop continues
            }
            8 => {
                return exit_setup(&cfg).await;
            }
            _ => {}
        }

        eprintln!();
    }
}

fn warn_invalid_connections(cfg: &VoidConfig) {
    if let Err(e) = connectors::validate_all_connections(cfg) {
        eprintln!("Warning: invalid connection settings in config: {e}");
        eprintln!("Fix settings in config.toml or remove broken [[connections]] entries.");
        eprintln!();
    }
}

fn show_menu_header(cfg: &VoidConfig) {
    eprintln!("╔══════════════════════════════════════════════╗");
    eprintln!("║              Void — Setup                    ║");
    eprintln!("╚══════════════════════════════════════════════╝");
    eprintln!();

    if cfg.connections.is_empty() {
        eprintln!("Current connections: (none)");
    } else {
        eprintln!("Current connections:");
        for acc in &cfg.connections {
            eprintln!("  • {} ({})", acc.id, acc.connector_type);
        }
    }
    eprintln!();
}
