//! Per-message identity changes needed by connectors: delete one message
//! (remote deletion) and re-key one message (identity format migration).

use rusqlite::{params, OptionalExtension};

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
        let tx = conn.transaction()?;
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
        }
        tx.commit()?;
        Ok(changed > 0)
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
            unread_count: 0,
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
