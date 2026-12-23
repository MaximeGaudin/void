use super::fixtures::*;
use crate::db::{Database, WakeReason};
use crate::models::Message;

fn in_context(mut msg: Message, ctx: &str) -> Message {
    msg.context_id = Some(ctx.into());
    msg
}

fn archived(db: &Database, id: &str) -> bool {
    db.get_message(id).unwrap().unwrap().is_archived
}

/// Two messages of thread `t1` plus an unrelated one, `m2` snoozed until 5_000.
fn seed_snoozed_thread(db: &Database) -> Message {
    db.upsert_conversation(&make_conversation("c1", "test-slack", "C1"))
        .unwrap();
    db.upsert_message(&in_context(
        make_message("m1", "c1", "test-slack", "a", 1_000),
        "t1",
    ))
    .unwrap();
    let m2 = in_context(make_message("m2", "c1", "test-slack", "b", 1_100), "t1");
    db.upsert_message(&m2).unwrap();
    db.upsert_message(&make_message("other", "c1", "test-slack", "c", 1_200))
        .unwrap();

    db.mark_message_archived_with_context("m2").unwrap();
    db.snooze_message(&m2, 2_000, 5_000).unwrap();
    m2
}

#[test]
fn snooze_is_listed_and_not_due_before_its_time() {
    let db = test_db();
    seed_snoozed_thread(&db);

    let active = db.list_active_snoozes().unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].group_key, "ctx:t1");
    assert_eq!(active[0].snoozed_until, 5_000);
    assert!(db.snoozes_to_wake(4_999).unwrap().is_empty());
}

#[test]
fn due_snooze_resurfaces_the_whole_group() {
    let db = test_db();
    seed_snoozed_thread(&db);

    let due = db.snoozes_to_wake(5_000).unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].1, WakeReason::Due);

    let unarchived = db.resurface_snooze(&due[0].0, 5_000).unwrap();
    assert_eq!(unarchived, 2);
    assert!(!archived(&db, "m1"));
    assert!(!archived(&db, "m2"));
    assert!(db.list_active_snoozes().unwrap().is_empty());

    let m2 = db.get_message("m2").unwrap().unwrap();
    let row = db.snooze_for_message(&m2).unwrap().unwrap();
    assert_eq!(row.resurfaced_at, Some(5_000));
    // Resurfaced rows are not woken again.
    assert!(db.snoozes_to_wake(9_999).unwrap().is_empty());
}

#[test]
fn new_unarchived_message_in_group_interrupts_snooze() {
    let db = test_db();
    seed_snoozed_thread(&db);

    db.upsert_message(&in_context(
        make_message("m3", "c1", "test-slack", "new", 3_000),
        "t1",
    ))
    .unwrap();

    let due = db.snoozes_to_wake(3_000).unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].1, WakeReason::Interrupted);
}

#[test]
fn unrelated_activity_does_not_interrupt_snooze() {
    let db = test_db();
    seed_snoozed_thread(&db);

    db.upsert_message(&make_message("m4", "c1", "test-slack", "elsewhere", 3_000))
        .unwrap();
    assert!(db.snoozes_to_wake(3_000).unwrap().is_empty());
}

#[test]
fn message_without_context_snoozes_alone() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c1", "test-slack", "C1"))
        .unwrap();
    let solo = make_message("solo", "c1", "test-slack", "x", 1_000);
    db.upsert_message(&solo).unwrap();
    db.upsert_message(&make_message("peer", "c1", "test-slack", "y", 1_000))
        .unwrap();

    db.mark_message_archived_with_context("solo").unwrap();
    let snooze = db.snooze_message(&solo, 1_500, 2_000).unwrap();
    assert_eq!(snooze.group_key, "msg:solo");
    // `peer` is unarchived but not in the group.
    assert!(db.snoozes_to_wake(1_999).unwrap().is_empty());

    assert_eq!(db.resurface_snooze(&snooze, 2_000).unwrap(), 1);
    assert!(!archived(&db, "solo"));
}

#[test]
fn cancel_unarchives_and_forgets_snooze() {
    let db = test_db();
    let m2 = seed_snoozed_thread(&db);
    let snooze = db.snooze_for_message(&m2).unwrap().unwrap();

    assert_eq!(db.cancel_snooze(&snooze).unwrap(), 2);
    assert!(!archived(&db, "m1"));
    assert!(db.snooze_for_message(&m2).unwrap().is_none());
}

#[test]
fn snoozing_again_replaces_a_resurfaced_row() {
    let db = test_db();
    let m2 = seed_snoozed_thread(&db);
    let snooze = db.snooze_for_message(&m2).unwrap().unwrap();
    db.resurface_snooze(&snooze, 5_000).unwrap();

    let again = db.snooze_message(&m2, 6_000, 9_000).unwrap();
    assert_eq!(again.resurfaced_at, None);
    let row = db.snooze_for_message(&m2).unwrap().unwrap();
    assert_eq!(row.snoozed_until, 9_000);
    assert!(row.is_active());
}

#[test]
fn snoozes_for_messages_keys_by_group() {
    let db = test_db();
    seed_snoozed_thread(&db);
    let m1 = db.get_message("m1").unwrap().unwrap();
    let other = db.get_message("other").unwrap().unwrap();

    let map = db.snoozes_for_messages(&[m1, other]).unwrap();
    assert_eq!(map.len(), 1);
    assert!(map.contains_key("ctx:t1"));
}

#[test]
fn archive_until_archives_nothing_when_the_snooze_cannot_be_recorded() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c", "acc", "c"))
        .unwrap();
    db.upsert_message(&make_message("m", "c", "acc", "hello", 50))
        .unwrap();
    let msg = db.get_message("m").unwrap().unwrap();
    let run = |sql: &str| db.conn().unwrap().execute_batch(sql).unwrap();
    run("CREATE TRIGGER full BEFORE INSERT ON snoozes BEGIN SELECT RAISE(ABORT, 'full'); END");
    assert!(db.archive_until(&msg, 1, 1_000).is_err());
    assert!(!db.get_message("m").unwrap().unwrap().is_archived);

    run("DROP TRIGGER full");
    let (archived, snooze) = db.archive_until(&msg, 1, 1_000).unwrap();
    assert_eq!((archived.len(), snooze.snoozed_until), (1, 1_000));
    assert!(db.get_message("m").unwrap().unwrap().is_archived);
    assert_eq!(db.list_active_snoozes().unwrap(), [snooze]);
}

/// The first reply to a Slack message moves it from its one-hour group to a
/// thread: its snooze ended on a group without it, and it stayed archived.
#[test]
fn a_snooze_follows_a_message_that_changes_group() {
    // The snoozed message moves, then the one archived with it.
    for moved in ["m2", "m1"] {
        let db = test_db();
        db.upsert_conversation(&make_conversation("c1", "test-slack", "C1"))
            .unwrap();
        let message =
            |id: &str, at, ctx| in_context(make_message(id, "c1", "test-slack", id, at), ctx);
        let old = message("old", 900, "hour");
        db.upsert_message(&old).unwrap();
        db.mark_message_archived("old").unwrap();
        for (id, at) in [("m1", 1_000), ("m2", 1_100)] {
            db.upsert_message(&message(id, at, "hour")).unwrap();
        }
        let m2 = db.get_message_exact("m2").unwrap().unwrap();
        db.archive_until(&m2, 2_000, 5_000).unwrap();

        db.upsert_message(&message(moved, 1_050, "thread")).unwrap();
        let m2 = db.get_message_exact("m2").unwrap().unwrap();
        assert!(db.snooze_for_message(&m2).unwrap().unwrap().is_active());
        assert!(db.snoozes_to_wake(4_999).unwrap().is_empty(), "{moved}");

        let due = db.snoozes_to_wake(5_000).unwrap();
        assert_eq!(due.len(), 2, "the thread and what is left of the group");
        for (snooze, _) in due {
            assert!(db.get_message_exact(&snooze.message_id).unwrap().is_some());
            db.resurface_snooze(&snooze, 5_000).unwrap();
        }
        assert!(!archived(&db, "m1") && !archived(&db, "m2"), "{moved}");
    }
}

/// A snooze that a deleted message alone would keep is over.
#[test]
fn a_group_left_with_deleted_messages_only_loses_its_snooze() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c1", "test-slack", "C1"))
        .unwrap();
    let message = |id: &str, ctx| in_context(make_message(id, "c1", "test-slack", id, 1_000), ctx);
    for id in ["m1", "m2"] {
        db.upsert_message(&message(id, "hour")).unwrap();
    }
    db.archive_until(&message("m2", "hour"), 2_000, 5_000)
        .unwrap();
    db.mark_message_deleted("m1", 3_000).unwrap();
    db.upsert_message(&message("m2", "thread")).unwrap();
    let left = db.list_active_snoozes().unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].group_key, "ctx:thread");
}

/// A reply in the thread the snoozed message started wakes it.
#[test]
fn a_reply_in_the_new_thread_interrupts_the_snooze() {
    let db = test_db();
    seed_snoozed_thread(&db);
    let thread = |id: &str, at| in_context(make_message(id, "c1", "test-slack", id, at), "t2");
    db.upsert_message(&thread("reply", 3_000)).unwrap();
    assert!(db.snoozes_to_wake(3_000).unwrap().is_empty());
    db.upsert_message(&thread("m2", 1_100)).unwrap();
    let woken = db.snoozes_to_wake(3_000).unwrap();
    assert_eq!(woken.len(), 1);
    assert_eq!(woken[0].1, WakeReason::Interrupted);
    db.resurface_snooze(&woken[0].0, 3_000).unwrap();
    assert!(!archived(&db, "m2"));
    // The other message of the group is still snoozed.
    assert!(archived(&db, "m1"));
    let left = db.list_active_snoozes().unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].message_id, "m1");
}

#[test]
fn a_message_alone_takes_its_snooze_to_its_first_group() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c1", "test-slack", "C1"))
        .unwrap();
    let solo = make_message("solo", "c1", "test-slack", "x", 1_000);
    db.upsert_message(&solo).unwrap();
    db.archive_until(&solo, 1_500, 2_000).unwrap();
    db.upsert_message(&in_context(solo, "t1")).unwrap();
    let active = db.list_active_snoozes().unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].group_key, "ctx:t1");
    assert_eq!(db.resurface_snooze(&active[0], 2_000).unwrap(), 1);
}
