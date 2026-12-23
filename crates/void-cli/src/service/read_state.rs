//! `void read` and `void unread`.
//!
//! The service first: what the user has read shows in the official apps, and to
//! other people as a blue tick on WhatsApp. The store follows once the service
//! took the change, or will (`remote_pending`).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};
use tracing::warn;
use void_core::config::VoidConfig;
use void_core::connector::Connector;
use void_core::db::{Database, ReadPlace};
use void_core::models::{Conversation, Message};
use void_core::read_state::ReadRequest;
use void_core::remote_changes::{self, unix_now, Applied, ChangeKind, NewChange};
use void_core::sync::is_daemon_running;

use super::journal;
use super::writes::{
    connection_of_message, conversation_change, via_daemon_or_direct, Batch, RemoteUpdate,
};
use crate::commands::connector_factory;
use crate::commands::resolve::resolve_message;
use crate::connectors;

/// Mark conversations as read up to a message each, or as unread from it.
/// `ids`: of messages, or of conversations for their newest one.
pub async fn mark(
    db: &Database,
    cfg: &VoidConfig,
    store_path: &Path,
    ids: &[String],
    unread: bool,
) -> anyhow::Result<Value> {
    if ids.is_empty() {
        anyhow::bail!("at least one message or conversation ID is required");
    }
    let mut connectors = HashMap::new();
    let mut results = Batch::default();
    for (index, id) in ids.iter().enumerate() {
        let target = Target::resolve(db, id, unread);
        if let Ok(target) = &target {
            journal::message(index, &target.message);
        }
        let row = match target {
            Ok(target) => target.mark(db, cfg, store_path, &mut connectors).await,
            Err(e) => Err(e),
        };
        results.push(row.unwrap_or_else(|e| json!({ "target": id, "error": format!("{e:#}") })));
    }
    Ok(results.envelope())
}

struct Target<'a> {
    id: &'a str,
    conversation: Conversation,
    message: Message,
    unread: bool,
}

impl<'a> Target<'a> {
    fn resolve(db: &Database, id: &'a str, unread: bool) -> anyhow::Result<Self> {
        let whole = db.get_conversation(id)?;
        let (conversation, mut message) = match whole {
            Some(conversation) => {
                let message = db.newest_message(&conversation.id, unread)?;
                let message = message
                    .ok_or_else(|| anyhow::anyhow!("no message received in this conversation"))?;
                (conversation, message)
            }
            None => {
                let message = resolve_message(db, id)?;
                let conversation = db.get_conversation(&message.conversation_id)?;
                let conversation =
                    conversation.ok_or_else(|| anyhow::anyhow!("conversation not found"))?;
                (conversation, message)
            }
        };
        check_supported(&message.connector, unread)?;
        let slack = message.connector == void_slack::CONNECTOR_ID;
        if slack
            && message
                .reply_to_id
                .as_ref()
                .is_some_and(|root| *root != message.id)
        {
            anyhow::bail!(
                "this is a reply in a Slack thread: void can only mark the channel, with the id \
                 of the conversation or of a message that is not a reply"
            );
        }
        // Telegram marks the chat, not a message in it.
        if unread && message.connector == void_telegram::CONNECTOR_ID {
            if let Some(newest) = db.newest_message(&conversation.id, true)? {
                message = newest;
            }
        }
        Ok(Self {
            id,
            conversation,
            message,
            unread,
        })
    }

    async fn mark(
        self,
        db: &Database,
        cfg: &VoidConfig,
        store_path: &Path,
        connectors: &mut HashMap<String, Arc<dyn Connector>>,
    ) -> anyhow::Result<Value> {
        let messages = if self.unread {
            db.messages_to_unread(&self.message)?
        } else {
            db.messages_to_read(&self.message)?
        };
        if self.unread && messages.is_empty() {
            anyhow::bail!("nothing was received from this message on");
        }
        let request = ReadRequest::new(&self.conversation.external_id, &self.message, &messages);

        let mut remote = RemoteUpdate::default();
        let mut warning = None;
        match self
            .on_service(db, cfg, store_path, connectors, request)
            .await
        {
            Ok(Sent::Now(note)) => warning = note,
            Ok(Sent::Deferrable(applied)) => remote.add(applied),
            Err(e) => {
                warn!(conversation = %self.conversation.id, error = %e, "read state not changed on the service");
                remote = RemoteUpdate::failed(format!("{e:#}"));
            }
        }
        if remote.will_be_made() {
            let place = ReadPlace::from(&self.message);
            if self.unread {
                db.mark_unread_from(&self.conversation.id, place)?;
            } else {
                db.mark_read_up_to(&self.conversation.id, place)?;
            }
        }

        let message = db.get_message_exact(&self.message.id)?;
        let conversation = db.get_conversation(&self.conversation.id)?;
        let mut row = json!({
            "target": self.id,
            "conversation_id": self.conversation.id,
            "message_id": self.message.id,
            "is_read": message.and_then(|m| m.is_read),
            "unread_count": conversation.and_then(|c| c.unread_count),
        });
        remote.describe(&mut row, store_path);
        if remote.overtaken {
            row["note"] = json!(
                "not marked: the service only marks whole conversations, and there are newer \
                 unread messages. Give the id of the conversation to mark them too"
            );
        }
        if let Some(warning) = warning {
            row["warning"] = json!(warning);
        }
        Ok(row)
    }

    async fn on_service(
        &self,
        db: &Database,
        cfg: &VoidConfig,
        store_path: &Path,
        connectors: &mut HashMap<String, Arc<dyn Connector>>,
        request: ReadRequest,
    ) -> anyhow::Result<Sent> {
        let connection = connection_of_message(cfg, &self.message)?;
        let mut connector = || -> anyhow::Result<Arc<dyn Connector>> {
            if let Some(known) = connectors.get(&connection.id) {
                return Ok(Arc::clone(known));
            }
            let built = connector_factory::build_outbound_connector(connection, store_path)?;
            connectors.insert(connection.id.clone(), Arc::clone(&built));
            Ok(built)
        };
        let from_store = connectors::by_id(&self.message.connector)
            .is_some_and(|plugin| plugin.writes_from_store);
        if from_store {
            let conn = connector()?;
            let Some(service) = conn.deferred_read(&self.conversation.external_id) else {
                anyhow::bail!("{} cannot mark this as read", self.message.connector);
            };
            let up_to = self.message.timestamp;
            let change = NewChange {
                data: Some(json!({ "up_to": up_to })),
                archived_up_to: up_to,
                ..conversation_change(&self.conversation, ChangeKind::Read)
            };
            let applied = remote_changes::request(db, service.as_ref(), &change, &unix_now);
            return Ok(Sent::Deferrable(applied.await?));
        }
        let warning = via_daemon_or_direct(
            is_daemon_running(store_path),
            || {
                let request = request.clone();
                void_whatsapp::rpc::mark_read(store_path, &connection.id, request, self.unread)
            },
            || async {
                let conn = connector()?;
                if self.unread {
                    conn.mark_unread(&request).await
                } else {
                    conn.mark_read(&request).await
                }
            },
        )
        .await?;
        Ok(Sent::Now(warning))
    }
}

/// What became of a mark.
enum Sent {
    /// Made, with what the user has to know about it.
    Now(Option<String>),
    /// By a service whose limits can hold it back.
    Deferrable(Applied),
}

fn check_supported(connector: &str, unread: bool) -> anyhow::Result<()> {
    let plugin = connectors::by_id(connector);
    let supported = plugin.is_some_and(|p| {
        if unread {
            p.supports_unread
        } else {
            p.supports_read
        }
    });
    if supported {
        return Ok(());
    }
    // "iMessage (macOS)" is "iMessage" here.
    let name = plugin.map_or(connector, |p| {
        let label = p.menu_label;
        label.split_once(" (").map_or(label, |(name, _)| name)
    });
    anyhow::bail!(
        "void cannot mark {name} messages as {}",
        if unread { "unread" } else { "read" }
    )
}
