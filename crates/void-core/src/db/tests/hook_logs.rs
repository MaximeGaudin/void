use super::fixtures::*;
use crate::hooks::{
    ActionOutcome, Hook, HookAction, HookExecResult, HookLog, HookLogInsert, HookLogQuery,
    HookRunStart, MessageFilter, RunStatus, Trigger,
};

fn log(db: &crate::db::Database, name: &str, started_at: i64, success: bool) {
    db.insert_hook_log(&HookLogInsert {
        hook_name: name,
        trigger_type: "new_message",
        started_at,
        duration_ms: 10,
        success,
        result: None,
        error: None,
        message_id: None,
        input_prompt: None,
        raw_output: None,
    })
    .unwrap();
}

#[test]
fn hook_last_runs_reports_latest_entry_per_hook() {
    let db = test_db();
    assert!(db.hook_last_runs().unwrap().is_empty());

    log(&db, "slack-triage", 100, true);
    log(&db, "slack-triage", 200, false);
    log(&db, "digest", 150, true);

    let runs = db.hook_last_runs().unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].hook_name, "digest");
    assert_eq!(runs[0].runs, 1);
    assert_eq!(runs[1].hook_name, "slack-triage");
    assert_eq!(runs[1].last_started_at, 200);
    assert_eq!(runs[1].last_status, RunStatus::Failed);
    assert_eq!(runs[1].runs, 2);
}

#[test]
fn count_messages_for_hook_counts_what_should_have_fired() {
    let db = test_db();
    for (id, muted) in [("c1", false), ("c2", true)] {
        let mut conv = make_conversation_with_connector(id, "acct", id, "slack");
        conv.is_muted = muted;
        db.upsert_conversation(&conv).unwrap();
    }
    let add = |id: &str, conv: &str, connector: &str, sender: &str, sent: i64, synced: i64| {
        let mut m = make_message_with_connector(id, conv, "acct", "body", sent, connector);
        m.external_id = format!("ext-{id}");
        m.sender = sender.into();
        m.synced_at = Some(synced);
        db.upsert_message(&m).unwrap();
    };
    add("before", "c1", "slack", "U1", 1_000, 1_000);
    add("alice", "c1", "slack", "U1", 20_000, 20_000);
    add("bob", "c1", "slack", "U2", 20_000, 20_000);
    add("mail", "c1", "gmail", "U1", 20_000, 20_000);
    add("own", "c1", "slack", "me", 20_000, 20_000);
    add("muted", "c2", "slack", "U1", 20_000, 20_000);
    add("backfill", "c1", "slack", "U1", 10, 20_000);

    let count = |trigger: Trigger, since: i64| {
        db.count_messages_for_hook(&Hook::new("h", trigger, "p"), since)
            .unwrap()
    };
    assert_eq!(count(Trigger::new_message(None), 1_500), 3);
    assert_eq!(count(Trigger::new_message(Some("slack")), 1_500), 2);
    assert_eq!(count(Trigger::new_message(Some("slack")), 0), 3);
    assert_eq!(count(Trigger::new_message(Some("slack")), 20_000), 0);

    let from = |senders: &[&str]| Trigger::NewMessage {
        connector: Some("slack".into()),
        filter: MessageFilter {
            from: Some(senders.iter().map(|s| s.to_string()).collect()),
            ..Default::default()
        },
    };
    assert_eq!(count(from(&["u1"]), 1_500), 1);
    assert_eq!(count(from(&["U9"]), 1_500), 0);
    assert_eq!(
        count(from(&[]), 1_500),
        0,
        "an invalid filter accepts nothing"
    );
}

fn start(db: &crate::db::Database, run_id: &str, trigger: &str, started_at: i64) {
    db.start_hook_run(&HookRunStart {
        run_id,
        hook_name: "triage",
        trigger_type: trigger,
        started_at,
        message_id: None,
        input_prompt: "the prompt",
    })
    .unwrap();
}

fn exec(status: RunStatus) -> anyhow::Result<HookExecResult> {
    Ok(HookExecResult {
        input_prompt: "the prompt".into(),
        raw_output: "the output".into(),
        result_summary: "the summary".into(),
        status,
        error: None,
    })
}

/// The newest first.
fn logs(db: &crate::db::Database, full: bool) -> Vec<HookLog> {
    db.list_hook_logs(&HookLogQuery {
        limit: 100,
        full,
        ..Default::default()
    })
    .unwrap()
}

#[test]
fn a_run_is_visible_while_it_lasts() {
    let db = test_db();
    start(&db, "r1", "schedule", 100);
    let running = &logs(&db, true)[0];
    assert_eq!(running.status, RunStatus::Running);
    assert!(!running.success);
    assert_eq!(running.input_prompt.as_deref(), Some("the prompt"));

    db.finish_hook_run("r1", 1500, &exec(RunStatus::Timeout))
        .unwrap();
    let done = &logs(&db, true)[0];
    assert_eq!((done.status, done.duration_ms), (RunStatus::Timeout, 1500));
    assert_eq!(done.raw_output.as_deref(), Some("the output"));
    let light = &logs(&db, false)[0];
    assert_eq!(light.result.as_deref(), Some("the summary"));
    assert!(light.input_prompt.is_none() && light.raw_output.is_none());
}

#[test]
fn leftovers_are_interrupted_but_not_a_test_in_progress() {
    let db = test_db();
    for (run, trigger) in [("r1", "new_message"), ("r2", "schedule"), ("r3", "test")] {
        start(&db, run, trigger, 100);
    }
    start(&db, "r4", "schedule", 100);
    db.finish_hook_run("r4", 1, &exec(RunStatus::Success))
        .unwrap();

    let me = std::process::id();
    assert_eq!(db.interrupt_stale_hook_runs(|pid| pid == me).unwrap(), 2);
    let status = |run: &str| {
        let all = logs(&db, false);
        all.iter()
            .find(|l| l.run_id.as_deref() == Some(run))
            .unwrap()
            .status
    };
    assert_eq!(status("r1"), RunStatus::Interrupted);
    assert_eq!(status("r2"), RunStatus::Interrupted);
    assert_eq!(status("r3"), RunStatus::Running);
    assert_eq!(status("r4"), RunStatus::Success);

    // The process of the test is gone.
    assert_eq!(db.interrupt_stale_hook_runs(|_| false).unwrap(), 1);
    assert_eq!(status("r3"), RunStatus::Interrupted);
}

#[test]
fn tests_do_not_count_as_runs_for_doctor() {
    let db = test_db();
    start(&db, "r1", "test", 500);
    assert!(db.hook_last_runs().unwrap().is_empty());
    start(&db, "r2", "schedule", 100);
    let runs = db.hook_last_runs().unwrap();
    assert_eq!((runs[0].last_started_at, runs[0].runs), (100, 1));
}

fn action(name: &str, outcome: ActionOutcome, created_at: i64) -> HookAction {
    HookAction {
        action: name.into(),
        outcome,
        created_at,
        ..Default::default()
    }
}

#[test]
fn journal_rows_are_completed_and_counted() {
    let db = test_db();
    let begun = [
        action("archive", ActionOutcome::Pending, 1),
        action("archive", ActionOutcome::Pending, 1),
        action("send", ActionOutcome::Pending, 1),
    ];
    let ids = db.begin_hook_actions("r1", &begun).unwrap();
    db.begin_hook_actions("other", &begun[..1]).unwrap();
    assert!(db
        .hook_actions("r1")
        .unwrap()
        .iter()
        .all(|a| a.outcome == ActionOutcome::Pending));

    let ended = [
        HookAction {
            message_id: Some("m1".into()),
            ..action("archive", ActionOutcome::Done, 1)
        },
        action("archive", ActionOutcome::Failed, 1),
        action("send", ActionOutcome::Refused, 1),
    ];
    let sibling = action("archive", ActionOutcome::Done, 2);
    db.finish_hook_actions("r1", &ids, &ended, &[(Some(0), sibling)])
        .unwrap();

    let rows = db.hook_actions("r1").unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0].message_id.as_deref(), Some("m1"));
    assert_eq!(rows[3].parent_id, Some(ids[0]));
    let counts = &db.hook_action_counts(&["r1", "none"]).unwrap()["r1"];
    assert_eq!(
        counts.action_counts,
        [("archive".to_string(), 1)].into(),
        "the sibling comes with the first archive"
    );
    assert_eq!((counts.actions_refused, counts.actions_failed), (1, 1));
}

#[test]
fn retention_drops_the_output_first_then_the_run() {
    const DAY: i64 = 86_400;
    let db = test_db();
    let now = 1_000 * DAY;
    for (run, age) in [("new", 5), ("old", 20), ("ancient", 50)] {
        start(&db, run, "schedule", now - age * DAY);
        db.finish_hook_run(run, 1, &exec(RunStatus::Success))
            .unwrap();
        db.begin_hook_actions(
            run,
            &[action("archive", ActionOutcome::Done, now - age * DAY)],
        )
        .unwrap();
    }
    db.prune_hook_logs(now - 10 * DAY, now - 40 * DAY).unwrap();
    let left = logs(&db, true);
    assert_eq!(left.len(), 2);
    assert_eq!(left[0].run_id.as_deref(), Some("old"));
    assert!(left[0].raw_output.is_none() && left[0].input_prompt.is_none());
    assert_eq!(left[0].result.as_deref(), Some("the summary"));
    assert!(left[1].raw_output.is_some());
    assert_eq!(db.hook_actions("old").unwrap().len(), 1);
    assert!(db.hook_actions("ancient").unwrap().is_empty());
}

/// Two commands at the same moment cannot both take the last action.
#[test]
fn the_action_limit_holds_under_concurrency() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    let db = crate::db::Database::open(&path).unwrap();
    start(&db, "r1", "schedule", 100);
    let refused = action("send", ActionOutcome::Refused, 1);
    db.begin_hook_actions("r1", &[refused]).unwrap();

    let threads: Vec<_> = (0..8)
        .map(|_| {
            let path = path.clone();
            std::thread::spawn(move || {
                let db = crate::db::Database::open(&path).unwrap();
                let one = [action("archive", ActionOutcome::Pending, 1)];
                let taken = (0..5).filter(|_| {
                    let begun = db.begin_limited_hook_actions("r1", "triage", 7, &one);
                    begun.unwrap().is_some()
                });
                taken.count()
            })
        })
        .collect();
    let taken: usize = threads.into_iter().map(|t| t.join().unwrap()).sum();
    assert_eq!(taken, 7);

    let two = [
        action("archive", ActionOutcome::Pending, 1),
        action("archive", ActionOutcome::Pending, 1),
    ];
    let begin =
        |run: &str, hook: &str, max: u32| db.begin_limited_hook_actions(run, hook, max, &two);
    assert_eq!(begin("r1", "triage", 8).unwrap(), None, "all or nothing");
    assert!(begin("r1", "triage", 9).unwrap().is_some());
    assert!(begin("unknown", "triage", 9).is_err());
    assert!(begin("r1", "other", 9).is_err());
    db.finish_hook_run("r1", 1, &exec(RunStatus::Success))
        .unwrap();
    assert!(begin("r1", "triage", 100).is_err(), "the run is over");
}
