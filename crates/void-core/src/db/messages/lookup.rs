use super::super::row::{MESSAGE_COLUMNS, MESSAGE_COLUMNS_M};
use rusqlite::{params, Connection, OptionalExtension};

use super::super::row;
use crate::error::DbError;
use crate::models::Message;

pub fn find_by_connector_external_id(
    conn: &Connection,
    connector: &str,
    external_id: &str,
) -> Result<Option<Message>, DbError> {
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

pub fn find_by_external_id(
    conn: &Connection,
    connection_id: &str,
    external_id: &str,
) -> Result<Option<Message>, DbError> {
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
pub fn find_by_slack_link(
    conn: &Connection,
    channel_external_id: &str,
    message_ts: &str,
) -> Result<Option<Message>, DbError> {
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

pub fn last_in_conversation(
    conn: &Connection,
    conversation_id: &str,
) -> Result<Option<Message>, DbError> {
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
