//! `new_message` trigger: decide whether a stored message is an event, queue
//! it, and run the matching hooks from a bounded queue.

use std::collections::VecDeque;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use tracing::{debug, warn};

use crate::models::{Conversation, Message};

use super::super::model::{is_own_message, Hook, HookLogInsert};
use super::super::placeholders::expand_placeholders;
use super::super::suppress::hooks_suppressed;
use super::run::{run_and_log, TriggerKind};
use super::{HookRunner, InFlight, InFlightGuard, MAX_CONCURRENT_HOOKS};

/// Pending `new_message` runs kept at most. When full, the oldest entry is
/// dropped (and logged): fresh messages matter more than a backlog.
pub(crate) const QUEUE_CAPACITY: usize = 100;

/// One pending run: which hook, for which message.
pub(super) struct Pending {
    hook_name: String,
    msg: Message,
    _guard: InFlightGuard,
}

#[derive(Default)]
pub(super) struct Queue {
    items: std::sync::Mutex<VecDeque<Pending>>,
    ready: tokio::sync::Notify,
    workers: std::sync::OnceLock<()>,
}

/// Why a message does not fire any hook.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Skip {
    /// Stored inside `without_hooks` (backfill, own send).
    Suppressed,
    /// Deleted on its service before it was stored.
    Deleted,
    /// Sent by the account itself.
    OwnMessage,
    /// The conversation is muted.
    Muted,
}

/// Whether `hook` should run for `msg` at `now` (trigger, filters, age,
/// window). `conversation` is the message's, as stored.
fn hook_wants(
    hook: &Hook,
    msg: &Message,
    conversation: Option<&Conversation>,
    now: DateTime<Utc>,
) -> bool {
    hook.enabled
        && !hook.too_old(msg, now.timestamp())
        && matches!(hook.trigger.message_rejection(msg, conversation), Ok(None))
        && hook
            .active_window
            .as_ref()
            .is_none_or(|w| w.is_active_at(now))
}

fn skip_reason(msg: &Message, conversation: Option<&Conversation>) -> Option<Skip> {
    if hooks_suppressed() {
        return Some(Skip::Suppressed);
    }
    if msg.is_deleted() {
        return Some(Skip::Deleted);
    }
    if is_own_message(msg) {
        return Some(Skip::OwnMessage);
    }
    conversation
        .is_some_and(|c| c.is_muted)
        .then_some(Skip::Muted)
}

impl HookRunner {
    /// Called by the database layer when a new message is inserted.
    ///
    /// A message is an event only when it was not stored by a backfill
    /// (`without_hooks`), was not sent by the account, is not in a muted
    /// conversation, is recent enough for the hook and passes the trigger's
    /// filters. Matching hooks are
    /// queued; at most [`QUEUE_CAPACITY`] runs wait at any time.
    pub fn on_new_message(self: &Arc<Self>, msg: &Message) {
        // A new message can interrupt a snoozed thread: let the daemon's
        // wake loop check now rather than at its next deadline.
        crate::sync::notify_snooze_activity();
        let conversation = self.conversation_of(msg);
        if let Some(skip) = skip_reason(msg, conversation.as_ref()) {
            debug!(message_id = %msg.id, ?skip, "new message does not fire hooks");
            return;
        }
        self.refresh();
        let msg = &self.with_mentions(msg, false);
        let now = self.clock.now();
        let names: Vec<String> = self
            .hooks()
            .iter()
            .filter(|h| hook_wants(h, msg, conversation.as_ref(), now))
            .map(|h| h.name.clone())
            .collect();
        for hook_name in names {
            self.enqueue(Pending {
                hook_name,
                msg: msg.clone(),
                _guard: InFlight::enter(&self.in_flight),
            });
        }
    }

    fn current(&self, msg: &Message) -> Option<Message> {
        self.db.as_ref()?.get_message_exact(&msg.id).ok().flatten()
    }

    /// `msg` with who it mentions; with `resolve`, their names in the body.
    fn with_mentions(&self, msg: &Message, resolve: bool) -> Message {
        let mut msg = [msg.clone()];
        if let Some(Err(e)) = self
            .db
            .as_ref()
            .map(|db| db.fill_mentions(&mut msg, resolve))
        {
            warn!(message_id = %msg[0].id, error = %e, "cannot read who a message mentions");
        }
        let [msg] = msg;
        msg
    }

    fn conversation_of(&self, msg: &Message) -> Option<Conversation> {
        let db = self.db.as_ref()?;
        db.get_conversation(&msg.conversation_id).ok().flatten()
    }

    fn enqueue(self: &Arc<Self>, item: Pending) {
        let dropped = {
            let mut items = self.queue.items.lock().expect("hook queue lock");
            items.push_back(item);
            (items.len() > QUEUE_CAPACITY)
                .then(|| items.pop_front())
                .flatten()
        };
        if let Some(old) = dropped {
            self.log_dropped(&old);
        }
        self.queue.workers.get_or_init(|| {
            for _ in 0..MAX_CONCURRENT_HOOKS {
                let runner = Arc::clone(self);
                tokio::spawn(async move { runner.work().await });
            }
        });
        self.queue.ready.notify_one();
    }

    fn pop(&self) -> Option<Pending> {
        self.queue
            .items
            .lock()
            .expect("hook queue lock")
            .pop_front()
    }

    /// Worker: run queued hooks until the runner shuts down.
    async fn work(self: Arc<Self>) {
        loop {
            let Some(item) = self.pop() else {
                tokio::select! {
                    _ = self.queue.ready.notified() => continue,
                    _ = self.cancel.cancelled() => break,
                }
            };
            if self.cancel.is_cancelled() {
                break;
            }
            self.run_pending(item).await;
            // Another item may be waiting with no permit left to wake us.
            self.queue.ready.notify_one();
        }
        // Drop what is left so `shutdown` does not wait for it.
        while self.pop().is_some() {}
    }

    async fn run_pending(&self, item: Pending) {
        let permit = tokio::select! {
            permit = self.semaphore.acquire() => permit,
            _ = self.cancel.cancelled() => return,
        };
        let Ok(_permit) = permit else { return };
        // Re-check at run time: the hook may have changed, and a run queued
        // just before the window closed must not run after it.
        let now = self.clock.now();
        // The message may have been edited or deleted while it waited: the
        // agent must not answer a text that is no longer there.
        let msg = self.current(&item.msg).unwrap_or(item.msg);
        let msg = self.with_mentions(&msg, false);
        if msg.is_deleted() {
            debug!(hook = %item.hook_name, message_id = %msg.id, "message deleted before its hook ran");
            return;
        }
        let conversation = self.conversation_of(&msg);
        let Some(hook) = self
            .hooks()
            .iter()
            .find(|h| h.name == item.hook_name && hook_wants(h, &msg, conversation.as_ref(), now))
            .cloned()
        else {
            debug!(hook = %item.hook_name, message_id = %msg.id, "queued hook no longer applies");
            return;
        };
        let shown = self.with_mentions(&msg, true);
        let prompt = expand_placeholders(&hook.prompt.text, Some(&shown));
        run_and_log(
            &hook,
            prompt,
            TriggerKind::NewMessage,
            Some(&msg.id),
            self.db.as_deref(),
            self.executor.as_ref(),
            &self.cancel,
        )
        .await;
    }

    fn log_dropped(&self, item: &Pending) {
        warn!(
            hook = %item.hook_name,
            message_id = %item.msg.id,
            "hook queue full ({QUEUE_CAPACITY} pending): dropping the oldest run"
        );
        let Some(db) = self.db.as_deref() else { return };
        let error = format!("not run: hook queue full ({QUEUE_CAPACITY} pending runs)");
        let insert = HookLogInsert {
            hook_name: &item.hook_name,
            trigger_type: TriggerKind::NewMessage.as_str(),
            started_at: self.clock.now().timestamp(),
            duration_ms: 0,
            success: false,
            result: None,
            error: Some(&error),
            message_id: Some(&item.msg.id),
            input_prompt: None,
            raw_output: None,
        };
        if let Err(e) = db.insert_hook_log(&insert) {
            warn!(error = %e, "cannot record dropped hook run");
        }
    }
}
