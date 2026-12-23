use super::fixtures::*;
use crate::hooks::{Hook, HookLogInsert, MessageFilter, Trigger};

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
    assert!(!runs[1].last_success);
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
