use super::super::row::{MESSAGE_COLUMNS, MESSAGE_COLUMNS_M};
use rusqlite::{params, Connection, OptionalExtension};

use super::super::row;
use crate::db::Database;
use crate::error::DbError;
use crate::models::Message;

impl Database {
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
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        conn.query_row(
            &format!(
                "SELECT {MESSAGE_COLUMNS}
         FROM messages WHERE connector = ?1 AND external_id = ?2 LIMIT 1"
            ),
            params![connector, external_id],
            row::row_to_message,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn find_message_by_external_id(
        &self,
        connection_id: &str,
        external_id: &str,
    ) -> Result<Option<Message>, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        conn.query_row(
            &format!(
                "SELECT {MESSAGE_COLUMNS}
         FROM messages WHERE connection_id = ?1 AND external_id = ?2"
            ),
            params![connection_id, external_id],
            row::row_to_message,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Find a Slack message by its native Slack identifiers: the channel's
    /// `external_id` (e.g. `C08UDH5JE57`) and the message `ts` (e.g.
    /// `1776936528.857609`). The message's `external_id` is `<channel>:<ts>`,
    /// or the bare `ts` for a row stored before that format.
    ///
    /// Searches across all Slack connections — the void connection ID does not
    /// have to match the Slack workspace subdomain, so we must route by the
    /// (channel, ts) pair which is globally unique for Slack.
    pub fn find_slack_message_by_link(
        &self,
        channel_external_id: &str,
        message_ts: &str,
    ) -> Result<Option<Message>, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        conn.query_row(
            &format!(
                "SELECT {MESSAGE_COLUMNS_M}
         FROM messages m
         JOIN conversations c ON m.conversation_id = c.id
         WHERE m.connector = 'slack'
           AND (m.external_id = ?2 || ':' || ?1 OR m.external_id = ?1)
           AND c.external_id = ?2
         LIMIT 1"
            ),
            params![message_ts, channel_external_id],
            row::row_to_message,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Get the most recent message in a conversation (used for time-window context grouping).
    pub fn last_message_in_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<Message>, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        conn.query_row(
            &format!(
                "SELECT {MESSAGE_COLUMNS}
         FROM messages WHERE conversation_id = ?1 ORDER BY timestamp DESC LIMIT 1"
            ),
            params![conversation_id],
            row::row_to_message,
        )
        .optional()
        .map_err(Into::into)
    }
}
