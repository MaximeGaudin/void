//! Who the user is on each connection, and `is_from_me` of every message.

use super::fixtures::*;
use super::*;
use crate::models::{Identity, Message};

const PHONE: &str = "33600000000@s.whatsapp.net";
const LID: &str = "940040@lid";

fn message(id: &str, sender: &str) -> Message {
    let mut m = make_message(id, "c1", "wa", "hi", 1_000);
    m.connector = "whatsapp".into();
    m.sender = sender.into();
    m
}

fn store() -> Database {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c1", "wa", "ext"))
        .unwrap();
    db
}

fn stored(db: &Database, id: &str) -> Option<bool> {
    db.get_message(id).unwrap().unwrap().is_from_me
}

fn me(ids: &[&str]) -> Identity {
    Identity::new(ids.iter().map(|id| id.to_string()))
}

#[test]
fn old_messages_are_attributed_once_the_ids_are_known() {
    let db = store();
    for (id, sender) in [
        ("lid", LID),
        ("phone", PHONE),
        ("device", "33600000000:7@s.whatsapp.net"),
        ("connection", "wa"),
        ("bob", "33611111111@s.whatsapp.net"),
        ("bob-lid", "5555@lid"),
    ] {
        db.upsert_message(&message(id, sender)).unwrap();
        assert_eq!(stored(&db, id), None, "{id}: not known yet");
    }

    // The phone number comes first: LIDs still cannot be told apart.
    db.learn_identity("wa", "whatsapp", &me(&[PHONE])).unwrap();
    assert_eq!(stored(&db, "lid"), None);
    assert_eq!(stored(&db, "bob-lid"), None);
    assert_eq!(stored(&db, "bob"), Some(false));

    db.learn_identity("wa", "whatsapp", &me(&[PHONE, LID]))
        .unwrap();
    for id in ["lid", "phone", "device", "connection"] {
        assert_eq!(stored(&db, id), Some(true), "{id}");
    }
    for id in ["bob", "bob-lid"] {
        assert_eq!(stored(&db, id), Some(false), "{id}");
    }
    let mine = SearchFilter {
        from_me: true,
        ..Default::default()
    };
    assert_eq!(db.search(&mine, 10, 0).unwrap().total, 4, "--from-me");
}

#[test]
fn a_fill_goes_through_every_message_and_changes_none_twice() {
    let db = store();
    let messages: Vec<Message> = (0..4_500)
        .map(|n| {
            let sender = if n % 3 == 0 { PHONE } else { "unknown" };
            message(&format!("m{n}"), sender)
        })
        .collect();
    for m in &messages {
        db.upsert_message(m).unwrap();
    }
    let who = |m: &Unattributed<'_>| (m.sender == PHONE).then_some(true);
    assert_eq!(db.fill_is_from_me("wa", who).unwrap(), 1_500);
    assert_eq!(db.fill_is_from_me("wa", who).unwrap(), 0);
    assert_eq!(db.fill_is_from_me("wa", |_| Some(false)).unwrap(), 3_000);
    assert_eq!(stored(&db, "m4497"), Some(true), "not overwritten");
    assert_eq!(db.oldest_unattributed("wa").unwrap(), None);
    assert_eq!(db.fill_is_from_me("other", |_| Some(true)).unwrap(), 0);
}

#[test]
fn what_the_connector_says_wins_over_the_sender() {
    let db = store();
    db.learn_identity("wa", "whatsapp", &me(&[PHONE])).unwrap();

    // Derived from the sender.
    db.upsert_message(&message("m1", PHONE)).unwrap();
    assert_eq!(stored(&db, "m1"), Some(true));

    // Said by the connector, in the field or in the metadata.
    let mut m2 = message("m2", PHONE);
    m2.is_from_me = Some(false);
    db.upsert_message(&m2).unwrap();
    assert_eq!(stored(&db, "m2"), Some(false));
    let mut m3 = message("m3", "unknown");
    m3.metadata = Some(serde_json::json!({ "is_from_me": true }));
    db.upsert_message(&m3).unwrap();
    assert_eq!(stored(&db, "m3"), Some(true));

    // A later write that does not know keeps it; one that says so replaces it.
    m3.metadata = None;
    m3.body = Some("edited".into());
    db.upsert_message(&m3).unwrap();
    assert_eq!(stored(&db, "m3"), Some(true));
    m2.is_from_me = Some(true);
    db.upsert_message(&m2).unwrap();
    assert_eq!(stored(&db, "m2"), Some(true));
}

#[test]
fn ids_of_one_account_add_up_and_another_account_replaces_them() {
    let db = store();
    let ids = || db.identity("wa").unwrap().unwrap().ids;
    assert!(db.identity("wa").unwrap().is_none());

    let named = me(&[PHONE]).with_name(Some("Max".into()));
    db.record_identity("wa", "whatsapp", &named).unwrap();
    db.record_identity("wa", "whatsapp", &me(&[LID, PHONE]))
        .unwrap();
    assert_eq!(ids(), [PHONE, LID]);
    assert_eq!(
        db.identity("wa").unwrap().unwrap().name.as_deref(),
        Some("Max")
    );

    let other = "33699999999@s.whatsapp.net";
    db.record_identity("wa", "whatsapp", &me(&[other])).unwrap();
    assert_eq!(ids(), [other]);
    assert_eq!(db.identity("wa").unwrap().unwrap().name, None);
}

#[test]
fn identities_list_every_connection() {
    let db = store();
    let mut mine = message("m1", LID);
    mine.sender_name = Some("Max".into());
    mine.sender_avatar_url = Some("https://x.test/me.png".into());
    db.upsert_message(&mine).unwrap();
    db.upsert_conversation(&make_conversation("c2", "tg", "ext"))
        .unwrap();
    db.learn_identity("wa", "whatsapp", &me(&[PHONE, LID]))
        .unwrap();
    db.learn_identity("hn", "hackernews", &Identity::default())
        .unwrap();

    let all = db.list_identities().unwrap();
    let of = |id: &str| {
        let mut found = all.iter().filter(|c| c.connection_id == id);
        let one = found.next().unwrap_or_else(|| panic!("{id}: {all:?}"));
        assert!(found.all(|c| c.connector != one.connector), "{all:?}");
        one.identity.clone()
    };
    assert_eq!(of("tg"), None, "not known yet");
    assert_eq!(of("hn"), Some(Identity::default()));
    let wa = all.iter().find(|c| c.connector == "whatsapp").unwrap();
    let wa = wa.identity.clone().unwrap();
    assert_eq!(wa.ids, [PHONE, LID]);
    assert_eq!(wa.name.as_deref(), Some("Max"), "from my latest message");
    assert_eq!(wa.avatar_url.as_deref(), Some("https://x.test/me.png"));
}

#[test]
fn a_restricted_handle_does_not_say_who_the_user_is_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    let full = Database::open(&path).unwrap();
    full.record_identity("mine", "slack", &me(&["UME"]))
        .unwrap();
    full.record_identity("other", "whatsapp", &me(&[PHONE]))
        .unwrap();

    let db = Database::open(&path).unwrap();
    db.restrict_to_connections(&["mine".into()]).unwrap();
    assert!(db.identity("other").unwrap().is_none());
    let seen = db.list_identities().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].connection_id, "mine");
}

#[test]
fn a_renamed_connection_keeps_its_identity() {
    let db = store();
    db.learn_identity("wa", "whatsapp", &me(&[LID])).unwrap();
    db.rename_connection("wa", "phone").unwrap();
    assert!(db.identity("wa").unwrap().is_none());
    assert_eq!(db.identity("phone").unwrap().unwrap().ids, [LID]);
}

/// v21 copies what the rows say themselves; the rest waits for the connector.
#[test]
fn migration_keeps_what_is_known_and_guesses_nothing() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL);")
        .unwrap();
    for migration in &super::schema::MIGRATIONS[..20] {
        migration(&conn).unwrap();
    }
    conn.execute_batch(
        "INSERT INTO conversations (id, connection_id, connector, external_id, name, kind)
         VALUES ('c1', 'x', 'slack', 'C1', 'general', 'channel');",
    )
    .unwrap();
    let cases = [
        ("whatsapp", LID, Some(r#"{"is_from_me":true}"#), Some(true)),
        (
            "whatsapp",
            "5@lid",
            Some(r#"{"is_from_me":false}"#),
            Some(false),
        ),
        ("whatsapp", "6@lid", None, None),
        ("slack", "U1", Some(r#"{"thread_ts":"1"}"#), None),
        ("slack", "U2", Some("not json"), None),
        ("imessage", "me", None, Some(true)),
        ("imessage", "+33611111111", None, Some(false)),
        ("hackernews", "pg", None, Some(false)),
        ("linkedin", "ACoAA", None, None),
        (
            "linkedin",
            "ACoAB",
            Some(r#"{"source":"linkedin_invitation"}"#),
            Some(false),
        ),
    ];
    for (n, (connector, sender, metadata, _)) in cases.iter().enumerate() {
        conn.execute(
            "INSERT INTO messages (id, conversation_id, connection_id, connector, external_id,
                                   sender, body, timestamp, metadata)
             VALUES (?1, 'c1', 'x', ?2, ?1, ?3, 'hi', 1, ?4)",
            rusqlite::params![format!("m{n}"), connector, sender, metadata],
        )
        .unwrap();
    }

    super::schema::run_migrations(&conn).unwrap();
    for (n, (connector, sender, _, expected)) in cases.iter().enumerate() {
        let got: Option<bool> = conn
            .query_row(
                "SELECT is_from_me FROM messages WHERE id = ?1",
                [format!("m{n}")],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(got, *expected, "{connector} {sender}");
    }
}
