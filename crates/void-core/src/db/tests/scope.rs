//! A handle restricted to some connections never shows nor changes the rest.

use super::fixtures::*;
use super::*;
use crate::models::{CalendarEvent, Message};

fn event(id: &str, connection_id: &str) -> CalendarEvent {
    CalendarEvent {
        id: id.into(),
        connection_id: connection_id.into(),
        connector: "calendar".into(),
        external_id: id.into(),
        title: "Standup".into(),
        description: None,
        location: None,
        start_at: 1_000,
        end_at: 2_000,
        all_day: false,
        attendees: None,
        status: None,
        calendar_name: None,
        meet_link: None,
        metadata: None,
    }
}

fn message(connection: &str, n: i64) -> Message {
    let id = format!("{connection}-m{n}");
    let mut m = make_message(&id, &format!("{connection}-c"), connection, "invoice", n);
    m.sender = format!("someone@{connection}");
    // The same context on both sides, as a hostile or unlucky id could be.
    m.context_id = Some("shared".into());
    m.synced_at = Some(n);
    m
}

/// Connections `mine` and `other`, with the same content.
fn seeded(path: &std::path::Path) -> Database {
    let db = Database::open(path).unwrap();
    for c in ["mine", "other"] {
        let mut conv = make_conversation(&format!("{c}-c"), c, &format!("ext-{c}"));
        conv.name = Some("budget".into());
        db.upsert_conversation(&conv).unwrap();
        for n in 1..=2 {
            db.upsert_message(&message(c, n)).unwrap();
        }
        db.upsert_event(&event(&format!("{c}-e"), c)).unwrap();
        db.set_sync_state(c, "cursor", "1").unwrap();
    }
    db
}

fn restricted(path: &std::path::Path) -> Database {
    let db = Database::open(path).unwrap();
    db.restrict_to_connections(&["mine".into()]).unwrap();
    db
}

#[test]
fn reads_return_the_allowed_connections_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    let full = seeded(&path);
    full.snooze_message(&message("other", 1), 1, 9_999).unwrap();
    let db = restricted(&path);
    let own = |ids: Vec<String>| {
        assert!(!ids.is_empty());
        assert!(ids.iter().all(|c| c == "mine"), "{ids:?}");
    };
    let connections =
        |messages: &[Message]| messages.iter().map(|m| m.connection_id.clone()).collect();

    let (mut inbox, total) = db
        .recent_messages_paginated(None, None, 50, 0, true, true, false)
        .unwrap();
    assert_eq!(total, 2);
    own(connections(&inbox));
    db.enrich_with_context(&mut inbox).unwrap();
    own(connections(inbox[0].context.as_ref().unwrap()));

    // By text, by conversation name, and with a filter naming the other.
    for query in ["invoice", "budget"] {
        let (found, total) = db
            .search_messages_paginated(query, None, None, 50, 0, true, false)
            .unwrap();
        assert_eq!(total, 2, "{query}");
        own(connections(&found));
    }
    let (found, total) = db
        .search_messages_paginated("invoice", Some("other"), None, 50, 0, true, false)
        .unwrap();
    assert!(found.is_empty() && total == 0);

    let conversations = db.list_conversations(None, None, 50, true).unwrap();
    own(conversations.into_iter().map(|c| c.connection_id).collect());
    let (contacts, total) = db.list_contacts_paginated(None, None, None, 50, 0).unwrap();
    assert_eq!((contacts.len(), total), (1, 1));
    assert!(db.get_message("other-m1").unwrap().is_none());
    assert!(db.get_message_exact("other-m1").unwrap().is_none());
    assert!(db.get_conversation("other-c").unwrap().is_none());
    assert!(db.list_active_snoozes().unwrap().is_empty());
    let states = db.list_sync_states().unwrap();
    own(states.into_iter().map(|(c, _, _)| c).collect());
    let (events, _) = db
        .list_events_paginated(None, None, None, None, 50, 0)
        .unwrap();
    own(events.into_iter().map(|e| e.connection_id).collect());
}

#[test]
fn writes_leave_the_other_connections_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    let full = seeded(&path);
    let db = restricted(&path);
    let archived = |id: &str| full.get_message_exact(id).unwrap().unwrap().is_archived;
    let state = || {
        let mine = [archived("mine-m1"), archived("mine-m2")];
        assert!(!archived("other-m1") && !archived("other-m2"));
        mine
    };

    assert_eq!(
        db.mark_message_archived_with_context("mine-m1")
            .unwrap()
            .len(),
        2
    );
    assert_eq!(state(), [true, true]);
    assert_eq!(
        db.unarchive_message_with_context("mine-m1").unwrap().len(),
        2
    );
    assert_eq!(state(), [false, false]);

    db.mark_message_archived_with_context("mine-m1").unwrap();
    let snooze = db.snooze_message(&message("mine", 1), 1, 9_999).unwrap();
    assert_eq!(db.list_active_snoozes().unwrap().len(), 1);
    assert_eq!(db.cancel_snooze(&snooze).unwrap(), 2);
    assert_eq!(state(), [false, false]);

    assert_eq!(db.bulk_archive_before(1_000, None).unwrap().len(), 2);
    assert_eq!(state(), [true, true]);

    assert!(db
        .mark_message_archived_with_context("other-m1")
        .unwrap()
        .is_empty());
    assert!(!archived("other-m1"));

    db.unarchive_message_with_context("mine-m1").unwrap();
    assert!(db.mark_message_archived("mine-m1").unwrap());

    let everything = ["*".to_string()];
    db.sync_ignore_conversations("mine", &everything).unwrap();
    db.sync_ignore_conversations("other", &everything).unwrap();
    let other = full.get_conversation("other-c").unwrap().unwrap();
    assert!(!other.is_muted);
    db.upsert_event(&event("mine-new", "mine")).unwrap();
    db.set_sync_state("mine", "cursor", "2").unwrap();
    assert_eq!(
        full.get_sync_state("mine", "cursor").unwrap().as_deref(),
        Some("2")
    );
}

#[test]
fn an_empty_list_hides_everything() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    seeded(&path);
    let db = Database::open(&path).unwrap();
    db.restrict_to_connections(&[]).unwrap();
    assert!(db
        .list_conversations(None, None, 50, true)
        .unwrap()
        .is_empty());

    // A read-only handle (remote snapshot) can be restricted too.
    let db = Database::open_readonly(&path).unwrap();
    db.restrict_to_connections(&["mine".into()]).unwrap();
    assert_eq!(
        db.list_conversations(None, None, 50, true).unwrap().len(),
        1
    );
}
