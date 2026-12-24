//! Fill the holes a long time offline leaves.
//!
//! After an interruption Telegram sends the updates that were missed, unless
//! there are too many: it then only gives the new state, and grammers goes on
//! from there without a word. So after a long silence each chat that was active
//! meanwhile, and of which nothing arrived, is read from its history.

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use grammers_mtsender::InvocationError;
use tokio::sync::{watch, Notify};
use tracing::{info, warn};
use void_core::db::Database;
use void_core::models::Conversation;

use super::backfill::{HistorySource, BACKFILL_DONE_KEY};
use super::ids;
use super::sync::build_void_message;
use super::{read_state, read_status};

/// `sync_state` keys: when the last update was handled, and the period
/// (`<from> <to>`) that is still to be checked. Unix seconds.
const LAST_UPDATE_KEY: &str = "last_update_at";
const PENDING_KEY: &str = "gap_pending";

/// A silence shorter than this is not checked: Telegram sends what was missed.
const MIN_SILENCE_SECS: i64 = 60 * 60;
/// The period to check ends this long before the update that ended the silence.
/// That one is often a live message: counted in, it would make its chat look
/// like one whose missed messages arrived.
const LIVE_MARGIN_SECS: i64 = 5 * 60;
/// [`LAST_UPDATE_KEY`] is written at most this often.
const SAVE_EVERY_SECS: i64 = 30;
/// Time left to the updates that were missed to arrive.
const SETTLE: Duration = Duration::from_secs(60);
/// Wait after a failure (network, flood wait). It is tried for as long as the
/// gap is open: `--unless-reply` messages wait for it.
const RETRY_AFTER: Duration = Duration::from_secs(15 * 60);

/// Limits of one pass.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    pub per_dialog: usize,
    pub total: usize,
    /// Pause between the history requests of two chats.
    pub spacing: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            per_dialog: 500,
            total: 5_000,
            spacing: Duration::from_secs(1),
        }
    }
}

/// Notices the silences of the update stream.
pub(crate) struct GapWatch<'a> {
    db: &'a Database,
    connection_id: &'a str,
    last: AtomicI64,
    saved: AtomicI64,
    found: Notify,
    /// Whether the import of this run has ended.
    imported: watch::Sender<bool>,
}

impl<'a> GapWatch<'a> {
    /// Also looks at the time void was stopped.
    pub(crate) fn start(db: &'a Database, connection_id: &'a str, now: i64) -> Self {
        let state = |key| db.get_sync_state(connection_id, key).ok().flatten();
        let last = state(LAST_UPDATE_KEY).and_then(|v| v.parse().ok());
        let watch = Self {
            db,
            connection_id,
            last: AtomicI64::new(last.unwrap_or(now)),
            saved: AtomicI64::new(0),
            found: Notify::new(),
            imported: watch::Sender::new(false),
        };
        if state(PENDING_KEY).is_some() {
            watch.found.notify_one();
        }
        watch.seen(now);
        watch
    }

    /// An update was handled at `now`, or Telegram answered after an
    /// interruption.
    pub(crate) fn seen(&self, now: i64) {
        let last = self.last.swap(now, Ordering::SeqCst);
        if now - last >= MIN_SILENCE_SECS {
            // A period that was not checked yet is extended.
            let from = self.pending().map_or(last, |(from, _)| from.min(last));
            let to = now - LIVE_MARGIN_SECS;
            self.save(PENDING_KEY, &format!("{from} {to}"));
            void_core::sync::missed_something(self.db, self.connection_id);
            self.found.notify_one();
        }
        if now - self.saved.load(Ordering::SeqCst) >= SAVE_EVERY_SECS {
            self.saved.store(now, Ordering::SeqCst);
            self.save(LAST_UPDATE_KEY, &now.to_string());
        }
    }

    fn save(&self, key: &str, value: &str) {
        if let Err(e) = self.db.set_sync_state(self.connection_id, key, value) {
            warn!(connection_id = self.connection_id, error = %e, "could not save the Telegram sync state");
        }
    }

    /// Whether messages that Telegram did not send may be missing.
    pub(crate) fn is_open(&self) -> bool {
        self.pending().is_some()
    }

    fn pending(&self) -> Option<(i64, i64)> {
        let value = self
            .db
            .get_sync_state(self.connection_id, PENDING_KEY)
            .ok()
            .flatten()?;
        let (from, to) = value.split_once(' ')?;
        Some((from.parse().ok()?, to.parse().ok()?))
    }

    /// The import of this run has ended, complete or not.
    pub(crate) fn import_ended(&self) {
        self.imported.send_replace(true);
    }

    /// The first import reads the recent history itself: a gap is what it did
    /// not read. One that was over before only checks what is read.
    async fn after_first_import(&self) {
        let done = self
            .db
            .get_sync_state(self.connection_id, BACKFILL_DONE_KEY);
        if !matches!(done, Ok(Some(_))) {
            // The sender lives as long as `self`.
            let _ = self.imported.subscribe().wait_for(|ended| *ended).await;
        }
    }

    /// Fill each gap found, for as long as the sync runs.
    pub(crate) async fn fill<S: HistorySource>(&self, source: &mut S, cutoff: Option<i64>) {
        loop {
            self.found.notified().await;
            self.after_first_import().await;
            tokio::time::sleep(SETTLE).await;
            while let Some(gap) = self.pending() {
                let id = self.connection_id;
                match fill_gap(source, self.db, id, gap, cutoff, Limits::default()).await {
                    Ok(stored) => {
                        info!(
                            connection_id = id,
                            stored, "checked what Telegram did not send"
                        );
                        // Unless it was extended meanwhile.
                        if self.pending() == Some(gap) {
                            let key = |key: &str| key != PENDING_KEY;
                            if let Err(e) = self.db.retain_sync_state(id, key) {
                                warn!(connection_id = id, error = %e, "could not save the Telegram sync state");
                            }
                        }
                        break;
                    }
                    Err(e) => {
                        warn!(connection_id = id, error = %e, "could not check what Telegram did not send");
                        tokio::time::sleep(RETRY_AFTER).await;
                    }
                }
            }
        }
    }
}

/// Whether a chat cannot be read, now or later: the user left it, for example.
/// Unlike a flood wait or the network.
fn is_unreadable(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<InvocationError>() {
        Some(InvocationError::Rpc(e)) => {
            (400..500).contains(&e.code) && e.code != 401 && e.code != 420
        }
        Some(_) => false,
        // Telegram did not say how to reach it: nothing was asked.
        None => true,
    }
}

/// Read the chats with messages after `from` of which void stored none dated
/// between `from` and `to`. Stops at the first failure (a long flood wait),
/// but goes on without a chat that cannot be read. Returns the number of
/// messages stored.
///
/// What was read elsewhere meanwhile was not sent either: it comes with the
/// list of chats.
pub(crate) async fn fill_gap<S: HistorySource>(
    source: &mut S,
    db: &Database,
    connection_id: &str,
    (from, to): (i64, i64),
    cutoff: Option<i64>,
    limits: Limits,
) -> anyhow::Result<usize> {
    let from = cutoff.map_or(from, |cutoff| from.max(cutoff));
    let (mut read, mut stored) = (0usize, 0usize);
    let dialogs = source.dialogs().await?;
    for dialog in &dialogs {
        if let Some(max_id) = dialog.read_outbox_max_id {
            read_status::read_up_to(db, connection_id, &dialog.chat_id, max_id, None)?;
        }
        if let Some(read) = dialog.read {
            read_state::apply_dialog(db, connection_id, &dialog.chat_id, read)?;
        }
    }
    for dialog in &dialogs {
        let Some((top_id, top_date)) = dialog.top else {
            continue;
        };
        let conv_id = ids::conversation_row_id(connection_id, &dialog.chat_id);
        let has = |id: i32| {
            let id = ids::message_external_id(connection_id, &dialog.chat_id, id);
            db.message_exists(connection_id, &id)
        };
        if top_date <= from
            || (top_date <= to && has(top_id)?)
            || !db
                .list_messages(&conv_id, 1, Some(from + 1), Some(to))?
                .is_empty()
        {
            continue;
        }
        let limit = limits.per_dialog.min(limits.total - read);
        if limit == 0 {
            warn!(
                connection_id,
                "too many Telegram messages were missed, the oldest chats are not complete"
            );
            break;
        }
        if read > 0 {
            tokio::time::sleep(limits.spacing).await;
        }
        let messages = match source.recent_messages(dialog, limit, Some(from)).await {
            Err(e) if is_unreadable(&e) => {
                warn!(connection_id, conversation = %conv_id, error = %e, "cannot read what this Telegram chat missed");
                read += 1;
                continue;
            }
            messages => messages?,
        };
        read += messages.len().max(1);
        if messages.len() == limit {
            warn!(connection_id, conversation = %conv_id, limit, "more Telegram messages were missed than are read again");
        }
        let read_up_to = read_status::position(db, connection_id, &dialog.chat_id)?;
        let mut missing = Vec::new();
        for fields in &messages {
            if !has(fields.id)? {
                let mut message =
                    build_void_message(fields, connection_id, &dialog.chat_id, &conv_id);
                read_status::set(&mut message, fields.id, dialog.kind, read_up_to);
                missing.push(message);
            }
        }
        if missing.is_empty() {
            continue;
        }
        let existing = db.get_conversation(&conv_id)?;
        db.upsert_conversation(&Conversation {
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
            unread_count: existing.is_none().then_some(0),
            is_muted: false,
            metadata: existing.and_then(|c| c.metadata),
        })?;
        // Oldest first: hooks run in the order of the messages.
        missing.reverse();
        db.upsert_messages(&missing)?;
        db.touch_conversation(&conv_id, top_date)?;
        if let Some(read) = dialog.read {
            read_state::apply_dialog(db, connection_id, &dialog.chat_id, read)?;
        }
        stored += missing.len();
    }
    Ok(stored)
}

#[cfg(test)]
mod tests {
    use super::super::backfill::DialogInfo;
    use super::super::sync::TgMessageFields;
    use super::*;
    use void_core::models::ConversationKind;

    /// Chats with the ids of their messages, newest first; a message is dated
    /// by its id.
    struct Chats(Vec<(&'static str, Vec<i32>)>, Vec<String>);

    /// `Chats` whose list is refused the first times.
    struct Offline(Chats, u32);

    impl HistorySource for Offline {
        type Handle = usize;

        async fn dialogs(&mut self) -> anyhow::Result<Vec<DialogInfo<usize>>> {
            if self.1 > 0 {
                self.1 -= 1;
                anyhow::bail!("no network");
            }
            self.0.dialogs().await
        }

        async fn recent_messages(
            &mut self,
            dialog: &DialogInfo<usize>,
            limit: usize,
            since: Option<i64>,
        ) -> anyhow::Result<Vec<TgMessageFields>> {
            self.0.recent_messages(dialog, limit, since).await
        }
    }

    impl HistorySource for Chats {
        type Handle = usize;

        async fn dialogs(&mut self) -> anyhow::Result<Vec<DialogInfo<usize>>> {
            let chats = self.0.iter().enumerate();
            Ok(chats
                .map(|(i, (chat, ids))| DialogInfo {
                    chat_id: chat.to_string(),
                    name: Some(format!("chat {chat}")),
                    kind: ConversationKind::Group,
                    read: None,
                    read_outbox_max_id: None,
                    top: ids.first().map(|id| (*id, i64::from(*id))),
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
            self.1.push(dialog.chat_id.clone());
            // Stands for an error code.
            if let [code @ ..=-400] = self.0[dialog.handle].1[1..] {
                return Err(InvocationError::Rpc(grammers_mtsender::RpcError {
                    code: -code,
                    name: "REFUSED".into(),
                    value: None,
                    caused_by: None,
                })
                .into());
            }
            let ids = self.0[dialog.handle].1.iter();
            let recent = ids.filter(|id| since.is_none_or(|s| i64::from(**id) >= s));
            Ok(recent.take(limit).map(|id| fields(*id)).collect())
        }
    }

    fn fields(id: i32) -> TgMessageFields {
        TgMessageFields {
            id,
            date: id.into(),
            ..Default::default()
        }
    }

    /// A store that has `messages` (chat, id), its first import done.
    fn store(messages: &[(&str, i32)]) -> Database {
        let db = Database::open_in_memory().unwrap();
        db.set_sync_state("tg", BACKFILL_DONE_KEY, "1").unwrap();
        for (chat, id) in messages {
            let chat = super::super::sync::LiveChat {
                id: chat.to_string(),
                name: None,
                kind: ConversationKind::Group,
            };
            super::super::sync::store_live(&db, "tg", &chat, &fields(*id), false).unwrap();
        }
        db
    }

    fn limits(per_dialog: usize, total: usize) -> Limits {
        Limits {
            per_dialog,
            total,
            spacing: Duration::ZERO,
        }
    }

    fn has(db: &Database, chat: &str, id: i32) -> bool {
        let id = ids::message_row_id("tg", chat, id);
        db.get_message(&id).unwrap().is_some()
    }

    /// CH-14: only the chats with a hole are read, also when a message arrived
    /// after it.
    #[tokio::test]
    async fn a_chat_that_was_skipped_is_read() {
        let db = store(&[("1", 90), ("1", 310), ("2", 90), ("2", 150), ("3", 90)]);
        let mut chats = Chats(
            vec![
                ("1", vec![310, 200, 150, 90, 80]), // hole, then a live message
                ("2", vec![150, 90]),               // its updates arrived
                ("3", vec![90]),                    // quiet
                ("4", vec![120, 60]),               // new
            ],
            Vec::new(),
        );
        let stored = fill_gap(&mut chats, &db, "tg", (100, 300), None, limits(10, 100))
            .await
            .unwrap();
        assert_eq!(chats.1, ["1", "4"]);
        assert_eq!(stored, 3);
        assert!(has(&db, "1", 150) && has(&db, "1", 200) && has(&db, "4", 120));
        assert!(!has(&db, "1", 80) && !has(&db, "4", 60), "before the gap");
        let conv = db.get_conversation("tg-1").unwrap().unwrap();
        assert_eq!(conv.last_message_at, Some(310));
    }

    #[tokio::test]
    async fn a_pass_is_bounded() {
        let db = store(&[]);
        let busy = || (101..=150).rev().collect::<Vec<i32>>();
        let mut chats = Chats(vec![("1", busy()), ("2", busy()), ("3", busy())], vec![]);
        let stored = fill_gap(&mut chats, &db, "tg", (100, 300), None, limits(10, 15))
            .await
            .unwrap();
        assert_eq!(stored, 15);
        assert_eq!(chats.1, ["1", "2"]);

        // Past retention: nothing to read.
        let mut chats = Chats(vec![("4", busy())], vec![]);
        let cutoff = Some(200);
        fill_gap(&mut chats, &db, "tg", (100, 300), cutoff, limits(10, 15))
            .await
            .unwrap();
        assert!(chats.1.is_empty());
    }

    #[test]
    fn only_a_long_silence_is_a_gap() {
        let db = store(&[]);
        let watch = GapWatch::start(&db, "tg", 1_000);
        assert_eq!(watch.pending(), None, "first start");
        watch.seen(1_000 + MIN_SILENCE_SECS - 1);
        assert_eq!(watch.pending(), None);
        drop(watch);

        // Stopped for a day, then asleep for another.
        let last = 1_000 + MIN_SILENCE_SECS - 1;
        let watch = GapWatch::start(&db, "tg", last + 86_400);
        assert_eq!(
            watch.pending(),
            Some((last, last + 86_400 - LIVE_MARGIN_SECS))
        );
        watch.seen(last + 2 * 86_400);
        assert_eq!(
            watch.pending(),
            Some((last, last + 2 * 86_400 - LIVE_MARGIN_SECS))
        );
    }

    /// R2-CH-7: the silence ended with a message, in a chat where others were
    /// missed.
    #[tokio::test]
    async fn the_message_that_ends_a_silence_does_not_hide_the_missed_ones() {
        let (slept, woke): (i32, i32) = (1_000, 100_000);
        let db = store(&[("1", 900)]);
        let watch = GapWatch::start(&db, "tg", i64::from(slept));
        let live = super::super::sync::LiveChat {
            id: "1".into(),
            name: None,
            kind: ConversationKind::Group,
        };
        // Stored, then reported, as the update loop does.
        super::super::sync::store_live(&db, "tg", &live, &fields(woke - 2), false).unwrap();
        watch.seen(woke.into());

        let mut chats = Chats(vec![("1", vec![woke - 2, 50_000, 900])], vec![]);
        let gap = watch.pending().unwrap();
        let stored = fill_gap(&mut chats, &db, "tg", gap, None, limits(10, 100)).await;
        assert_eq!(stored.unwrap(), 1);
        assert!(has(&db, "1", 50_000));
    }

    #[tokio::test(start_paused = true)]
    async fn a_filled_gap_is_forgotten() {
        let db = store(&[("1", 90)]);
        db.set_sync_state("tg", PENDING_KEY, "100 300").unwrap();
        let watch = GapWatch::start(&db, "tg", 400);
        let mut chats = Chats(vec![("1", vec![200, 90])], vec![]);
        let pass = watch.fill(&mut chats, None);
        let _ = tokio::time::timeout(SETTLE * 2, pass).await;
        assert!(has(&db, "1", 200));
        assert_eq!(watch.pending(), None);
        assert!(db
            .get_sync_state("tg", BACKFILL_DONE_KEY)
            .unwrap()
            .is_some());
    }

    /// R4-CH-1: a gap left open would hold back `--unless-reply` messages until
    /// the next start.
    #[tokio::test(start_paused = true)]
    async fn a_gap_is_tried_until_it_is_filled() {
        let db = store(&[("1", 90)]);
        db.set_sync_state("tg", PENDING_KEY, "100 300").unwrap();
        let watch = GapWatch::start(&db, "tg", 400);
        let mut chats = Offline(Chats(vec![("1", vec![200, 90])], vec![]), 6);
        let pass = watch.fill(&mut chats, None);
        let _ = tokio::time::timeout(RETRY_AFTER * 7, pass).await;
        assert!(has(&db, "1", 200));
        assert!(!watch.is_open());
    }

    /// R4-CH-2: a chat the user was removed from must not keep the others from
    /// being read, for ever. A flood wait is about all of them.
    #[tokio::test]
    async fn a_chat_that_cannot_be_read_does_not_stop_the_others() {
        for (code, read) in [(-400, true), (-403, true), (-420, false), (-500, false)] {
            let db = store(&[]);
            let chats = vec![("1", vec![200, code]), ("2", vec![150, 90])];
            let mut chats = Chats(chats, vec![]);
            let gap = (100, 300);
            let done = fill_gap(&mut chats, &db, "tg", gap, None, limits(10, 100)).await;
            assert_eq!(done.is_ok(), read, "{code}");
            assert_eq!(has(&db, "2", 150), read, "{code}");
        }
    }

    /// R4-CH-3: the gap was forgotten while the first import was under way, and
    /// the store said to have every message.
    #[tokio::test(start_paused = true)]
    async fn a_gap_found_during_the_first_import_is_checked_after_it() {
        let db = Database::open_in_memory().unwrap();
        db.set_sync_state("tg", PENDING_KEY, "100 300").unwrap();
        let watch = GapWatch::start(&db, "tg", 400);
        let mut chats = Chats(vec![("1", vec![200, 90])], vec![]);
        let story = async {
            tokio::time::sleep(SETTLE * 10).await;
            assert!(watch.is_open(), "the import is not over");
            // A chat failed: the import is not complete.
            watch.import_ended();
            tokio::time::sleep(SETTLE * 2).await;
            assert!(!watch.is_open());
        };
        tokio::select! {
            () = watch.fill(&mut chats, None) => unreachable!(),
            () = story => {}
        }
        assert!(has(&db, "1", 200));
    }

    /// R4-CH-4: grammers connects again without a word, so the gap is the only
    /// sign that replies may be missing.
    #[test]
    fn a_gap_holds_back_what_waits_for_replies() {
        let db = store(&[]);
        let watch = GapWatch::start(&db, "tg", 1_000);
        void_core::sync::caught_up(&db, "tg", 1_000);
        let known = || db.get_sync_state("tg", "caught_up_at").unwrap().unwrap();
        watch.seen(1_000 + MIN_SILENCE_SECS - 1);
        assert_ne!(known(), "");
        watch.seen(1_000 + 3 * MIN_SILENCE_SECS);
        assert_eq!(known(), "");
    }

    /// Chats read up to 200, by the user and by the others.
    struct ReadOnPhone(Chats);

    impl HistorySource for ReadOnPhone {
        type Handle = usize;

        async fn dialogs(&mut self) -> anyhow::Result<Vec<DialogInfo<usize>>> {
            let mut dialogs = self.0.dialogs().await?;
            for dialog in &mut dialogs {
                dialog.read_outbox_max_id = Some(200);
                dialog.read = Some(read_state::DialogRead {
                    up_to: 200,
                    unread: 1,
                    marked: false,
                });
            }
            Ok(dialogs)
        }

        async fn recent_messages(
            &mut self,
            dialog: &DialogInfo<usize>,
            limit: usize,
            since: Option<i64>,
        ) -> anyhow::Result<Vec<TgMessageFields>> {
            let mut messages = self.0.recent_messages(dialog, limit, since).await?;
            for message in &mut messages {
                message.outgoing = message.id == 180;
            }
            Ok(messages)
        }
    }

    /// R4-CH-6: what the user read on the phone during the gap stays read, in
    /// the chats that are read again and in the others.
    #[tokio::test]
    async fn reads_made_during_the_gap_are_followed() {
        let db = store(&[("1", 90), ("2", 150), ("2", 250)]);
        let chats = vec![
            ("1", vec![210, 200, 180, 150, 90]),
            ("2", vec![250, 150]),
            ("3", vec![220, 190]),
        ];
        let mut chats = ReadOnPhone(Chats(chats, vec![]));
        fill_gap(&mut chats, &db, "tg", (100, 300), None, limits(10, 100))
            .await
            .unwrap();
        let stored = |chat, id| {
            let id = ids::message_row_id("tg", chat, id);
            db.get_message(&id).unwrap().unwrap()
        };
        for (chat, id, read) in [
            ("1", 90, true),
            ("1", 150, true),
            ("1", 210, false),
            ("2", 150, true),
            ("2", 250, false),
            ("3", 190, true),
            ("3", 220, false),
        ] {
            assert_eq!(stored(chat, id).is_read, Some(read), "{chat} {id}");
        }
        for chat in ["1", "2", "3"] {
            let conv = ids::conversation_row_id("tg", chat);
            let conv = db.get_conversation(&conv).unwrap().unwrap();
            assert_eq!(conv.unread_count, Some(1), "{chat}");
        }
        let own = stored("1", 180);
        assert!(own
            .delivery()
            .is_some_and(|d| d.status == void_core::models::DeliveryStatus::Read));
    }
}
