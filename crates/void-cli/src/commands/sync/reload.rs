//! Follow `config.toml` while the daemon runs.
//!
//! The daemon remembers the file's size and modification time and re-reads
//! it when they change, so `void mute`, a connection added by `void setup` or
//! a hand edit apply without `void sync --restart`. A `stat` every
//! [`CONFIG_CHECK_INTERVAL`] costs nothing next to a file-watcher dependency,
//! and also sees edits made by `scp`, editors that replace the file, and
//! other machines in remote-store setups.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use void_core::config::VoidConfig;
use void_core::db::Database;

/// How often the daemon looks at `config.toml`.
pub(super) const CONFIG_CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// Size and modification time of a file (`None` when it cannot be read).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct FileStamp(Option<(u64, Option<SystemTime>)>);

impl FileStamp {
    pub(super) fn of(path: &Path) -> Self {
        Self(
            std::fs::metadata(path)
                .ok()
                .map(|m| (m.len(), m.modified().ok())),
        )
    }
}

/// `ignore_conversations` patterns of every connection, by connection id.
pub(super) fn ignore_rules(cfg: &VoidConfig) -> HashMap<String, Vec<String>> {
    cfg.connections
        .iter()
        .map(|c| (c.id.clone(), c.ignore_conversations.clone()))
        .collect()
}

/// Make the database follow `cfg`'s mute patterns: new conversations are
/// muted when they are stored (see `Database::set_ignore_patterns`), existing
/// ones are reconciled now.
pub(super) fn apply_mute_rules(db: &Database, cfg: &VoidConfig) {
    let rules = ignore_rules(cfg);
    db.set_ignore_patterns(rules.clone());
    let mut sorted: Vec<_> = rules.into_iter().collect();
    sorted.sort();
    apply_ignore_rules(db, &sorted);
}

fn apply_ignore_rules(db: &Database, rules: &[(String, Vec<String>)]) {
    for (connection_id, patterns) in rules {
        match db.sync_ignore_conversations(connection_id, patterns) {
            Ok((muted, unmuted)) if muted > 0 || unmuted > 0 => {
                void_core::status!(
                    "[{connection_id}] applied mute list: {muted} muted, {unmuted} unmuted"
                );
                info!(
                    connection_id,
                    muted, unmuted, "synced conversation mute flags from config"
                );
            }
            Err(e) => {
                void_core::status!("[{connection_id}] failed to apply ignore patterns: {e}");
            }
            _ => {}
        }
    }
}

/// Watches one config file and hands each successfully parsed new version
/// to the caller.
pub(super) struct ConfigWatch {
    path: PathBuf,
    seen: FileStamp,
}

impl ConfigWatch {
    /// Start watching `path`; its current content counts as already seen.
    pub(super) fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            seen: FileStamp::of(path),
        }
    }

    /// The new config when the file changed since the last call. A file that
    /// no longer parses is reported once and ignored: the daemon keeps the
    /// last good configuration.
    pub(super) fn poll(&mut self) -> Option<VoidConfig> {
        let current = FileStamp::of(&self.path);
        if current == self.seen {
            return None;
        }
        self.seen = current;
        match VoidConfig::load(&self.path) {
            Ok(cfg) => {
                info!(path = %self.path.display(), "config.toml changed, reloaded");
                Some(cfg)
            }
            Err(e) => {
                warn!(path = %self.path.display(), error = %e, "config.toml changed but does not parse");
                void_core::status!(
                    "config.toml changed but cannot be read ({e}); keeping the previous configuration"
                );
                None
            }
        }
    }

    /// Call `on_change` with each new config until `cancel` fires.
    pub(super) async fn run(
        mut self,
        cancel: CancellationToken,
        mut on_change: impl FnMut(VoidConfig),
    ) {
        let mut interval = tokio::time::interval(CONFIG_CHECK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    if let Some(cfg) = self.poll() {
                        on_change(cfg);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use void_core::models::{Conversation, ConversationKind};

    fn conversation(id: &str, name: &str) -> Conversation {
        Conversation {
            id: id.into(),
            connection_id: "slack".into(),
            connector: "slack".into(),
            external_id: format!("ext-{id}"),
            name: Some(name.into()),
            kind: ConversationKind::Channel,
            last_message_at: None,
            unread_count: 0,
            is_muted: false,
            metadata: None,
        }
    }

    fn config(patterns: &str) -> String {
        format!("[[connections]]\nid = \"slack\"\ntype = \"slack\"\nignore_conversations = [{patterns}]\n")
    }

    fn write(path: &Path, content: &str) {
        std::fs::write(path, content).unwrap();
        // Make the change visible even on file systems with coarse mtimes.
        let f = std::fs::File::options().write(true).open(path).unwrap();
        f.set_modified(SystemTime::now() + Duration::from_secs(5))
            .unwrap();
    }

    #[test]
    fn watch_reports_changes_once_and_skips_unparseable_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        write(&path, &config(""));
        let mut watch = ConfigWatch::new(&path);
        assert!(watch.poll().is_none(), "unchanged file");

        write(&path, &config("\"random\""));
        let cfg = watch.poll().expect("changed file is reloaded");
        assert_eq!(cfg.connections[0].ignore_conversations, ["random"]);
        assert!(watch.poll().is_none(), "reported once");

        write(&path, "[[connections]\nbroken");
        assert!(watch.poll().is_none(), "unparseable file is ignored");
    }

    /// Regression for the 120 s reconcile that undid `void mute`: the daemon
    /// now follows the file, and a message arriving in a conversation muted
    /// by another process does not unmute it.
    #[test]
    fn mute_from_another_process_survives_the_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        write(&path, &config(""));
        let db = Database::open_in_memory().unwrap();
        let daemon_cfg = VoidConfig::load(&path).unwrap();
        apply_mute_rules(&db, &daemon_cfg);
        let mut watch = ConfigWatch::new(&path);

        let conv = conversation("c1", "random");
        db.upsert_conversation(&conv).unwrap();
        assert!(!db.get_conversation("c1").unwrap().unwrap().is_muted);

        // `void mute random` in another process: config, then database.
        write(&path, &config("\"random\""));
        db.sync_ignore_conversations("slack", &["random".into()])
            .unwrap();
        // A new message arrives before the daemon looks at the file.
        db.upsert_conversation(&conv).unwrap();
        assert!(db.get_conversation("c1").unwrap().unwrap().is_muted);

        // The daemon picks the change up; a conversation created afterwards
        // and matching the pattern is muted on insert.
        apply_mute_rules(&db, &watch.poll().expect("reload"));
        assert!(db.get_conversation("c1").unwrap().unwrap().is_muted);
        db.upsert_conversation(&conversation("c2", "random-2"))
            .unwrap();
        assert!(db.get_conversation("c2").unwrap().unwrap().is_muted);

        // `void mute --unmute` is not re-muted either.
        write(&path, &config(""));
        db.sync_ignore_conversations("slack", &[]).unwrap();
        apply_mute_rules(&db, &watch.poll().expect("reload"));
        assert!(!db.get_conversation("c1").unwrap().unwrap().is_muted);
    }
}
