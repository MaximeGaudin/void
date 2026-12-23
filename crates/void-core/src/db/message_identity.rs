//! Per-message identity changes needed by connectors: delete one message
//! (remote deletion) and re-key one message (identity format migration).

use rusqlite::{params, OptionalExtension, TransactionBehavior};

use super::Database;
use crate::error::DbError;

impl Database {
    /// Delete the message stored under `(connection_id, external_id)`.
    /// Returns `true` if a row was removed.
    pub fn delete_message_by_external_id(
        &self,
        connection_id: &str,
        external_id: &str,
    ) -> Result<bool, DbError> {
        let conn = self.conn()?;
        let id: Option<String> = conn
            .query_row(
                "SELECT id FROM messages WHERE connection_id = ?1 AND external_id = ?2",
                params![connection_id, external_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(id) = id else {
            return Ok(false);
        };
        conn.execute(
            "DELETE FROM snoozes WHERE group_key = ?1 AND message_id = ?1",
            params![id],
        )?;
        Ok(conn.execute("DELETE FROM messages WHERE id = ?1", params![id])? > 0)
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
            let senders = conn
                .prepare("SELECT DISTINCT sender FROM messages WHERE connection_id = ?1")?
                .query_map(params![connection_id], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            let mut changed = 0;
            for sender in senders {
                if let Some(name) = name(&sender) {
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
                params![old_id, new_id],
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
            params![old_id, kept],
        )?;
        tx.execute("DELETE FROM snoozes WHERE group_key = ?1", params![old_id])?;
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
