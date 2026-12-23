use std::path::{Path, PathBuf};

use tracing::warn;

use crate::error::HookError;

use super::model::Hook;

pub fn hooks_dir() -> PathBuf {
    hooks_dir_for(&crate::config::default_config_path())
}

/// Hooks live in a `hooks/` directory next to the config file in use, so a
/// daemon or proxied command started with `--config <path>` reads the same set.
pub fn hooks_dir_for(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .map(|path| path.join("hooks"))
        .unwrap_or_else(|| PathBuf::from(".config/void/hooks"))
}

/// Paths of hook definition files (`*.toml`) in `dir`, sorted by name.
pub fn hook_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("toml"))
        .collect();
    files.sort();
    files
}

pub fn slugify(name: &str) -> String {
    name.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// Every valid hook in `dir` with the file it was loaded from, sorted by
/// path. Invalid files are skipped with a warning; two files whose hooks
/// share a name (after [`slugify`]) are both returned, with a warning.
pub fn load_hook_files(dir: &Path) -> Vec<(PathBuf, Hook)> {
    let mut loaded: Vec<(PathBuf, Hook)> = Vec::new();
    for path in hook_files(dir) {
        match std::fs::read_to_string(&path) {
            Ok(content) => match toml::from_str::<Hook>(&content) {
                Ok(mut hook) => {
                    // Agents are given the name in a variable, and runs are
                    // logged and found by it: one spelling everywhere.
                    hook.name = hook.name.trim().to_string();
                    if let Err(e) = hook.validate() {
                        warn!(path = %path.display(), "hook will not run: {e}");
                    }
                    for key in unknown_trigger_keys(&content, &hook) {
                        warn!(path = %path.display(), "unknown key `{key}` in [trigger] is ignored");
                    }
                    for key in unknown_top_level_keys(&content) {
                        warn!(path = %path.display(), "unknown key `{key}` is ignored");
                    }
                    let slug = slugify(&hook.name);
                    if let Some((other, _)) = loaded.iter().find(|(_, h)| slugify(&h.name) == slug)
                    {
                        warn!(
                            path = %path.display(),
                            other = %other.display(),
                            "two hook files define the hook '{}'", hook.name
                        );
                    }
                    loaded.push((path, hook));
                }
                Err(e) => warn!(path = %path.display(), "invalid hook file: {e}"),
            },
            Err(e) => warn!(path = %path.display(), "cannot read hook file: {e}"),
        }
    }
    loaded
}

/// Keys and sections a hook file does not have: a misspelled `[permissions]`
/// would otherwise go unnoticed.
fn unknown_top_level_keys(content: &str) -> Vec<String> {
    const KNOWN: &[&str] = &[
        "name",
        "enabled",
        "max_turns",
        "timeout_secs",
        "max_message_age_secs",
        "agent",
        "extra_args",
        "runner",
        "active_window",
        "permissions",
        "trigger",
        "prompt",
    ];
    let keys = content.parse::<toml::Table>().unwrap_or_default();
    keys.into_iter()
        .map(|(key, _)| key)
        .filter(|key| !KNOWN.contains(&key.as_str()))
        .collect()
}

/// Keys of `[trigger]` that `hook` did not take from its file: a misspelled
/// filter would otherwise silently widen the hook.
fn unknown_trigger_keys(content: &str, hook: &Hook) -> Vec<String> {
    let known = toml::Table::try_from(&hook.trigger).unwrap_or_default();
    content
        .parse::<toml::Table>()
        .ok()
        .and_then(|mut file| match file.remove("trigger") {
            Some(toml::Value::Table(trigger)) => Some(trigger),
            _ => None,
        })
        .unwrap_or_default()
        .into_iter()
        .map(|(key, _)| key)
        .filter(|key| !known.contains_key(key))
        .collect()
}

/// Every valid hook in `dir`, sorted by file name.
pub fn load_hooks(dir: &Path) -> Vec<Hook> {
    load_hook_files(dir).into_iter().map(|(_, h)| h).collect()
}

/// Write `hook` to `<dir>/<slug(name)>.toml`, replacing that file.
///
/// Prefer [`create_hook`] for new hooks and [`update_hook_enabled`] for
/// existing ones: both write to the file a hook actually lives in.
pub fn save_hook(dir: &Path, hook: &Hook) -> Result<(), HookError> {
    let slug = slugify(&hook.name);
    if slug.is_empty() {
        return Err(empty_slug(&hook.name));
    }
    write_hook(&dir.join(format!("{slug}.toml")), hook)
}

/// Create a new hook file for `hook` and return its path.
///
/// Fails when the name has no letter or digit, or when a hook with the same
/// name (after [`slugify`]) or the target file already exists, unless
/// `force` is set; with `force` the existing hook's file is replaced.
pub fn create_hook(dir: &Path, hook: &Hook, force: bool) -> Result<PathBuf, HookError> {
    let slug = slugify(&hook.name);
    if slug.is_empty() {
        return Err(empty_slug(&hook.name));
    }
    let existing = match find_hook_file(dir, &hook.name) {
        Ok(found) => Some(found),
        Err(HookError::NotFound(_)) => None,
        Err(e) => return Err(e),
    };
    let path = match existing {
        Some((path, _)) if force => path,
        Some((path, found)) => {
            return Err(HookError::Other(format!(
                "a hook named '{}' already exists in {} (use --force to replace it)",
                found.name,
                path.display()
            )))
        }
        None => {
            let path = dir.join(format!("{slug}.toml"));
            if path.exists() && !force {
                return Err(HookError::Other(format!(
                    "{} already exists (use --force to replace it)",
                    path.display()
                )));
            }
            path
        }
    };
    write_hook(&path, hook)?;
    Ok(path)
}

/// Replace the hook `name` by `hook`, in the file it was loaded from, and
/// return its path.
///
/// `hook` may carry another name, which must not be in use. A file named
/// after the former name is then renamed too. The content is replaced
/// atomically first, so a daemon following `dir` always loads exactly one
/// complete version.
pub fn replace_hook(dir: &Path, name: &str, hook: &Hook) -> Result<PathBuf, HookError> {
    let slug = slugify(&hook.name);
    if slug.is_empty() {
        return Err(empty_slug(&hook.name));
    }
    let (path, current) = find_hook_file(dir, name)?;
    let former = slugify(&current.name);
    if slug != former {
        if let Ok((other, found)) = find_hook_file(dir, &hook.name) {
            return Err(HookError::Other(format!(
                "a hook named '{}' already exists in {}",
                found.name,
                other.display()
            )));
        }
    }
    write_hook(&path, hook)?;
    let target = dir.join(format!("{slug}.toml"));
    let named_after_hook = path.file_stem().and_then(|s| s.to_str()) == Some(former.as_str());
    // The file name has no meaning: when it cannot follow, the edit is done.
    if slug != former
        && named_after_hook
        && !target.exists()
        && std::fs::rename(&path, &target).is_ok()
    {
        return Ok(target);
    }
    Ok(path)
}

fn empty_slug(name: &str) -> HookError {
    HookError::Other(format!(
        "invalid hook name '{name}': it needs at least one letter or digit"
    ))
}

fn write_hook(path: &Path, hook: &Hook) -> Result<(), HookError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let content = toml::to_string_pretty(hook).map_err(|e| HookError::Other(e.to_string()))?;
    crate::config::write_secure(path, content)?;
    Ok(())
}

/// Delete the file that defines the hook `name`. Returns `false` when no
/// hook has that name.
pub fn delete_hook(dir: &Path, name: &str) -> Result<bool, HookError> {
    match find_hook_file(dir, name) {
        Ok((path, _)) => {
            std::fs::remove_file(&path)?;
            Ok(true)
        }
        Err(HookError::NotFound(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// The hook named `name` (compared after [`slugify`]) and its file.
pub fn find_hook_file(dir: &Path, name: &str) -> Result<(PathBuf, Hook), HookError> {
    let slug = slugify(name);
    load_hook_files(dir)
        .into_iter()
        .find(|(_, h)| slugify(&h.name) == slug)
        .ok_or_else(|| HookError::NotFound(name.to_string()))
}

pub fn find_hook(dir: &Path, name: &str) -> Result<Hook, HookError> {
    find_hook_file(dir, name).map(|(_, h)| h)
}

/// Set `enabled` on the hook `name`, in the file it was loaded from.
/// Returns `false` when no hook has that name.
pub fn update_hook_enabled(dir: &Path, name: &str, enabled: bool) -> Result<bool, HookError> {
    match find_hook_file(dir, name) {
        Ok((path, mut hook)) => {
            hook.enabled = enabled;
            write_hook(&path, &hook)?;
            Ok(true)
        }
        Err(HookError::NotFound(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_hook_renames_the_file_unless_it_was_named_by_hand() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let hook = |name: &str| Hook::new(name, super::super::Trigger::new_message(None), "p");
        let names = || {
            let files = hook_files(dir);
            let name = |p: &PathBuf| p.file_name().unwrap().to_str().unwrap().to_string();
            files.iter().map(name).collect::<Vec<_>>()
        };
        create_hook(dir, &hook("one"), false).unwrap();
        replace_hook(dir, "one", &hook("Two")).unwrap();
        assert_eq!(names(), ["two.toml"]);
        assert_eq!(find_hook(dir, "two").unwrap().name, "Two");

        std::fs::rename(dir.join("two.toml"), dir.join("mine.toml")).unwrap();
        replace_hook(dir, "two", &hook("three")).unwrap();
        assert_eq!(names(), ["mine.toml"]);

        // A file that is not this hook's is never overwritten.
        create_hook(dir, &hook("four"), false).unwrap();
        std::fs::write(dir.join("five.toml"), "broken").unwrap();
        replace_hook(dir, "four", &hook("five")).unwrap();
        assert_eq!(names(), ["five.toml", "four.toml", "mine.toml"]);
        assert_eq!(std::fs::read(dir.join("five.toml")).unwrap(), b"broken");

        assert!(replace_hook(dir, "five", &hook("Three")).is_err());
        assert!(replace_hook(dir, "five", &hook("!!")).is_err());
        assert!(find_hook(dir, "five").is_ok());
    }

    /// `max_actions` and `answer_invitations` compare the name of the run
    /// with the one its agent was given, which has no outer space.
    #[test]
    fn a_name_is_loaded_without_outer_spaces() {
        let dir = tempfile::tempdir().unwrap();
        let hook = Hook::new(" pad ", super::super::Trigger::new_message(None), "p");
        create_hook(dir.path(), &hook, false).unwrap();
        assert_eq!(load_hooks(dir.path())[0].name, "pad");
    }

    #[test]
    fn misspelled_filters_are_found() {
        let file = |trigger: &str| {
            format!("name = \"h\"\n[trigger]\ntype = \"new_message\"\n{trigger}\n[prompt]\ntext = \"p\"\n")
        };
        let unknown =
            |content: &str| unknown_trigger_keys(content, &toml::from_str(content).unwrap());
        assert_eq!(unknown(&file("form = [\"a\"]")), ["form"]);
        let hook = file("") + "[permission]\ncommands = [\"inbox\"]\n";
        assert_eq!(unknown_top_level_keys(&hook), ["permission"]);
        let mut full = Hook::new("h", super::super::Trigger::new_message(None), "p");
        full.permissions.max_actions = Some(1);
        full.extra_args = vec!["x".into()];
        full.runner = super::super::Runner::Container(super::super::ContainerRunner::new("x"));
        full.active_window = Some(super::super::ActiveWindow {
            days: vec![super::super::Weekday::Mon],
            start: "08:00".into(),
            end: "09:00".into(),
            utc_offset_hours: None,
        });
        let full = toml::to_string(&full).unwrap();
        assert!(unknown_top_level_keys(&full).is_empty(), "{full}");
        assert!(unknown(&file("from = [\"a\"]\nmatch = \"x\"\nkind = [\"dm\"]")).is_empty());
    }
}
