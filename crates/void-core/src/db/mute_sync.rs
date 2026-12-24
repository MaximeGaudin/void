//! Mute flags and sync_state / connection rename.

use rusqlite::{params, Connection, OptionalExtension};
use tracing::debug;

use super::Database;
use crate::config::conversation_matches_ignore;
use crate::error::DbError;
use crate::models::Conversation;

/// `sync_state` namespace: external id of a conversation -> that of the one
/// merged into it.
pub(super) fn merged_namespace(connection_id: &str) -> String {
    format!("{connection_id}/merged")
}

impl Database {
    pub fn update_conversation_mute(
        &self,
        conversation_id: &str,
        is_muted: bool,
    ) -> Result<bool, DbError> {
        update_conversation_mute(&*self.conn()?, conversation_id, is_muted)
    }

    /// Remember each connection's `ignore_conversations` patterns, so that
    /// [`upsert_conversation`](Self::upsert_conversation) mutes a matching
    /// conversation the moment it is stored. The sync daemon calls this at
    /// start and whenever `config.toml` changes, followed by
    /// [`sync_ignore_conversations`](Self::sync_ignore_conversations) for the
    /// rows that already exist. Connections absent from `rules` keep the
    /// flag the connector passes.
    pub fn set_ignore_patterns(&self, rules: std::collections::HashMap<String, Vec<String>>) {
        if let Ok(mut guard) = self.ignore_patterns.write() {
            *guard = rules;
        }
    }

    /// Whether `conv` matches its connection's `ignore_conversations`
    /// patterns, or `None` when the patterns of that connection are unknown.
    pub fn pattern_mute(&self, conv: &Conversation) -> Option<bool> {
        let guard = self.ignore_patterns.read().ok()?;
        let patterns = guard.get(&conv.connection_id)?;
        if conversation_matches_ignore(conv.name.as_deref(), &conv.external_id, patterns) {
            return Some(true);
        }
        if patterns.is_empty() {
            return Some(false);
        }
        let former = self
            .merged_external_id(&conv.connection_id, &conv.external_id)
            .ok()?;
        Some(former.is_some_and(|id| conversation_matches_ignore(None, &id, patterns)))
    }

    /// The external id of the conversation that was merged into the one with
    /// `external_id`, if any. `ignore_conversations` may still name it.
    pub fn merged_external_id(
        &self,
        connection_id: &str,
        external_id: &str,
    ) -> Result<Option<String>, DbError> {
        // `main.`: the handle of a hook does not show this namespace.
        self.conn()?
            .query_row(
                "SELECT value FROM main.sync_state WHERE connection_id = ?1 AND key = ?2",
                params![merged_namespace(connection_id), external_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Sync conversation mute flags from config ignore patterns for one
    /// connection, in one transaction. Returns `(newly_muted, newly_unmuted)`.
    pub fn sync_ignore_conversations(
        &self,
        connection_id: &str,
        patterns: &[String],
    ) -> Result<(usize, usize), DbError> {
        super::in_immediate_tx(&*self.conn()?, |conn| {
            sync_ignore_conversations(conn, connection_id, patterns)
        })
    }
}

fn update_conversation_mute(
    conn: &Connection,
    conversation_id: &str,
    is_muted: bool,
) -> Result<bool, DbError> {
    debug!(
        conversation_id,
        is_muted, "updating conversation mute state"
    );
    let updated = conn.execute(
        "UPDATE main.conversations SET is_muted = ?2 WHERE id = ?1",
        params![conversation_id, is_muted as i32],
    )?;
    Ok(updated > 0)
}

fn sync_ignore_conversations(
    conn: &Connection,
    connection_id: &str,
    patterns: &[String],
) -> Result<(usize, usize), DbError> {
    let mut stmt = conn.prepare(
        "SELECT c.id, c.name, c.external_id, c.is_muted, s.value FROM conversations c
         LEFT JOIN main.sync_state s ON s.connection_id = ?2 AND s.key = c.external_id
         WHERE c.connection_id = ?1",
    )?;
    let merged = merged_namespace(connection_id);
    let rows = stmt.query_map(params![connection_id, merged], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i32>(3)? != 0,
            row.get::<_, Option<String>>(4)?,
        ))
    })?;

    let mut newly_muted = 0;
    let mut newly_unmuted = 0;
    for row in rows {
        let (id, name, external_id, is_muted, former) = row?;
        let should_mute = conversation_matches_ignore(name.as_deref(), &external_id, patterns)
            || former.is_some_and(|id| conversation_matches_ignore(None, &id, patterns));
        if should_mute == is_muted {
            continue;
        }
        update_conversation_mute(conn, &id, should_mute)?;
        if should_mute {
            newly_muted += 1;
        } else {
            newly_unmuted += 1;
        }
    }

    if newly_muted > 0 || newly_unmuted > 0 {
        debug!(
            connection_id,
            newly_muted,
            newly_unmuted,
            "synced conversation mute flags from config ignore patterns"
        );
    }
    Ok((newly_muted, newly_unmuted))
}

impl Database {
    pub fn list_sync_states(&self) -> Result<Vec<(String, String, String)>, DbError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT connection_id, key, value FROM sync_state ORDER BY connection_id, key",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn get_sync_state(
        &self,
        connection_id: &str,
        key: &str,
    ) -> Result<Option<String>, DbError> {
        self.conn()?
            .query_row(
                "SELECT value FROM sync_state WHERE connection_id = ?1 AND key = ?2",
                params![connection_id, key],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// The value of `key` for each connection that has it, by connection id.
    /// `connection_filter` is a `--connection` value.
    pub fn sync_states_of_key(
        &self,
        key: &str,
        connection_filter: Option<&str>,
    ) -> Result<Vec<(String, String)>, DbError> {
        let conn = self.conn()?;
        let mut f = super::filter::Filter::new();
        f.bind(" AND key = ?", key.to_string()).connection(
            &conn,
            "connection_id",
            connection_filter,
        )?;
        let sql = format!(
            "SELECT connection_id, value FROM sync_state WHERE 1=1{} ORDER BY connection_id",
            f.sql()
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(f.params().as_slice(), |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Keep only the `sync_state` keys of `connection_id` that `keep` accepts.
    /// Returns the number of keys removed.
    pub fn retain_sync_state(
        &self,
        connection_id: &str,
        keep: impl Fn(&str) -> bool,
    ) -> Result<usize, DbError> {
        super::in_immediate_tx(&*self.conn()?, |conn| {
            let keys = conn
                .prepare("SELECT key FROM sync_state WHERE connection_id = ?1")?
                .query_map(params![connection_id], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            let mut removed = 0;
            for key in keys.iter().filter(|k| !keep(k)) {
                removed += conn.execute(
                    "DELETE FROM main.sync_state WHERE connection_id = ?1 AND key = ?2",
                    params![connection_id, key],
                )?;
            }
            Ok(removed)
        })
    }

    pub fn set_sync_state(
        &self,
        connection_id: &str,
        key: &str,
        value: &str,
    ) -> Result<(), DbError> {
        debug!(connection_id, key, "setting sync state");
        self.conn()?.execute(
            "INSERT INTO main.sync_state (connection_id, key, value) VALUES (?1, ?2, ?3)
         ON CONFLICT(connection_id, key) DO UPDATE SET value = excluded.value",
            params![connection_id, key, value],
        )?;
        Ok(())
    }
}

/// Rewrite a stored id that embeds the connection id `old` so that it embeds `new`.
///
/// Connectors build ids in two shapes: `{connection_id}-{native}` (most ids,
/// Gmail `context_id`s, calendar event ids) and `{prefix}_{connection_id}_{native}`
/// or `{prefix}_{connection_id}-{native}` (Telegram/Reddit/LinkedIn/... external
/// ids, WhatsApp and iMessage ids). Only that leading occurrence is replaced, never
/// an occurrence inside the native part. Returns `None` when `value` does not embed
/// `old` in one of those shapes.
pub(crate) fn rewrite_connection_in_id(value: &str, old: &str, new: &str) -> Option<String> {
    if let Some(rest) = value.strip_prefix(old) {
        if rest.starts_with('-') {
            return Some(format!("{new}{rest}"));
        }
    }
    let (prefix, rest) = value.split_once('_')?;
    if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    let tail = rest.strip_prefix(old)?;
    if tail.starts_with('_') || tail.starts_with('-') {
        return Some(format!("{prefix}_{new}{tail}"));
    }
    None
}

fn rewrite_opt(value: Option<String>, old: &str, new: &str) -> Option<String> {
    value.map(|v| rewrite_connection_in_id(&v, old, new).unwrap_or(v))
}

fn rewrite_or_keep(value: String, old: &str, new: &str) -> String {
    rewrite_connection_in_id(&value, old, new).unwrap_or(value)
}

/// Rename a connection everywhere in the database, atomically.
///
/// Rewrites `connection_id` and every id that embeds it (see
/// [`rewrite_connection_in_id`]) in `sync_state`, `conversations`, `messages`
/// (`id`, `conversation_id`, `external_id`, `context_id`, `reply_to_id`),
/// `events`, `snoozes`, `remote_changes`, `scheduled_messages`, `hook_actions` and `hook_logs.message_id`. Runs in one `BEGIN IMMEDIATE`
/// transaction with deferred foreign keys: on any error nothing is changed.
/// Refuses to rename onto a connection id that already has rows.
impl Database {
    pub fn rename_connection(&self, old_id: &str, new_id: &str) -> Result<(), DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        if old_id == new_id {
            return Ok(());
        }
        if new_id.is_empty() {
            return Err(DbError::Other("new connection id is empty".into()));
        }
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch("PRAGMA defer_foreign_keys = ON")?;

        for table in [
            "sync_state",
            "conversations",
            "messages",
            "events",
            "snoozes",
            "remote_changes",
            "scheduled_messages",
        ] {
            let in_use: bool = tx.query_row(
                &format!("SELECT EXISTS (SELECT 1 FROM {table} WHERE connection_id = ?1)"),
                params![new_id],
                |row| row.get(0),
            )?;
            if in_use {
                return Err(DbError::Other(format!(
                "cannot rename connection '{old_id}' to '{new_id}': '{new_id}' already has data in the database"
            )));
            }
        }

        // Also `<connection>/avatar`, `<connection>/jid-alias`...
        const SIDE_NAMESPACE: &str = "substr(connection_id, 1, length(?1) + 1) = ?1 || '/'";
        // Those of the new name, if any, were left by a former connection.
        tx.execute(
            &format!("DELETE FROM sync_state WHERE {SIDE_NAMESPACE}"),
            params![new_id],
        )?;
        tx.execute(
            &format!(
                "UPDATE sync_state SET connection_id = ?2 || substr(connection_id, length(?1) + 1)
                 WHERE connection_id = ?1 OR {SIDE_NAMESPACE}"
            ),
            params![old_id, new_id],
        )?;

        // conversations
        let rows: Vec<(i64, String, String)> = tx
            .prepare("SELECT rowid, id, external_id FROM conversations WHERE connection_id = ?1")?
            .query_map(params![old_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        {
            let mut upd = tx.prepare(
            "UPDATE conversations SET connection_id = ?2, id = ?3, external_id = ?4 WHERE rowid = ?1",
        )?;
            for (rowid, id, ext) in rows {
                upd.execute(params![
                    rowid,
                    new_id,
                    rewrite_or_keep(id, old_id, new_id),
                    rewrite_or_keep(ext, old_id, new_id)
                ])?;
            }
        }

        // messages (keep an old -> new id map for hook_logs)
        tx.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS rename_msg_map (old TEXT PRIMARY KEY, new TEXT NOT NULL);
         DELETE FROM temp.rename_msg_map;",
    )?;
        type MsgRow = (i64, String, String, String, Option<String>, Option<String>);
        let rows: Vec<MsgRow> = tx
            .prepare(
                "SELECT rowid, id, conversation_id, external_id, context_id, reply_to_id
             FROM messages WHERE connection_id = ?1",
            )?
            .query_map(params![old_id], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })?
            .collect::<Result<_, _>>()?;
        {
            let mut upd = tx.prepare(
                "UPDATE messages SET connection_id = ?2, id = ?3, conversation_id = ?4,
                 external_id = ?5, context_id = ?6, reply_to_id = ?7
             WHERE rowid = ?1",
            )?;
            let mut map =
                tx.prepare("INSERT INTO temp.rename_msg_map (old, new) VALUES (?1, ?2)")?;
            for (rowid, id, conv_id, ext, ctx, reply) in rows {
                let new_msg_id = rewrite_or_keep(id.clone(), old_id, new_id);
                if new_msg_id != id {
                    map.execute(params![id, new_msg_id])?;
                }
                upd.execute(params![
                    rowid,
                    new_id,
                    new_msg_id,
                    rewrite_or_keep(conv_id, old_id, new_id),
                    rewrite_or_keep(ext, old_id, new_id),
                    rewrite_opt(ctx, old_id, new_id),
                    rewrite_opt(reply, old_id, new_id)
                ])?;
            }
        }
        tx.execute(
            "UPDATE hook_logs
         SET message_id = (SELECT new FROM temp.rename_msg_map WHERE old = hook_logs.message_id)
         WHERE message_id IN (SELECT old FROM temp.rename_msg_map)",
            [],
        )?;
        tx.execute_batch("DROP TABLE temp.rename_msg_map")?;

        // events
        let rows: Vec<(i64, String, String)> = tx
            .prepare("SELECT rowid, id, external_id FROM events WHERE connection_id = ?1")?
            .query_map(params![old_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        {
            let mut upd = tx.prepare(
                "UPDATE events SET connection_id = ?2, id = ?3, external_id = ?4 WHERE rowid = ?1",
            )?;
            for (rowid, id, ext) in rows {
                upd.execute(params![
                    rowid,
                    new_id,
                    rewrite_or_keep(id, old_id, new_id),
                    rewrite_or_keep(ext, old_id, new_id)
                ])?;
            }
        }

        // hook_actions: the journal keeps ids of messages that may be gone
        type ActionRow = (i64, Option<String>, Option<String>);
        let rows: Vec<ActionRow> = tx
            .prepare(
                "SELECT id, message_id, conversation_id FROM hook_actions WHERE connection_id = ?1",
            )?
            .query_map(params![old_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        {
            let mut upd = tx.prepare(
                "UPDATE hook_actions SET connection_id = ?2, message_id = ?3, conversation_id = ?4
             WHERE id = ?1",
            )?;
            for (id, msg_id, conv_id) in rows {
                upd.execute(params![
                    id,
                    new_id,
                    rewrite_opt(msg_id, old_id, new_id),
                    rewrite_opt(conv_id, old_id, new_id)
                ])?;
            }
        }

        // snoozes: group_key is `msg:{message_id}` or `ctx:{context_id}`
        type SnoozeRow = (String, String, String, Option<String>);
        let rows: Vec<SnoozeRow> = tx
            .prepare(
                "SELECT group_key, message_id, conversation_id, context_id
             FROM snoozes WHERE connection_id = ?1",
            )?
            .query_map(params![old_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<Result<_, _>>()?;
        {
            let mut upd = tx.prepare(
                "UPDATE snoozes SET group_key = ?2, connection_id = ?3, message_id = ?4,
                 conversation_id = ?5, context_id = ?6
             WHERE group_key = ?1",
            )?;
            for (key, msg_id, conv_id, ctx) in rows {
                let new_key = match key.split_once(':') {
                    Some((kind, rest)) => {
                        format!(
                            "{kind}:{}",
                            rewrite_or_keep(rest.to_string(), old_id, new_id)
                        )
                    }
                    None => key.clone(),
                };
                upd.execute(params![
                    key,
                    new_key,
                    new_id,
                    rewrite_or_keep(msg_id, old_id, new_id),
                    rewrite_or_keep(conv_id, old_id, new_id),
                    rewrite_opt(ctx, old_id, new_id)
                ])?;
            }
        }

        // remote_changes
        let rows: Vec<(i64, String, String, String)> = tx
            .prepare(
                "SELECT rowid, conversation_id, external_id, message_id
                 FROM remote_changes WHERE connection_id = ?1",
            )?
            .query_map(params![old_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<Result<_, _>>()?;
        for (rowid, id, ext, message_id) in rows {
            tx.execute(
                "UPDATE remote_changes SET connection_id = ?2, conversation_id = ?3,
                 external_id = ?4, message_id = ?5 WHERE rowid = ?1",
                params![
                    rowid,
                    new_id,
                    rewrite_or_keep(id, old_id, new_id),
                    rewrite_or_keep(ext, old_id, new_id),
                    rewrite_or_keep(message_id, old_id, new_id)
                ],
            )?;
        }

        super::scheduled::rename_connection(&tx, old_id, new_id)?;

        tx.commit()?;
        debug!(old_id, new_id, "renamed connection");
        Ok(())
    }
}

/// WhatsApp sync briefly stored messages under the account JID instead of the
/// config connection name. Remap JID-based rows onto the canonical config id
/// when unambiguous (single non-JID whatsapp connection in the DB).
pub(super) fn migrate_whatsapp_jid_connections(conn: &Connection) -> Result<(), DbError> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT connection_id FROM messages
         WHERE connector = 'whatsapp' AND instr(connection_id, '@') > 0",
    )?;
    let jid_ids: Vec<String> = stmt
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    if jid_ids.is_empty() {
        return Ok(());
    }

    let mut canonical_ids: Vec<String> = conn
        .prepare(
            "SELECT DISTINCT connection_id FROM (
                SELECT connection_id FROM messages WHERE connector = 'whatsapp'
                UNION
                SELECT connection_id FROM conversations WHERE connector = 'whatsapp'
             ) WHERE instr(connection_id, '@') = 0",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    canonical_ids.sort();
    canonical_ids.dedup();

    let Some(canonical) = (canonical_ids.len() == 1).then(|| canonical_ids[0].clone()) else {
        debug!(
            jid_count = jid_ids.len(),
            config_count = canonical_ids.len(),
            "skipping WhatsApp JID connection migration (ambiguous or no canonical id)"
        );
        return Ok(());
    };

    for jid_id in jid_ids {
        merge_connection_id(conn, &jid_id, &canonical)?;
    }
    Ok(())
}

/// Like `rename_connection`, but drops rows whose target id already exists.
fn merge_connection_id(conn: &Connection, old_id: &str, new_id: &str) -> Result<(), DbError> {
    debug!(old_id, new_id, "merging WhatsApp JID connection id");
    // Runs inside the migration transaction, where `PRAGMA foreign_keys` is a
    // no-op: defer the checks to commit instead.
    conn.execute_batch("PRAGMA defer_foreign_keys = ON")?;

    let mut stmt = conn
        .prepare("SELECT id, conversation_id, context_id FROM messages WHERE connection_id = ?1")?;
    let rows: Vec<(String, String, Option<String>)> = stmt
        .query_map(params![old_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<Result<_, _>>()?;

    for (msg_id, conv_id, context_id) in rows {
        let new_msg_id = msg_id.replace(old_id, new_id);
        let new_conv_id = conv_id.replace(old_id, new_id);
        let new_context_id = context_id.map(|c| c.replace(old_id, new_id));

        let target_exists = conn
            .query_row(
                "SELECT 1 FROM messages WHERE id = ?1",
                params![new_msg_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();

        if target_exists {
            conn.execute("DELETE FROM messages WHERE id = ?1", params![msg_id])?;
        } else {
            conn.execute(
                "UPDATE messages SET id = ?1, connection_id = ?2, conversation_id = ?3, context_id = ?4 WHERE id = ?5",
                params![new_msg_id, new_id, new_conv_id, new_context_id, msg_id],
            )?;
        }
    }

    let mut stmt = conn.prepare("SELECT id FROM conversations WHERE connection_id = ?1")?;
    let conv_ids: Vec<String> = stmt
        .query_map(params![old_id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;

    for conv_id in conv_ids {
        let new_conv_id = conv_id.replace(old_id, new_id);
        let target_exists = conn
            .query_row(
                "SELECT 1 FROM conversations WHERE id = ?1",
                params![new_conv_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();

        if target_exists {
            conn.execute("DELETE FROM conversations WHERE id = ?1", params![conv_id])?;
        } else {
            conn.execute(
                "UPDATE conversations SET id = ?1, connection_id = ?2 WHERE id = ?3",
                params![new_conv_id, new_id, conv_id],
            )?;
        }
    }

    conn.execute(
        "UPDATE sync_state SET connection_id = ?2 WHERE connection_id = ?1",
        params![old_id, new_id],
    )?;
    Ok(())
}
