use super::fixtures::*;
use super::*;

#[test]
fn upsert_message_reports_new_then_existing_and_updates() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();
    let mut m = make_message("m", "c", "test-slack", "first", 1);
    assert!(!db.message_exists("test-slack", "ext-m").unwrap());
    assert!(db.upsert_message(&m).unwrap(), "first upsert is new");
    assert!(db.message_exists("test-slack", "ext-m").unwrap());

    m.body = Some("edited".into());
    m.sender_avatar_url = None;
    assert!(
        !db.upsert_message(&m).unwrap(),
        "second upsert is an update"
    );
    assert_eq!(
        db.get_message("m").unwrap().unwrap().body.as_deref(),
        Some("edited")
    );
}

#[test]
fn concurrent_upserts_of_one_message_report_new_once() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("void.db");
    let setup = Database::open(&path).unwrap();
    setup
        .upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();

    let handles: Vec<_> = (0..4)
        .map(|_| {
            let path = path.clone();
            std::thread::spawn(move || {
                let db = Database::open(&path).unwrap();
                let m = make_message("m", "c", "test-slack", "hi", 1);
                (0..5)
                    .map(|_| db.upsert_message(&m).unwrap())
                    .filter(|new| *new)
                    .count()
            })
        })
        .collect();
    let news: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
    assert_eq!(news, 1, "exactly one handle sees the message as new");
}
