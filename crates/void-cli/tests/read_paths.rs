//! Read-path smoke tests against a real, seeded on-disk store.
//!
//! We seed `<store>/void.db` using void-core's public `Database::open` +
//! `upsert_conversation` / `upsert_message`, then run the read commands and
//! assert exit 0 and that seeded content appears in stdout (JSON output).

mod common;

use common::SeededStore;
use predicates::prelude::*;

#[test]
fn inbox_shows_seeded_messages() {
    let sb = SeededStore::new();
    sb.cmd()
        .arg("inbox")
        .assert()
        .success()
        .stdout(predicate::str::contains("ZEBRAFISH"))
        .stdout(predicate::str::contains("QUOKKA"));
}

#[test]
fn search_finds_seeded_message() {
    let sb = SeededStore::new();
    sb.cmd()
        .args(["search", "ZEBRAFISH"])
        .assert()
        .success()
        .stdout(predicate::str::contains("ZEBRAFISH"))
        .stdout(predicate::str::contains("QUOKKA").not());
}

#[test]
fn conversations_lists_seeded_conversations() {
    let sb = SeededStore::new();
    sb.cmd()
        .arg("conversations")
        .assert()
        .success()
        .stdout(predicate::str::contains("Direct With Alice"))
        .stdout(predicate::str::contains("general-announcements"));
}

#[test]
fn messages_shows_messages_for_conversation() {
    let sb = SeededStore::new();
    sb.cmd()
        .args(["messages", "c-dm"])
        .assert()
        .success()
        .stdout(predicate::str::contains("ZEBRAFISH"));
}

#[test]
fn contacts_lists_seeded_senders() {
    let sb = SeededStore::new();
    sb.cmd()
        .arg("contacts")
        .assert()
        .success()
        .stdout(predicate::str::contains("alice@example.com"));
}

#[test]
fn channels_lists_only_channel_conversations() {
    let sb = SeededStore::new();
    // `channels` excludes DMs (kind = dm), includes group/channel.
    sb.cmd()
        .arg("channels")
        .assert()
        .success()
        .stdout(predicate::str::contains("general-announcements"))
        .stdout(predicate::str::contains("Direct With Alice").not());
}

/// CLI-21: a batch where an item failed exits non-zero, with the per-item
/// rows on stdout and a top-level `error`.
#[test]
fn archive_with_unknown_id_exits_non_zero() {
    let sb = SeededStore::new();
    let out = sb
        .cmd()
        .args(["archive", "no-such-message"])
        .output()
        .expect("run void");
    assert!(!out.status.success(), "{out:?}");
    let stdout: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json envelope");
    assert_eq!(stdout["error"], "1 of 1 item(s) failed");
    assert_eq!(stdout["data"][0]["message_id"], "no-such-message");
    assert!(String::from_utf8_lossy(&out.stderr).contains("1 of 1 item(s) failed"));
}

fn inbox_json(sb: &SeededStore, args: &[&str]) -> serde_json::Value {
    let out = sb.cmd().arg("inbox").args(args).output().expect("run void");
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).expect("json envelope")
}

fn bodies(v: &serde_json::Value) -> String {
    v["data"].to_string()
}

#[test]
fn inbox_page_past_the_end_is_empty_not_an_error() {
    let sb = SeededStore::new();
    let v = inbox_json(&sb, &["--size", "1", "--page", "99"]);
    assert_eq!(v["data"].as_array().unwrap().len(), 0, "{v}");
    assert_eq!(v["error"], serde_json::Value::Null);
    assert_eq!(v["pagination"]["has_more"], false, "{v}");
}

#[test]
fn inbox_connector_filter() {
    let sb = SeededStore::new();
    assert!(bodies(&inbox_json(&sb, &["--connector", "slack"])).contains("ZEBRAFISH"));
    assert!(!bodies(&inbox_json(&sb, &["--connector", "gmail"])).contains("ZEBRAFISH"));
}

#[test]
fn inbox_hides_muted_and_archived_unless_asked() {
    let sb = SeededStore::new();
    let db = sb.db();
    db.update_conversation_mute("c-dm", true).unwrap();
    db.mark_message_archived_with_context("m2").unwrap();
    drop(db);

    let default = bodies(&inbox_json(&sb, &[]));
    assert!(!default.contains("ZEBRAFISH"), "muted hidden: {default}");
    assert!(!default.contains("QUOKKA"), "archived hidden: {default}");
    assert!(bodies(&inbox_json(&sb, &["--include-muted"])).contains("ZEBRAFISH"));
    assert!(bodies(&inbox_json(&sb, &["--all"])).contains("QUOKKA"));
}

/// `void message`: inbox rows plus the conversation name, in argument order,
/// for archived, snoozed and muted messages too; an unknown id fails alone.
#[test]
fn message_reads_by_id_whatever_the_state() {
    let sb = SeededStore::new();
    let inbox = inbox_json(&sb, &[]);
    let db = sb.db();
    db.update_conversation_mute("c-dm", true).unwrap();
    db.mark_message_archived_with_context("m2").unwrap();
    let m2 = db.get_message("m2").unwrap().unwrap();
    db.snooze_message(&m2, 1_700_000_300, 2_000_000_000)
        .unwrap();
    drop(db);

    let read = |args: &[&str]| {
        let out = sb.cmd().arg("message").args(args).output().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json envelope");
        (out.status.success(), v)
    };

    let (ok, v) = read(&["m2", "m1"]);
    assert!(ok, "{v}");
    assert_eq!(v["error"], serde_json::Value::Null);
    let rows = v["data"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["id"], "m2");
    assert_eq!(rows[0]["conversation_name"], "general-announcements");
    assert_eq!(rows[0]["is_archived"], true);
    assert_eq!(rows[0]["snoozed_until"], "2033-05-18T03:33:20Z");
    let mut m1 = rows[1].clone();
    assert_eq!(
        m1.as_object_mut().unwrap().remove("conversation_name"),
        Some("Direct With Alice".into())
    );
    assert_eq!(m1, inbox["data"][0], "same object as in the inbox");

    let (ok, v) = read(&["nope", "m1", "nada", "m2"]);
    assert!(!ok, "{v}");
    assert_eq!(v["error"], "2 of 4 item(s) failed");
    assert_eq!(v["data"][0]["message_id"], "nope");
    assert_eq!(v["data"][0]["error"], "Message not found: nope");
    assert_eq!(v["data"][1]["id"], "m1");
    assert_eq!(v["data"][2]["message_id"], "nada");
    assert_eq!(v["data"][3]["id"], "m2");
}

/// GH-226: every command that prints a message says who sent it, and `void me`
/// says who the user is, `null` when void does not know.
#[test]
fn messages_say_who_sent_them_and_me_says_who_i_am() {
    use void_core::models::Identity;
    let store = SeededStore::new();
    // A direct chat on Slack says who it is with.
    let mut dm = store.db().get_conversation("c-dm").unwrap().unwrap();
    dm.metadata = Some(serde_json::json!({"slack": {"id": "D1", "user": "UBOB"}}));
    store.db().upsert_conversation(&dm).unwrap();
    let json = |args: &[&str]| -> serde_json::Value {
        let out = store.cmd().args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let flag = |args: &[&str], id: &str| {
        let found = json(args)["data"].as_array().unwrap().iter().find_map(|m| {
            (m["id"] == id).then(|| m.get("is_from_me").expect("always there").clone())
        });
        found.unwrap_or_else(|| panic!("{id} not in {args:?}"))
    };
    let shows = [
        (&["messages", "c-dm"][..], "m1"),
        (&["message", "m1"], "m1"),
        (&["search", "ZEBRAFISH"], "m1"),
    ];
    let inbox = [(&["inbox"][..], "m1"), (&["search", "--inbox"], "m1")];
    for (args, id) in shows.into_iter().chain(inbox) {
        assert_eq!(flag(args, id), serde_json::Value::Null, "{args:?}");
    }
    let connection = store.db().get_message("m1").unwrap().unwrap().connection_id;
    let me = json(&["me"]);
    assert_eq!(me["error"], serde_json::Value::Null);
    let mine = |me: &serde_json::Value| {
        let all = me["data"].as_array().unwrap();
        let one = all
            .iter()
            .find(|c| c["connection_id"] == connection.as_str());
        one.unwrap().clone()
    };
    assert_eq!(mine(&me)["ids"], serde_json::Value::Null);

    let connector = store.db().get_message("m1").unwrap().unwrap().connector;
    let identity = Identity::new(["alice@example.com".to_string(), "UALICE".to_string()])
        .with_name(Some("Alice".into()));
    store
        .db()
        .learn_identity(&connection, &connector, &identity)
        .unwrap();
    for (args, id) in shows {
        assert_eq!(flag(args, id), true, "{args:?}");
    }
    // GH-266: a message of the user, alone in the inbox, leaves it.
    for (args, id) in inbox {
        let rows = json(args)["data"].as_array().unwrap().clone();
        assert!(rows.iter().all(|m| m["id"] != id), "{args:?}");
    }
    assert_eq!(flag(&["message", "m2"], "m2"), false);
    let found = json(&["search", "--from-me"]);
    assert_eq!(found["pagination"]["total_elements"], 1);
    assert_eq!(found["data"][0]["id"], "m1");
    let me = mine(&json(&["me"]));
    assert_eq!(me["connector"], connector.as_str());
    assert_eq!(
        me["ids"],
        serde_json::json!(["alice@example.com", "UALICE"])
    );
    assert_eq!(me["name"], "Alice");
    assert_eq!(me["avatar_url"], serde_json::Value::Null);
}

fn search_json(sb: &SeededStore, args: &[&str]) -> serde_json::Value {
    let out = sb.cmd().arg("search").args(args).output().unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn search_filters_work_without_a_query() {
    let sb = SeededStore::new();
    for (args, expected) in [
        (&["--from", "ALICE@example.com"][..], &["m1"][..]),
        (&["--conversation", "c-chan"], &["m2"]),
        (&["--kind", "dm"], &["m1"]),
        (&["--since", "1700000200"], &["m2"]),
        (&["--until", "1700000200"], &["m1"]),
        (&["--inbox"], &["m2", "m1"]),
        (&["--archived"], &[]),
        (&["--has", "file,link"], &[]),
        (&["--from-me"], &[]),
        (&["--file-name", "x.pdf"], &[]),
        (&["zebra", "--prefix", "--sort", "date"], &["m1"]),
        (&["plans OR deploy", "--sort", "date"], &["m2", "m1"]),
        (&["plans OR deploy", "--sort", "oldest"], &["m1", "m2"]),
        (&["--inbox", "--sort", "oldest"], &["m1", "m2"]),
        (&["plans OR deploy -quokka"], &["m1"]),
        // Only what to exclude: `--` tells it from an option.
        (&["--", "-quokka"], &["m1"]),
        // A blank query alone finds nothing, as before.
        (&[""], &[]),
    ] {
        let json = search_json(&sb, args);
        let rows = json["data"].as_array().unwrap();
        let ids: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(ids, expected, "{args:?}");
        assert_eq!(json["pagination"]["total_elements"], expected.len());
    }
}

#[test]
fn search_results_have_a_snippet_and_say_what_matched() {
    let sb = SeededStore::new();
    let json = search_json(&sb, &["lunch"]);
    let row = &json["data"][0];
    assert_eq!(row["matched"], "body");
    assert_eq!(
        row["snippet"],
        serde_json::json!({
            "text": "ZEBRAFISH lunch plans",
            "offset": 0,
            "matches": [{"start": 10, "end": 15}],
        })
    );
    let row = &search_json(&sb, &["announcements"])["data"][0];
    assert_eq!(row["matched"], "conversation");
    assert_eq!(row["snippet"]["matches"], serde_json::json!([]));
    let row = &search_json(&sb, &["--inbox"])["data"][0];
    assert!(row["matched"].is_null());
}

/// Each word in a different place, and the result says which one came first.
#[test]
fn search_looks_in_every_place_at_once() {
    let sb = SeededStore::new();
    let mut m = void_core::test_fixtures::make_message_with_sender(
        "m3",
        "c-dm",
        "carol@example.com",
        "the R&amp;D numbers",
        1_700_000_300,
    );
    m.metadata = Some(serde_json::json!({
        "subject": "Quotation",
        "attachments": [{"filename": "bilan.pdf", "mime_type": "application/pdf"}],
    }));
    sb.db().upsert_message(&m).unwrap();
    for (query, matched) in [
        ("r&d quotation direct", "body"),
        ("quotation bilan", "subject"),
        ("bilan direct", "file"),
        ("carol@example.com", "sender"),
    ] {
        let json = search_json(&sb, &[query]);
        assert_eq!(json["pagination"]["total_elements"], 1, "{query}");
        assert_eq!(json["data"][0]["id"], "m3", "{query}");
        assert_eq!(json["data"][0]["matched"], matched, "{query}");
    }
}

#[test]
fn search_gives_the_events_apart() {
    let sb = SeededStore::new();
    sb.db()
        .upsert_event(&void_core::models::CalendarEvent {
            id: "e1".into(),
            connection_id: "cal".into(),
            connector: "calendar".into(),
            external_id: "e1".into(),
            title: "Lunch with Bob".into(),
            description: None,
            location: None,
            start_at: 1_700_000_000,
            end_at: 1_700_003_600,
            all_day: false,
            attendees: None,
            status: None,
            calendar_name: None,
            meet_link: None,
            metadata: None,
        })
        .unwrap();
    for (args, messages, events) in [
        (&["lunch"][..], 1, 1),
        (&["lunch", "--connector", "calendar"], 0, 1),
        (&["lunch", "--connector", "slack"], 1, 0),
        (&["lunch", "--inbox"], 1, 0),
        (&["--inbox"], 2, 0),
        (&[""], 0, 0),
    ] {
        let json = search_json(&sb, args);
        assert_eq!(json["pagination"]["total_elements"], messages, "{args:?}");
        assert_eq!(json["events"]["total_elements"], events, "{args:?}");
        assert_eq!(json["events"]["data"].as_array().unwrap().len(), events);
    }
    let json = search_json(&sb, &["lunch"]);
    assert_eq!(json["events"]["data"][0]["title"], "Lunch with Bob");
}

#[test]
fn search_says_which_words_it_corrected() {
    let sb = SeededStore::new();
    let json = search_json(&sb, &["zebrafihs lunch"]);
    assert_eq!(json["data"][0]["id"], "m1");
    assert_eq!(
        json["corrections"],
        serde_json::json!([{"typed": "zebrafihs", "used": ["zebrafish"]}])
    );
    let json = search_json(&sb, &["when is the lunch with quixote"]);
    assert_eq!(json["data"][0]["id"], "m1");
    assert_eq!(json["partial"], true);
    for query in ["lunch", "", "nothinglikeit"] {
        let json = search_json(&sb, &[query]);
        assert_eq!(json["partial"], false, "{query}");
        assert_eq!(json["corrections"], serde_json::json!([]), "{query}");
    }
}

#[test]
fn search_refuses_what_it_cannot_apply() {
    let sb = SeededStore::new();
    for (args, message) in [
        (&[][..], "give a query, or a filter"),
        (&["--prefix"], "give a query, or a filter"),
        (&["--from", " "], "--from is empty"),
        (&["--to", ""], "--to is empty"),
        (&["--file-name", ""], "--file-name is empty"),
        (&["x", "--conversation", "nope"], "Conversation not found"),
        (&["--archived", "--inbox"], "cannot be used with"),
        (&["--since", "garbage"], "--since"),
        (&["--kind", "nope"], "--kind"),
    ] {
        sb.cmd()
            .arg("search")
            .args(args)
            .assert()
            .failure()
            .stderr(predicate::str::contains(message));
    }
}

#[test]
fn search_in_a_muted_conversation_by_its_id() {
    let sb = SeededStore::new();
    sb.db().update_conversation_mute("c-dm", true).unwrap();
    let total = |args: &[&str]| search_json(&sb, args)["pagination"]["total_elements"].clone();
    assert_eq!(total(&["ZEBRAFISH"]), 0);
    assert_eq!(total(&["ZEBRAFISH", "--conversation", "c-dm"]), 1);
}
