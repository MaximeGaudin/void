//! First-run dialog backfill, written against a [`HistorySource`] seam so
//! it can be tested without a Telegram connection.
//!
//! The live update stream already catches up from the persisted update
//! state (`catch_up: true`), so the dialog walk only runs until it has
//! completed once (`backfill_done` in `sync_state`).

use std::future::Future;

use grammers_client::client::Client;
use grammers_client::peer::Peer;
use tracing::{info, warn};

use void_core::db::Database;
use void_core::models::{Conversation, ConversationKind};
use void_core::progress::BackfillProgress;

use super::ids;
use super::sync::{build_void_message, conversation_kind, TgMessageFields};

pub(crate) const BACKFILL_DONE_KEY: &str = "backfill_done";

/// Messages read per dialog on the first run.
const MESSAGES_PER_DIALOG: usize = 100;

/// One dialog as the backfill needs it.
pub(crate) struct DialogInfo<H> {
    pub chat_id: String,
    pub name: Option<String>,
    pub kind: ConversationKind,
    /// Server-side unread count, when the dialog carries one.
    pub unread_count: Option<i64>,
    pub handle: H,
}

pub(crate) trait HistorySource {
    type Handle;

    fn dialogs(
        &mut self,
    ) -> impl Future<Output = anyhow::Result<Vec<DialogInfo<Self::Handle>>>> + Send;

    fn recent_messages(
        &mut self,
        dialog: &DialogInfo<Self::Handle>,
        limit: usize,
    ) -> impl Future<Output = anyhow::Result<Vec<TgMessageFields>>> + Send;
}

/// The real source: grammers dialogs and history.
pub(crate) struct ClientHistory<'a> {
    pub client: &'a Client,
}

impl HistorySource for ClientHistory<'_> {
    type Handle = Peer;

    async fn dialogs(&mut self) -> anyhow::Result<Vec<DialogInfo<Peer>>> {
        let mut out = Vec::new();
        let mut dialogs = self.client.iter_dialogs();
        while let Some(dialog) = dialogs.next().await? {
            let unread_count = match &dialog.raw {
                grammers_tl_types::enums::Dialog::Dialog(d) => Some(d.unread_count as i64),
                _ => None,
            };
            let peer = dialog.peer().clone();
            out.push(DialogInfo {
                chat_id: peer.id().to_string(),
                name: peer.name().map(str::to_string),
                kind: conversation_kind(&peer),
                unread_count,
                handle: peer,
            });
        }
        Ok(out)
    }

    async fn recent_messages(
        &mut self,
        dialog: &DialogInfo<Peer>,
        limit: usize,
    ) -> anyhow::Result<Vec<TgMessageFields>> {
        let peer_ref = dialog
            .handle
            .to_ref()
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .ok_or_else(|| anyhow::anyhow!("could not resolve peer ref for backfill"))?;
        let mut messages = self.client.iter_messages(peer_ref).limit(limit);
        let mut out = Vec::new();
        while let Some(msg) = messages.next().await? {
            out.push(TgMessageFields::from_message(&msg));
        }
        Ok(out)
    }
}

/// Walk every dialog once and store its recent messages.
///
/// Skipped when a previous run completed. A dialog that fails is logged and
/// skipped; the others are still stored, and `backfill_done` is only
/// recorded when every dialog succeeded, so the next start retries.
/// Messages already stored (for example delivered live while the walk was
/// running) are skipped without stopping the walk, so older ones below them
/// are still fetched. Returns the number of dialogs that failed.
pub(crate) async fn backfill_dialogs<S: HistorySource>(
    source: &mut S,
    db: &Database,
    connection_id: &str,
) -> anyhow::Result<usize> {
    if db
        .get_sync_state(connection_id, BACKFILL_DONE_KEY)?
        .is_some()
    {
        info!(
            connection_id,
            "telegram backfill already done, relying on update catch-up"
        );
        return Ok(0);
    }

    info!(connection_id, "starting telegram dialog backfill");
    let dialogs = source.dialogs().await?;
    let mut progress = BackfillProgress::new("telegram", "dialogs").with_secondary("messages");
    progress.set_items_total(dialogs.len() as u64);

    let mut failed = 0usize;
    for dialog in &dialogs {
        progress.inc(1);
        let conv_id = ids::conversation_row_id(connection_id, &dialog.chat_id);
        let existing = db.get_conversation(&conv_id)?;
        let conv = Conversation {
            id: conv_id.clone(),
            connection_id: connection_id.to_string(),
            connector: "telegram".to_string(),
            external_id: ids::conversation_external_id(connection_id, &dialog.chat_id),
            name: dialog
                .name
                .clone()
                .or_else(|| existing.as_ref().and_then(|c| c.name.clone())),
            kind: dialog.kind,
            last_message_at: None,
            unread_count: dialog
                .unread_count
                .or_else(|| existing.as_ref().map(|c| c.unread_count))
                .unwrap_or(0),
            is_muted: false,
            metadata: None,
        };
        db.upsert_conversation(&conv)?;

        let messages = match source.recent_messages(dialog, MESSAGES_PER_DIALOG).await {
            Ok(m) => m,
            Err(e) => {
                warn!(connection_id, chat_id = %dialog.chat_id, error = %e, "telegram backfill of one dialog failed, continuing");
                failed += 1;
                continue;
            }
        };
        let mut newest: Option<i64> = None;
        let mut batch = Vec::with_capacity(messages.len());
        for fields in &messages {
            newest = newest.max(Some(fields.date));
            let external_id = ids::message_external_id(connection_id, &dialog.chat_id, fields.id);
            if db.message_exists(connection_id, &external_id)? {
                continue;
            }
            batch.push(build_void_message(
                fields,
                connection_id,
                &dialog.chat_id,
                &conv_id,
            ));
        }
        // One transaction per dialog.
        db.upsert_messages(&batch)?;
        progress.inc_secondary(batch.len() as u64);
        if newest.is_some() {
            let mut update = conv.clone();
            update.last_message_at = newest;
            db.upsert_conversation(&update)?;
        }
    }

    progress.finish();
    if failed == 0 {
        db.set_sync_state(connection_id, BACKFILL_DONE_KEY, "1")?;
    }
    info!(
        connection_id,
        dialogs = dialogs.len(),
        failed,
        "telegram backfill complete"
    );
    Ok(failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeHistory {
        dialogs: Vec<(String, Result<Vec<i32>, String>)>,
        history_calls: usize,
    }

    impl HistorySource for FakeHistory {
        type Handle = usize;

        async fn dialogs(&mut self) -> anyhow::Result<Vec<DialogInfo<usize>>> {
            Ok(self
                .dialogs
                .iter()
                .enumerate()
                .map(|(i, (chat, _))| DialogInfo {
                    chat_id: chat.clone(),
                    name: Some(format!("chat {chat}")),
                    kind: ConversationKind::Group,
                    unread_count: Some(3),
                    handle: i,
                })
                .collect())
        }

        async fn recent_messages(
            &mut self,
            dialog: &DialogInfo<usize>,
            _limit: usize,
        ) -> anyhow::Result<Vec<TgMessageFields>> {
            self.history_calls += 1;
            match &self.dialogs[dialog.handle].1 {
                Ok(ids) => Ok(ids
                    .iter()
                    .map(|id| TgMessageFields {
                        id: *id,
                        date: *id as i64,
                        text: Some(format!("m{id}")),
                        ..Default::default()
                    })
                    .collect()),
                Err(e) => Err(anyhow::anyhow!("{e}")),
            }
        }
    }

    fn stored(db: &Database, chat: &str, id: i32) -> bool {
        db.get_message(&ids::message_row_id("tg", chat, id))
            .unwrap()
            .is_some()
    }

    #[tokio::test]
    async fn one_failing_dialog_does_not_stop_the_others() {
        let db = Database::open_in_memory().unwrap();
        let mut src = FakeHistory {
            dialogs: vec![
                ("1".into(), Ok(vec![10])),
                ("2".into(), Err("FLOOD_WAIT".into())),
                ("3".into(), Ok(vec![30])),
            ],
            history_calls: 0,
        };
        assert_eq!(backfill_dialogs(&mut src, &db, "tg").await.unwrap(), 1);
        assert!(stored(&db, "1", 10));
        assert!(stored(&db, "3", 30));
        assert!(db
            .get_sync_state("tg", BACKFILL_DONE_KEY)
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn existing_newest_message_does_not_hide_older_ones() {
        let db = Database::open_in_memory().unwrap();
        let mut src = FakeHistory {
            dialogs: vec![("1".into(), Ok(vec![12, 11, 10]))],
            history_calls: 0,
        };
        // The newest message arrived live before the walk reached the chat.
        let conv = ids::conversation_row_id("tg", "1");
        db.upsert_conversation(&Conversation {
            id: conv.clone(),
            connection_id: "tg".into(),
            connector: "telegram".into(),
            external_id: ids::conversation_external_id("tg", "1"),
            name: None,
            kind: ConversationKind::Group,
            last_message_at: None,
            unread_count: 0,
            is_muted: false,
            metadata: None,
        })
        .unwrap();
        let live = TgMessageFields {
            id: 12,
            date: 12,
            ..Default::default()
        };
        db.upsert_message(&build_void_message(&live, "tg", "1", &conv))
            .unwrap();

        backfill_dialogs(&mut src, &db, "tg").await.unwrap();
        assert!(stored(&db, "1", 11));
        assert!(stored(&db, "1", 10));
        let c = db.get_conversation(&conv).unwrap().unwrap();
        assert_eq!(c.unread_count, 3, "server-side unread count is used");
    }

    #[tokio::test]
    async fn second_start_makes_no_history_calls() {
        let db = Database::open_in_memory().unwrap();
        let mut src = FakeHistory {
            dialogs: vec![("1".into(), Ok(vec![10]))],
            history_calls: 0,
        };
        assert_eq!(backfill_dialogs(&mut src, &db, "tg").await.unwrap(), 0);
        assert_eq!(src.history_calls, 1);
        assert_eq!(backfill_dialogs(&mut src, &db, "tg").await.unwrap(), 0);
        assert_eq!(src.history_calls, 1);
    }
}
