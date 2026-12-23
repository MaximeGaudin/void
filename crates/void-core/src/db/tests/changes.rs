//! The log of changes: what is recorded, by whichever path, and what a reader
//! gets from a position.

use std::path::{Path, PathBuf};

use serde_json::json;

use super::*;
use crate::db::{ChangeTarget, MessageChange, ReceiptTarget};
use crate::models::{Conversation, Delivery, DeliveryStatus, Message};
use crate::reactions::ReactionChange;
use crate::sync::SUPERVISOR_STATUS_KEY;
use crate::test_fixtures::{make_conversation, make_message};

struct Store {
    _dir: tempfile::TempDir,
    path: PathBuf,
    /// What the daemon writes through.
    db: Database,
    /// What `void watch` reads through.
    reader: Database,
    position: std::cell::Cell<i64>,
}

fn store() -> Store {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    let db = Database::open(&path).unwrap();
    db.upsert_conversation(&conversation()).unwrap();
    let reader = Database::open_readonly(&path).unwrap();
    let position = reader.last_change().unwrap().into();
    Store {
        _dir: dir,
        path,
        db,
        reader,
        position,
    }
}

impl Store {
    /// `type message_id-or-conversation_id` of the changes since the last call.
    fn news(&self) -> Vec<String> {
        match self
            .reader
            .changes_since(self.position.get(), 1_000)
            .unwrap()
        {
            Changes::Next { changes, position } => {
                self.position.set(position);
                changes
                    .into_iter()
                    .map(|c| {
                        let id = c.message_id.or(c.conversation_id);
                        let id = id.or(c.connection_id).unwrap_or_default();
                        format!("{} {id}", c.kind)
                    })
                    .collect()
            }
            Changes::Lost { position } => {
                self.position.set(position);
                vec!["lost".into()]
            }
        }
    }
}

fn conversation() -> Conversation {
    make_conversation("c", "acme", "C1")
}

fn message(n: i64) -> Message {
    let mut m = make_message(&format!("m{n}"), "c", "acme", "hello", 1_000 + n);
    m.synced_at = Some(1_000 + n);
    m
}

#[test]
fn each_kind_of_write_is_logged_once() {
    let s = store();
    let db = &s.db;
    assert!(s.news().is_empty());

    db.upsert_message(&message(1)).unwrap();
    assert_eq!(s.news(), ["message.new m1"]);

    db.mark_message_edited("m1", "hello!", 2_000).unwrap();
    assert_eq!(s.news(), ["message.edited m1"]);

    let react = ReactionChange::Named {
        name: "eyes".into(),
        user: "U1".into(),
        is_from_me: Some(false),
        added: true,
        changed: true,
    };
    db.apply_reaction_change("m1", &react).unwrap();
    assert_eq!(s.news(), ["message.reactions m1"]);
    db.apply_reaction_change("m1", &react).unwrap();
    assert!(s.news().is_empty(), "the echo of the same reaction");

    db.mark_message_archived_with_context("m1").unwrap();
    assert_eq!(s.news(), ["message.archived m1"]);
    db.unarchive_message_with_context("m1").unwrap();
    assert_eq!(s.news(), ["message.unarchived m1"]);

    db.mark_message_archived_with_context("m1").unwrap();
    let snooze = db.snooze_message(&message(1), 1, 10).unwrap();
    assert_eq!(s.news(), ["message.archived m1", "message.snoozed m1"]);
    db.resurface_snooze(&snooze, 20).unwrap();
    assert_eq!(s.news(), ["message.unarchived m1", "message.resurfaced m1"]);

    // What other code adds to the metadata: delivery, a downloaded file.
    db.edit_message_metadata("m1", |m| m["delivery"] = json!("read"))
        .unwrap();
    assert_eq!(s.news(), ["message.updated m1"]);

    db.mark_message_deleted("m1", 3_000).unwrap();
    assert_eq!(s.news(), ["message.deleted m1"], "and nothing else");

    db.update_conversation_mute("c", true).unwrap();
    db.update_conversation_mute("c", true).unwrap();
    assert_eq!(s.news(), ["conversation.updated c"]);
    db.upsert_conversation(&Conversation {
        unread_count: Some(3),
        ..conversation()
    })
    .unwrap();
    assert_eq!(s.news(), ["conversation.updated c"]);

    for status in ["starting", "starting", "running"] {
        db.set_sync_state("acme", SUPERVISOR_STATUS_KEY, status)
            .unwrap();
    }
    db.set_sync_state("acme", "cursor", "12").unwrap();
    assert_eq!(s.news(), ["sync.status acme", "sync.status acme"]);
}

#[test]
fn an_unknown_message_that_is_already_deleted_is_not_new() {
    let s = store();
    let mut gone = message(1);
    gone.metadata = Some(json!({"deleted_at": 5}));
    s.db.upsert_message(&gone).unwrap();
    assert_eq!(s.news(), ["message.deleted m1"]);

    // A change that came first is applied when its message arrives.
    let target = ChangeTarget {
        connection_id: "acme",
        external_id: "ext-m2",
        conversation_id: "c",
    };
    let edit = MessageChange::Edited {
        body: "later".into(),
        at: 9,
        mentions: None,
    };
    s.db.apply_message_change(target, &crate::db::ChangeAuthor::Trusted, &edit)
        .unwrap();
    assert!(s.news().is_empty());
    s.db.upsert_message(&message(2)).unwrap();
    assert_eq!(s.news(), ["message.new m2", "message.edited m2"]);
}

/// Receipts go to messages already stored: without a line, a client would not
/// know that its message was read.
#[test]
fn the_status_of_a_sent_message_is_an_update() {
    let s = store();
    let mut sent = message(1);
    sent.is_from_me = Some(true);
    s.db.upsert_message(&sent).unwrap();
    s.news();
    let conversation_ids = ["c".to_string()];
    let target = ReceiptTarget {
        connection_id: "acme",
        external_id: "ext-m1",
        conversation_ids: &conversation_ids,
        any_direct: false,
    };
    let read = Delivery::new(DeliveryStatus::Read, Some(2_000));
    s.db.apply_receipt(&target, &read).unwrap();
    assert_eq!(s.news(), ["message.updated m1"]);
    s.db.apply_receipt(&target, &read).unwrap();
    assert!(s.news().is_empty(), "the same receipt again");
}

/// Every sync stores again what it already has.
#[test]
fn storing_the_same_again_logs_nothing() {
    let s = store();
    let mut msg = message(1);
    let file = |signature: &str| {
        json!({
            "files": [{"id": "F1", "url": format!("https://cdn.example/f1.png?e={signature}")}],
            "reactions": [],
        })
    };
    msg.metadata = Some(file("aaa"));
    s.db.upsert_message(&msg).unwrap();
    s.news();

    s.db.upsert_messages(&[msg.clone(), msg.clone()]).unwrap();
    s.db.upsert_conversation(&conversation()).unwrap();
    // The last message of a conversation comes with its `message.new`.
    s.db.upsert_conversation(&Conversation {
        last_message_at: Some(1_800_000_000),
        ..conversation()
    })
    .unwrap();
    msg.metadata = Some(file("bbb"));
    s.db.upsert_message(&msg).unwrap();
    s.db.set_sender_avatar("acme", &["sender@test".into()], Some("https://a"))
        .unwrap();
    s.db.fill_is_from_me("acme", |_| Some(true)).unwrap();
    assert!(s.news().is_empty());

    msg.metadata = Some(json!({"files": []}));
    s.db.upsert_message(&msg).unwrap();
    assert_eq!(s.news(), ["message.updated m1"]);
}

/// #227: reading, or marking as unread, is news. The first look at a
/// conversation is one change, not one for each of its messages.
#[test]
fn what_is_read_is_news() {
    let s = store();
    s.db.upsert_conversation(&Conversation {
        connector: "slack".into(),
        unread_count: None,
        ..make_conversation("s", "acme", "S1")
    })
    .unwrap();
    let message = |n: i64| Message {
        connector: "slack".into(),
        conversation_id: "s".into(),
        external_id: format!("S1:{n}"),
        ..message(n)
    };
    let place = |external_id| crate::db::ReadPlace {
        external_id,
        timestamp: 0,
    };
    for n in 1..=3 {
        s.db.upsert_message(&message(n)).unwrap();
    }
    s.news();
    let follow = |up_to, unread| {
        let before = s.db.known_read_up_to("s").unwrap();
        s.db.follow_read_up_to("s", place(up_to), before.as_deref(), unread)
            .unwrap();
        let mut news = s.news();
        news.sort();
        news
    };
    // The service counts more than void has: the same answer is no news.
    assert_eq!(follow("S1:1", 5), ["conversation.updated s"]);
    assert!(follow("S1:1", 5).is_empty());
    assert_eq!(
        follow("S1:2", 1),
        ["conversation.updated s", "message.updated m2"]
    );
    assert_eq!(
        follow("S1:1", 2),
        ["conversation.updated s", "message.updated m2"]
    );
    s.db.mark_read_up_to("s", place("S1:3")).unwrap();
    assert_eq!(s.news().len(), 3);
    for n in [3, 2, 1] {
        s.db.upsert_message(&message(n)).unwrap();
    }
    assert!(s.news().is_empty());
}

/// Broken metadata must not make the write fail.
/// GH-236: names and members are void's own notes, and the same mentions are
/// the same message.
#[test]
fn learning_who_is_mentioned_logs_nothing() {
    use crate::db::KnownName;
    use crate::mentions::{set_mentions, Member, MentionKind, Mentioned};
    let s = store();
    let mut m = message(1);
    let mentioned = [Mentioned::user(
        "@33600000000",
        "33600000000@s.whatsapp.net",
    )];
    set_mentions(&mut m.metadata, &mentioned);
    s.db.upsert_message(&m).unwrap();
    s.news();
    s.db.upsert_message(&m).unwrap();
    for name in ["Alice", "Alice B"] {
        let known = KnownName {
            name: Some(name.into()),
            ..Default::default()
        };
        let member = Member {
            id: "U1".into(),
            name: Some(name.into()),
            ..Default::default()
        };
        let conn = m.connection_id.as_str();
        s.db.remember_name(conn, MentionKind::User, "U1", &known)
            .unwrap();
        s.db.remember_members(conn, &m.conversation_id, &[member])
            .unwrap();
    }
    assert_eq!(s.news(), [""; 0]);
}

#[test]
fn metadata_that_is_not_json_is_tolerated() {
    let s = store();
    s.db.upsert_message(&message(1)).unwrap();
    s.news();
    let conn = s.db.conn().unwrap();
    for metadata in ["{oops", "[1]", "3", "{\"a\":null}"] {
        conn.execute("UPDATE messages SET metadata = ?1", [metadata])
            .unwrap();
        conn.execute("UPDATE conversations SET metadata = ?1", [metadata])
            .unwrap();
    }
    conn.execute("UPDATE messages SET body = 'x'", []).unwrap();
    drop(conn);
    assert_eq!(s.news().last().unwrap(), "message.edited m1");
}

#[test]
fn a_change_that_is_rolled_back_is_not_logged() {
    let s = store();
    {
        let conn = s.db.conn().unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        tx.execute("UPDATE conversations SET name = 'x'", [])
            .unwrap();
    }
    assert!(s.news().is_empty());
}

#[test]
fn retention_is_silent_and_a_removed_connection_is_a_reset() {
    let s = store();
    s.db.upsert_message(&message(1)).unwrap();
    s.db.snooze_message(&message(1), 1, 10).unwrap();
    // A message that is still snoozed is kept.
    let snooze = s.db.snooze_for_message(&message(1)).unwrap().unwrap();
    s.db.resurface_snooze(&snooze, 10).unwrap();
    s.news();
    s.db.prune_messages_before(i64::MAX).unwrap();
    assert!(s.db.get_message("m1").unwrap().is_none());
    assert!(s.news().is_empty());

    s.db.upsert_conversation(&conversation()).unwrap();
    s.news();
    s.db.clear_connection_data("acme").unwrap();
    assert_eq!(s.news(), ["reset acme"]);
    s.db.upsert_conversation(&conversation()).unwrap();
    s.news();
    s.db.clear_connector_data("slack", &[]).unwrap();
    assert_eq!(s.news(), ["reset acme"]);
}

#[test]
fn new_ids_are_one_reset() {
    let s = store();
    for n in 1..=3 {
        s.db.upsert_message(&message(n)).unwrap();
    }
    s.news();
    s.db.rename_connection("acme", "acme2").unwrap();
    assert_eq!(s.news(), ["reset acme2"]);

    // A second one replaces the first: a reader that has seen the first one
    // must still learn of it.
    s.db.rekey_message("m1", "n1", "x1", None).unwrap();
    assert_eq!(s.news(), ["lost"]);
}

#[test]
fn merging_conversations_moves_messages_then_resets() {
    let s = store();
    s.db.upsert_conversation(&make_conversation("d", "acme", "C2"))
        .unwrap();
    s.db.upsert_message(&message(1)).unwrap();
    s.news();
    s.db.merge_conversation("c", "d").unwrap();
    assert_eq!(s.news(), ["message.updated m1", "reset acme"]);
}

#[test]
fn a_restricted_handle_logs_its_writes_and_reads_only_its_own() {
    let s = store();
    let mut other = make_message("o1", "oc", "other", "hi", 1);
    s.db.upsert_conversation(&make_conversation("oc", "other", "C9"))
        .unwrap();
    s.db.upsert_message(&other).unwrap();
    s.db.upsert_message(&message(1)).unwrap();
    let start = s.position.get();
    s.news();

    let hook = Database::open(&s.path).unwrap();
    hook.restrict_to_connections(&["acme".into()]).unwrap();
    hook.mark_message_archived_with_context("m1").unwrap();
    hook.snooze_message(&message(1), 1, 10).unwrap();
    hook.mark_message_edited("m1", "x", 5).unwrap();
    hook.update_conversation_mute("c", true).unwrap();
    hook.set_sync_state("acme", SUPERVISOR_STATUS_KEY, "x")
        .unwrap();
    assert_eq!(
        s.news(),
        [
            "message.archived m1",
            "message.snoozed m1",
            "message.edited m1",
            "conversation.updated c",
            "sync.status acme"
        ]
    );

    let Changes::Next { changes, position } = hook.changes_since(start, 100).unwrap() else {
        panic!("a known position");
    };
    assert!(!changes.is_empty());
    assert!(changes
        .iter()
        .all(|c| c.connection_id.as_deref() == Some("acme")));
    // Past what it may not see, from any position.
    other.id = "o2".into();
    other.external_id = "o2".into();
    s.db.upsert_message(&other).unwrap();
    let Changes::Next {
        changes,
        position: after,
    } = hook.changes_since(position, 100).unwrap()
    else {
        panic!("a known position");
    };
    assert!(changes.is_empty() && after > position);
    assert!(matches!(
        hook.changes_since(after, 100).unwrap(),
        Changes::Next { .. }
    ));
}

/// Reading in small steps while others write neither loses nor repeats.
#[test]
fn a_replay_during_writes_is_complete() {
    let s = store();
    let start = s.position.get();
    let path = s.path.clone();
    let writers: Vec<_> = (0..2)
        .map(|w| {
            let path = path.clone();
            std::thread::spawn(move || {
                let db = Database::open(&path).unwrap();
                for n in 0..150 {
                    db.upsert_message(&message(w * 1_000 + n)).unwrap();
                }
            })
        })
        .collect();
    let mut position = start;
    let mut seen = Vec::new();
    loop {
        let done = writers.iter().all(|w| w.is_finished());
        // A new handle each time: `--since` after a restart.
        let reader = Database::open_readonly(&path).unwrap();
        let Changes::Next {
            changes,
            position: next,
        } = reader.changes_since(position, 7).unwrap()
        else {
            panic!("a known position");
        };
        let caught_up = changes.is_empty();
        seen.extend(changes.into_iter().map(|c| (c.seq, c.message_id.unwrap())));
        position = next;
        if done && caught_up {
            break;
        }
    }
    for w in writers {
        w.join().unwrap();
    }
    assert!(seen.windows(2).all(|w| w[0].0 < w[1].0), "in order");
    let ids: std::collections::HashSet<_> = seen.iter().map(|(_, id)| id).collect();
    assert_eq!((seen.len(), ids.len()), (300, 300));
}

fn seq_of_all(path: &Path) -> Vec<i64> {
    let conn = rusqlite::Connection::open(path).unwrap();
    let mut stmt = conn
        .prepare("SELECT seq FROM changes ORDER BY seq")
        .unwrap();
    let rows = stmt.query_map([], |r| r.get(0)).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

#[test]
fn seq_never_goes_back() {
    let s = store();
    s.db.upsert_message(&message(1)).unwrap();
    // As after a period with the clock in the future.
    let future = 9_000_000_000_000_000_i64 - 10;
    s.db.conn()
        .unwrap()
        .execute(
            "INSERT INTO changes (seq, type) VALUES (?1, 'message.new')",
            [future],
        )
        .unwrap();
    s.db.upsert_message(&message(2)).unwrap();
    assert_eq!(*seq_of_all(&s.path).last().unwrap(), future + 1);

    // Emptied by hand: the numbers are not used again, the position of who
    // was up to date stays good and the others are told.
    s.news();
    s.db.conn()
        .unwrap()
        .execute("DELETE FROM changes", [])
        .unwrap();
    assert!(s.news().is_empty());
    assert_eq!(
        s.reader.changes_since(future, 10).unwrap(),
        Changes::Lost {
            position: future + 1
        }
    );
    s.db.upsert_message(&message(3)).unwrap();
    assert_eq!(seq_of_all(&s.path), [future + 2]);
}

#[test]
fn pruning_keeps_the_position_of_who_is_up_to_date() {
    let s = store();
    for n in 1..=9 {
        s.db.upsert_message(&message(n)).unwrap();
    }
    let all = seq_of_all(&s.path);
    s.news();
    let now = chrono::Utc::now().timestamp();
    assert_eq!(s.db.prune_changes(now).unwrap(), 0);
    assert_eq!(s.db.prune_changes_to(now, 4).unwrap(), all.len() - 4);
    assert_eq!(seq_of_all(&s.path), all[all.len() - 4..]);
    assert_eq!(s.db.prune_changes(now + 8 * 86_400).unwrap(), 3);
    assert_eq!(seq_of_all(&s.path), all[all.len() - 1..]);
    assert!(s.news().is_empty(), "not lost");
    assert!(matches!(
        s.reader.changes_since(all[2], 10).unwrap(),
        Changes::Lost { .. }
    ));
    s.db.upsert_message(&message(10)).unwrap();
    assert_eq!(s.news(), ["message.new m10"]);
}

/// The database is replaced by an older copy, then lives on: its log has
/// numbers above the reader's, but not the reader's.
#[test]
fn a_restored_backup_is_noticed() {
    let s = store();
    let backup = s.path.with_extension("bak");
    s.db.conn()
        .unwrap()
        .execute("VACUUM INTO ?1", [backup.to_str().unwrap()])
        .unwrap();
    let before = s.position.get();
    s.db.upsert_message(&message(1)).unwrap();
    s.news();

    let restored = Database::open(&backup).unwrap();
    for n in 2..=6 {
        restored.upsert_message(&message(n)).unwrap();
    }
    assert!(restored.last_change().unwrap() > s.position.get());
    assert!(matches!(
        restored.changes_since(s.position.get(), 10).unwrap(),
        Changes::Lost { .. }
    ));
    // Someone who had not read past the copy loses nothing.
    let Changes::Next { changes, .. } = restored.changes_since(before, 10).unwrap() else {
        panic!("a known position");
    };
    assert_eq!(changes.len(), 5);
}

#[test]
fn data_version_moves_with_the_writes_of_others() {
    let s = store();
    let version = s.reader.data_version().unwrap();
    assert_eq!(s.reader.data_version().unwrap(), version);
    s.db.upsert_message(&message(1)).unwrap();
    assert_ne!(s.reader.data_version().unwrap(), version);
}

/// Figures for the docs: `cargo test --release -p void-core -- --ignored
/// --nocapture cost_of_the_log`.
#[test]
#[ignore = "a measure, not a check"]
fn cost_of_the_log() {
    let measure = |triggers: bool| {
        let s = store();
        if !triggers {
            let conn = s.db.conn().unwrap();
            conn.execute_batch(
                "DROP TRIGGER changes_message_insert; DROP TRIGGER changes_message_update;",
            )
            .unwrap();
        }
        let msgs: Vec<Message> = (0..10_000)
            .map(|n| {
                let mut m = message(n);
                m.id = format!("acme-C0123456789-17000000{n:05}.000100");
                m.external_id = format!("C0123456789:17000000{n:05}.000100");
                m.body = Some("some words of a message of an ordinary length, and more".into());
                m.metadata = Some(json!({"channel_id": "C0123456789", "files": [], "n": n}));
                m
            })
            .collect();
        let store_all = || {
            let start = std::time::Instant::now();
            for page in msgs.chunks(100) {
                s.db.upsert_messages(page).unwrap();
            }
            start.elapsed()
        };
        let (first, again) = (store_all(), store_all());
        let conn = s.db.conn().unwrap();
        let start = std::time::Instant::now();
        conn.execute("UPDATE messages SET is_archived = 1", [])
            .unwrap();
        let archive = start.elapsed();
        let one = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        let rows = one("SELECT COUNT(*) FROM changes");
        conn.execute_batch("VACUUM").unwrap();
        let with = one("PRAGMA page_count") * one("PRAGMA page_size");
        conn.execute_batch("DELETE FROM changes; VACUUM").unwrap();
        let without = one("PRAGMA page_count") * one("PRAGMA page_size");
        println!(
            "triggers {triggers}: insert {first:?}, again {again:?}, archive {archive:?}, \
             {rows} rows, {} bytes of {with}",
            with - without
        );
    };
    for triggers in [false, true, false, true] {
        measure(triggers);
    }
}
