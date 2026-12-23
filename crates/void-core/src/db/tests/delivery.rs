//! Delivery and read status of the user's own messages.

use super::fixtures::*;
use super::*;
use crate::models::{
    Conversation, ConversationKind, Delivery, DeliveryStatus::*, Message, Reader, MAX_READERS,
};
use serde_json::json;

const CONN: &str = "wa";

fn db() -> Database {
    let db = test_db();
    for (id, kind) in [
        ("dm", ConversationKind::Dm),
        ("group", ConversationKind::Group),
    ] {
        let conv = Conversation {
            kind,
            ..make_conversation(id, CONN, id)
        };
        db.upsert_conversation(&conv).unwrap();
    }
    db
}

fn own(id: &str, conv: &str, ts: i64) -> Message {
    Message {
        is_from_me: Some(true),
        metadata: Some(json!({"is_from_me": true, "delivery": Delivery::new(Sent, Some(ts))})),
        ..make_message(id, conv, CONN, "hello", ts)
    }
}

fn receive(db: &Database, id: &str, conv: &str, delivery: Delivery) -> ChangeOutcome {
    let external = make_message(id, conv, CONN, "", 0).external_id;
    db.apply_receipt(
        &ReceiptTarget {
            connection_id: CONN,
            external_id: &external,
            conversation_ids: &[conv.to_string()],
            any_direct: false,
        },
        &delivery,
    )
    .unwrap()
}

fn get(db: &Database, id: &str) -> Message {
    db.get_message(id).unwrap().unwrap()
}

fn status(db: &Database, id: &str) -> Option<(crate::models::DeliveryStatus, Option<i64>)> {
    get(db, id).delivery().map(|d| (d.status, d.at))
}

fn read_by(id: &str, at: i64) -> Delivery {
    Delivery::new(Read, Some(at)).with_readers(vec![Reader {
        id: id.into(),
        name: None,
        at: Some(at),
    }])
}

fn waiting(db: &Database) -> i64 {
    let conn = db.conn().unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM sync_state WHERE connection_id = 'wa/pending-receipt'",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn the_status_only_moves_forward() {
    let db = db();
    db.upsert_message(&own("m", "dm", 10)).unwrap();
    assert_eq!(status(&db, "m"), Some((Sent, Some(10))));
    for (received, outcome, expected) in [
        ((Failed, 11), ChangeOutcome::Applied, (Failed, 11)),
        ((Sent, 12), ChangeOutcome::Unchanged, (Failed, 11)),
        ((Read, 20), ChangeOutcome::Applied, (Read, 20)),
        ((Delivered, 15), ChangeOutcome::Unchanged, (Read, 20)),
        ((Read, 30), ChangeOutcome::Unchanged, (Read, 20)),
        ((Failed, 40), ChangeOutcome::Unchanged, (Read, 20)),
    ] {
        let received = Delivery::new(received.0, Some(received.1));
        assert_eq!(receive(&db, "m", "dm", received), outcome);
        assert_eq!(status(&db, "m"), Some((expected.0, Some(expected.1))));
    }
    // Synced again, with or without a status.
    db.upsert_message(&own("m", "dm", 10)).unwrap();
    db.upsert_message(&Message {
        metadata: None,
        ..own("m", "dm", 10)
    })
    .unwrap();
    assert_eq!(status(&db, "m"), Some((Read, Some(20))));
}

#[test]
fn a_version_older_than_the_edit_still_brings_its_status() {
    let db = db();
    let mut msg = own("m", "dm", 10);
    db.upsert_message(&msg).unwrap();
    db.mark_message_edited("m", "new", 20).unwrap();
    assert_eq!(status(&db, "m"), Some((Sent, Some(10))));
    msg.metadata = Some(json!({"delivery": Delivery::new(Read, None)}));
    db.upsert_message(&msg).unwrap();
    assert_eq!(status(&db, "m"), Some((Read, None)));
    assert_eq!(get(&db, "m").body.as_deref(), Some("new"));
}

#[test]
fn only_own_messages_of_the_right_conversation_have_one() {
    let db = db();
    db.upsert_message(&own("mine", "group", 10)).unwrap();
    db.upsert_message(&Message {
        is_from_me: Some(false),
        ..make_message("theirs", "dm", CONN, "hi", 10)
    })
    .unwrap();
    let read = || Delivery::new(Read, Some(20));
    assert_eq!(receive(&db, "theirs", "dm", read()), ChangeOutcome::Refused);
    assert_eq!(receive(&db, "mine", "dm", read()), ChangeOutcome::Refused);
    let external = get(&db, "mine").external_id;
    let target = ReceiptTarget {
        connection_id: CONN,
        external_id: &external,
        conversation_ids: &[],
        any_direct: true,
    };
    assert_eq!(
        db.apply_receipt(&target, &read()).unwrap(),
        ChangeOutcome::Refused
    );
    assert_eq!(status(&db, "mine"), Some((Sent, Some(10))));
    assert_eq!(status(&db, "theirs"), None);
    let json = serde_json::to_value(get(&db, "theirs")).unwrap();
    assert!(json.get("delivery").is_none());
}

#[test]
fn a_deleted_message_has_no_status() {
    let db = db();
    db.upsert_message(&own("m", "dm", 10)).unwrap();
    db.mark_message_deleted("m", 20).unwrap();
    assert_eq!(
        receive(&db, "m", "dm", Delivery::new(Read, None)),
        ChangeOutcome::Unchanged
    );
    db.upsert_message(&own("m", "dm", 10)).unwrap();
    assert_eq!(status(&db, "m"), None);

    // Read, then deleted, both before it arrives.
    receive(&db, "late", "dm", Delivery::new(Read, None));
    let late = own("late", "dm", 10);
    let target = ChangeTarget {
        connection_id: CONN,
        external_id: &late.external_id,
        conversation_id: "dm",
    };
    let deleted = MessageChange::Deleted { at: 20 };
    db.apply_message_change(target, &ChangeAuthor::Trusted, &deleted)
        .unwrap();
    db.upsert_message(&late).unwrap();
    assert!(get(&db, "late").is_deleted());
    assert_eq!(status(&db, "late"), None);
}

#[test]
fn receipts_wait_for_their_message() {
    let db = db();
    for (reader, at) in [("bob", 20), ("eve", 30), ("bob", 40)] {
        assert_eq!(
            receive(&db, "m", "group", read_by(reader, at)),
            ChangeOutcome::Waiting
        );
    }
    receive(&db, "m", "dm", Delivery::new(Failed, None));
    assert_eq!(waiting(&db), 2);
    db.upsert_message(&own("m", "group", 10)).unwrap();
    assert_eq!(waiting(&db), 0);
    let delivery = get(&db, "m").delivery().unwrap();
    assert_eq!((delivery.status, delivery.at), (Read, Some(20)));
    let readers = delivery.read_by.unwrap();
    let readers: Vec<_> = readers.iter().map(|r| (r.id.as_str(), r.at)).collect();
    assert_eq!(readers, [("bob", Some(20)), ("eve", Some(30))]);
}

#[test]
fn what_waits_is_bounded() {
    let db = db();
    for i in 0..510 {
        receive(&db, &format!("m{i}"), "dm", Delivery::new(Read, None));
    }
    assert_eq!(waiting(&db), 500);
}

#[test]
fn readers_of_a_large_group_are_bounded() {
    let db = db();
    db.upsert_message(&own("m", "group", 10)).unwrap();
    for i in 0..MAX_READERS + 5 {
        let outcome = receive(&db, "m", "group", read_by(&format!("p{i}"), 20));
        let expected = if i < MAX_READERS {
            ChangeOutcome::Applied
        } else {
            ChangeOutcome::Unchanged
        };
        assert_eq!(outcome, expected, "{i}");
    }
    let readers = get(&db, "m").delivery().unwrap().read_by.unwrap();
    assert_eq!(readers.len(), MAX_READERS);
}

#[tokio::test]
async fn a_status_runs_no_hook() {
    let db = db();
    let (runner, runs) = crate::test_fixtures::hooks::counting_hook_runner();
    db.set_hook_runner(runner);
    let msg = own("m", "dm", chrono::Utc::now().timestamp());
    receive(&db, "m", "dm", Delivery::new(Delivered, None));
    db.upsert_message(&msg).unwrap();
    receive(&db, "m", "dm", Delivery::new(Read, None));
    db.update_deliveries(
        CONN,
        &[(msg.external_id.clone(), Delivery::new(Read, Some(1)))],
    )
    .unwrap();
    assert_eq!(status(&db, "m"), Some((Read, Some(1))));
    assert!(runs.settled_runs().await.is_empty());
}

#[test]
fn a_failed_message_can_be_sent_again() {
    let db = db();
    let msg = own("m", "dm", 10);
    db.upsert_message(&msg).unwrap();
    let now = |status| {
        let current = [
            (msg.external_id.clone(), Delivery::new(status, Some(50))),
            ("unknown".to_string(), Delivery::new(status, None)),
        ];
        db.update_deliveries(CONN, &current).unwrap()
    };
    assert_eq!((now(Failed), now(Failed)), (1, 0));
    assert_eq!((now(Sent), now(Sent)), (1, 0));
    assert_eq!((now(Read), now(Sent)), (1, 0));
    assert_eq!(status(&db, "m"), Some((Read, Some(50))));
}

#[test]
fn the_json_has_it_at_the_top_level_only() {
    let db = db();
    let mut msg = own("m", "group", 0);
    msg.metadata = Some(json!({ "delivery": read_by("bob", 0) }));
    db.upsert_message(&msg).unwrap();
    let json = serde_json::to_value(get(&db, "m")).unwrap();
    assert_eq!(
        json["delivery"],
        json!({"status": "read", "at": "1970-01-01T00:00:00Z",
               "read_by": [{"id": "bob", "name": null, "at": "1970-01-01T00:00:00Z"}]})
    );
    assert!(json["metadata"].is_null());
    let back: Message = serde_json::from_value(json).unwrap();
    assert_eq!(back.delivery(), msg.delivery());
}
