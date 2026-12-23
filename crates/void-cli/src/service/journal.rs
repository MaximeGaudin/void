//! The journal of a hook run (`hook_actions`): every command that changes
//! something, and every command void refuses, adds rows to it while
//! `VOID_HOOK_RUN` is set.
//!
//! [`Recorder`] wraps the execution of a command, for the CLI (`cli::run`)
//! and the MCP tools alike: it writes what the command asks for
//! ([`describe::changes`]) before it runs, and completes the rows with its
//! result. The code that acts only adds what it alone knows (the message an
//! ID resolves to, the ID of a new draft…) through [`message`], [`object`]…,
//! which do nothing outside a hook run.
//!
//! [`Recorder::begin`] is also where the hook's permissions are checked, since
//! every command and tool goes through it: what it refuses never runs.
//!
//! The journal never changes the outcome of a command: when it cannot be
//! written, a warning is printed and the command goes on (unless the hook has
//! a `max_actions`, which is counted from it).

use std::sync::{Arc, Mutex};

use serde_json::Value;
use void_core::db::Database;
use void_core::hooks::{ActionOutcome, HookAction, HOOK_RUN_ENV_VAR};
use void_core::models::Message;

use crate::service::describe;
use crate::service::guard::{self, AgentContext};
use crate::Command;

/// Longest text stored in one column.
const MAX_TEXT_CHARS: usize = 500;

#[derive(Default)]
struct Draft {
    actions: Vec<HookAction>,
    /// Further rows, with the index of the action they come with, if any.
    more: Vec<(Option<usize>, HookAction)>,
}

type Shared = Arc<Mutex<Draft>>;

tokio::task_local! {
    static CURRENT: Shared;
}

/// Records one command.
#[derive(Default)]
pub struct Recorder {
    draft: Shared,
    /// `None` outside a hook run, or when the store cannot be written.
    journal: Option<Journal>,
}

struct Journal {
    db: Database,
    run_id: String,
    /// The command's path, for a refused read.
    path: &'static str,
    ids: Vec<i64>,
}

/// The hook run this process works for, if any.
pub fn run_id() -> Option<String> {
    std::env::var(HOOK_RUN_ENV_VAR)
        .ok()
        .filter(|id| !id.trim().is_empty())
}

impl Recorder {
    /// Check that the agent may run `command` (`None`: `void` alone) and start
    /// recording it; `open` gives the store of the config in use. An error
    /// is a refusal, already recorded.
    pub fn begin(
        command: Option<&Command>,
        open: impl FnOnce() -> anyhow::Result<Database>,
    ) -> anyhow::Result<Self> {
        Self::begin_as(&AgentContext::detect(), run_id().as_deref(), command, open)
    }

    /// [`Self::begin`] for a known agent and run, whatever the environment.
    pub fn begin_as(
        ctx: &AgentContext,
        run_id: Option<&str>,
        command: Option<&Command>,
        open: impl FnOnce() -> anyhow::Result<Database>,
    ) -> anyhow::Result<Self> {
        if let Err(refusal) = guard::check_command(ctx, command) {
            refused(run_id, command, open, &refusal);
            return Err(refusal);
        }
        let actions = command.map(describe::changes).unwrap_or_default();
        let limit = ctx.hook.as_ref().and_then(|hook| {
            let max = hook.permissions.as_ref().ok()?.max_actions?;
            (!actions.is_empty()).then_some((hook.name.as_str(), max))
        });
        let Some((hook, max)) = limit else {
            return Ok(
                Self::new(run_id, command, actions, open, |db, run_id, actions| {
                    Ok(db.begin_hook_actions(run_id, actions)?)
                })
                .unwrap_or_else(|e| {
                    warn(e);
                    Self::default()
                }),
            );
        };

        // The limit is counted from the journal: no journal, no action.
        let counted = Self::new(run_id, command, actions, open, |db, run_id, actions| {
            if let Some(ids) = db.begin_limited_hook_actions(run_id, hook, max, actions)? {
                return Ok(ids);
            }
            let why = format!(
                "refused: the hook '{hook}' may make {max} change(s) per run (`max_actions` in \
                 its [permissions])"
            );
            let refused = actions.iter().map(|a| HookAction {
                outcome: ActionOutcome::Refused,
                error: Some(why.clone()),
                ..a.clone()
            });
            db.begin_hook_actions(run_id, &refused.collect::<Vec<_>>())?;
            Err(guard::refusal(why))
        });
        match counted {
            Ok(recorder) if recorder.journal.is_some() => Ok(recorder),
            Ok(_) => Err(guard::refusal(format!(
                "refused: the changes of the hook '{hook}' cannot be counted for its \
                 `max_actions` ({HOOK_RUN_ENV_VAR} is not set)"
            ))),
            Err(e) if guard::is_refusal(&e) => Err(e),
            Err(e) => Err(guard::refusal(format!(
                "refused: the changes of the hook '{hook}' cannot be counted for its \
                 `max_actions`: {e}"
            ))),
        }
    }

    /// A recorder whose rows `insert` adds; without a journal outside a run.
    fn new(
        run_id: Option<&str>,
        command: Option<&Command>,
        mut actions: Vec<HookAction>,
        open: impl FnOnce() -> anyhow::Result<Database>,
        insert: impl FnOnce(&Database, &str, &[HookAction]) -> anyhow::Result<Vec<i64>>,
    ) -> anyhow::Result<Self> {
        let Some(run_id) = run_id else {
            return Ok(Self::default());
        };
        let now = chrono::Utc::now().timestamp();
        for action in &mut actions {
            action.created_at = now;
            shorten(action);
        }
        let db = open()?;
        let ids = match actions.as_slice() {
            [] => Vec::new(),
            actions => insert(&db, run_id, actions)?,
        };
        Ok(Self {
            draft: Arc::new(Mutex::new(Draft {
                actions,
                more: Vec::new(),
            })),
            journal: Some(Journal {
                db,
                run_id: run_id.to_string(),
                path: command.map_or("status", describe::path),
                ids,
            }),
        })
    }

    /// Run `fut`, whose notes go to this recorder.
    pub async fn track<F: std::future::Future>(&self, fut: F) -> F::Output {
        CURRENT.scope(Arc::clone(&self.draft), fut).await
    }

    /// Record how the command ended.
    pub fn finish<T>(self, result: &anyhow::Result<T>) {
        let Some(journal) = self.journal else { return };
        let mut draft = std::mem::take(&mut *self.draft.lock().unwrap_or_else(|e| e.into_inner()));
        let (outcome, error) = match result {
            Ok(_) => (ActionOutcome::Done, None),
            Err(e) if guard::is_refusal(e) => (ActionOutcome::Refused, Some(format!("{e:#}"))),
            Err(e) => (ActionOutcome::Failed, Some(format!("{e:#}"))),
        };
        // A command that only reads is recorded when it is refused.
        if draft.actions.is_empty() && outcome == ActionOutcome::Refused {
            draft.more.push((
                None,
                HookAction {
                    action: journal.path.replace(' ', "_"),
                    ..Default::default()
                },
            ));
        }
        let now = chrono::Utc::now().timestamp();
        let more = draft.more.iter_mut().map(|(_, a)| {
            a.created_at = now;
            a
        });
        for action in draft.actions.iter_mut().chain(more) {
            if action.outcome == ActionOutcome::Pending {
                action.outcome = outcome;
                action.error = error.clone();
            }
            shorten(action);
        }
        if draft.actions.is_empty() && draft.more.is_empty() {
            return;
        }
        let finished = journal.db.finish_hook_actions(
            &journal.run_id,
            &journal.ids,
            &draft.actions,
            &draft.more,
        );
        if let Err(e) = finished {
            warn(e.into());
        }
    }
}

/// Run `fut`, the execution of `command`, and record it.
pub async fn recorded<T>(
    command: &Command,
    open: impl FnOnce() -> anyhow::Result<Database>,
    fut: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    let recorder = Recorder::begin(Some(command), open)?;
    let result = recorder.track(fut).await;
    recorder.finish(&result);
    result
}

/// Record that `command` was refused before it could begin.
pub fn refused(
    run_id: Option<&str>,
    command: Option<&Command>,
    open: impl FnOnce() -> anyhow::Result<Database>,
    refusal: &anyhow::Error,
) {
    let actions = command.map(describe::changes).unwrap_or_default();
    let recorder = Recorder::new(run_id, command, actions, open, |db, run_id, actions| {
        Ok(db.begin_hook_actions(run_id, actions)?)
    });
    match recorder {
        Ok(recorder) => recorder.finish::<()>(&Err(guard::refusal(format!("{refusal:#}")))),
        Err(e) => warn(e),
    }
}

fn warn(e: anyhow::Error) {
    eprintln!("[warn] this command is missing from the hook's journal: {e}");
}

fn shorten(action: &mut HookAction) {
    for text in [
        &mut action.recipient,
        &mut action.subject,
        &mut action.detail,
        &mut action.error,
    ]
    .into_iter()
    .flatten()
    {
        if let Some((end, _)) = text.char_indices().nth(MAX_TEXT_CHARS) {
            text.truncate(end);
            text.push('…');
        }
    }
}

fn note(f: impl FnOnce(&mut Draft)) {
    let _ = CURRENT.try_with(|draft| f(&mut draft.lock().unwrap_or_else(|e| e.into_inner())));
}

fn set_message(action: &mut HookAction, msg: &Message) {
    let subject = msg.metadata.as_ref().and_then(|m| m.get("subject"));
    action.message_id = Some(msg.id.clone());
    action.conversation_id = Some(msg.conversation_id.clone());
    action.connection_id = Some(msg.connection_id.clone());
    action.subject = subject.and_then(|s| s.as_str()).map(String::from);
}

/// The `index`-th action is about `msg`.
pub fn message(index: usize, msg: &Message) {
    note(|d| {
        if let Some(action) = d.actions.get_mut(index) {
            set_message(action, msg);
        }
    });
}

/// `messages` changed along with the message of the `index`-th action.
pub fn along_with(index: usize, messages: &[Message]) {
    note(|d| {
        let Some(action) = d.actions.get(index) else {
            return;
        };
        let (name, main) = (action.action.clone(), action.message_id.clone());
        for msg in messages.iter().filter(|m| Some(&m.id) != main.as_ref()) {
            let mut row = HookAction {
                action: name.clone(),
                outcome: ActionOutcome::Done,
                ..Default::default()
            };
            set_message(&mut row, msg);
            d.more.push((Some(index), row));
        }
    });
}

/// The command's only action turned out to be about `messages`: one row each.
pub fn spread(messages: &[Message]) {
    note(|d| {
        let Some(action) = d.actions.first_mut() else {
            return;
        };
        let Some((first, rest)) = messages.split_first() else {
            action.outcome = ActionOutcome::Unchanged;
            return;
        };
        let template = action.clone();
        set_message(action, first);
        for msg in rest {
            let mut row = template.clone();
            set_message(&mut row, msg);
            d.more.push((None, row));
        }
    });
}

/// The account the command acts through, unless its messages tell.
pub fn connection(id: &str) {
    note(|d| {
        for action in &mut d.actions {
            action.connection_id = Some(id.to_string());
        }
    });
}

/// Who a reply goes to.
pub fn recipient(name: &str) {
    note(|d| {
        if let Some(action) = d.actions.first_mut() {
            action.recipient.get_or_insert_with(|| name.to_string());
        }
    });
}

/// Subject of what is sent.
pub fn subject(text: &str) {
    note(|d| {
        if let Some(action) = d.actions.first_mut() {
            action.subject = Some(text.to_string());
        }
    });
}

/// The command's first action is done, whatever happens to the rest.
pub fn done() {
    note(|d| {
        if let Some(action) = d.actions.first_mut() {
            action.outcome = ActionOutcome::Done;
        }
    });
}

/// The command had nothing it could do.
pub fn unchanged() {
    note(|d| {
        if let Some(action) = d.actions.first_mut() {
            action.outcome = ActionOutcome::Unchanged;
        }
    });
}

/// Run `fut`, a further command made of `count` times `action`: its rows come
/// after those of the command that runs it.
pub async fn also<F: std::future::Future>(action: &str, count: usize, fut: F) -> F::Output {
    let action = HookAction {
        action: action.into(),
        ..Default::default()
    };
    let inner: Shared = Arc::new(Mutex::new(Draft {
        actions: vec![action; count],
        more: Vec::new(),
    }));
    let output = CURRENT.scope(Arc::clone(&inner), fut).await;
    let inner = std::mem::take(&mut *inner.lock().unwrap_or_else(|e| e.into_inner()));
    note(|d| {
        let along = inner.more.into_iter().map(|(_, action)| action);
        let rows = inner.actions.into_iter().chain(along);
        d.more.extend(rows.map(|action| (None, action)));
    });
    output
}

/// The other actions of the command are about what the first one is about.
pub fn same_target() {
    note(|d| {
        let Some((first, others)) = d.actions.split_first_mut() else {
            return;
        };
        for action in others {
            action.message_id = first.message_id.clone();
            action.conversation_id = first.conversation_id.clone();
            action.connection_id = first.connection_id.clone();
            action.recipient = first.recipient.clone();
            action.subject = first.subject.clone();
        }
    });
}

/// How the `index`-th message of a command that sends several ended.
pub fn delivery(index: usize, id: Option<&str>, error: Option<&str>) {
    note(|d| {
        if let Some(action) = d.actions.get_mut(index) {
            action.object_id = id.map(String::from);
            action.error = error.map(String::from);
            action.outcome = match error {
                Some(_) => ActionOutcome::Failed,
                None => ActionOutcome::Done,
            };
        }
    });
}

/// The command took `count` actions, fewer than it could have.
pub fn unused_from(count: usize) {
    note(|d| {
        for action in d.actions.iter_mut().skip(count) {
            action.outcome = ActionOutcome::Unchanged;
        }
    });
}

/// The change is made in void, but not on the service: why it waits.
pub fn waiting(reason: String) {
    note(|d| {
        if let Some(action) = d.actions.first_mut() {
            action.outcome = ActionOutcome::Done;
            action.error = Some(reason);
        }
    });
}

/// ID of what the command created or changed.
pub fn object(id: &str) {
    note(|d| {
        if let Some(action) = d.actions.first_mut() {
            action.object_id = Some(id.to_string());
        }
    });
}

/// `row`, the result of a batch command for its `index`-th item.
pub fn batch_row(index: usize, row: &Value) {
    let text = |key: &str| row.get(key).and_then(|v| v.as_str()).map(String::from);
    let none = |a: &str, b: &str| row.get(a).or_else(|| row.get(b)).is_some_and(|n| n == 0);
    note(|d| {
        let mut extra = None;
        let first = d.actions.first().map(|a| a.action.clone());
        let action = match d.actions.get_mut(index) {
            Some(action) => action,
            // More results than items: a name matched several conversations.
            None => extra.insert(HookAction {
                action: first.unwrap_or_default(),
                ..Default::default()
            }),
        };
        if let Some(id) = text("id") {
            action.conversation_id = Some(id);
            action.connection_id = text("connection_id");
        }
        action.outcome = if row.get("error").is_some_and(|e| !e.is_null()) {
            ActionOutcome::Failed
        } else if row.get("is_archived").is_some() && none("archived_count", "unarchived_count") {
            ActionOutcome::Unchanged
        } else {
            ActionOutcome::Done
        };
        let waits = row.get("remote_pending").is_some_and(|p| p == true);
        action.error = text("error")
            .or_else(|| text("remote_error"))
            .or_else(|| text("note").filter(|_| waits));
        if let Some(row) = extra {
            d.more.push((Some(0), row));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `gmail unsubscribe --archive-all`: archiving is noted in rows of its
    /// own, and its failures are not those of the unsubscription.
    #[tokio::test]
    async fn a_command_run_by_another_has_its_own_rows() {
        let named = |action: &str| HookAction {
            action: action.into(),
            ..Default::default()
        };
        let draft: Shared = Arc::new(Mutex::new(Draft {
            actions: vec![named("unsubscribe")],
            more: Vec::new(),
        }));
        let run = async {
            recipient("news.example");
            done();
            also("archive", 2, async {
                batch_row(
                    0,
                    &serde_json::json!({"is_archived": true, "archived_count": 1}),
                );
                batch_row(1, &serde_json::json!({"error": "no"}));
            })
            .await;
        };
        CURRENT.scope(Arc::clone(&draft), run).await;
        let draft = draft.lock().unwrap();
        let [action] = draft.actions.as_slice() else {
            panic!("{:?}", draft.actions);
        };
        assert_eq!(action.outcome, ActionOutcome::Done);
        assert_eq!(action.recipient.as_deref(), Some("news.example"));
        let rows: Vec<_> = draft
            .more
            .iter()
            .map(|(parent, a)| (*parent, a.action.as_str(), a.outcome))
            .collect();
        assert_eq!(
            rows,
            [
                (None, "archive", ActionOutcome::Done),
                (None, "archive", ActionOutcome::Failed)
            ]
        );
    }
}
