//! Per-message identity changes needed by connectors: delete one message
//! (remote deletion) and re-key one message (identity format migration).

use std::collections::HashMap;

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use super::Database;
use crate::error::DbError;
use crate::models::Snooze;

/// Key of the snooze of a message without context.
fn own_key(message_id: &str) -> String {
    Snooze::group_key_for(message_id, None)
}

impl Database {
    /// Delete the message stored under `(connection_id, external_id)`.
    /// and the snooze it leaves without any message. Returns `true` if a row
    /// was removed.
    pub fn delete_message_by_external_id(
        &self,
        connection_id: &str,
        external_id: &str,
    ) -> Result<bool, DbError> {
        super::in_immediate_tx(&*self.conn()?, |conn| {
            let found: Option<(String, Option<String>)> = conn
                .query_row(
                    "SELECT id, context_id FROM messages
                     WHERE connection_id = ?1 AND external_id = ?2",
                    params![connection_id, external_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((id, context_id)) = found else {
                return Ok(false);
            };
            conn.execute("DELETE FROM messages WHERE id = ?1", params![id])?;
            conn.execute(
                "DELETE FROM snoozes WHERE group_key = ?1
                    OR (context_id = ?2
                        AND NOT EXISTS (SELECT 1 FROM messages WHERE context_id = ?2))",
                params![own_key(&id), context_id],
            )?;
            Ok(true)
        })
    }

    /// Set the display name of the senders of a connection. `name` maps a
    /// sender id to its name, or `None` to leave its messages alone. Returns
    /// the number of messages changed.
    pub fn update_sender_names(
        &self,
        connection_id: &str,
        name: impl Fn(&str) -> Option<String>,
    ) -> Result<usize, DbError> {
        super::in_immediate_tx(&*self.conn()?, |conn| {
            let mut changed = 0;
            for (sender, stored) in values_by_sender(conn, connection_id, "sender_name")? {
                if let Some(name) = name(&sender).filter(|n| differs(&stored, Some(n))) {
                    changed += conn.execute(
                        "UPDATE messages SET sender_name = ?3
                         WHERE connection_id = ?1 AND sender = ?2 AND sender_name IS NOT ?3",
                        params![connection_id, sender, name],
                    )?;
                }
            }
            Ok(changed)
        })
    }

    /// Sender ids of a connection, the most recent writer first.
    pub fn list_senders(&self, connection_id: &str) -> Result<Vec<String>, DbError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT sender FROM messages WHERE connection_id = ?1
             GROUP BY sender ORDER BY MAX(timestamp) DESC, sender",
        )?;
        let rows = stmt.query_map(params![connection_id], |r| r.get(0))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Set (or clear, with `None`) the profile picture of `senders` on all
    /// their messages. Returns the number of messages changed.
    pub fn set_sender_avatar(
        &self,
        connection_id: &str,
        senders: &[String],
        url: Option<&str>,
    ) -> Result<usize, DbError> {
        super::in_immediate_tx(&*self.conn()?, |conn| {
            let mut changed = 0;
            for sender in senders {
                changed += conn.execute(
                    "UPDATE messages SET sender_avatar_url = ?3
                     WHERE connection_id = ?1 AND sender = ?2 AND sender_avatar_url IS NOT ?3",
                    params![connection_id, sender, url],
                )?;
            }
            Ok(changed)
        })
    }

    /// [`Self::set_sender_avatar`] for many senders, each with its picture.
    /// Reads the messages once, then writes only to the senders whose picture
    /// changed.
    pub fn set_sender_avatars(
        &self,
        connection_id: &str,
        avatars: &[(&str, Option<&str>)],
    ) -> Result<usize, DbError> {
        if avatars.is_empty() {
            return Ok(0);
        }
        let stored = values_by_sender(&*self.conn()?, connection_id, "sender_avatar_url")?;
        let mut changed = 0;
        for (sender, url) in avatars {
            if stored.get(*sender).is_some_and(|s| differs(s, *url)) {
                changed += self.set_sender_avatar(connection_id, &[sender.to_string()], *url)?;
            }
        }
        Ok(changed)
    }

    /// Give a stored message a new `id`, `external_id` and `reply_to_id`
    /// (snoozes keyed on the message follow it). Returns `false` when
    /// `old_id` does not exist or the new identity is already taken.
    pub fn rekey_message(
        &self,
        old_id: &str,
        new_id: &str,
        new_external_id: &str,
        reply_to_id: Option<&str>,
    ) -> Result<bool, DbError> {
        let mut conn = self.conn()?;
        // Take the write lock up front: a transaction that starts by reading
        // fails at once with "database is locked", whatever the busy timeout,
        // when another connection commits between its read and its write.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let taken: bool = tx
            .query_row(
                "SELECT 1 FROM messages m, messages o
                 WHERE o.id = ?1 AND m.id != ?1
                   AND (m.id = ?2 OR (m.connection_id = o.connection_id AND m.external_id = ?3))",
                params![old_id, new_id, new_external_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if taken {
            return Ok(false);
        }
        let changed = tx.execute(
            "UPDATE messages SET id = ?2, external_id = ?3, reply_to_id = ?4 WHERE id = ?1",
            params![old_id, new_id, new_external_id, reply_to_id],
        )?;
        if changed > 0 && old_id != new_id {
            tx.execute(
                "UPDATE snoozes SET group_key = ?2 WHERE group_key = ?1",
                params![own_key(old_id), own_key(new_id)],
            )?;
            tx.execute(
                "UPDATE snoozes SET message_id = ?2 WHERE message_id = ?1",
                params![old_id, new_id],
            )?;
            tx.execute(
                "UPDATE scheduled_messages SET reply_to = ?2 WHERE reply_to = ?1",
                params![old_id, new_id],
            )?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Drop `old_id`, a second copy of the message stored under
    /// `new_external_id` on the same connection. What the user did to the old
    /// copy (archived, saved, snoozed) is carried over to the kept one.
    /// Returns `false`, changing nothing, when either row is missing.
    pub fn merge_duplicate_message(
        &self,
        old_id: &str,
        new_external_id: &str,
    ) -> Result<bool, DbError> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let kept: Option<(String, String)> = tx
            .query_row(
                "SELECT m.id, m.connection_id FROM messages m, messages o
                 WHERE o.id = ?1 AND m.id != ?1
                   AND m.connection_id = o.connection_id AND m.external_id = ?2",
                params![old_id, new_external_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((kept, connection)) = kept else {
            return Ok(false);
        };
        tx.execute(
            "UPDATE messages SET
                 is_archived = MAX(is_archived, (SELECT is_archived FROM messages WHERE id = ?1)),
                 is_saved = MAX(is_saved, (SELECT is_saved FROM messages WHERE id = ?1)),
                 is_from_me = COALESCE(is_from_me, (SELECT is_from_me FROM messages WHERE id = ?1))
             WHERE id = ?2",
            params![old_id, kept],
        )?;
        tx.execute(
            "UPDATE OR IGNORE snoozes SET group_key = ?2 WHERE group_key = ?1",
            params![own_key(old_id), own_key(&kept)],
        )?;
        tx.execute(
            "DELETE FROM snoozes WHERE group_key = ?1",
            params![own_key(old_id)],
        )?;
        tx.execute(
            "UPDATE snoozes SET message_id = ?2 WHERE message_id = ?1",
            params![old_id, kept],
        )?;
        tx.execute(
            "UPDATE scheduled_messages SET reply_to = ?2 WHERE reply_to = ?1",
            params![old_id, kept],
        )?;
        tx.execute("DELETE FROM messages WHERE id = ?1", params![old_id])?;
        super::changes::log_reset(&tx, Some(&connection))?;
        tx.commit()?;
        Ok(true)
    }
}

/// The different values of `column` in the messages of each sender. There is
/// no index on the sender: looking them up one by one reads every message of
/// the connection each time.
fn values_by_sender(
    conn: &Connection,
    connection_id: &str,
    column: &str,
) -> Result<HashMap<String, Vec<Option<String>>>, DbError> {
    let mut out: HashMap<String, Vec<Option<String>>> = HashMap::new();
    let mut stmt = conn.prepare(&format!(
        "SELECT DISTINCT sender, {column} FROM messages WHERE connection_id = ?1"
    ))?;
    let mut rows = stmt.query(params![connection_id])?;
    while let Some(row) = rows.next()? {
        out.entry(row.get(0)?).or_default().push(row.get(1)?);
    }
    Ok(out)
}

/// Whether a message of a sender has another value than `wanted`.
fn differs(stored: &[Option<String>], wanted: Option<&str>) -> bool {
    stored.iter().any(|value| value.as_deref() != wanted)
}

#[cfg(test)]
mod tests {
    use crate::db::Database;
    use crate::models::{Conversation, ConversationKind, Message};

    fn seed(db: &Database, id: &str, external_id: &str) {
        db.upsert_conversation(&Conversation {
            id: "c-1".into(),
            connection_id: "c".into(),
            connector: "telegram".into(),
            external_id: "chat".into(),
            name: None,
            kind: ConversationKind::Dm,
            last_message_at: None,
            unread_count: None,
            is_muted: false,
            metadata: None,
        })
        .unwrap();
        db.upsert_message(&Message {
            id: id.into(),
            conversation_id: "c-1".into(),
            connection_id: "c".into(),
            connector: "telegram".into(),
            external_id: external_id.into(),
            sender: "s".into(),
            sender_name: None,
            sender_avatar_url: None,
            body: Some("hello world".into()),
            timestamp: 1,
            synced_at: None,
            is_archived: false,
            is_saved: false,
            reply_to_id: None,
            media_type: None,
            metadata: None,
            context_id: None,
            context: None,
            is_from_me: None,
            is_read: None,
            mentions: None,
        })
        .unwrap();
    }

    #[test]
    fn delete_by_external_id_removes_only_that_row() {
        let db = Database::open_in_memory().unwrap();
        seed(&db, "c-1", "e1");
        seed(&db, "c-2", "e2");
        assert!(db.delete_message_by_external_id("c", "e1").unwrap());
        assert!(!db.delete_message_by_external_id("c", "e1").unwrap());
        assert!(db.get_message("c-1").unwrap().is_none());
        assert!(db.get_message("c-2").unwrap().is_some());
    }

    /// One read of the messages, whatever the number of senders: it took one
    /// per sender, every ten minutes, to change nothing.
    #[test]
    fn pictures_already_shown_are_not_written_again() {
        let db = Database::open_in_memory().unwrap();
        for n in 0..3 {
            seed(&db, &format!("m{n}"), &format!("e{n}"));
        }
        let run = |sql: &str| db.conn().unwrap().execute(sql, []).unwrap();
        run("UPDATE messages SET sender = 'x' WHERE id = 'm2'");
        let set = |url| db.set_sender_avatars("c", &[("s", url), ("x", None), ("gone", url)]);
        assert_eq!(set(Some("https://a")).unwrap(), 2);
        assert_eq!(set(Some("https://a")).unwrap(), 0);
        // A message stored since has none yet.
        seed(&db, "m3", "e3");
        run(
            "CREATE TRIGGER once BEFORE UPDATE ON messages WHEN old.id != 'm3'
             BEGIN SELECT RAISE(ABORT, 'written again'); END",
        );
        assert_eq!(set(Some("https://a")).unwrap(), 1);
        run("DROP TRIGGER once");
        assert_eq!(set(None).unwrap(), 3);

        let name = |s: &str| (s == "s").then(|| "Sam".to_string());
        assert_eq!(db.update_sender_names("c", name).unwrap(), 3);
        assert_eq!(db.update_sender_names("c", name).unwrap(), 0);
    }

    fn snooze(db: &Database, id: &str) {
        let msg = db.get_message_exact(id).unwrap().unwrap();
        db.snooze_message(&msg, 1, 1_000).unwrap();
    }

    fn active(db: &Database) -> Vec<(String, String)> {
        let active = db.list_active_snoozes().unwrap().into_iter();
        active.map(|s| (s.group_key, s.message_id)).collect()
    }

    #[test]
    fn a_snooze_follows_its_message() {
        let db = Database::open_in_memory().unwrap();
        for (id, external_id) in [("old", "e1"), ("dup", "e2"), ("kept", "e3")] {
            seed(&db, id, external_id);
        }
        snooze(&db, "old");
        assert!(db.rekey_message("old", "new", "e9", None).unwrap());
        assert_eq!(active(&db), [("msg:new".into(), "new".into())]);
        let new = db.get_message_exact("new").unwrap().unwrap();
        assert!(db.snooze_for_message(&new).unwrap().is_some());

        assert!(db.delete_message_by_external_id("c", "e9").unwrap());
        assert!(active(&db).is_empty());

        snooze(&db, "dup");
        assert!(db.merge_duplicate_message("dup", "e3").unwrap());
        assert_eq!(active(&db), [("msg:kept".into(), "kept".into())]);
    }

    #[test]
    fn the_snooze_of_a_group_goes_with_its_last_message() {
        let db = Database::open_in_memory().unwrap();
        for (id, external_id) in [("a", "e1"), ("b", "e2")] {
            seed(&db, id, external_id);
        }
        let conn = db.conn().unwrap();
        conn.execute("UPDATE messages SET context_id = 'x'", [])
            .unwrap();
        drop(conn);
        snooze(&db, "a");
        db.delete_message_by_external_id("c", "e1").unwrap();
        assert_eq!(active(&db).len(), 1);
        db.delete_message_by_external_id("c", "e2").unwrap();
        assert!(active(&db).is_empty());
    }

    #[test]
    fn rekey_survives_another_connection_writing() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("void.db");
        let db = Database::open(&path).unwrap();
        for i in 0..300 {
            seed(&db, &format!("c-{i}"), &format!("e{i}"));
        }
        let other = Database::open(&path).unwrap();
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut n = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    n += 1;
                    other.set_sync_state("x", "n", &n.to_string()).unwrap();
                    // Leaves the lock free between two writes: without a pause
                    // a loaded machine starves the other side past its timeout.
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
            });
            let results: Vec<_> = (0..300)
                .map(|i| {
                    db.rekey_message(&format!("c-{i}"), &format!("n-{i}"), &format!("x{i}"), None)
                })
                .collect();
            stop.store(true, Ordering::Relaxed);
            for r in results {
                assert!(r.unwrap());
            }
        });
    }

    #[test]
    fn merge_duplicate_keeps_archived_and_saved_state() {
        let db = Database::open_in_memory().unwrap();
        seed(&db, "old", "e1");
        seed(&db, "new", "ex1");
        db.conn()
            .unwrap()
            .execute(
                "UPDATE messages SET is_archived = 1, is_saved = 1 WHERE id = 'old'",
                [],
            )
            .unwrap();
        assert!(!db.merge_duplicate_message("old", "absent").unwrap());
        assert!(db.merge_duplicate_message("old", "ex1").unwrap());
        assert!(db.get_message("old").unwrap().is_none());
        let kept = db.get_message("new").unwrap().unwrap();
        assert!(kept.is_archived && kept.is_saved);
        assert!(!db.merge_duplicate_message("old", "ex1").unwrap());
    }

    #[test]
    fn rekey_moves_identity_and_refuses_collisions() {
        let db = Database::open_in_memory().unwrap();
        seed(&db, "c-1", "e1");
        seed(&db, "c-2", "e2");
        assert!(db.rekey_message("c-1", "c-x-1", "ex1", Some("r")).unwrap());
        let moved = db.get_message("c-x-1").unwrap().unwrap();
        assert_eq!(moved.external_id, "ex1");
        assert_eq!(moved.reply_to_id.as_deref(), Some("r"));
        assert!(db.get_message("c-1").unwrap().is_none());
        // Target identity already used by another row.
        assert!(!db.rekey_message("c-2", "c-x-1", "e9", None).unwrap());
        assert!(!db.rekey_message("c-2", "c-9", "ex1", None).unwrap());
        assert!(!db.rekey_message("missing", "m", "m", None).unwrap());
    }
}
