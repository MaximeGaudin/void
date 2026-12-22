use std::sync::Arc;

use crate::models::Message;

use super::super::model::Trigger;
use super::super::placeholders::expand_placeholders;
use super::run::{run_and_log, TriggerKind};
use super::HookRunner;

impl HookRunner {
    /// Called by the database layer when a new message is inserted.
    pub fn on_new_message(self: &Arc<Self>, msg: &Message) {
        let now = self.clock.now();
        let event_hooks: Vec<_> = self
            .hooks
            .iter()
            .filter(|h| h.enabled)
            .filter(|h| {
                matches!(&h.trigger, Trigger::NewMessage { connector } if
                connector.is_none() || connector.as_deref() == Some(&msg.connector))
            })
            .filter(|h| h.active_window.as_ref().is_none_or(|w| w.is_active_at(now)))
            .cloned()
            .collect();

        for hook in event_hooks {
            let prompt = expand_placeholders(&hook.prompt.text, Some(msg));
            let log_id = msg.id.clone();
            let runner = Arc::clone(self);

            self.spawn_tracked(async move {
                let permit = tokio::select! {
                    permit = runner.semaphore.acquire() => permit,
                    _ = runner.cancel.cancelled() => return,
                };
                let Ok(_permit) = permit else { return };
                run_and_log(
                    &hook,
                    prompt,
                    TriggerKind::NewMessage,
                    Some(&log_id),
                    runner.db.as_deref(),
                    runner.executor.as_ref(),
                    &runner.cancel,
                )
                .await;
            });
        }
    }
}
