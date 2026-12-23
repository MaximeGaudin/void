//! Pictures of senders whose service gives no link to them (iMessage,
//! Telegram). A message or conversation points at one with
//! `void-avatar:<hash>` where other connectors put a URL; `void avatar` reads
//! it back. They live in the database so that a remote client has them in its
//! snapshot, once each however many messages use them.

use rusqlite::{params, OptionalExtension};
use sha2::{Digest, Sha256};

use super::Database;
use crate::error::DbError;

/// Prefix of a reference to a stored picture.
pub const AVATAR_SCHEME: &str = "void-avatar:";
/// A larger picture is not a thumbnail and is not stored.
pub const MAX_AVATAR_BYTES: usize = 256 * 1024;

impl Database {
    /// Store a picture and return its reference, or `None` when it is empty
    /// or too large.
    pub fn save_avatar(&self, data: &[u8]) -> Result<Option<String>, DbError> {
        if data.is_empty() || data.len() > MAX_AVATAR_BYTES {
            return Ok(None);
        }
        let hash: String = Sha256::digest(data)
            .iter()
            .take(16)
            .map(|b| format!("{b:02x}"))
            .collect();
        self.conn()?.execute(
            "INSERT OR IGNORE INTO avatars (hash, data) VALUES (?1, ?2)",
            params![hash, data],
        )?;
        Ok(Some(format!("{AVATAR_SCHEME}{hash}")))
    }

    /// The picture behind a `void-avatar:` reference.
    pub fn get_avatar(&self, reference: &str) -> Result<Option<Vec<u8>>, DbError> {
        let Some(hash) = reference.strip_prefix(AVATAR_SCHEME) else {
            return Ok(None);
        };
        Ok(self
            .conn()?
            .query_row("SELECT data FROM avatars WHERE hash = ?1", [hash], |r| {
                r.get(0)
            })
            .optional()?)
    }

    /// Delete the pictures no message or conversation uses any more.
    pub fn prune_avatars(&self) -> Result<usize, DbError> {
        let conn = self.conn()?;
        let pruned = conn.execute(
            "DELETE FROM avatars WHERE ?1 || hash NOT IN (
                 SELECT sender_avatar_url FROM messages
                 WHERE sender_avatar_url LIKE ?1 || '%'
                 UNION
                 SELECT json_extract(metadata, '$.avatar_url') FROM conversations
                 WHERE metadata LIKE '%' || ?1 || '%' AND json_valid(metadata)
                   AND json_extract(metadata, '$.avatar_url') IS NOT NULL)",
            [AVATAR_SCHEME],
        )?;
        // What a connector remembers of a picture (`<photo id> void-avatar:…`)
        // is of no use without it.
        conn.execute(
            "DELETE FROM sync_state
             WHERE connection_id LIKE '%/avatar' AND instr(value, ?1) > 0
               AND substr(value, instr(value, ?1) + length(?1)) NOT IN (SELECT hash FROM avatars)",
            [AVATAR_SCHEME],
        )?;
        Ok(pruned)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::fixtures::*;
    use super::*;

    #[test]
    fn pictures_are_stored_once_and_dropped_when_unused() {
        let db = test_db();
        let conv = make_conversation("c1", "im", "X");
        db.upsert_conversation(&conv).unwrap();
        db.upsert_message(&make_message("m1", "c1", "im", "hi", 1))
            .unwrap();
        let sender = db.get_message("m1").unwrap().unwrap().sender;

        let a = db.save_avatar(b"jpeg a").unwrap().unwrap();
        assert_eq!(db.save_avatar(b"jpeg a").unwrap().unwrap(), a);
        let b = db.save_avatar(b"jpeg b").unwrap().unwrap();
        let unused = db.save_avatar(b"jpeg c").unwrap().unwrap();
        assert!(a.starts_with(AVATAR_SCHEME) && a != b);
        db.set_sender_avatar("im", &[sender], Some(&a)).unwrap();
        db.set_conversation_avatar("c1", Some(&b)).unwrap();

        for (peer, reference) in [("1", &a), ("2", &unused)] {
            db.set_sync_state("tg/avatar", peer, &format!("7 {reference}"))
                .unwrap();
        }
        assert_eq!(db.prune_avatars().unwrap(), 1);
        assert!(db.get_sync_state("tg/avatar", "1").unwrap().is_some());
        assert!(db.get_sync_state("tg/avatar", "2").unwrap().is_none());
        assert_eq!(db.get_avatar(&a).unwrap().unwrap(), b"jpeg a");
        assert!(db.get_avatar(&b).unwrap().is_some());
        assert!(db.get_avatar(&unused).unwrap().is_none());
        assert!(db
            .get_avatar("https://example.com/x.jpg")
            .unwrap()
            .is_none());
    }

    #[test]
    fn empty_and_oversized_pictures_are_not_stored() {
        let db = test_db();
        assert!(db.save_avatar(b"").unwrap().is_none());
        assert!(db
            .save_avatar(&vec![0; MAX_AVATAR_BYTES + 1])
            .unwrap()
            .is_none());
    }
}
