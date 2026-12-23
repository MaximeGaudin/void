//! `void members`: who is in a conversation.

use std::path::Path;

use serde_json::Value;
use void_core::config::VoidConfig;
use void_core::db::Database;
use void_core::models::Conversation;

use crate::commands::connector_factory;
use crate::output::json_wrap;
use crate::service::guard::not_found;
use crate::service::writes::{via_daemon_or_direct, Daemon};

const SUPPORTED: &[&str] = &[
    void_slack::CONNECTOR_ID,
    void_whatsapp::CONNECTOR_ID,
    void_telegram::CONNECTOR_ID,
    void_linkedin::CONNECTOR_ID,
    void_imessage::CONNECTOR_ID,
];

/// The members of `conversation_id`. The service is asked, except for
/// LinkedIn when sync kept them; nothing is stored.
pub async fn members(
    db: &Database,
    cfg: &VoidConfig,
    store_path: &Path,
    conversation_id: &str,
) -> anyhow::Result<Value> {
    // Read first: a hook only sees the conversations of its connections.
    let conversation = db
        .get_conversation(conversation_id)?
        .ok_or_else(|| not_found(format!("Conversation not found: {conversation_id}")))?;
    let connector = conversation.connector.as_str();
    anyhow::ensure!(
        SUPPORTED.contains(&connector),
        "members are only supported for {}, not for {connector}",
        SUPPORTED.join(", ")
    );
    let mut members = match db.known_members(&conversation.connection_id, &conversation.id)? {
        Some(members) => members,
        None => ask(cfg, store_path, &conversation).await?,
    };
    db.complete_members(&conversation.connection_id, connector, &mut members)?;
    Ok(json_wrap(members))
}

async fn ask(
    cfg: &VoidConfig,
    store_path: &Path,
    conversation: &Conversation,
) -> anyhow::Result<Vec<void_core::mentions::Member>> {
    let id = &conversation.connection_id;
    let connection = cfg.find_connection(id).ok_or_else(|| {
        anyhow::anyhow!("Connection '{id}' of this conversation is not in config.toml")
    })?;
    via_daemon_or_direct(
        Daemon::for_connection(store_path, connection),
        || void_whatsapp::rpc::members(store_path, &connection.id, &conversation.external_id),
        || async {
            connector_factory::build_connector(connection, store_path)?
                .members(&conversation.external_id)
                .await
        },
    )
    .await
}
