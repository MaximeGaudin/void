use super::fixtures::*;
use super::*;

use crate::models::Message;

fn new(kind: ChangeKind) -> NewChange {
    NewChange {
        conversation_id: "li-c".into(),
        connection_id: "li".into(),
        external_id: "linkedin_li_c".into(),
        kind,
        data: None,
        archived_up_to: 100,
        from_inbox: true,
    }
}

fn message(id: &str, timestamp: i64) -> Message {
    make_message(id, "li-c", "li", "hi", timestamp)
}

/// An archived conversation of one message.
fn seeded() -> Database {
    let db = test_db();
    db.upsert_conversation(&make_conversation("li-c", "li", "linkedin_li_c"))
        .unwrap();
    let mut msg = message("li-1", 100);
    msg.is_archived = true;
    db.upsert_message(&msg).unwrap();
    db
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Store `kind` and send it: the caller says how it went.
fn claimed(db: &Database, kind: ChangeKind) -> RemoteChange {
    match db.request_change(&new(kind), None, now()).unwrap() {
        Requested::Claimed(change) => change,
        other => panic!("{other:?}"),
    }
}

/// Refused by the limits: nothing was sent.
fn queued(db: &Database, kind: ChangeKind) {
    let change = claimed(db, kind);
    db.change_waits(&change, Some(now()), 0, "limit", false)
        .unwrap();
}

fn stored(db: &Database) -> Option<ChangeKind> {
    db.remote_change("li-c").unwrap().map(|c| c.kind)
}

#[test]
fn the_last_wish_wins_and_one_never_sent_is_undone() {
    let db = seeded();
    queued(&db, ChangeKind::Archive);
    queued(&db, ChangeKind::Archive);
    let undone = db.request_change(&new(ChangeKind::Unarchive), None, now());
    assert!(matches!(undone, Ok(Requested::NothingToDo)));
    assert!(stored(&db).is_none());

    // The archive may have reached the service: it has to be taken back.
    let change = claimed(&db, ChangeKind::Archive);
    db.change_waits(&change, Some(now()), 1, "HTTP 503", true)
        .unwrap();
    queued(&db, ChangeKind::Unarchive);
    assert_eq!(stored(&db), Some(ChangeKind::Unarchive));
    // The service may be in any state: this archive cannot be undone either.
    queued(&db, ChangeKind::Archive);
    claimed(&db, ChangeKind::Unarchive);
}

/// Archived in void before: the service may have it archived already.
#[test]
fn an_archive_of_an_archived_conversation_is_not_undone_without_a_request() {
    let db = seeded();
    let again = NewChange {
        from_inbox: false,
        ..new(ChangeKind::Archive)
    };
    let Requested::Claimed(change) = db.request_change(&again, None, now()).unwrap() else {
        panic!("not claimed");
    };
    db.change_waits(&change, Some(now()), 0, "limit", false)
        .unwrap();
    claimed(&db, ChangeKind::Unarchive);
}

#[test]
fn a_wish_changed_while_the_former_is_sent_is_kept() {
    for outcome in ["done", "waits", "refused"] {
        let db = seeded();
        let sending = claimed(&db, ChangeKind::Archive);
        let meanwhile = db.request_change(&new(ChangeKind::Unarchive), None, now());
        assert!(matches!(meanwhile, Ok(Requested::Waiting(_))));
        // Not together with the archive.
        assert!(db.claim_next_change("li", true, now()).unwrap().is_none());

        match outcome {
            "done" => db.change_done(&sending),
            "waits" => db.change_waits(&sending, Some(now() + 999), 3, "e", true),
            _ => db.change_given_up(&sending, "e", now()),
        }
        .unwrap();
        let next = db.claim_next_change("li", true, now()).unwrap().unwrap();
        assert_eq!(next.kind, ChangeKind::Unarchive, "{outcome}");
        assert_eq!((next.attempts, next.error), (0, None), "{outcome}");
        // What the first says late changes nothing.
        db.change_done(&sending).unwrap();
        assert_eq!(stored(&db), Some(ChangeKind::Unarchive));
    }
}

#[test]
fn two_processes_do_not_send_the_same_change() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    let (a, b) = (
        Database::open(&path).unwrap(),
        Database::open(&path).unwrap(),
    );
    queued(&a, ChangeKind::Archive);
    let now = now();
    let sending = a.claim_next_change("li", true, now).unwrap().unwrap();
    assert!(b.claim_next_change("li", true, now).unwrap().is_none());
    let same = b.request_change(&new(ChangeKind::Archive), None, now);
    assert!(matches!(same, Ok(Requested::Waiting(_))));

    // Killed while sending: it is sent again, and can no longer be undone.
    let later = now + 601;
    let again = b.claim_next_change("li", true, later).unwrap().unwrap();
    a.change_done(&sending).unwrap();
    assert!(stored(&b).is_some(), "the claim is no longer its own");
    b.change_waits(&again, Some(later), 1, "e", false).unwrap();
    let taken_back = b.request_change(&new(ChangeKind::Unarchive), None, later);
    assert!(matches!(taken_back, Ok(Requested::Claimed(_))));
}

#[test]
fn a_new_message_cancels_a_waiting_archive_only() {
    let db = seeded();
    queued(&db, ChangeKind::Archive);
    // Stored as archived, or known already: nothing comes back.
    let mut old = message("li-0", 50);
    old.is_archived = true;
    db.upsert_message(&old).unwrap();
    db.upsert_message(&message("li-1", 100)).unwrap();
    assert_eq!(stored(&db), Some(ChangeKind::Archive));

    db.upsert_message(&message("li-2", 200)).unwrap();
    assert!(stored(&db).is_none());

    // The command archived the first ones, then the message came.
    let late = db.request_change(&new(ChangeKind::Archive), None, now());
    assert!(matches!(late, Ok(Requested::Overtaken)));
    assert!(stored(&db).is_none());

    for kind in [ChangeKind::Accept, ChangeKind::Unarchive] {
        queued(&db, kind);
        db.upsert_messages(&[message(kind.as_str(), 300)]).unwrap();
        assert_eq!(stored(&db), Some(kind));
    }
}

#[test]
fn a_new_message_during_the_archive_takes_it_back() {
    let db = seeded();
    let sending = claimed(&db, ChangeKind::Archive);
    db.upsert_message(&message("li-2", 200)).unwrap();
    db.change_done(&sending).unwrap();
    let next = db.claim_next_change("li", true, now()).unwrap().unwrap();
    assert_eq!(next.kind, ChangeKind::Unarchive);
}

#[test]
fn changes_follow_their_connection() {
    let db = seeded();
    queued(&db, ChangeKind::Archive);
    db.restrict_to_connections(&["other".to_string()]).unwrap();
    assert!(db.remote_changes("li").unwrap().is_empty());

    let db = seeded();
    queued(&db, ChangeKind::Archive);
    db.rename_connection("li", "pro").unwrap();
    let change = db.remote_change("pro-c").unwrap().unwrap();
    assert_eq!(
        (change.connection_id.as_str(), change.external_id.as_str()),
        ("pro", "linkedin_pro_c")
    );
    db.clear_connection_data("pro").unwrap();
    assert!(db.remote_changes("pro").unwrap().is_empty());
}

/// The agent of a hook sees the store through views.
#[test]
fn changes_are_stored_through_a_restricted_database() {
    let db = seeded();
    db.restrict_to_connections(&["li".to_string()]).unwrap();
    queued(&db, ChangeKind::Archive);
    let change = db.claim_next_change("li", true, now()).unwrap().unwrap();
    db.change_given_up(&change, "HTTP 404", now()).unwrap();
    assert!(!db.remote_changes("li").unwrap()[0].is_waiting());
    db.delay_changes("li", now()).unwrap();
    db.forget_given_up_changes("li", now() + 1).unwrap();
    assert!(db.remote_changes("li").unwrap().is_empty());
}

#[test]
fn v20_adds_the_table_to_an_existing_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL);")
        .unwrap();
    for migration in &schema::MIGRATIONS[..19] {
        migration(&conn).unwrap();
    }
    conn.execute_batch(
        "INSERT INTO conversations (id, connection_id, connector, external_id, kind)
             VALUES ('li-c', 'li', 'linkedin', 'linkedin_li_c', 'dm');
         INSERT INTO sync_state (connection_id, key, value) VALUES ('li', 'k', 'v');",
    )
    .unwrap();
    drop(conn);
    let db = Database::open(&path).unwrap();
    assert!(db.get_conversation("li-c").unwrap().is_some());
    assert_eq!(db.get_sync_state("li", "k").unwrap().as_deref(), Some("v"));
    queued(&db, ChangeKind::Archive);
}
