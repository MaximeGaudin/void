use super::fixtures::*;
use super::*;

use crate::db::mute_sync::rewrite_connection_in_id;
use crate::hooks::{HookAction, HookLogInsert};
use crate::models::{CalendarEvent, Message};

fn event(id: &str, connection_id: &str, ext: &str) -> CalendarEvent {
    CalendarEvent {
        id: id.into(),
        connection_id: connection_id.into(),
        connector: "calendar".into(),
        external_id: ext.into(),
        title: "Standup".into(),
        description: None,
        location: None,
        start_at: 1_700_000_000,
        end_at: 1_700_001_800,
        all_day: false,
        attendees: None,
        status: None,
        calendar_name: None,
        meet_link: None,
        metadata: None,
    }
}

/// A message shaped like the connectors build them for connection `conn`:
/// Reddit-style external id, Gmail-style context, Telegram-style reply id.
fn connector_message(conn: &str, native: &str, ts: i64) -> Message {
    let mut m = make_message(
        &format!("{conn}-{native}"),
        &format!("{conn}-reddit"),
        conn,
        &format!("body {native}"),
        ts,
    );
    m.external_id = format!("reddit_{conn}_{native}");
    m.context_id = Some(format!("{conn}-thread-T1"));
    m.reply_to_id = Some(format!("reddit_{conn}_p0"));
    m
}

/// Connection "red" whose native ids contain "red" again ("reddit").
fn seed_red(db: &Database) {
    let mut conv = make_conversation("red-reddit", "red", "reddit_red_reddit");
    conv.name = Some("r/reddit".into());
    db.upsert_conversation(&conv).unwrap();
    db.upsert_message(&connector_message("red", "p1", 1_000))
        .unwrap();
    let mut lone = make_message("red-p2", "red-reddit", "red", "lone", 2_000);
    lone.external_id = "reddit_red_p2".into();
    db.upsert_message(&lone).unwrap();
    db.set_sync_state("red", "cursor", "42").unwrap();
    db.upsert_event(&event("red-ev1", "red", "ev1")).unwrap();
    db.snooze_message(&lone, 10, 99_999).unwrap();
    db.snooze_message(&connector_message("red", "p1", 1_000), 10, 99_999)
        .unwrap();
    db.insert_hook_log(&HookLogInsert {
        hook_name: "h",
        trigger_type: "new_message",
        started_at: 1,
        duration_ms: 1,
        success: true,
        result: None,
        error: None,
        message_id: Some("red-p1"),
        input_prompt: None,
        raw_output: None,
    })
    .unwrap();
    let archived = |message_id: &str| HookAction {
        action: "archive".into(),
        connection_id: Some("red".into()),
        conversation_id: Some("red-reddit".into()),
        message_id: Some(message_id.into()),
        ..Default::default()
    };
    // The second message was pruned since.
    db.begin_hook_actions("run", &[archived("red-p1"), archived("red-gone")])
        .unwrap();
}

#[test]
fn rewrite_connection_in_id_only_rewrites_the_embedded_prefix() {
    assert_eq!(
        rewrite_connection_in_id("red-reddit", "red", "r2").as_deref(),
        Some("r2-reddit")
    );
    assert_eq!(
        rewrite_connection_in_id("reddit_red_reddit", "red", "r2").as_deref(),
        Some("reddit_r2_reddit")
    );
    assert_eq!(
        rewrite_connection_in_id("wa_red-group-x-1", "red", "r2").as_deref(),
        Some("wa_r2-group-x-1")
    );
    assert_eq!(
        rewrite_connection_in_id("telegram_telegram_100", "telegram", "tg").as_deref(),
        Some("telegram_tg_100")
    );
    // Not embedding the connection: left alone.
    assert_eq!(rewrite_connection_in_id("redux-1", "red", "r2"), None);
    assert_eq!(rewrite_connection_in_id("1700000.0001", "red", "r2"), None);
    assert_eq!(rewrite_connection_in_id("Abc_red_1", "red", "r2"), None);
}

#[test]
fn rename_connection_rewrites_every_table_and_survives_resync() {
    let db = test_db();
    seed_red(&db);
    db.set_sync_state("red/avatar", "bob", "his").unwrap();
    db.set_sync_state("r2/avatar", "bob", "left over").unwrap();
    db.set_sync_state("reddit/avatar", "bob", "other").unwrap();

    db.rename_connection("red", "r2").unwrap();

    let avatar = |ns: &str| db.get_sync_state(ns, "bob").unwrap();
    assert_eq!(avatar("r2/avatar").as_deref(), Some("his"));
    assert_eq!(avatar("red/avatar"), None);
    assert_eq!(avatar("reddit/avatar").as_deref(), Some("other"));

    let conv = db.get_conversation("r2-reddit").unwrap().expect("conv");
    assert_eq!(conv.connection_id, "r2");
    assert_eq!(conv.external_id, "reddit_r2_reddit");
    assert!(db.get_conversation("red-reddit").unwrap().is_none());

    let m = db.get_message("r2-p1").unwrap().expect("message");
    assert_eq!(m.connection_id, "r2");
    assert_eq!(m.conversation_id, "r2-reddit");
    assert_eq!(m.external_id, "reddit_r2_p1");
    assert_eq!(m.context_id.as_deref(), Some("r2-thread-T1"));
    assert_eq!(m.reply_to_id.as_deref(), Some("reddit_r2_p0"));

    assert_eq!(
        db.get_sync_state("r2", "cursor").unwrap().as_deref(),
        Some("42")
    );
    assert!(db.get_sync_state("red", "cursor").unwrap().is_none());

    let events = db.list_events(None, None, None, None, 100).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].id, "r2-ev1");
    assert_eq!(events[0].connection_id, "r2");

    let mut keys: Vec<String> = db
        .list_active_snoozes()
        .unwrap()
        .into_iter()
        .map(|s| {
            assert_eq!(s.connection_id, "r2");
            assert_eq!(s.conversation_id, "r2-reddit");
            s.group_key
        })
        .collect();
    keys.sort();
    assert_eq!(keys, vec!["ctx:r2-thread-T1", "msg:r2-p2"]);

    let actions = db.hook_actions("run").unwrap();
    let ids: Vec<_> = actions
        .iter()
        .map(|a| a.message_id.as_deref().unwrap())
        .collect();
    assert_eq!(ids, ["r2-p1", "r2-gone"]);
    assert_eq!(actions[0].connection_id.as_deref(), Some("r2"));
    assert_eq!(actions[0].conversation_id.as_deref(), Some("r2-reddit"));
    let logs = db
        .list_hook_logs(&crate::hooks::HookLogQuery {
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(logs[0].message_id.as_deref(), Some("r2-p1"));

    // The connector re-syncs the same rows under the new name: no error, no
    // duplicate, and the existing message is recognised as already stored.
    db.upsert_conversation(&{
        let mut c = make_conversation("r2-reddit", "r2", "reddit_r2_reddit");
        c.name = Some("r/reddit".into());
        c
    })
    .unwrap();
    assert!(!db
        .upsert_message(&connector_message("r2", "p1", 1_000))
        .unwrap());
    assert!(db
        .upsert_message(&connector_message("r2", "p3", 3_000))
        .unwrap());
    db.upsert_event(&event("r2-ev1", "r2", "ev1")).unwrap();
    assert_eq!(
        db.list_events(None, None, None, None, 100).unwrap().len(),
        1
    );
    let thread: Vec<_> = db
        .list_messages("r2-reddit", 100, None, None)
        .unwrap()
        .into_iter()
        .filter(|m| m.context_id.as_deref() == Some("r2-thread-T1"))
        .collect();
    assert_eq!(thread.len(), 2, "new reply joins the existing thread");
}

#[test]
fn rename_connection_onto_used_id_fails_and_changes_nothing() {
    let db = test_db();
    seed_red(&db);
    db.set_sync_state("taken", "k", "v").unwrap();

    let err = db.rename_connection("red", "taken").unwrap_err();
    assert!(err.to_string().contains("already has data"), "{err}");

    assert!(db.get_message("red-p1").unwrap().is_some());
    assert_eq!(
        db.get_sync_state("red", "cursor").unwrap().as_deref(),
        Some("42")
    );
    let fk: i64 = db
        .conn()
        .unwrap()
        .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
        .unwrap();
    assert_eq!(fk, 1, "foreign keys must stay enabled");
}

#[test]
fn rename_connection_failure_midway_rolls_back() {
    let db = test_db();
    seed_red(&db);
    // A message of another connection already holds the id the rename would
    // produce for red-p2, so the messages UPDATE fails after sync_state and
    // conversations were rewritten.
    let mut other_conv = make_conversation("other-c", "other", "X");
    other_conv.connector = "slack".into();
    db.upsert_conversation(&other_conv).unwrap();
    db.upsert_message(&make_message("r2-p2", "other-c", "other", "x", 5))
        .unwrap();

    assert!(db.rename_connection("red", "r2").is_err());
    assert!(db.get_conversation("red-reddit").unwrap().is_some());
    assert!(db.get_conversation("r2-reddit").unwrap().is_none());
    assert_eq!(
        db.get_sync_state("red", "cursor").unwrap().as_deref(),
        Some("42")
    );
}
