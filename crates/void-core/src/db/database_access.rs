//! `Database` methods: hook logs and delegated CRUD entry points.

use std::time::Duration;

use crate::error::DbError;
use crate::models::{CalendarEvent, Contact, Conversation, Message};

use super::{
    conversations, directory, events, hook_logs, messages, messages::PruneResult, mute_sync,
    rate_limit, Database,
};

impl Database {
    pub fn insert_hook_log(&self, log: &crate::hooks::HookLogInsert<'_>) -> Result<(), DbError> {
        hook_logs::insert(&*self.conn()?, log)
    }

    pub fn list_hook_logs(&self, limit: usize) -> Result<Vec<crate::hooks::HookLog>, DbError> {
        hook_logs::list(&*self.conn()?, limit)
    }

    /// Latest execution of each hook that has run at least once.
    pub fn hook_last_runs(&self) -> Result<Vec<crate::hooks::HookRunSummary>, DbError> {
        hook_logs::last_runs(&*self.conn()?)
    }

    /// Count messages ingested after `since` (unix seconds), optionally for one connector.
    pub fn count_messages_synced_since(
        &self,
        connector: Option<&str>,
        since: i64,
    ) -> Result<i64, DbError> {
        hook_logs::count_messages_synced_since(&*self.conn()?, connector, since)
    }

    // -- Conversations --

    pub fn upsert_conversation(&self, conv: &Conversation) -> Result<(), DbError> {
        let pattern_mute = self.pattern_mute(conv);
        conversations::upsert(&*self.conn()?, conv, pattern_mute)
    }

    pub fn list_conversations(
        &self,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        limit: i64,
        include_muted: bool,
    ) -> Result<Vec<Conversation>, DbError> {
        conversations::list(
            &*self.conn()?,
            connection_filter,
            connector_filter,
            limit,
            0,
            include_muted,
        )
    }

    pub fn list_conversations_paginated(
        &self,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        limit: i64,
        offset: i64,
        include_muted: bool,
    ) -> Result<(Vec<Conversation>, i64), DbError> {
        let conn = self.conn()?;
        let rows = conversations::list(
            &conn,
            connection_filter,
            connector_filter,
            limit,
            offset,
            include_muted,
        )?;
        let total =
            conversations::count(&conn, connection_filter, connector_filter, include_muted)?;
        Ok((rows, total))
    }

    pub fn find_conversation_by_name(
        &self,
        name: &str,
        connector: &str,
    ) -> Result<Option<Conversation>, DbError> {
        conversations::find_by_name(&*self.conn()?, name, connector)
    }

    pub fn find_conversations_by_name_contains(
        &self,
        name_substring: &str,
        connector_filter: Option<&str>,
    ) -> Result<Vec<Conversation>, DbError> {
        conversations::find_by_name_contains(&*self.conn()?, name_substring, connector_filter)
    }

    /// Merge conversation `from` into `into` (messages, snoozes, unread
    /// count), then delete `from`. Returns whether anything was merged.
    pub fn merge_conversation(&self, from: &str, into: &str) -> Result<bool, DbError> {
        conversations::merge_into(&*self.conn()?, from, into)
    }

    pub fn get_conversation(&self, id: &str) -> Result<Option<Conversation>, DbError> {
        conversations::get(&*self.conn()?, id)
    }

    // -- Messages --

    /// Returns `true` if a message with this (connection_id, external_id) already exists.
    pub fn message_exists(&self, connection_id: &str, external_id: &str) -> Result<bool, DbError> {
        messages::message_exists(&*self.conn()?, connection_id, external_id)
    }

    /// Insert or update a message. Returns `true` if the message was newly inserted.
    pub fn upsert_message(&self, msg: &Message) -> Result<bool, DbError> {
        let conn = self.conn()?;
        let is_new = messages::upsert_row(&conn, msg)?;
        drop(conn);
        if is_new {
            if let Ok(guard) = self.hook_runner.read() {
                if let Some(ref runner) = *guard {
                    runner.on_new_message(msg);
                }
            }
        }
        Ok(is_new)
    }

    /// Insert or update many messages in one `BEGIN IMMEDIATE` transaction (one
    /// commit instead of one per message). Returns, per message, whether it was
    /// newly inserted. Hooks fire for new messages after the commit.
    pub fn upsert_messages(&self, msgs: &[Message]) -> Result<Vec<bool>, DbError> {
        let flags = {
            let conn = self.conn()?;
            super::in_immediate_tx(&conn, |conn| {
                msgs.iter()
                    .map(|m| messages::upsert_row(conn, m))
                    .collect::<Result<Vec<_>, _>>()
            })?
        };
        if let Ok(guard) = self.hook_runner.read() {
            if let Some(ref runner) = *guard {
                for (msg, _) in msgs.iter().zip(&flags).filter(|(_, new)| **new) {
                    runner.on_new_message(msg);
                }
            }
        }
        Ok(flags)
    }

    pub fn list_messages(
        &self,
        conversation_id: &str,
        limit: i64,
        since: Option<i64>,
        until: Option<i64>,
    ) -> Result<Vec<Message>, DbError> {
        messages::list_for_conversation(
            &*self.conn()?,
            conversation_id,
            limit,
            0,
            since,
            until,
            false,
        )
    }

    pub fn list_messages_paginated(
        &self,
        conversation_id: &str,
        limit: i64,
        offset: i64,
        since: Option<i64>,
        until: Option<i64>,
        dedup_context: bool,
    ) -> Result<(Vec<Message>, i64), DbError> {
        let conn = self.conn()?;
        let rows = messages::list_for_conversation(
            &conn,
            conversation_id,
            limit,
            offset,
            since,
            until,
            dedup_context,
        )?;
        let total =
            messages::count_for_conversation(&conn, conversation_id, since, until, dedup_context)?;
        Ok((rows, total))
    }

    /// Look a message up by its exact id, with no suffix matching. Use this for
    /// ids read back from the database (snoozes, hook logs, ...).
    pub fn get_message_exact(&self, id: &str) -> Result<Option<Message>, DbError> {
        messages::get_exact(&*self.conn()?, id)
    }

    pub fn get_message(&self, id: &str) -> Result<Option<Message>, DbError> {
        messages::get(&*self.conn()?, id)
    }

    pub fn latest_message_timestamp(
        &self,
        connection_id: &str,
        connector: &str,
    ) -> Result<Option<i64>, DbError> {
        messages::latest_timestamp(&*self.conn()?, connection_id, connector)
    }

    pub fn recent_messages(
        &self,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        limit: i64,
        include_archived: bool,
        include_muted: bool,
    ) -> Result<Vec<Message>, DbError> {
        messages::list_recent(
            &*self.conn()?,
            connection_filter,
            connector_filter,
            limit,
            0,
            include_archived,
            include_muted,
            false,
        )
    }

    /// Paginated inbox-style listing with optional filters (shared by CLI inbox/search).
    #[allow(clippy::too_many_arguments)]
    pub fn recent_messages_paginated(
        &self,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        limit: i64,
        offset: i64,
        include_archived: bool,
        include_muted: bool,
        dedup_context: bool,
    ) -> Result<(Vec<Message>, i64), DbError> {
        let conn = self.conn()?;
        let rows = messages::list_recent(
            &conn,
            connection_filter,
            connector_filter,
            limit,
            offset,
            include_archived,
            include_muted,
            dedup_context,
        )?;
        let total = messages::count_recent(
            &conn,
            connection_filter,
            connector_filter,
            include_archived,
            include_muted,
            dedup_context,
        )?;
        Ok((rows, total))
    }

    /// Archive all unarchived messages older than `before_ts`, optionally
    /// filtered by connector type. Returns the affected messages so callers
    /// can clean up cached files.
    pub fn bulk_archive_before(
        &self,
        before_ts: i64,
        connector_filter: Option<&str>,
    ) -> Result<Vec<Message>, DbError> {
        messages::bulk_archive_before(&*self.conn()?, before_ts, connector_filter)
    }

    /// Archive a message and all siblings sharing its `context_id` (inbox thread/group).
    pub fn mark_message_archived_with_context(&self, id: &str) -> Result<Vec<Message>, DbError> {
        messages::mark_archived_with_context(&*self.conn()?, id)
    }

    pub fn update_message_metadata(
        &self,
        id: &str,
        metadata: &serde_json::Value,
    ) -> Result<bool, DbError> {
        messages::update_metadata(&*self.conn()?, id, metadata)
    }

    /// Reconcile `is_archived` per conversation: messages of conversations in
    /// `inbox_conversation_ids` are unarchived, all others archived.
    /// Returns (unarchived_count, archived_count).
    pub fn reconcile_inbox_conversations(
        &self,
        connection_id: &str,
        connector: &str,
        inbox_conversation_ids: &std::collections::HashSet<String>,
    ) -> Result<(usize, usize), DbError> {
        super::in_immediate_tx(&*self.conn()?, |conn| {
            messages::reconcile_inbox_conversations(
                conn,
                connection_id,
                connector,
                inbox_conversation_ids,
            )
        })
    }

    /// Set `is_archived` on every message of a conversation. Returns the
    /// number of rows whose state changed.
    pub fn set_conversation_archived(
        &self,
        conversation_id: &str,
        archived: bool,
    ) -> Result<usize, DbError> {
        messages::set_conversation_archived(&*self.conn()?, conversation_id, archived)
    }

    /// Reconcile `is_saved` for all messages of a connection to match the given saved set.
    /// Returns (newly_saved_count, newly_unsaved_count).
    pub fn reconcile_saved(
        &self,
        connection_id: &str,
        connector: &str,
        saved_external_ids: &std::collections::HashSet<String>,
    ) -> Result<(usize, usize), DbError> {
        super::in_immediate_tx(&*self.conn()?, |conn| {
            messages::reconcile_saved(conn, connection_id, connector, saved_external_ids)
        })
    }

    pub fn list_saved_messages(
        &self,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<Message>, i64), DbError> {
        let conn = self.conn()?;
        let rows = messages::list_saved(&conn, connection_filter, connector_filter, limit, offset)?;
        let total = messages::count_saved(&conn, connection_filter, connector_filter)?;
        Ok((rows, total))
    }

    pub fn find_message_by_external_id(
        &self,
        connection_id: &str,
        external_id: &str,
    ) -> Result<Option<Message>, DbError> {
        messages::find_by_external_id(&*self.conn()?, connection_id, external_id)
    }

    /// Look up a message by connector + native id, across connection ids.
    ///
    /// Gmail stores `connection_id` as the account email after the first sync,
    /// while CLI commands may still key off the config id. Routing by
    /// `(connector, external_id)` finds the row either way.
    pub fn find_message_by_connector_external_id(
        &self,
        connector: &str,
        external_id: &str,
    ) -> Result<Option<Message>, DbError> {
        messages::find_by_connector_external_id(&*self.conn()?, connector, external_id)
    }

    pub fn find_conversation_by_connector_external_id(
        &self,
        connector: &str,
        external_id: &str,
    ) -> Result<Option<Conversation>, DbError> {
        conversations::find_by_connector_external_id(&*self.conn()?, connector, external_id)
    }

    /// Resolve a Slack permalink to a stored message.
    ///
    /// Looks up by the Slack-native `(channel external_id, message ts)` pair,
    /// which is globally unique and independent of the void connection ID.
    /// This is necessary because the Slack workspace subdomain from the URL
    /// does not have to match the configured `connection_id`.
    pub fn find_slack_message_by_link(
        &self,
        channel_external_id: &str,
        message_ts: &str,
    ) -> Result<Option<Message>, DbError> {
        messages::find_by_slack_link(&*self.conn()?, channel_external_id, message_ts)
    }

    /// Populate the `context` field on each message by fetching all messages sharing the same `context_id`.
    pub fn enrich_with_context(&self, messages: &mut [Message]) -> Result<(), DbError> {
        messages::enrich_with_context(&*self.conn()?, messages)
    }

    /// Find messages that have files with `url_private` but no cached `local_path`.
    pub fn messages_pending_file_download(
        &self,
        connection_id: &str,
        connector: &str,
        limit: i64,
    ) -> Result<Vec<Message>, DbError> {
        messages::messages_pending_file_download(&*self.conn()?, connection_id, connector, limit)
    }

    /// Bulk-set `sender_avatar_url` for messages missing one.
    /// Returns the number of rows updated.
    pub fn backfill_avatar_urls(
        &self,
        connection_id: &str,
        connector: &str,
        avatars: &std::collections::HashMap<String, String>,
    ) -> Result<usize, DbError> {
        messages::backfill_avatar_urls(&*self.conn()?, connection_id, connector, avatars)
    }

    /// Return distinct sender IDs that have no `sender_avatar_url`.
    pub fn senders_missing_avatar(
        &self,
        connection_id: &str,
        connector: &str,
    ) -> Result<Vec<String>, DbError> {
        messages::senders_missing_avatar(&*self.conn()?, connection_id, connector)
    }

    /// Get the most recent message in a conversation (used for time-window context grouping).
    pub fn last_message_in_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<Message>, DbError> {
        messages::last_in_conversation(&*self.conn()?, conversation_id)
    }

    // -- Calendar events --

    pub fn upsert_event(&self, event: &CalendarEvent) -> Result<(), DbError> {
        events::upsert(&*self.conn()?, event)
    }

    pub fn delete_event(&self, connection_id: &str, external_id: &str) -> Result<bool, DbError> {
        events::delete(&*self.conn()?, connection_id, external_id)
    }

    /// Delete messages older than `before_ts`. Saved messages are kept.
    ///
    /// Returns cached file paths from the deleted rows so the caller can remove them.
    pub fn prune_messages_before(&self, before_ts: i64) -> Result<PruneResult, DbError> {
        messages::prune_before(&*self.conn()?, before_ts)
    }

    /// Rewrite the database file so deleted pages are returned to the OS.
    pub fn vacuum(&self) -> Result<(), DbError> {
        self.conn()?.execute_batch("VACUUM")?;
        Ok(())
    }

    /// Delete all data (messages, conversations, events, sync_state) for a given connector type.
    /// Returns a summary of how many rows were deleted from each table.
    pub fn clear_connector_data(
        &self,
        connector_type: &str,
    ) -> Result<(usize, usize, usize, usize), DbError> {
        super::in_immediate_tx(&*self.conn()?, |conn| {
            events::clear_connector_data(conn, connector_type)
        })
    }

    /// Number of conversations (muted included), without loading them.
    pub fn count_conversations(&self) -> Result<i64, DbError> {
        Ok(self
            .conn()?
            .query_row("SELECT COUNT(*) FROM conversations", [], |r| r.get(0))?)
    }

    /// Number of calendar events, without loading them.
    pub fn count_events(&self) -> Result<i64, DbError> {
        Ok(self
            .conn()?
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))?)
    }

    /// Delete all data of one connection (messages, conversations, events,
    /// snoozes, sync_state), in one transaction. Used when a connection is
    /// removed from the config. Returns the number of deleted rows.
    pub fn clear_connection_data(&self, connection_id: &str) -> Result<usize, DbError> {
        let conn = self.conn()?;
        let tx = conn.unchecked_transaction()?;
        let mut deleted = 0;
        for table in [
            "messages",
            "snoozes",
            "conversations",
            "events",
            "sync_state",
        ] {
            deleted += tx.execute(
                &format!("DELETE FROM {table} WHERE connection_id = ?1"),
                rusqlite::params![connection_id],
            )?;
        }
        tx.commit()?;
        Ok(deleted)
    }

    pub fn list_events(
        &self,
        from: Option<i64>,
        to: Option<i64>,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        limit: i64,
    ) -> Result<Vec<CalendarEvent>, DbError> {
        events::list(
            &*self.conn()?,
            from,
            to,
            connection_filter,
            connector_filter,
            limit,
        )
    }

    /// One page of [`Self::list_events`] and the total number of matching
    /// events, so a caller can tell the list was cut.
    pub fn list_events_paginated(
        &self,
        from: Option<i64>,
        to: Option<i64>,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<CalendarEvent>, i64), DbError> {
        events::list_page(
            &*self.conn()?,
            from,
            to,
            connection_filter,
            connector_filter,
            limit,
            offset,
        )
    }

    // -- Contacts --

    /// Test shorthand; production code uses the paginated variant.
    #[cfg(test)]
    pub fn list_contacts(
        &self,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        search: Option<&str>,
        limit: i64,
    ) -> Result<Vec<Contact>, DbError> {
        directory::list_contacts(
            &*self.conn()?,
            connection_filter,
            connector_filter,
            search,
            limit,
            0,
        )
    }

    pub fn list_contacts_paginated(
        &self,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        search: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<Contact>, i64), DbError> {
        let conn = self.conn()?;
        let rows = directory::list_contacts(
            &conn,
            connection_filter,
            connector_filter,
            search,
            limit,
            offset,
        )?;
        let total = directory::count_contacts(&conn, connection_filter, connector_filter, search)?;
        Ok((rows, total))
    }

    // -- Channels --

    /// Test shorthand; production code uses the paginated variant.
    #[cfg(test)]
    pub fn list_channels(
        &self,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        search: Option<&str>,
        limit: i64,
        include_muted: bool,
    ) -> Result<Vec<Conversation>, DbError> {
        directory::list_channels(
            &*self.conn()?,
            connection_filter,
            connector_filter,
            search,
            limit,
            0,
            include_muted,
        )
    }

    pub fn list_channels_paginated(
        &self,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        search: Option<&str>,
        limit: i64,
        offset: i64,
        include_muted: bool,
    ) -> Result<(Vec<Conversation>, i64), DbError> {
        let conn = self.conn()?;
        let rows = directory::list_channels(
            &conn,
            connection_filter,
            connector_filter,
            search,
            limit,
            offset,
            include_muted,
        )?;
        let total = directory::count_channels(
            &conn,
            connection_filter,
            connector_filter,
            search,
            include_muted,
        )?;
        Ok((rows, total))
    }

    // -- Mute state --

    pub fn update_conversation_mute(
        &self,
        conversation_id: &str,
        is_muted: bool,
    ) -> Result<bool, DbError> {
        mute_sync::update_conversation_mute(&*self.conn()?, conversation_id, is_muted)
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

    fn pattern_mute(&self, conv: &Conversation) -> Option<bool> {
        let guard = self.ignore_patterns.read().ok()?;
        let patterns = guard.get(&conv.connection_id)?;
        Some(crate::config::conversation_matches_ignore(
            conv.name.as_deref(),
            &conv.external_id,
            patterns,
        ))
    }

    /// Sync conversation mute flags from config ignore patterns for one connection.
    pub fn sync_ignore_conversations(
        &self,
        connection_id: &str,
        patterns: &[String],
    ) -> Result<(usize, usize), DbError> {
        super::in_immediate_tx(&*self.conn()?, |conn| {
            mute_sync::sync_ignore_conversations(conn, connection_id, patterns)
        })
    }

    pub fn list_muted_conversations(&self) -> Result<Vec<crate::models::Conversation>, DbError> {
        conversations::list_muted(&*self.conn()?)
    }

    // -- Sync state --

    pub fn list_sync_states(&self) -> Result<Vec<(String, String, String)>, DbError> {
        mute_sync::list_sync_states(&*self.conn()?)
    }

    pub fn get_sync_state(
        &self,
        connection_id: &str,
        key: &str,
    ) -> Result<Option<String>, DbError> {
        mute_sync::get_sync_state(&*self.conn()?, connection_id, key)
    }

    pub fn set_sync_state(
        &self,
        connection_id: &str,
        key: &str,
        value: &str,
    ) -> Result<(), DbError> {
        mute_sync::set_sync_state(&*self.conn()?, connection_id, key, value)
    }

    /// Take one token from a named bucket. Returns how long to sleep (zero = go).
    ///
    /// Uses `BEGIN IMMEDIATE` so two processes sharing the store serialize.
    /// Does not sleep; the caller waits outside the write lock.
    pub fn take_rate_token(
        &self,
        connection_id: &str,
        key: &str,
        capacity: f64,
        refill_per_sec: f64,
    ) -> Result<Duration, DbError> {
        self.take_rate_tokens(connection_id, key, 1.0, capacity, refill_per_sec)
    }

    /// [`Self::take_rate_token`] for a call that costs `cost` tokens (a bucket
    /// counted in API quota units rather than requests).
    pub fn take_rate_tokens(
        &self,
        connection_id: &str,
        key: &str,
        cost: f64,
        capacity: f64,
        refill_per_sec: f64,
    ) -> Result<Duration, DbError> {
        let mut conn = self.conn()?;
        rate_limit::take_tokens(
            &mut conn,
            connection_id,
            key,
            cost,
            capacity,
            refill_per_sec,
        )
    }

    pub fn rename_connection(&self, old_id: &str, new_id: &str) -> Result<(), DbError> {
        mute_sync::rename_connection(&*self.conn()?, old_id, new_id)
    }
}
