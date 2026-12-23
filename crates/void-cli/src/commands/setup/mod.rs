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
pub(crate) mod ntfy;
pub(crate) mod prompt;
pub(crate) mod reddit;
pub(crate) mod slack;
pub(crate) mod telegram;
pub(crate) mod whatsapp;
pub(crate) mod withings;
mod wizard;

#[cfg(test)]
mod tests;

use void_core::config::{ConnectionConfig, VoidConfig};

use crate::connectors;

use self::config_ui::{edit_config_file, show_configuration};
use self::connection_menu::{
    add_connection, reauthenticate_connection, remove_connection, rename_connection,
};
use self::prompt::{back_is_no, select};
use self::wizard::{exit_setup, run_full_wizard};
use crate::ui::{self, say};

pub async fn run() -> anyhow::Result<()> {
    ui::use_pages();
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
        if !ui::interactive() {
            show_menu_header(&cfg);
        }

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

        if cfg.connections.is_empty() && !ui::interactive() {
            say!("No connections configured yet. Run the full setup wizard to get started.");
            say!();
        }

        let question = "What would you like to do?";
        let answer = if ui::interactive() {
            ui::home("setup", connection_lines(&cfg), question, &options)
        } else {
            select(question, &options)
        };
        let choice = match answer {
            Err(e) if e.is::<prompt::Back>() => options.len() - 1,
            other => other?,
        };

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
                ui::page("setup › Add a connection")?;
                let result = add_connection(&mut cfg, &store_path).await;
                cfg.save(&config_path)?;
                match result {
                    Ok(()) => say!("\nConfiguration saved."),
                    Err(e) if e.is::<prompt::StdinClosed>() => return Err(e),
                    Err(e) if e.is::<prompt::Back>() => {}
                    Err(e) => say!("\n  ✗ Setup failed: {e:#}"),
                }
            }
            2 => {
                ui::page("setup › Remove a connection")?;
                if back_is_no(remove_connection(&mut cfg, &store_path))? {
                    cfg.save(&config_path)?;
                    say!("\nConnection removed. Configuration saved.");
                }
            }
            3 => {
                ui::page("setup › Rename a connection")?;
                if back_is_no(rename_connection(&mut cfg, &store_path))? {
                    cfg.save(&config_path)?;
                    say!("\nConnection renamed. Configuration saved.");
                }
            }
            4 => {
                ui::page("setup › Re-authenticate")?;
                match reauthenticate_connection(&mut cfg, &config_path, &store_path).await {
                    Ok(()) => {}
                    Err(e) if e.is::<prompt::StdinClosed>() => return Err(e),
                    Err(e) if e.is::<prompt::Back>() => {}
                    Err(e) => say!("\n  ✗ Re-authentication failed: {e:#}"),
                }
            }
            5 => {
                ui::page("setup › Configuration")?;
                show_configuration(&config_path, &cfg);
            }
            6 => match edit_config_file(&config_path, &cfg) {
                Ok(edited) => {
                    cfg = edited;
                    warn_invalid_connections(&cfg);
                }
                Err(e) if e.is::<prompt::StdinClosed>() => return Err(e),
                Err(e) => say!("\n  ✗ {e:#}"),
            },
            7 => {
                run_full_wizard(&mut cfg, &store_path, &config_path).await?;
                // Wizard saves and may prompt for sync; loop continues
            }
            8 => {
                return exit_setup(&cfg).await;
            }
            _ => {}
        }

        say!();
    }
}

fn warn_invalid_connections(cfg: &VoidConfig) {
    if let Err(e) = connectors::validate_all_connections(cfg) {
        say!("Warning: invalid connection settings in config: {e}");
        say!("Fix settings in config.toml or remove broken [[connections]] entries.");
        say!();
    }
}

fn show_menu_header(cfg: &VoidConfig) {
    say!("╔══════════════════════════════════════════════╗");
    say!("║              Void — Setup                    ║");
    say!("╚══════════════════════════════════════════════╝");
    say!();

    if cfg.connections.is_empty() {
        say!("Current connections: (none)");
    } else {
        say!("Current connections:");
        list_connections(cfg);
    }
    say!();
}

fn list_connections(cfg: &VoidConfig) {
    if ui::styled() {
        for l in connection_lines(cfg) {
            eprintln!("{l}");
        }
        return;
    }
    for c in &cfg.connections {
        eprintln!("  • {} ({})", c.id, c.connector_type);
    }
}

fn connection_lines(cfg: &VoidConfig) -> Vec<String> {
    let names = cfg.connections.iter().map(|c| ui::width(&c.id)).max();
    let line = |c: &ConnectionConfig| {
        ui::connection_line(&c.id, c.connector_type.as_str(), names.unwrap_or(0))
    };
    match cfg.connections.is_empty() {
        true => vec![format!("{}No connections yet.", ui::MARGIN)],
        false => cfg.connections.iter().map(line).collect(),
    }
}
