//! `void messages` from the newest message, around a message, and by thread.

mod common;

use common::SeededStore;
use serde_json::{json, Value};
use void_core::models::{ConversationKind, Message};
use void_core::test_fixtures::{make_conversation, make_message};

fn run(sb: &SeededStore, args: &[&str]) -> Value {
    let out = sb.cmd().arg("messages").args(args).output().unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

fn error(sb: &SeededStore, args: &[&str]) -> String {
    let out = sb.cmd().arg("messages").args(args).output().unwrap();
    assert!(!out.status.success(), "{args:?}: {out:?}");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn ids(v: &Value) -> Vec<&str> {
    let rows = v["data"].as_array().unwrap();
    rows.iter().map(|m| m["id"].as_str().unwrap()).collect()
}

fn slack(ts: u32, thread: Option<&str>) -> Message {
    let ts = format!("{ts}.000100");
    let mut m = make_message(
        &format!("work-C1-{ts}"),
        "work-C1",
        "work",
        "x",
        ts.split('.').next().unwrap().parse().unwrap(),
    );
    m.external_id = format!("C1:{ts}");
    m.context_id = Some(match thread {
        Some(root) => format!("work-thread-{root}"),
        None => "work-group-C1-1".into(),
    });
    m.reply_to_id = thread.map(|root| format!("work-C1-{root}"));
    m
}

/// A Slack channel with ten messages of one hour, grouped by void.
fn store() -> SeededStore {
    let sb = SeededStore::new();
    let db = sb.db();
    let mut channel = make_conversation("work-C1", "work", "C1");
    channel.kind = ConversationKind::Channel;
    db.upsert_conversation(&channel).unwrap();
    for i in 1..=10 {
        db.upsert_message(&slack(1_700_000_000 + i, None)).unwrap();
    }
    sb
}

fn id(i: u32) -> String {
    format!("work-C1-{}.000100", 1_700_000_000 + i)
}

#[test]
fn the_newest_messages_then_the_older_ones() {
    let sb = store();
    let v = run(&sb, &["work-C1", "--order", "desc", "-n", "4"]);
    // One row per message: the hour is not grouped in its newest one.
    assert_eq!(ids(&v), [id(10), id(9), id(8), id(7)]);
    assert!(v["data"][0].get("context").is_none(), "{v}");
    assert_eq!(
        v["pagination"],
        json!({"current_page": 1, "page_size": 4, "total_elements": 10, "total_pages": 3,
               "has_more": true, "has_more_before": true, "has_more_after": false})
    );
    let v = run(
        &sb,
        &["work-C1", "--order", "desc", "-n", "4", "--page", "3"],
    );
    assert_eq!(ids(&v), [id(2), id(1)]);
    assert_eq!(v["pagination"]["has_more"], false);
    assert_eq!(v["pagination"]["has_more_after"], true);

    // The page before a message, in the usual order; no conversation needed.
    let v = run(&sb, &["--before", &id(7), "-n", "4"]);
    assert_eq!(ids(&v), [id(3), id(4), id(5), id(6)]);
    assert_eq!(
        v["pagination"],
        json!({"current_page": null, "page_size": 4, "total_elements": 10, "total_pages": null,
               "has_more": true, "has_more_before": true, "has_more_after": true})
    );
    let v = run(&sb, &["work-C1", "--after", &id(8), "--order", "desc"]);
    assert_eq!(ids(&v), [id(10), id(9)]);
    assert_eq!(v["pagination"]["has_more"], false);

    let v = run(&sb, &["--around", &id(5), "-n", "2"]);
    assert_eq!(ids(&v), [id(4), id(5), id(6)]);
    let link = "https://acme.slack.com/archives/C1/p1700000005000100";
    assert_eq!(ids(&run(&sb, &["--around", link, "-n", "2"])).len(), 3);
}

/// Without the new options, the rows and their order are those of before.
#[test]
fn the_default_listing_is_unchanged() {
    let sb = store();
    let v = run(&sb, &["work-C1"]);
    assert_eq!(ids(&v), [id(10)], "one row per group");
    assert_eq!(v["data"][0]["context"].as_array().unwrap().len(), 10);
    assert_eq!(v["pagination"]["has_more"], false);
    let out = sb
        .cmd()
        .args([
            "--no-context",
            "messages",
            "work-C1",
            "-n",
            "3",
            "--page",
            "2",
        ])
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(ids(&v), [id(4), id(5), id(6)]);
    assert_eq!(v["pagination"]["has_more"], true);
    assert_eq!(v["pagination"]["has_more_before"], true);
    assert_eq!(v["pagination"]["has_more_after"], true);
    // A whole connector starts with its newest page.
    let v = run(&sb, &["slack", "-n", "1"]);
    assert_eq!(v["pagination"]["has_more_after"], false);
}

#[test]
fn a_cursor_that_cannot_be_used_says_why() {
    let sb = store();
    assert!(error(&sb, &["work-C1", "--before", &id(99)]).contains("start again"));
    assert!(error(&sb, &["c-dm", "--before", &id(5)]).contains("in the conversation work-C1"));
    assert!(error(&sb, &["slack", "--order", "desc"]).contains("need a conversation"));
}

fn root_with(sb: &SeededStore, metadata: Value) -> String {
    let mut root = slack(1_600_000_000, None);
    root.metadata = Some(metadata);
    sb.db().upsert_message(&root).unwrap();
    root.id
}

#[test]
fn a_slack_thread_is_read_alone_and_says_what_is_missing() {
    let sb = store();
    let root_ts = "1600000000.000100";
    let replies: Vec<Message> = [1_600_000_500, 1_600_000_100]
        .map(|ts| slack(ts, Some(root_ts)))
        .into();
    sb.db().upsert_messages(&replies).unwrap();
    let last = &replies[0].id;

    // The first message was never synced.
    let v = run(&sb, &["--thread", last]);
    assert_eq!(ids(&v), [&replies[1].id, last]);
    assert_eq!(v["thread"]["complete"], false, "{v}");
    assert_eq!(v["thread"]["reply_count"], Value::Null);
    assert_eq!(v["thread"]["root_id"], "work-C1-1600000000.000100");

    // It is, but Slack did not say how many replies it has.
    let root = root_with(&sb, json!({}));
    let v = run(&sb, &["--thread", last]);
    assert_eq!(ids(&v), [&root, &replies[1].id, last]);
    assert_eq!(v["thread"]["complete"], Value::Null);
    assert_eq!(v["data"][0]["reply_count"], 2);
    assert_eq!(v["data"][0]["last_reply_at"], "2020-09-13T12:35:00Z");

    // Slack counts five, one of which void does not store.
    root_with(
        &sb,
        json!({"reply_count": 5, "latest_reply": "1600000900.000100", "replies_not_stored": 1}),
    );
    let v = run(&sb, &["--thread", &root, "--order", "desc"]);
    assert_eq!(ids(&v), [last, &replies[1].id, &root]);
    assert_eq!(
        v["thread"],
        json!({"conversation_id": "work-C1", "root_id": root, "reply_count": 5,
               "last_reply_at": "2020-09-13T12:41:40Z", "complete": false, "missing": 2,
               "live": null})
    );
    let v = run(
        &sb,
        &["work-C1", "--until", "2021-01-01", "--order", "desc"],
    );
    assert_eq!(v["data"][2]["reply_count"], 5);
    assert!(v["data"][0].get("reply_count").is_none(), "{v}");
    let out = sb.cmd().args(["message", &root]).output().unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["data"][0]["reply_count"], 5);
}

#[test]
fn a_mail_thread_and_the_comments_of_a_post_are_their_conversation() {
    let sb = SeededStore::new();
    for (connector, context) in [("gmail", "g-thread-1"), ("linkedin", "post-1")] {
        let conv = format!("{connector}-1");
        let mut conversation = make_conversation(&conv, connector, &conv);
        conversation.connector = connector.into();
        conversation.kind = ConversationKind::Thread;
        sb.db().upsert_conversation(&conversation).unwrap();
        for i in 1..=3 {
            let mut m = make_message(&format!("{conv}-m{i}"), &conv, connector, "x", i);
            m.connector = connector.into();
            m.context_id = Some(context.into());
            sb.db().upsert_message(&m).unwrap();
        }
        let v = run(&sb, &["--thread", &format!("{conv}-m2")]);
        assert_eq!(ids(&v).len(), 3);
        assert_eq!(v["thread"]["complete"], Value::Null);
        assert!(v["data"][0].get("reply_count").is_none());
    }
    // LinkedIn is never read again: its limits are kept for the sync.
    sb.append_config("[[connections]]\nid = \"linkedin\"\ntype = \"linkedin\"\napi_key = \"k\"\ndsn = \"http://127.0.0.1:9\"\naccount_id = \"a\"\n");
    let e = error(&sb, &["--thread", "linkedin-1-m2", "--live"]);
    assert!(e.contains("cannot read a thread again"), "{e}");

    let mut chat = make_conversation("wa-1", "wa", "wa-1");
    chat.connector = "whatsapp".into();
    sb.db().upsert_conversation(&chat).unwrap();
    let mut m = make_message("wa-m1", "wa-1", "wa", "x", 1);
    m.connector = "whatsapp".into();
    m.context_id = Some("wa-group-1".into());
    sb.db().upsert_message(&m).unwrap();
    assert!(error(&sb, &["--thread", "wa-m1"]).contains("--around"));
}
