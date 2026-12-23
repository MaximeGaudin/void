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
        reaction: None,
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

/// `kind` with 👍 on `li-1`.
fn reaction(kind: ChangeKind) -> NewChange {
    NewChange {
        external_id: "linkedin_li_1".into(),
        archived_up_to: 0,
        from_inbox: false,
        reaction: Some(OwnReaction {
            message_id: "li-1".into(),
            emoji: "👍".into(),
        }),
        ..new(kind)
    }
}

fn react(db: &Database, kind: ChangeKind) -> RemoteChange {
    match db.request_change(&reaction(kind), None, now()).unwrap() {
        Requested::Claimed(change) => change,
        other => panic!("{other:?}"),
    }
}

fn wait(db: &Database, change: &RemoteChange, sent: bool) {
    db.change_waits(change, Some(now()), 0, "limit", sent)
        .unwrap();
}

/// Whether the store shows 👍 as the user's.
fn shown(db: &Database) -> bool {
    let metadata = db.get_message("li-1").unwrap().unwrap().metadata;
    metadata.is_some_and(|m| crate::reactions::has_own(&m, "👍"))
}

fn all_kinds(db: &Database) -> Vec<ChangeKind> {
    let changes = db.remote_changes("li").unwrap();
    changes.iter().map(|c| c.kind).collect()
}

#[test]
fn a_reaction_and_an_archive_wait_side_by_side() {
    let db = seeded();
    queued(&db, ChangeKind::Archive);
    wait(&db, &react(&db, ChangeKind::React), false);
    let mut other = reaction(ChangeKind::React);
    other.reaction.as_mut().unwrap().emoji = "🎉".into();
    let Requested::Claimed(other) = db.request_change(&other, None, now()).unwrap() else {
        panic!("not claimed");
    };
    wait(&db, &other, false);
    use ChangeKind::{Archive, React};
    assert_eq!(all_kinds(&db), [Archive, React, React]);
    assert_eq!(stored(&db), Some(Archive), "of the conversation");

    // Each ends alone, whatever happens to the others.
    let archive = db.claim_next_change("li", true, now()).unwrap().unwrap();
    let first = db.claim_next_change("li", true, now()).unwrap().unwrap();
    assert_eq!(first.reaction.as_ref().unwrap().emoji, "👍");
    db.change_done(&first).unwrap();
    assert_eq!(all_kinds(&db), [Archive, React]);
    db.change_waits(&archive, Some(now()), 0, "limit", false)
        .unwrap();
    // A new message cancels the archive only.
    db.upsert_message(&message("li-2", 200)).unwrap();
    assert_eq!(all_kinds(&db), [React]);
}

#[test]
fn a_reaction_taken_back_before_it_left_makes_no_request() {
    let db = seeded();
    wait(&db, &react(&db, ChangeKind::React), false);
    assert!(shown(&db));
    let undone = db.request_change(&reaction(ChangeKind::Unreact), None, now());
    assert!(matches!(undone, Ok(Requested::NothingToDo)));
    assert!(!shown(&db) && all_kinds(&db).is_empty());

    // The same for a removal, once the service has the reaction.
    let change = react(&db, ChangeKind::React);
    db.change_done(&change).unwrap();
    wait(&db, &react(&db, ChangeKind::Unreact), false);
    assert!(!shown(&db));
    let undone = db.request_change(&reaction(ChangeKind::React), None, now());
    assert!(matches!(undone, Ok(Requested::NothingToDo)));
    assert!(shown(&db));

    // Asked again although it was there: the removal has to be sent.
    wait(&db, &react(&db, ChangeKind::React), false);
    react(&db, ChangeKind::Unreact);
}

/// The message is deleted while its reaction waits: the tombstone stays bare.
#[test]
fn a_reaction_made_late_leaves_a_tombstone_alone() {
    let db = seeded();
    let change = react(&db, ChangeKind::React);
    db.mark_message_deleted("li-1", 300).unwrap();
    db.change_done(&change).unwrap();
    assert!(!shown(&db) && all_kinds(&db).is_empty());
}

#[test]
fn a_reaction_that_may_have_left_is_taken_back_with_a_request() {
    let db = seeded();
    wait(&db, &react(&db, ChangeKind::React), true);
    react(&db, ChangeKind::Unreact);

    let db = seeded();
    let sending = react(&db, ChangeKind::React);
    let meanwhile = db.request_change(&reaction(ChangeKind::Unreact), None, now());
    assert!(matches!(meanwhile, Ok(Requested::Waiting(_))));
    db.change_done(&sending).unwrap();
    assert!(!shown(&db), "the last wish");
    let next = db.claim_next_change("li", true, now()).unwrap().unwrap();
    assert_eq!(next.kind, ChangeKind::Unreact);
}

#[test]
fn a_refused_reaction_no_longer_shows() {
    let db = seeded();
    for _ in 0..2 {
        let change = react(&db, ChangeKind::React);
        assert!(shown(&db));
        db.change_given_up(&change, "HTTP 403", now()).unwrap();
        assert!(!shown(&db));
    }
    // The service may have taken the first request, and refuse the second.
    wait(&db, &react(&db, ChangeKind::React), true);
    let again = db.claim_next_change("li", true, now()).unwrap().unwrap();
    db.change_given_up(&again, "HTTP 400", now()).unwrap();
    assert!(shown(&db));
}

#[test]
fn a_listing_does_not_hide_what_the_service_does_not_have_yet() {
    let db = seeded();
    let bob = serde_json::json!({"emoji": "🎉", "count": 1, "is_from_me": false});
    let listed = |mine: bool| {
        let mine = mine.then(|| serde_json::json!({"emoji": "👍", "count": 1, "is_from_me": true}));
        [Some(bob.clone()), mine].into_iter().flatten().collect()
    };
    let store = |list: Vec<_>, at| db.store_reactions("li-1", &list, at).unwrap();
    let later = now() + 60;
    assert!(store(listed(false), later));
    assert!(!store(listed(false), later), "nothing new");

    let change = react(&db, ChangeKind::React);
    wait(&db, &change, false);
    store(listed(false), later);
    assert!(shown(&db), "it waits");
    let change = db.claim_next_change("li", true, now()).unwrap().unwrap();
    db.change_done(&change).unwrap();
    store(listed(false), now() - 5);
    assert!(shown(&db), "read before it was made");
    store(listed(true), later);
    assert!(shown(&db));
    // Taken back on another device.
    assert!(store(listed(false), later));
    assert!(!shown(&db));
    assert!(store(vec![], later));
    assert!(!db.store_reactions("unknown", &[], later).unwrap());
}

#[test]
fn reactions_follow_their_connection() {
    let db = seeded();
    db.restrict_to_connections(&["li".to_string()]).unwrap();
    let change = react(&db, ChangeKind::React);
    db.change_given_up(&change, "e", now()).unwrap();
    assert!(!shown(&db));

    let db = seeded();
    wait(&db, &react(&db, ChangeKind::React), false);
    db.rename_connection("li", "pro").unwrap();
    let change = db.claim_next_change("pro", true, now()).unwrap().unwrap();
    assert_eq!(change.external_id, "linkedin_pro_1");
    assert_eq!(change.reaction.unwrap().message_id, "pro-1");
}

#[test]
fn v22_keeps_what_waits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL);")
        .unwrap();
    for migration in &schema::MIGRATIONS[..21] {
        migration(&conn).unwrap();
    }
    conn.execute_batch(
        "INSERT INTO remote_changes (conversation_id, connection_id, external_id, kind, data,
             queued_at, retry_at, attempts, error, rev, undoable)
         VALUES ('li-c', 'li', 'linkedin_li_c', 'archive', '{\"a\":1}', 5, 6, 2, 'e', 'r', 1),
                ('li-b', 'li', 'linkedin_li_b', 'unarchive', NULL, 5, NULL, 0, NULL, 's', 0);",
    )
    .unwrap();
    drop(conn);
    let db = Database::open(&path).unwrap();
    use ChangeKind::{Archive, Unarchive};
    assert_eq!(all_kinds(&db), [Archive, Unarchive], "in the same order");
    let change = db.remote_change("li-c").unwrap().unwrap();
    assert_eq!((change.attempts, change.retry_at), (2, Some(6)));
    assert_eq!(change.data.unwrap()["a"], 1);
    let undone = db.request_change(&new(Unarchive), None, now());
    assert!(
        matches!(undone, Ok(Requested::NothingToDo)),
        "still undoable"
    );
}
