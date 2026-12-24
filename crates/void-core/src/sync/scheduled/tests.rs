use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;

use super::*;
use crate::db::{HeldBy, NewScheduled, Transition};
use crate::models::{ConnectorType, HealthStatus, MessageContent};
use crate::scheduled::{
    cancel_held, edit_held, not_sent, run_op, send_now, HeldChange, OpError, ScheduleOp,
    ScheduleReply, ScheduledContent, ScheduledFile, ScheduledPart, SendFailure, SentNow,
};
use crate::test_fixtures::{make_conversation, make_message};

const T0: i64 = 1_800_000_000;
const HOUR: i64 = 3600;

/// What the service answers to the next request.
enum Answer {
    Ok,
    Offline,
    Lost,
    Refused,
    /// Never answers.
    Stuck,
    Panic,
    /// The claim of message `a` ends, and the user cancels it, meanwhile.
    Cancelled(Arc<Database>),
}

#[derive(Default)]
struct Stub {
    id: String,
    answers: Mutex<Vec<Answer>>,
    sent: Mutex<Vec<(String, String)>>,
    offline: AtomicBool,
    ops: Mutex<Vec<ScheduleOp>>,
    /// Failures of the next operations on messages the service holds.
    op_errors: Mutex<Vec<Option<SendFailure>>>,
    edits_in_place: bool,
    /// What happens elsewhere before the service answers.
    meanwhile: Mutex<Option<Meanwhile>>,
    /// Before which of its answers, counted from 0.
    meanwhile_at: usize,
}

type Meanwhile = Box<dyn FnOnce() + Send>;

#[derive(Debug, thiserror::Error)]
#[error("stub: {0:?}")]
struct StubError(SendFailure);

impl Stub {
    fn new(answers: Vec<Answer>) -> Arc<Self> {
        Arc::new(Self {
            id: "w".into(),
            answers: Mutex::new(answers),
            ..Default::default()
        })
    }

    fn sent(&self) -> Vec<String> {
        let sent = self.sent.lock().unwrap();
        sent.iter().map(|(_, text)| text.clone()).collect()
    }
}

#[async_trait]
impl Connector for Stub {
    fn connector_type(&self) -> ConnectorType {
        ConnectorType::from_static("stub")
    }
    fn connection_id(&self) -> &str {
        &self.id
    }
    async fn start_sync(&self, db: Arc<Database>, cancel: CancellationToken) -> anyhow::Result<()> {
        caught_up(&db, &self.id, T0);
        cancel.cancelled().await;
        Ok(())
    }
    async fn health_check(&self) -> anyhow::Result<HealthStatus> {
        unreachable!()
    }
    fn ready_to_send(&self) -> bool {
        !self.offline.load(Ordering::SeqCst)
    }
    async fn send_message(&self, to: &str, content: MessageContent) -> anyhow::Result<String> {
        let answer = {
            let mut answers = self.answers.lock().unwrap();
            if answers.is_empty() {
                Answer::Ok
            } else {
                answers.remove(0)
            }
        };
        let text = match content.files().first() {
            Some(f) => format!("{}+{}", content.text(), f.path.display()),
            None => content.text().to_string(),
        };
        match answer {
            Answer::Offline => return Err(not_sent(anyhow::anyhow!("offline"))),
            Answer::Refused => return Err(StubError(SendFailure::Refused).into()),
            _ => self.sent.lock().unwrap().push((to.to_string(), text)),
        }
        match answer {
            Answer::Lost => anyhow::bail!("connection reset"),
            Answer::Stuck => std::future::pending().await,
            Answer::Panic => panic!("a bug"),
            Answer::Cancelled(db) => {
                db.sweep_scheduled(None, HOUR, T0 + HOUR)?;
                let done = db.cancel_scheduled("a", T0 + HOUR)?;
                assert!(matches!(done, Transition::Done(_)));
                Ok("id1".into())
            }
            _ => Ok(format!("id{}", self.sent.lock().unwrap().len())),
        }
    }
    fn send_failure(&self, error: &anyhow::Error) -> SendFailure {
        match error.downcast_ref::<StubError>() {
            Some(StubError(failure)) => *failure,
            None => crate::scheduled::common_failure(error),
        }
    }
    async fn scheduling(&self, op: &ScheduleOp) -> anyhow::Result<ScheduleReply> {
        let nth = self.ops.lock().unwrap().len();
        self.ops.lock().unwrap().push(op.clone());
        if nth == self.meanwhile_at {
            if let Some(meanwhile) = self.meanwhile.lock().unwrap().take() {
                meanwhile();
            }
        }
        if matches!(op, ScheduleOp::Edit { .. }) && !self.edits_in_place {
            return Ok(ScheduleReply::NotSupported);
        }
        let mut errors = self.op_errors.lock().unwrap();
        if !errors.is_empty() {
            if let Some(failure) = errors.remove(0) {
                return Err(StubError(failure).into());
            }
        }
        Ok(match op {
            ScheduleOp::Schedule { .. } => ScheduleReply::Scheduled {
                service_id: "Q2".into(),
                conversation: None,
            },
            _ => ScheduleReply::Done,
        })
    }
}

struct World {
    db: Arc<Database>,
    store: tempfile::TempDir,
    started: tokio::time::Instant,
    unhealthy: Unhealthy,
}

impl World {
    fn new() -> Self {
        Self {
            db: Arc::new(Database::open_in_memory().unwrap()),
            store: tempfile::tempdir().unwrap(),
            started: tokio::time::Instant::now(),
            unhealthy: Unhealthy::default(),
        }
    }

    /// The daemon, from now on. Stopped by the token.
    fn daemon(&self, stub: &Arc<Stub>) -> (CancellationToken, tokio::task::JoinHandle<()>) {
        let cancel = CancellationToken::new();
        let started = self.started;
        let sender = Sender {
            db: Arc::clone(&self.db),
            connectors: vec![Arc::clone(stub) as Arc<dyn Connector>],
            store: self.store.path().to_path_buf(),
            max_late: HOUR,
            clock: move || T0 + started.elapsed().as_secs() as i64,
            unhealthy: Arc::clone(&self.unhealthy),
            last_look: LastLook::default(),
        };
        (cancel.clone(), sender.start(cancel))
    }

    fn add(&self, id: &str, send_at: i64) -> ScheduledMessage {
        self.add_with(id, send_at, |_| {})
    }

    fn add_with(
        &self,
        id: &str,
        send_at: i64,
        change: impl FnOnce(&mut NewScheduled),
    ) -> ScheduledMessage {
        let mut new = NewScheduled {
            id: id.into(),
            connection_id: "w".into(),
            connector: "stub".into(),
            conversation_id: Some("w-c".into()),
            target: "bob".into(),
            reply_to: None,
            in_thread: false,
            reply_address: None,
            names: vec!["bob".into()],
            content: ScheduledContent::text_only("hello"),
            held_by: HeldBy::Void,
            service_id: None,
            unless_reply: false,
            send_at,
        };
        change(&mut new);
        self.db.insert_scheduled(&new, T0).unwrap()
    }

    fn status(&self, id: &str) -> ScheduledStatus {
        self.row(id).status
    }

    fn row(&self, id: &str) -> ScheduledMessage {
        self.db.get_scheduled(id).unwrap().unwrap()
    }

    fn message(&self, id: &str, at: i64, is_from_me: Option<bool>) {
        let conversation = make_conversation("w-c", "w", "c");
        self.db.upsert_conversation(&conversation).unwrap();
        let mut message = make_message(id, "w-c", "w", "text", at);
        message.is_from_me = is_from_me;
        self.db.upsert_message(&message).unwrap();
    }
}

async fn wait(secs: u64) {
    tokio::time::sleep(Duration::from_secs(secs)).await;
}

#[tokio::test(start_paused = true)]
async fn leaves_at_the_right_time_once() {
    let w = World::new();
    let stub = Stub::new(vec![]);
    let (cancel, daemon) = w.daemon(&stub);
    w.add("a", T0 + 100);
    wait(98).await;
    assert!(stub.sent().is_empty());
    wait(4).await;
    assert_eq!(stub.sent(), ["hello"]);
    wait(2 * HOUR as u64).await;
    cancel.cancel();
    daemon.await.unwrap();
    let (cancel, daemon) = w.daemon(&stub);
    wait(60).await;
    cancel.cancel();
    daemon.await.unwrap();
    assert_eq!(stub.sent(), ["hello"]);
    let row = w.row("a");
    assert_eq!(row.status, ScheduledStatus::Sent);
    assert_eq!(row.sent_ids, ["id1"]);
}

#[tokio::test(start_paused = true)]
async fn a_restart_sends_a_late_message_and_misses_a_very_late_one() {
    let w = World::new();
    let stub = Stub::new(vec![]);
    w.add("early", T0 + 2 * HOUR + 50);
    w.add("late", T0 + HOUR + 60);
    w.add("very_late", T0 + HOUR - 60);
    wait(2 * HOUR as u64).await;
    let (cancel, daemon) = w.daemon(&stub);
    wait(10).await;
    assert_eq!(w.status("early"), ScheduledStatus::Waiting);
    assert_eq!(w.status("late"), ScheduledStatus::Sent);
    assert_eq!(w.status("very_late"), ScheduledStatus::Missed);
    assert!(w.row("very_late").error.unwrap().contains("not running"));
    wait(60).await;
    assert_eq!(w.status("early"), ScheduledStatus::Sent);
    assert_eq!(stub.sent().len(), 2);
    cancel.cancel();
    daemon.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_message_of_a_connection_that_does_not_run_is_missed() {
    let w = World::new();
    let stub = Stub::new(vec![]);
    let (_cancel, _daemon) = w.daemon(&stub);
    w.add_with("a", T0 + 10, |m| m.connection_id = "other".into());
    wait(HOUR as u64).await;
    assert_eq!(w.status("a"), ScheduledStatus::Waiting);
    wait(30).await;
    assert_eq!(w.status("a"), ScheduledStatus::Missed);
}

#[tokio::test(start_paused = true)]
async fn waits_for_the_connection() {
    let w = World::new();
    let stub = Stub::new(vec![Answer::Offline, Answer::Offline]);
    stub.offline.store(true, Ordering::SeqCst);
    let (_cancel, _daemon) = w.daemon(&stub);
    w.add("a", T0 + 10);
    wait(600).await;
    assert_eq!(w.status("a"), ScheduledStatus::Waiting);
    stub.offline.store(false, Ordering::SeqCst);
    wait(5).await;
    let row = w.row("a");
    assert_eq!((row.status, row.attempts), (ScheduledStatus::Waiting, 1));
    assert_eq!(row.error.as_deref(), Some("offline"));
    wait(120).await;
    assert_eq!(w.status("a"), ScheduledStatus::Sent);
    assert_eq!(stub.sent(), ["hello"]);
}

/// The service would refuse everything, which would be final.
#[tokio::test(start_paused = true)]
async fn waits_for_a_connection_that_failed_its_health_check() {
    let w = World::new();
    let stub = Stub::new(vec![]);
    lock(&w.unhealthy).insert("w".into());
    let (_cancel, _daemon) = w.daemon(&stub);
    w.add("a", T0 + 10);
    wait(600).await;
    let row = w.row("a");
    assert_eq!((row.status, row.attempts), (ScheduledStatus::Waiting, 0));
    lock(&w.unhealthy).clear();
    wait(10).await;
    assert_eq!(w.status("a"), ScheduledStatus::Sent);
}

#[tokio::test(start_paused = true)]
async fn offline_for_too_long_is_missed() {
    let w = World::new();
    let stub = Stub::new((0..500).map(|_| Answer::Offline).collect());
    let (_cancel, _daemon) = w.daemon(&stub);
    w.add("a", T0 + 10);
    wait(2 * HOUR as u64).await;
    let row = w.row("a");
    assert_eq!(row.status, ScheduledStatus::Missed);
    assert!(row.error.unwrap().contains("offline"));
    assert!(stub.sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_unclear_failure_is_never_tried_again() {
    for answer in [Answer::Lost, Answer::Panic] {
        let w = World::new();
        let stub = Stub::new(vec![answer]);
        let (_cancel, _daemon) = w.daemon(&stub);
        w.add("a", T0 + 10);
        wait(3 * HOUR as u64).await;
        assert_eq!(w.status("a"), ScheduledStatus::Unknown);
        assert_eq!(stub.sent().len(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn a_refusal_is_final() {
    let w = World::new();
    let stub = Stub::new(vec![Answer::Refused]);
    let (_cancel, _daemon) = w.daemon(&stub);
    w.add("a", T0 + 10);
    wait(HOUR as u64).await;
    assert_eq!(w.status("a"), ScheduledStatus::Failed);
    assert!(stub.sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn stopping_while_sending_leaves_it_unknown() {
    let w = World::new();
    let stub = Stub::new(vec![Answer::Stuck]);
    let (cancel, daemon) = w.daemon(&stub);
    w.add("a", T0 + 10);
    // Longer than a claim: it is renewed while the sender lives.
    wait(20 * 60).await;
    assert_eq!(w.status("a"), ScheduledStatus::Sending);
    cancel.cancel();
    daemon.await.unwrap();
    assert_eq!(w.status("a"), ScheduledStatus::Unknown);
    let (_cancel, _daemon) = w.daemon(&stub);
    wait(HOUR as u64).await;
    assert_eq!(stub.sent().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_crash_between_the_claim_and_the_answer_is_unknown_and_never_sent() {
    let w = World::new();
    let due = ClaimFor::Due { max_late: HOUR };
    for (id, owner) in [("daemon", "daemon-dead"), ("command", "cli-dead")] {
        w.add(id, T0 - 5);
        let claim = w.db.claim_scheduled(id, owner, due, T0).unwrap();
        assert!(matches!(claim, Claim::Claimed(_)));
    }
    let stub = Stub::new(vec![]);
    let (_cancel, _daemon) = w.daemon(&stub);
    wait(1).await;
    // Only one daemon runs: the other is dead. A command may still be alive.
    assert_eq!(w.status("daemon"), ScheduledStatus::Unknown);
    assert_eq!(w.status("command"), ScheduledStatus::Sending);
    wait(HOUR as u64).await;
    assert_eq!(w.status("command"), ScheduledStatus::Unknown);
    assert!(stub.sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_message_never_leaves() {
    let w = World::new();
    let stub = Stub::new(vec![]);
    let (_cancel, _daemon) = w.daemon(&stub);
    w.add("a", T0 + 100);
    wait(50).await;
    let done = w.db.cancel_scheduled("a", T0 + 50).unwrap();
    assert!(matches!(done, Transition::Done(_)));
    wait(HOUR as u64).await;
    assert!(stub.sent().is_empty());
    assert_eq!(w.status("a"), ScheduledStatus::Cancelled);
    // Nor when the user asks for it afterwards.
    let sent = send_now(&w.db, stub.as_ref(), w.store.path(), "a", "cli-x", HOUR);
    assert!(matches!(sent.await.unwrap(), SentNow::Not(Some(_))));
    assert!(stub.sent().is_empty());
}

#[tokio::test]
async fn one_of_cancel_edit_and_two_senders_wins() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    let w = World {
        db: Arc::new(Database::open(&path).unwrap()),
        store: tempfile::tempdir().unwrap(),
        started: tokio::time::Instant::now(),
        unhealthy: Unhealthy::default(),
    };
    for round in 0..20 {
        let id = format!("m{round}");
        w.add(&id, T0);
        let barrier = std::sync::Barrier::new(3);
        let (one, two, cancelled) = std::thread::scope(|s| {
            let claim = |owner: &'static str| {
                let (db, id, barrier) = (Database::open(&path).unwrap(), &id, &barrier);
                s.spawn(move || {
                    barrier.wait();
                    let due = ClaimFor::Due { max_late: HOUR };
                    let claim = db.claim_scheduled(id, owner, due, T0).unwrap();
                    matches!(claim, Claim::Claimed(_))
                })
            };
            let (one, two) = (claim("daemon-a"), claim("cli-b"));
            let (db, id, barrier) = (Database::open(&path).unwrap(), &id, &barrier);
            let cancel = s.spawn(move || {
                barrier.wait();
                matches!(db.cancel_scheduled(id, T0).unwrap(), Transition::Done(_))
            });
            (
                one.join().unwrap(),
                two.join().unwrap(),
                cancel.join().unwrap(),
            )
        });
        assert_eq!([one, two, cancelled].iter().filter(|won| **won).count(), 1);
    }
}

#[tokio::test]
async fn an_edit_loses_to_the_sender_and_changes_a_waiting_one() {
    let w = World::new();
    w.add("a", T0 + 10);
    let new = ScheduledContent::text_only("new");
    let edited = w.db.edit_scheduled("a", Some(&new), Some(T0 + 20)).unwrap();
    let Transition::Done(row) = edited else {
        panic!("not edited");
    };
    assert_eq!(row.send_at, T0 + 20);
    assert_eq!(row.content.as_ref().unwrap().text(), "new");
    let due = ClaimFor::Due { max_late: HOUR };
    let early = w.db.claim_scheduled("a", "daemon-a", due, T0 + 15).unwrap();
    assert!(matches!(early, Claim::Not(Some(_))));
    let claim = w.db.claim_scheduled("a", "daemon-a", due, T0 + 20).unwrap();
    assert!(matches!(claim, Claim::Claimed(_)));
    let late = w.db.edit_scheduled("a", Some(&new), None).unwrap();
    assert!(matches!(late, Transition::Not(Some(row)) if row.status == ScheduledStatus::Sending));
}

#[tokio::test(start_paused = true)]
async fn a_missed_message_leaves_when_asked_and_an_unknown_one_does_not() {
    let w = World::new();
    let stub = Stub::new(vec![]);
    w.add("a", T0 - 2 * HOUR);
    w.db.sweep_scheduled(None, HOUR, T0).unwrap();
    assert_eq!(w.status("a"), ScheduledStatus::Missed);
    let sent = send_now(&w.db, stub.as_ref(), w.store.path(), "a", "cli-x", HOUR);
    assert!(matches!(sent.await.unwrap(), SentNow::Tried(m) if m.status == ScheduledStatus::Sent));

    w.add("b", T0);
    stub.answers.lock().unwrap().push(Answer::Lost);
    for expected in [true, false] {
        let sent = send_now(&w.db, stub.as_ref(), w.store.path(), "b", "cli-x", HOUR);
        assert_eq!(matches!(sent.await.unwrap(), SentNow::Tried(_)), expected);
        assert_eq!(w.status("b"), ScheduledStatus::Unknown);
    }
    assert_eq!(stub.sent().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn each_part_leaves_once_and_the_files_go_with_the_last() {
    let w = World::new();
    let stub = Stub::new(vec![Answer::Ok, Answer::Offline, Answer::Ok, Answer::Lost]);
    let dir = scheduled::files_dir(w.store.path(), "sch_1");
    let part = |n: usize| {
        std::fs::create_dir_all(dir.join(n.to_string())).unwrap();
        std::fs::write(dir.join(format!("{n}/f")), b"x").unwrap();
        ScheduledPart {
            text: (n == 0).then(|| "see".to_string()),
            files: vec![ScheduledFile {
                path: format!("{n}/f"),
                mime_type: None,
            }],
            ..Default::default()
        }
    };
    let content = ScheduledContent {
        parts: (0..3).map(part).collect(),
        ..Default::default()
    };
    w.add_with("sch_1", T0 + 5, |m| m.content = content.clone());
    let (_cancel, _daemon) = w.daemon(&stub);
    wait(10).await;
    assert_eq!(w.row("sch_1").sent_ids, ["id1"]);
    let edited = w.db.edit_scheduled("sch_1", Some(&content), None).unwrap();
    assert!(matches!(edited, Transition::Not(_)), "the text has left");
    wait(HOUR as u64).await;
    let row = w.row("sch_1");
    assert_eq!(row.status, ScheduledStatus::Unknown);
    assert_eq!(row.sent_ids, ["id1", "id2"]);
    assert_eq!(stub.sent().len(), 3);
    assert!(dir.exists(), "kept for the user");

    // Forgotten, then swept.
    w.db.cancel_scheduled("sch_1", T0).unwrap();
    wait(HOUR as u64 + 10).await;
    assert!(!dir.exists());
}

#[tokio::test(start_paused = true)]
async fn the_other_parts_do_not_leave_once_it_is_cancelled() {
    let w = World::new();
    let stub = Stub::new(vec![Answer::Cancelled(Arc::clone(&w.db))]);
    let part = |text: &str| ScheduledContent::text_only(text).parts.remove(0);
    w.add_with("a", T0 + 5, |m| {
        m.content.parts = vec![part("one"), part("two")];
    });
    let (_cancel, _daemon) = w.daemon(&stub);
    wait(60).await;
    assert_eq!(stub.sent(), ["one"]);
    assert_eq!(w.status("a"), ScheduledStatus::Cancelled);
}

#[tokio::test(start_paused = true)]
async fn a_lost_file_or_an_unknown_field_is_refused() {
    let w = World::new();
    let stub = Stub::new(vec![]);
    let (_cancel, _daemon) = w.daemon(&stub);
    w.add_with("file", T0 + 5, |m| {
        m.content.parts[0].files.push(ScheduledFile {
            path: "0/gone".into(),
            mime_type: None,
        });
    });
    w.add("newer", T0 + 5);
    w.db.conn()
        .unwrap()
        .execute(
            r#"UPDATE scheduled_messages SET content = '{"parts":[{"text":"hi","mentions":["U1"]}]}'
               WHERE id = 'newer'"#,
            [],
        )
        .unwrap();
    wait(60).await;
    for id in ["file", "newer"] {
        assert_eq!(w.status(id), ScheduledStatus::Failed);
    }
    assert!(w.row("newer").error.unwrap().contains("update void"));
    assert!(stub.sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn unless_reply_cancels_only_for_a_later_message_of_someone_else() {
    let w = World::new();
    let stub = Stub::new(vec![]);
    let (_cancel, _daemon) = w.daemon(&stub);
    caught_up(&w.db, "w", T0);
    w.message("before", T0 - 1, Some(false));
    w.message("mine", T0 + 1, Some(true));
    w.message("nobody", T0 + 1, None);
    w.add_with("a", T0 + 10, |m| m.unless_reply = true);
    w.add_with("b", T0 + 30, |m| m.unless_reply = true);
    w.add("c", T0 + 30);
    wait(20).await;
    assert_eq!(w.status("a"), ScheduledStatus::Sent);
    w.message("theirs", T0 + 20, Some(false));
    wait(20).await;
    let row = w.row("b");
    assert_eq!(row.status, ScheduledStatus::Cancelled);
    assert!(row.error.unwrap().contains("reply"));
    assert_eq!(w.status("c"), ScheduledStatus::Sent);
}

#[tokio::test(start_paused = true)]
async fn unless_reply_waits_until_the_connection_caught_up() {
    let w = World::new();
    let stub = Stub::new(vec![]);
    let (_cancel, _daemon) = w.daemon(&stub);
    w.add_with("a", T0 + 10, |m| m.unless_reply = true);
    w.add_with("b", T0 + 10, |m| m.unless_reply = true);
    wait(600).await;
    assert_eq!(w.status("a"), ScheduledStatus::Waiting);
    // The reply was among what the connection missed.
    w.message("theirs", T0 + 5, Some(false));
    caught_up(&w.db, "w", T0);
    wait(5).await;
    assert_eq!(w.status("a"), ScheduledStatus::Cancelled);
    assert!(stub.sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn unless_reply_that_never_knows_is_missed() {
    let w = World::new();
    let stub = Stub::new(vec![]);
    let (_cancel, _daemon) = w.daemon(&stub);
    w.add_with("a", T0 + 10, |m| m.unless_reply = true);
    wait(2 * HOUR as u64).await;
    assert_eq!(w.status("a"), ScheduledStatus::Missed);
    assert!(stub.sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_message_that_waits_for_replies_does_not_hold_back_the_others() {
    let w = World::new();
    let stub = Stub::new(vec![]);
    let (_cancel, _daemon) = w.daemon(&stub);
    w.add_with("a", T0 + 10, |m| m.unless_reply = true);
    w.add("b", T0 + 20);
    wait(30).await;
    assert_eq!(w.status("a"), ScheduledStatus::Waiting);
    assert_eq!(w.status("b"), ScheduledStatus::Sent);
}

#[test]
fn a_sleep_of_the_machine_asks_for_a_new_catch_up() {
    let db = Database::open_in_memory().unwrap();
    let known = |now| knows_replies(&db, "w", now).unwrap();
    assert!(!known(T0));
    caught_up(&db, "w", T0);
    assert!(known(T0 + 10));
    db.set_sync_state(DAEMON, RESUMED_KEY, &(T0 + 100).to_string())
        .unwrap();
    assert!(!known(T0 + 110));
    // It had time to notice that its connection was lost.
    assert!(known(T0 + 100 + RESUMED_SECS));
    // R5-1: a pass that started before the sleep ends after it.
    caught_up(&db, "w", T0 + 50);
    assert!(!known(T0 + 110));
    caught_up(&db, "w", T0 + 105);
    assert!(known(T0 + 110));
    missed_something(&db, "w");
    assert!(!known(T0 + 1000));
}

#[tokio::test(start_paused = true)]
async fn a_clock_that_jumps_is_followed() {
    let w = World::new();
    let stub = Stub::new(vec![]);
    let jump = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let (started, by) = (w.started, Arc::clone(&jump));
    let sender = Sender {
        db: Arc::clone(&w.db),
        connectors: vec![Arc::clone(&stub) as Arc<dyn Connector>],
        store: w.store.path().to_path_buf(),
        max_late: HOUR,
        unhealthy: Unhealthy::default(),
        last_look: LastLook::default(),
        clock: move || T0 + started.elapsed().as_secs() as i64 + by.load(Ordering::SeqCst),
    };
    w.add("soon", T0 + 5000);
    w.add("missed", T0 + 1000);
    let _daemon = sender.start(CancellationToken::new());
    wait(60).await;
    assert!(stub.sent().is_empty());
    // The machine slept for 5000 s.
    jump.store(5000, Ordering::SeqCst);
    wait(10).await;
    assert_eq!(w.status("soon"), ScheduledStatus::Sent);
    assert_eq!(w.status("missed"), ScheduledStatus::Missed);
    let resumed = w.db.get_sync_state(DAEMON, RESUMED_KEY).unwrap();
    assert!(resumed.is_some());
}

/// The loop of the connection wakes before the one of the sweeps: it must not
/// take what the store had before the sleep for all there is.
#[tokio::test(start_paused = true)]
async fn unless_reply_waits_for_a_catch_up_after_a_sleep() {
    // The time awake stands still during the sleep, or not (Windows).
    for stands_still in [true, false] {
        let w = World::new();
        let stub = Stub::new(vec![]);
        let jump = Arc::new(std::sync::atomic::AtomicI64::new(0));
        let (started, by) = (tokio::time::Instant::now(), Arc::clone(&jump));
        let sender = Sender {
            db: Arc::clone(&w.db),
            connectors: vec![Arc::clone(&stub) as Arc<dyn Connector>],
            store: w.store.path().to_path_buf(),
            max_late: HOUR,
            unhealthy: Unhealthy::default(),
            last_look: LastLook::default(),
            clock: move || T0 + started.elapsed().as_secs() as i64 + by.load(Ordering::SeqCst),
        };
        // The connection looks at 62 s, the sweeps at 60 s and 65 s.
        w.add("alarm", T0 + 62);
        w.add_with("a", T0 + 500, |m| m.unless_reply = true);
        let _daemon = sender.start(CancellationToken::new());
        caught_up(&w.db, "w", T0);
        wait(61).await;
        match stands_still {
            true => jump.store(1000, Ordering::SeqCst),
            false => tokio::time::advance(Duration::from_secs(1000)).await,
        }
        wait(20).await;
        assert_eq!(w.status("alarm"), ScheduledStatus::Sent);
        assert_eq!(w.status("a"), ScheduledStatus::Waiting, "{stands_still}");
    }
}

fn held(w: &World, id: &str) {
    w.add_with(id, T0 + HOUR, |m| {
        m.held_by = HeldBy::Service;
        m.service_id = Some("Q1".into());
    });
}

async fn change(w: &World, stub: &Arc<Stub>, id: &str, text: Option<&str>) -> HeldChange {
    let call = |op: ScheduleOp| -> scheduled::ServiceAnswer<'_> {
        Box::pin(async move { run_op(stub.as_ref(), &op).await })
    };
    match text {
        Some(text) => edit_held(&w.db, id, Some(text), None, "cli-x", call).await,
        None => cancel_held(&w.db, id, "cli-x", call).await,
    }
    .unwrap()
}

fn failing(errors: Vec<Option<SendFailure>>) -> Arc<Stub> {
    Arc::new(Stub {
        id: "w".into(),
        op_errors: Mutex::new(errors),
        ..Default::default()
    })
}

#[tokio::test]
async fn a_message_the_service_holds_is_not_sent_by_void() {
    let w = World::new();
    held(&w, "Q1");
    let due = ClaimFor::Due { max_late: HOUR };
    let claim = w.db.claim_scheduled("Q1", "daemon-a", due, T0 + HOUR);
    assert!(matches!(claim.unwrap(), Claim::Not(Some(_))));
    assert!(w
        .db
        .next_due_scheduled("w", true, T0 + 2 * HOUR)
        .unwrap()
        .is_none());
    let problems = w.db.sweep_scheduled(None, HOUR, T0 + HOUR + 61).unwrap();
    assert!(problems.is_empty());
    assert_eq!(w.status("Q1"), ScheduledStatus::HandedOver);
}

#[tokio::test]
async fn editing_on_the_service_deletes_before_it_schedules_again() {
    let w = World::new();
    held(&w, "Q1");
    let stub = failing(vec![]);
    let changed = change(&w, &stub, "Q1", Some("new")).await;
    assert!(matches!(changed, HeldChange::Done(_)));
    let row = w.row("Q1");
    assert_eq!(row.service_id.as_deref(), Some("Q2"));
    assert_eq!(row.content.unwrap().text(), "new");
    let ops = stub.ops.lock().unwrap();
    assert!(matches!(
        ops[..],
        [
            ScheduleOp::Edit { .. },
            ScheduleOp::Delete { .. },
            ScheduleOp::Schedule { .. }
        ]
    ));
}

#[tokio::test]
async fn a_failed_deletion_schedules_nothing() {
    for (failure, status) in [
        (SendFailure::Refused, ScheduledStatus::Waiting),
        (SendFailure::Unknown, ScheduledStatus::Unknown),
    ] {
        let w = World::new();
        held(&w, "Q1");
        let stub = failing(vec![Some(failure)]);
        let changed = change(&w, &stub, "Q1", Some("new")).await;
        assert!(matches!(changed, HeldChange::StillHeld(_)));
        let row = w.row("Q1");
        assert_eq!(row.status, status);
        assert_eq!(row.content.unwrap().text(), "hello");
        assert_eq!(stub.ops.lock().unwrap().len(), 2);

        held(&w, "Q3");
        let stub = failing(vec![Some(failure)]);
        let sent = send_now(&w.db, stub.as_ref(), w.store.path(), "Q3", "cli-x", HOUR);
        assert!(matches!(sent.await.unwrap(), SentNow::StillHeld(_)));
        assert!(stub.sent().is_empty());

        held(&w, "Q4");
        let stub = failing(vec![Some(failure)]);
        let cancelled = change(&w, &stub, "Q4", None).await;
        assert!(matches!(cancelled, HeldChange::StillHeld(_)));
        assert_eq!(w.status("Q4"), status);
    }
}

#[tokio::test]
async fn a_message_the_service_does_not_take_again_is_kept_and_does_not_leave() {
    for (failure, status) in [
        (SendFailure::Refused, ScheduledStatus::Failed),
        (SendFailure::Unknown, ScheduledStatus::Unknown),
    ] {
        let w = World::new();
        held(&w, "Q1");
        let stub = failing(vec![None, Some(failure)]);
        let changed = change(&w, &stub, "Q1", Some("new")).await;
        assert!(matches!(changed, HeldChange::Dropped(OpError { .. })));
        let row = w.row("Q1");
        assert_eq!((row.status, row.held_by), (status, HeldBy::Void));
        assert_eq!(row.content.unwrap().text(), "new");
    }
}

#[tokio::test]
async fn send_now_takes_a_message_back_from_the_service_first() {
    let w = World::new();
    held(&w, "Q1");
    let stub = failing(vec![]);
    let sent = send_now(&w.db, stub.as_ref(), w.store.path(), "Q1", "cli-x", HOUR);
    assert!(matches!(sent.await.unwrap(), SentNow::Tried(m) if m.status == ScheduledStatus::Sent));
    assert!(matches!(
        stub.ops.lock().unwrap()[..],
        [ScheduleOp::Delete { .. }]
    ));
    assert_eq!(stub.sent(), ["hello"]);
}

/// The service answers once the claim has ended, for example after a sleep of
/// the machine.
#[tokio::test]
async fn a_late_answer_of_the_service_does_not_send_a_cancelled_message() {
    for cancelled in [true, false] {
        let w = World::new();
        held(&w, "Q1");
        let stub = failing(vec![]);
        let db = Arc::clone(&w.db);
        *stub.meanwhile.lock().unwrap() = Some(Box::new(move || {
            let later = crate::remote_changes::unix_now() + HOUR;
            db.sweep_scheduled(None, HOUR, later).unwrap();
            if cancelled {
                let done = db.cancel_scheduled("Q1", later).unwrap();
                assert!(matches!(done, Transition::Done(_)));
            }
        }));
        let sent = send_now(&w.db, stub.as_ref(), w.store.path(), "Q1", "cli-x", HOUR);
        let sent = sent.await.unwrap();
        if cancelled {
            assert!(matches!(sent, SentNow::Not(Some(_))));
            assert_eq!(w.status("Q1"), ScheduledStatus::Cancelled);
            assert!(stub.sent().is_empty());
        } else {
            assert_eq!(w.status("Q1"), ScheduledStatus::Sent);
            assert_eq!(stub.sent(), ["hello"]);
        }
    }
}

/// R5-3: an edit asks the service to change, to delete, then to schedule. The
/// claim ends and the user cancels before the answer to one of the last two.
#[tokio::test]
async fn an_edit_does_not_bring_back_a_cancelled_message() {
    for cancelled_at in [1, 2] {
        let w = World::new();
        held(&w, "Q1");
        let db = Arc::clone(&w.db);
        let meanwhile: Meanwhile = Box::new(move || {
            let later = crate::remote_changes::unix_now() + HOUR;
            db.sweep_scheduled(None, HOUR, later).unwrap();
            let done = db.cancel_scheduled("Q1", later).unwrap();
            assert!(matches!(done, Transition::Done(_)));
        });
        let stub = Arc::new(Stub {
            id: "w".into(),
            meanwhile: Mutex::new(Some(meanwhile)),
            meanwhile_at: cancelled_at,
            ..Default::default()
        });
        let edited = change(&w, &stub, "Q1", Some("new")).await;
        assert!(matches!(edited, HeldChange::Not(Some(_))), "{edited:?}");
        assert_eq!(w.status("Q1"), ScheduledStatus::Cancelled);
        let last = stub.ops.lock().unwrap().last().cloned().unwrap();
        let ScheduleOp::Delete { service_id, .. } = last else {
            panic!("the service still holds it: {last:?}");
        };
        assert_eq!(service_id, ["Q1", "Q2"][cancelled_at - 1]);
    }
}

/// `void scheduled list` asks the service, and the message is edited, which
/// may give it another id there, before the answer is written.
#[tokio::test]
async fn an_old_answer_of_the_service_does_not_undo_an_edit() {
    // R5-4: Telegram edits in place, and keeps the id.
    for edits_in_place in [false, true] {
        let w = World::new();
        held(&w, "Q1");
        let before = w.row("Q1");
        let stub = Arc::new(Stub {
            id: "w".into(),
            edits_in_place,
            ..Default::default()
        });
        let edited = change(&w, &stub, "Q1", Some("new")).await;
        assert!(matches!(edited, HeldChange::Done(_)));
        let after = w.row("Q1");
        assert_eq!(before.service_id == after.service_id, edits_in_place);

        w.db.service_lost_scheduled(&before, T0).unwrap();
        assert_eq!(w.status("Q1"), ScheduledStatus::Waiting);
        let old = before.content.as_ref().unwrap();
        w.db.refresh_service_scheduled(&before, old, before.send_at)
            .unwrap();
        assert_eq!(w.row("Q1").content.unwrap().text(), "new");

        // An answer about the message as it is now counts.
        w.db.service_lost_scheduled(&after, T0).unwrap();
        assert_eq!(w.status("Q1"), ScheduledStatus::Cancelled);
    }
}

#[tokio::test]
async fn rows_follow_their_connection() {
    let w = World::new();
    w.add_with("a", T0 + 10, |m| {
        m.conversation_id = Some("w-c".into());
        m.target = "w-c:stub_w_7".into();
        m.reply_to = Some("w-7".into());
        m.names = vec!["w-c".into(), "bob".into()];
    });
    w.db.rename_connection("w", "z").unwrap();
    let row = w.row("a");
    assert_eq!(row.connection_id, "z");
    assert_eq!(row.conversation_id.as_deref(), Some("z-c"));
    assert_eq!(row.target, "z-c:stub_z_7");
    assert_eq!(row.reply_to.as_deref(), Some("z-7"));
    assert_eq!(row.names, ["z-c", "bob"]);

    // Another agent sees nothing of it, and cannot touch it.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    let all = Database::open(&path).unwrap();
    all.insert_scheduled(
        &NewScheduled {
            id: "a".into(),
            connection_id: "z".into(),
            connector: "stub".into(),
            conversation_id: None,
            target: "bob".into(),
            reply_to: None,
            in_thread: false,
            reply_address: None,
            names: vec![],
            content: ScheduledContent::text_only("hello"),
            held_by: HeldBy::Void,
            service_id: None,
            unless_reply: false,
            send_at: T0,
        },
        T0,
    )
    .unwrap();
    let scoped = Database::open(&path).unwrap();
    scoped.restrict_to_connections(&["other".into()]).unwrap();
    assert!(scoped.list_scheduled(true).unwrap().is_empty());
    assert!(matches!(
        scoped.cancel_scheduled("a", T0).unwrap(),
        Transition::Not(None)
    ));
    let own = Database::open(&path).unwrap();
    own.restrict_to_connections(&["z".into()]).unwrap();
    assert!(matches!(
        own.cancel_scheduled("a", T0).unwrap(),
        Transition::Done(_)
    ));

    assert_eq!(w.db.clear_connection_data("z").unwrap(), 1);
    assert!(w.db.get_scheduled("a").unwrap().is_none());
}
