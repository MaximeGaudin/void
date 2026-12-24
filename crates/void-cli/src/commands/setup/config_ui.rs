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
    let original = std::fs::read_to_string(config_path).unwrap_or_default();
    void_core::config::write_secure(&edit_path, &original)?;

    let result = loop {
        if let Err(e) = run_editor(&edit_path) {
            break Err(e);
        }
        match apply_edited_config(config_path, &original, &edit_path) {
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

    let set = |name: &str| std::env::var(name).ok().filter(|e| !e.trim().is_empty());
    let editor = set("VISUAL").or_else(|| set("EDITOR"));
    let editor = editor.unwrap_or_else(|| fallback_editor.into());
    let status = editor_command(&editor)
        .arg(path)
        .status()
        .map_err(|e| anyhow::anyhow!("cannot run the editor `{editor}`: {e}"))?;
    if !status.success() {
        anyhow::bail!("Editor exited with status: {}", status);
    }
    Ok(())
}

/// `$EDITOR` may hold arguments (`code --wait`): like git, let the shell read
/// it, unless it is the path of a program.
fn editor_command(editor: &str) -> std::process::Command {
    use std::process::Command;
    if Path::new(editor).is_file() {
        return Command::new(editor);
    }
    #[cfg(not(windows))]
    {
        let mut command = Command::new("sh");
        command.args(["-c", &format!("{editor} \"$@\""), editor]);
        command
    }
    #[cfg(windows)]
    {
        let mut words = editor.split_whitespace();
        let mut command = Command::new(words.next().unwrap_or(editor));
        command.args(words);
        command
    }
}

/// Parse the edited copy of `original`; only if it is a valid config, move it
/// over `config_path`. On error `config_path` is left byte-for-byte unchanged.
pub(crate) fn apply_edited_config(
    config_path: &Path,
    original: &str,
    edited: &Path,
) -> anyhow::Result<VoidConfig> {
    // For its migrations of former settings.
    VoidConfig::load(edited)?;
    // Not a rename: it would replace a `config_path` that is a link.
    let text = std::fs::read_to_string(edited)?;
    let cfg = VoidConfig::replace_edited(config_path, original, &text)?;
    let _ = std::fs::remove_file(edited);
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn an_editor_may_have_arguments_or_spaces_in_its_path() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("my editor");
        std::fs::write(&program, "#!/bin/sh\necho \"$#:$1\"\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run = |editor: &str| {
            let out = editor_command(editor).arg("a file").output().unwrap();
            String::from_utf8(out.stdout).unwrap()
        };
        let path = program.to_str().unwrap();
        assert_eq!(run(path), "1:a file\n");
        assert_eq!(run(&format!("'{path}' --wait")), "2:--wait\n");
    }

    #[cfg(unix)]
    #[test]
    fn an_edit_is_written_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let (target, link) = (dir.path().join("dotfile"), dir.path().join("config.toml"));
        std::fs::write(&target, "").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let edited = edit_copy_path(&link);
        std::fs::write(&edited, "[sync]\nretention_days = 3\n").unwrap();

        let cfg = apply_edited_config(&link, "", &edited).unwrap();
        assert_eq!(cfg.sync.retention_days(), 3);
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert!(std::fs::read_to_string(&target).unwrap().contains("= 3"));
        assert!(!edited.exists(), "the copy holds secrets");
    }

    #[test]
    fn invalid_edit_leaves_config_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let good = "[[connections]]\nid = \"slack\"\ntype = \"slack\"\napp_token = \"xapp\"\nuser_token = \"xoxp\"\n";
        std::fs::write(&config, good).unwrap();
        let edited = dir.path().join("edit.toml");
        std::fs::write(&edited, "[[connections]\nid = \"slack\"\n").unwrap();

        assert!(apply_edited_config(&config, "", &edited).is_err());
        assert_eq!(std::fs::read_to_string(&config).unwrap(), good);
    }

    /// The daemon stores the new token of Slack, whose former one is void.
    #[test]
    fn an_edit_keeps_what_the_daemon_wrote_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let slack = |token: &str, more: &str| {
            format!(
                "# mine\n[[connections]]\nid = \"s\"\ntype = \"slack\"\napp_token = \"xapp\"\n\
                 user_token = \"xoxp\"\nconfig_refresh_token = \"{token}\"\n{more}"
            )
        };
        std::fs::write(&config, slack("xoxe-2", "")).unwrap();
        let edited = dir.path().join("edit.toml");
        let more = "exclude_channels = [\"noise\"] # loud\n";
        std::fs::write(&edited, slack("xoxe-1", more)).unwrap();

        let cfg = apply_edited_config(&config, &slack("xoxe-1", ""), &edited).unwrap();
        let written = std::fs::read_to_string(&config).unwrap();
        assert_eq!(written, slack("xoxe-2", more));
        let token = cfg.connections[0].settings["config_refresh_token"].as_str();
        assert_eq!(token, Some("xoxe-2"));

        // Nor does it bring back a connection that was removed.
        std::fs::write(&edited, "# none\n").unwrap();
        apply_edited_config(&config, &slack("xoxe-1", ""), &edited).unwrap();
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "# none\n");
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

        let cfg = apply_edited_config(&config, "", &edited).unwrap();
        assert_eq!(cfg.connections.len(), 1);
        assert!(std::fs::read_to_string(&config)
            .unwrap()
            .contains("hackernews"));
        assert!(!edited.exists());
    }
}
