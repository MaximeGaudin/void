use std::path::Path;

use void_core::config::VoidConfig;

use crate::connectors;
use crate::ui::say;

pub(crate) fn show_configuration(config_path: &Path, cfg: &VoidConfig) {
    say!("Config file: {}", config_path.display());
    say!("Store path:  {}", cfg.store_path().display());
    say!();

    say!("[sync]");
    for plugin in connectors::all() {
        if let Some(default) = plugin.default_poll_interval_secs {
            let secs = cfg.sync.poll_interval_secs(plugin.id, default);
            say!(
                "  {plugin_id}_poll_interval_secs = {secs}",
                plugin_id = plugin.id
            );
        }
    }
    say!(
        "  linkedin_backfill_days        = {}",
        cfg.sync.linkedin_backfill_days()
    );
    say!();

    if cfg.connections.is_empty() {
        say!("No connections configured.");
    } else {
        say!("Connections ({}):", cfg.connections.len());
        for acc in &cfg.connections {
            say!("  - {} ({})", acc.id, acc.connector_type);
            if !acc.ignore_conversations.is_empty() {
                say!("    ignore_conversations: {:?}", acc.ignore_conversations);
            }
            if let Some(plugin) = connectors::by_id(acc.connector_type.as_str()) {
                let mut out = String::new();
                if (plugin.show_config)(&acc.settings, &mut out).is_ok() && !out.is_empty() {
                    eprint!("{out}");
                }
            }
        }
    }
}

/// Open `config.toml` in `$VISUAL`/`$EDITOR` the `visudo` way: the editor
/// works on a private copy, which replaces the real file only if it parses.
/// On a parse error the user can edit again or discard the edit; the real
/// file is never left unparseable and `previous` is returned unchanged.
pub(crate) fn edit_config_file(
    config_path: &Path,
    previous: &VoidConfig,
) -> anyhow::Result<VoidConfig> {
    let edit_path = edit_copy_path(config_path);
    let original = std::fs::read(config_path).unwrap_or_default();
    void_core::config::write_secure(&edit_path, &original)?;

    let result = loop {
        if let Err(e) = run_editor(&edit_path) {
            break Err(e);
        }
        match apply_edited_config(config_path, &edit_path) {
            Ok(cfg) => break Ok(cfg),
            Err(e) => {
                say!();
                say!("  ✗ The edited config does not parse: {e}");
                say!("    {} was NOT changed.", config_path.display());
                // No `?`: the copy, which holds secrets, is deleted below.
                match super::prompt::select(
                    "What would you like to do?",
                    &["Edit again", "Discard my changes"],
                ) {
                    Ok(0) => {}
                    Err(e) if !e.is::<super::prompt::Back>() => break Err(e),
                    _ => {
                        say!("  Edit discarded.");
                        break Ok(previous.clone());
                    }
                }
            }
        }
    };
    let _ = std::fs::remove_file(&edit_path);
    result
}

fn edit_copy_path(config_path: &Path) -> std::path::PathBuf {
    let dir = config_path.parent().unwrap_or_else(|| Path::new("."));
    dir.join(format!(".void-config-edit-{}.toml", std::process::id()))
}

fn run_editor(path: &Path) -> anyhow::Result<()> {
    #[cfg(windows)]
    let fallback_editor = "notepad";
    #[cfg(not(windows))]
    let fallback_editor = "vi";

    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| fallback_editor.into());
    let status = std::process::Command::new(&editor).arg(path).status()?;
    if !status.success() {
        anyhow::bail!("Editor exited with status: {}", status);
    }
    Ok(())
}

/// Parse the edited copy; only if it is a valid config, move it over
/// `config_path`. On error `config_path` is left byte-for-byte unchanged.
pub(crate) fn apply_edited_config(config_path: &Path, edited: &Path) -> anyhow::Result<VoidConfig> {
    let cfg = VoidConfig::load(edited)?;
    std::fs::rename(edited, config_path)?;
    void_core::config::restrict_file(config_path)?;
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_edit_leaves_config_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let good = "[[connections]]\nid = \"slack\"\ntype = \"slack\"\napp_token = \"xapp\"\nuser_token = \"xoxp\"\n";
        std::fs::write(&config, good).unwrap();
        let edited = dir.path().join("edit.toml");
        std::fs::write(&edited, "[[connections]\nid = \"slack\"\n").unwrap();

        assert!(apply_edited_config(&config, &edited).is_err());
        assert_eq!(std::fs::read_to_string(&config).unwrap(), good);
    }

    #[test]
    fn valid_edit_replaces_config() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "").unwrap();
        let edited = dir.path().join("edit.toml");
        std::fs::write(
            &edited,
            "[[connections]]\nid = \"hn\"\ntype = \"hackernews\"\n",
        )
        .unwrap();

        let cfg = apply_edited_config(&config, &edited).unwrap();
        assert_eq!(cfg.connections.len(), 1);
        assert!(std::fs::read_to_string(&config)
            .unwrap()
            .contains("hackernews"));
        assert!(!edited.exists());
    }
}
