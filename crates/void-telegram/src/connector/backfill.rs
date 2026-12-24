//! First-run dialog backfill, written against a [`HistorySource`] seam so
//! it can be tested without a Telegram connection.
//!
//! The live update stream already catches up from the persisted update
//! state (`catch_up: true`), so the dialog walk only runs until it has
//! completed once (`backfill_done` in `sync_state`), plus once more after
//! the message identity migration (`ids::IDENTITY_REWALK_KEY`, TG-01).

use std::future::Future;

use grammers_client::client::Client;
use grammers_client::peer::Peer;
use tracing::{info, warn};

use void_core::db::Database;
use void_core::models::{Conversation, ConversationKind, Message};
use void_core::progress::BackfillProgress;

use super::ids;
use super::read_state::{apply_dialog, DialogRead};
use super::read_status;
use super::sync::{build_void_message, conversation_kind, remember_sender, TgMessageFields};

pub(crate) const BACKFILL_DONE_KEY: &str = "backfill_done";

/// Messages read per dialog on the first run.
const MESSAGES_PER_DIALOG: usize = 100;
/// Upper bound for the one-time re-walk after the id migration (TG-01): it
/// reads back to the retention cutoff instead of the latest 100 messages, so
/// messages overwritten deeper in a busy chat are recovered too.
const REWALK_MAX_MESSAGES_PER_DIALOG: usize = 10_000;

/// One dialog as the backfill needs it.
pub(crate) struct DialogInfo<H> {
    pub chat_id: String,
    pub name: Option<String>,
    pub kind: ConversationKind,
    /// Id and date of the last message.
    pub top: Option<(i32, i64)>,
    /// What is read of it, when the dialog says so.
    pub read: Option<DialogRead>,
    /// The last of the user's messages the others read, when it says.
    pub read_outbox_max_id: Option<i32>,
    pub handle: H,
}

pub(crate) trait HistorySource {
    type Handle;

    fn dialogs(
        &mut self,
    ) -> impl Future<Output = anyhow::Result<Vec<DialogInfo<Self::Handle>>>> + Send;

    /// Newest-first history of `dialog`: at most `limit` messages, stopping
    /// at the first one older than `since` (unix seconds) when given.
    fn recent_messages(
        &mut self,
        dialog: &DialogInfo<Self::Handle>,
        limit: usize,
        since: Option<i64>,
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
            let read_outbox_max_id = match &dialog.raw {
                grammers_tl_types::enums::Dialog::Dialog(d) => Some(d.read_outbox_max_id),
                _ => None,
            };
            let peer = dialog.peer().clone();
            out.push(DialogInfo {
                chat_id: peer.id().to_string(),
                name: peer.name().map(str::to_string),
                kind: conversation_kind(&peer),
                top: dialog
                    .last_message
                    .as_ref()
                    .map(|m| (m.id(), m.date().as_second())),
                read: DialogRead::of(&dialog.raw),
                read_outbox_max_id,
                handle: peer,
            });
        }
        Ok(out)
    }

    async fn recent_messages(
        &mut self,
        dialog: &DialogInfo<Peer>,
        limit: usize,
        since: Option<i64>,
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
            let fields = TgMessageFields::from_message(&msg);
            if since.is_some_and(|s| fields.date < s) {
                break;
            }
            out.push(fields);
        }
        Ok(out)
    }
}

/// Walk every dialog once and store its recent messages.
///
/// Skipped when a previous run completed, unless the identity migration
/// scheduled a re-walk (TG-01): that walk also rewrites the messages already
/// stored, since a row may hold the content of another chat's message that
/// shared its id, and skips messages older than `cutoff` (unix seconds; the
/// retention window). It runs once: `ids::IDENTITY_REWALK_KEY` is set to done
/// when it completed.
///
/// A dialog that fails is logged and skipped; the others are still stored,
/// and completion is only recorded when every dialog succeeded, so the next
/// start retries. Messages already stored (for example delivered live while
/// the walk was running) are skipped without stopping the walk, so older
/// ones below them are still fetched. Returns the number of dialogs that
/// failed.
pub(crate) async fn backfill_dialogs<S: HistorySource>(
    source: &mut S,
    db: &Database,
    connection_id: &str,
    cutoff: Option<i64>,
) -> anyhow::Result<usize> {
    let rewalk = db
        .get_sync_state(connection_id, ids::IDENTITY_REWALK_KEY)?
        .as_deref()
        == Some(ids::REWALK_PENDING);
    if !rewalk
        && db
            .get_sync_state(connection_id, BACKFILL_DONE_KEY)?
            .is_some()
    {
        info!(
            connection_id,
            "telegram backfill already done, relying on update catch-up"
        );
        // Except for what was read before void followed it, or while it was
        // away for longer than Telegram keeps updates.
        for dialog in source.dialogs().await? {
            if let Some(read) = dialog.read {
                apply_dialog(db, connection_id, &dialog.chat_id, read)?;
            }
        }
        return Ok(0);
    }
    // Only the re-walk is bounded: a first backfill keeps its behaviour.
    let cutoff = cutoff.filter(|_| rewalk);

    if rewalk {
        info!(
            connection_id,
            "re-reading telegram history once after the message id migration"
        );
    } else {
        info!(connection_id, "starting telegram dialog backfill");
    }
    let dialogs = source.dialogs().await?;
    let mut progress = BackfillProgress::new("telegram", "dialogs").with_secondary("messages");
    progress.set_items_total(dialogs.len() as u64);

    let mut failed = 0usize;
    let mut repaired = 0usize;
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
            unread_count: None,
            is_muted: false,
            metadata: None,
        };
        db.upsert_conversation(&conv)?;

        if let Some(max_id) = dialog.read_outbox_max_id {
            read_status::read_up_to(db, connection_id, &dialog.chat_id, max_id, None)?;
        }

        let limit = if rewalk {
            REWALK_MAX_MESSAGES_PER_DIALOG
        } else {
            MESSAGES_PER_DIALOG
        };
        let messages = match source.recent_messages(dialog, limit, cutoff).await {
            Ok(m) => m,
            Err(e) => {
                warn!(connection_id, chat_id = %dialog.chat_id, error = %e, "telegram backfill of one dialog failed, continuing");
                failed += 1;
                continue;
            }
        };
        // After the history was read: it can have moved meanwhile.
        let read_up_to = read_status::position(db, connection_id, &dialog.chat_id)?;
        let mut newest: Option<i64> = None;
        let mut batch = Vec::with_capacity(messages.len());
        for fields in &messages {
            newest = newest.max(Some(fields.date));
            remember_sender(db, connection_id, fields);
            if cutoff.is_some_and(|c| fields.date < c) {
                continue;
            }
            let external_id = ids::message_external_id(connection_id, &dialog.chat_id, fields.id);
            let mut msg = build_void_message(fields, connection_id, &dialog.chat_id, &conv_id);
            if read_up_to.is_some() {
                read_status::set(&mut msg, fields.id, dialog.kind, read_up_to);
            }
            if db.message_exists(connection_id, &external_id)? {
                if !rewalk || !holds_other_message(db, &msg)? {
                    continue;
                }
                // The row carries another chat's message that shared this
                // id before the migration: store the real one in its place.
                db.delete_message_by_external_id(connection_id, &external_id)?;
                repaired += 1;
            }
            batch.push(msg);
        }
        // One transaction per dialog.
        db.upsert_messages(&batch)?;
        progress.inc_secondary(batch.len() as u64);
        if newest.is_some() {
            let mut update = conv.clone();
            update.last_message_at = newest;
            db.upsert_conversation(&update)?;
        }
        if let Some(read) = dialog.read {
            apply_dialog(db, connection_id, &dialog.chat_id, read)?;
        }
    }

    progress.finish();
    if failed == 0 {
        db.set_sync_state(connection_id, BACKFILL_DONE_KEY, "1")?;
        if rewalk {
            db.set_sync_state(connection_id, ids::IDENTITY_REWALK_KEY, ids::REWALK_DONE)?;
        }
    }
    info!(
        connection_id,
        dialogs = dialogs.len(),
        failed,
        repaired,
        "telegram backfill complete"
    );
    Ok(failed)
}

/// Whether the stored row of `msg` holds a different message: Telegram
/// never changes a message's sender or date, so a row whose sender or
/// timestamp differs from the server's was overwritten by another chat's
/// message with the same id (TG-01).
fn holds_other_message(db: &Database, msg: &Message) -> anyhow::Result<bool> {
    Ok(db
        .get_message(&msg.id)?
        .is_some_and(|stored| stored.sender != msg.sender || stored.timestamp != msg.timestamp))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeHistory {
        dialogs: Vec<(String, Result<Vec<i32>, String>)>,
        history_calls: usize,
        /// `(limit, since)` of the last history request.
        last_request: Option<(usize, Option<i64>)>,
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
                    top: None,
                    read: Some(DialogRead {
                        up_to: 9,
                        unread: 3,
                        marked: false,
                    }),
                    read_outbox_max_id: Some(2),
                    handle: i,
                })
                .collect())
        }

        async fn recent_messages(
            &mut self,
            dialog: &DialogInfo<usize>,
            limit: usize,
            since: Option<i64>,
        ) -> anyhow::Result<Vec<TgMessageFields>> {
            self.history_calls += 1;
            self.last_request = Some((limit, since));
            match &self.dialogs[dialog.handle].1 {
                Ok(ids) => Ok(ids
                    .iter()
                    .map(|id| TgMessageFields {
                        id: *id,
                        date: *id as i64,
                        outgoing: id % 2 == 0,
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
    async fn the_position_of_a_dialog_says_what_was_read() {
        let db = Database::open_in_memory().unwrap();
        let mut src = FakeHistory {
            dialogs: vec![("1".into(), Ok(vec![4, 3, 2, 1]))],
            history_calls: 0,
            last_request: None,
        };
        backfill_dialogs(&mut src, &db, "tg", None).await.unwrap();
        let status = |id| {
            let message = db.get_message(&ids::message_row_id("tg", "1", id));
            message.unwrap().unwrap().delivery().map(|d| d.status)
        };
        use void_core::models::DeliveryStatus::*;
        // Even ones are the user's; the others read up to 2.
        assert_eq!(
            [1, 2, 3, 4].map(status),
            [None, Some(Read), None, Some(Sent)]
        );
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
            last_request: None,
        };
        assert_eq!(
            backfill_dialogs(&mut src, &db, "tg", None).await.unwrap(),
            1
        );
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
            last_request: None,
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
            unread_count: None,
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

        backfill_dialogs(&mut src, &db, "tg", None).await.unwrap();
        assert!(stored(&db, "1", 11));
        assert!(stored(&db, "1", 10));
        let c = db.get_conversation(&conv).unwrap().unwrap();
        assert_eq!(c.unread_count, Some(3), "server-side unread count is used");
    }

    /// TG-01: after the identity migration, one more walk re-fetches the
    /// recent history, puts back a message another chat had overwritten,
    /// stores the one that had been lost, and does not run a second time.
    #[tokio::test]
    async fn identity_migration_schedules_one_history_rewalk() {
        let db = Database::open_in_memory().unwrap();
        db.set_sync_state("tg", BACKFILL_DONE_KEY, "1").unwrap();
        // Chat 1's message 10 was overwritten by chat 2's message 10 (other
        // sender and date) before the migration re-keyed it under chat 1.
        let conv1 = ids::conversation_row_id("tg", "1");
        db.upsert_conversation(&Conversation {
            id: conv1.clone(),
            connection_id: "tg".into(),
            connector: "telegram".into(),
            external_id: ids::conversation_external_id("tg", "1"),
            name: None,
            kind: ConversationKind::Group,
            last_message_at: None,
            unread_count: None,
            is_muted: false,
            metadata: None,
        })
        .unwrap();
        let intruder = TgMessageFields {
            id: 10,
            date: 99,
            sender_id: Some("other".into()),
            text: Some("chat 2 text".into()),
            ..Default::default()
        };
        db.upsert_message(&build_void_message(&intruder, "tg", "1", &conv1))
            .unwrap();
        db.set_sync_state("tg", ids::IDENTITY_REWALK_KEY, ids::REWALK_PENDING)
            .unwrap();

        let mut src = FakeHistory {
            // Message 3 is older than the cutoff: not re-read.
            dialogs: vec![("1".into(), Ok(vec![10, 3])), ("2".into(), Ok(vec![10]))],
            history_calls: 0,
            last_request: None,
        };
        assert_eq!(
            backfill_dialogs(&mut src, &db, "tg", Some(5))
                .await
                .unwrap(),
            0
        );
        assert_eq!(src.history_calls, 2, "the re-walk reads every dialog");
        assert_eq!(
            src.last_request,
            Some((REWALK_MAX_MESSAGES_PER_DIALOG, Some(5))),
            "the re-walk reads back to the retention cutoff, not the latest 100"
        );
        let m = db
            .get_message(&ids::message_row_id("tg", "1", 10))
            .unwrap()
            .unwrap();
        assert_eq!(m.body.as_deref(), Some("m10"), "chat 1's message is back");
        assert_eq!(m.timestamp, 10);
        assert!(stored(&db, "2", 10), "chat 2's message is stored too");
        assert!(!stored(&db, "1", 3), "older than the cutoff");
        assert_eq!(
            db.get_sync_state("tg", ids::IDENTITY_REWALK_KEY)
                .unwrap()
                .as_deref(),
            Some(ids::REWALK_DONE)
        );

        // Done once: the next start makes no history call.
        backfill_dialogs(&mut src, &db, "tg", Some(5))
            .await
            .unwrap();
        assert_eq!(src.history_calls, 2);
    }

    /// The re-walk leaves an intact stored message (and its local state)
    /// alone, and a failed dialog keeps it pending.
    #[tokio::test]
    async fn rewalk_keeps_intact_rows_and_retries_after_a_failure() {
        let db = Database::open_in_memory().unwrap();
        db.set_sync_state("tg", BACKFILL_DONE_KEY, "1").unwrap();
        db.set_sync_state("tg", ids::IDENTITY_REWALK_KEY, ids::REWALK_PENDING)
            .unwrap();
        let mut src = FakeHistory {
            dialogs: vec![("1".into(), Ok(vec![10]))],
            history_calls: 0,
            last_request: None,
        };
        // First pass stores the message; archive it locally.
        let mut first = FakeHistory {
            dialogs: vec![("1".into(), Ok(vec![10])), ("2".into(), Err("x".into()))],
            history_calls: 0,
            last_request: None,
        };
        assert_eq!(
            backfill_dialogs(&mut first, &db, "tg", None).await.unwrap(),
            1
        );
        assert_eq!(
            db.get_sync_state("tg", ids::IDENTITY_REWALK_KEY)
                .unwrap()
                .as_deref(),
            Some(ids::REWALK_PENDING),
            "a failed dialog keeps the re-walk pending"
        );
        let id = ids::message_row_id("tg", "1", 10);
        db.mark_message_archived_with_context(&id).unwrap();

        backfill_dialogs(&mut src, &db, "tg", None).await.unwrap();
        assert!(db.get_message(&id).unwrap().unwrap().is_archived);
        assert_eq!(
            db.get_sync_state("tg", ids::IDENTITY_REWALK_KEY)
                .unwrap()
                .as_deref(),
            Some(ids::REWALK_DONE)
        );
    }

    #[tokio::test]
    async fn second_start_makes_no_history_calls() {
        let db = Database::open_in_memory().unwrap();
        let mut src = FakeHistory {
            dialogs: vec![("1".into(), Ok(vec![10]))],
            history_calls: 0,
            last_request: None,
        };
        assert_eq!(
            backfill_dialogs(&mut src, &db, "tg", None).await.unwrap(),
            0
        );
        assert_eq!(src.history_calls, 1);
        assert_eq!(
            backfill_dialogs(&mut src, &db, "tg", None).await.unwrap(),
            0
        );
        assert_eq!(src.history_calls, 1);
    }
}
