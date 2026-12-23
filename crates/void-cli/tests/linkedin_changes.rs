//! LinkedIn changes that wait: what the commands and the MCP tools say, and
//! what `void sync status` and `void doctor` show.
//!
//! Without a session, or during a pause, void makes no request. The proxy
//! makes sure that nothing could leave anyway.

mod common;

use std::io::Write;

use common::SeededStore;
use serde_json::{json, Value};
use void_core::db::ChangeKind;
use void_core::hooks::{ActionOutcome, HookRunStart};
use void_core::test_fixtures::{make_conversation, make_message};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Conversations 1 to 3 in the inbox of the browser-session connection `li`.
fn store() -> SeededStore {
    let sb = SeededStore::new();
    sb.append_config("[[connections]]\nid = \"li\"\ntype = \"linkedin\"\nmode = \"browser\"\n");
    let db = sb.db();
    for n in 1..=3 {
        let external_id = format!("linkedin_li_2-{n}");
        let mut conv = make_conversation(&format!("li-2-{n}"), "li", &external_id);
        conv.connector = "linkedin".into();
        conv.name = Some(format!("Bob {n}"));
        db.upsert_conversation(&conv).unwrap();
        let mut msg = make_message(&format!("li-m{n}"), &conv.id, "li", "hi", 1_700_000_000);
        msg.connector = "linkedin".into();
        msg.external_id = format!("linkedin_li_2-m{n}");
        msg.context_id = Some(external_id);
        db.upsert_message(&msg).unwrap();
    }
    sb
}

/// The session `li`, paused for an hour after LinkedIn limited a request.
fn pause(sb: &SeededStore) {
    let cookies = sb.dir().join("store").join("linkedin-li.cookies");
    std::fs::write(&cookies, "li_at=a; JSESSIONID=b").unwrap();
    let until = chrono::Utc::now().timestamp_millis() + 3_600_000;
    let limits = json!({"paused_until": until}).to_string();
    std::fs::write(format!("{}.limits.json", cookies.display()), limits).unwrap();
}

fn command(sb: &SeededStore) -> assert_cmd::Command {
    let mut cmd = sb.cmd();
    for name in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY"] {
        cmd.env(name, "http://127.0.0.1:1");
    }
    cmd
}

/// The envelope of a command that succeeds.
fn data(sb: &SeededStore, args: &[&str]) -> Value {
    let out = command(sb).args(args).output().unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    let mut json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["error"], Value::Null, "{args:?}");
    json["data"].take()
}

fn kinds(sb: &SeededStore) -> Vec<(String, ChangeKind)> {
    let changes = sb.db().remote_changes("li").unwrap();
    changes
        .into_iter()
        .map(|c| (c.conversation_id, c.kind))
        .collect()
}

#[test]
fn a_change_that_waits_is_not_an_error() {
    let sb = store();
    pause(&sb);
    let rows = data(&sb, &["archive", "li-m1", "li-m2"]);
    for row in rows.as_array().unwrap() {
        assert_eq!(row["is_archived"], true, "{row}");
        assert_eq!(row["remote_synced"], false);
        assert_eq!(row["remote_pending"], true);
        assert!(row.get("remote_error").is_none(), "{row}");
        let at = row["remote_retry_at"].as_str().unwrap();
        let at = chrono::DateTime::parse_from_rfc3339(at).unwrap();
        let wait = at.timestamp() - chrono::Utc::now().timestamp();
        assert!((3_500..=3_602).contains(&wait), "{row}");
        let note = row["note"].as_str().unwrap();
        assert!(note.contains("void sync start --daemon"), "{note}");
    }

    // Taken back before it was sent: nothing is left to do.
    let row = data(&sb, &["unarchive", "li-m1"])[0].take();
    assert_eq!(row["remote_synced"], true, "{row}");
    assert!(row.get("remote_pending").is_none());

    let row = data(&sb, &["snooze", "li-m3", "--until", "2d"])[0].take();
    assert_eq!(row["remote_pending"], true, "{row}");
    let archive = |n: i32| (format!("li-2-{n}"), ChangeKind::Archive);
    assert_eq!(kinds(&sb), [archive(2), archive(3)]);
    let row = data(&sb, &["unsnooze", "li-m3"])[0].take();
    assert_eq!(row["remote_synced"], true, "{row}");
    assert_eq!(kinds(&sb), [archive(2)]);

    // LinkedIn has it archived, as far as void knows.
    sb.db()
        .change_done(
            &sb.db()
                .claim_next_change("li", true, i64::MAX / 2)
                .unwrap()
                .unwrap(),
        )
        .unwrap();
    let row = data(&sb, &["unarchive", "li-m2"])[0].take();
    assert_eq!(row["remote_pending"], true, "{row}");
    assert_eq!(kinds(&sb), [("li-2-2".into(), ChangeKind::Unarchive)]);
}

/// A read mark waits next to the archive of the same conversation.
#[test]
fn a_read_mark_waits_like_an_archive() {
    let sb = store();
    pause(&sb);
    sb.db().set_unread_count("li-2-1", 1).unwrap();
    data(&sb, &["archive", "li-m1"]);
    // Archiving marked nothing as read.
    let stored = || sb.db().get_conversation("li-2-1").unwrap().unwrap();
    assert_eq!(stored().unread_count, Some(1));

    let row = data(&sb, &["read", "li-2-1"])[0].take();
    assert_eq!(row["remote_pending"], true, "{row}");
    assert_eq!(row["remote_synced"], false);
    assert_eq!(
        (&row["is_read"], &row["unread_count"]),
        (&json!(true), &json!(0))
    );
    let mark = |kind| ("li-2-1".to_string(), kind);
    assert_eq!(
        kinds(&sb),
        [mark(ChangeKind::Archive), mark(ChangeKind::Read)]
    );
    // What LinkedIn still says does not bring it back meanwhile.
    sb.db().set_unread_count("li-2-1", 1).unwrap();
    assert_eq!(stored().unread_count, Some(0));

    let out = command(&sb).args(["unread", "li-2-1"]).output().unwrap();
    assert!(!out.status.success());
    let answer = String::from_utf8_lossy(&out.stdout);
    assert!(
        answer.contains("cannot mark LinkedIn messages as unread"),
        "{answer}"
    );
}

/// LinkedIn only knows whole conversations: one message must not mark the
/// newer ones.
#[test]
fn a_read_mark_does_not_cover_newer_messages() {
    let sb = store();
    pause(&sb);
    let db = sb.db();
    let mut newer = db.get_message("li-m1").unwrap().unwrap();
    newer.id = "li-m1b".into();
    newer.external_id = "linkedin_li_2-m1b".into();
    newer.timestamp += 60;
    db.upsert_message(&newer).unwrap();
    db.set_unread_count("li-2-1", 2).unwrap();
    let row = data(&sb, &["read", "li-m1"])[0].take();
    assert_eq!(
        (&row["is_read"], &row["unread_count"]),
        (&json!(false), &json!(2))
    );
    assert!(
        row["note"]
            .as_str()
            .unwrap()
            .contains("whole conversations"),
        "{row}"
    );
    assert!(kinds(&sb).is_empty());
    let row = data(&sb, &["read", "li-m1b"])[0].take();
    assert_eq!(row["unread_count"], 0, "{row}");
}

#[test]
fn mcp_and_the_journal_say_that_it_waits() {
    let sb = store();
    sb.cmd()
        .args(["hook", "create", "--name", "h", "--prompt", "p"])
        .args(["--trigger", "new_message", "--allow-command", "archive"])
        .assert()
        .success();
    let run = HookRunStart {
        run_id: "r1",
        hook_name: "h",
        trigger_type: "new_message",
        started_at: 1,
        message_id: None,
        input_prompt: "p",
    };
    sb.db().start_hook_run(&run).unwrap();

    let mut input = Vec::new();
    for request in [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "t", "version": "1"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "archive", "arguments": {"message_ids": ["li-m1"]}}}),
    ] {
        writeln!(input, "{request}").unwrap();
    }
    let out = command(&sb)
        .env("VOID_HOOK", "h")
        .env("VOID_HOOK_RUN", "r1")
        .arg("mcp")
        .write_stdin(input)
        .output()
        .unwrap();
    let answer = String::from_utf8(out.stdout).unwrap();
    let answer: Value = serde_json::from_str(answer.lines().last().unwrap()).unwrap();
    let result = &answer["result"];
    assert_ne!(result["isError"], true, "{answer}");
    let text = result["content"][0]["text"].as_str().unwrap();
    let envelope: Value = serde_json::from_str(text).unwrap();
    let row = &envelope["data"][0];
    assert_eq!(row["remote_pending"], true, "{envelope}");
    // Logged out: nobody knows when.
    assert!(row.get("remote_retry_at").is_none(), "{row}");
    assert_eq!(envelope["error"], Value::Null);

    let actions = sb.db().hook_actions("r1").unwrap();
    assert_eq!(actions[0].outcome, ActionOutcome::Done);
    let why = actions[0].error.as_deref().unwrap();
    assert!(why.contains("`void sync` makes the change later"), "{why}");
}

#[test]
fn status_and_doctor_count_what_waits_and_name_what_was_given_up() {
    let sb = store();
    sb.append_config("[[connections]]\nid = \"other\"\ntype = \"linkedin\"\nmode = \"browser\"\n");
    pause(&sb);
    data(&sb, &["archive", "li-m1", "li-m2", "li-m3"]);
    let db = sb.db();
    let later = chrono::Utc::now().timestamp() + 4_000;
    let first = db.claim_next_change("li", true, later).unwrap().unwrap();
    db.change_given_up(&first, "HTTP 404", later).unwrap();

    let status = data(&sb, &["sync", "status"]);
    let all = status["connections"].as_array().unwrap();
    let li = all.iter().find(|c| c["id"] == "li").unwrap();
    let changes = &li["remote_changes"];
    assert_eq!(changes["waiting"], 2, "{changes}");
    assert!(changes["next_retry_at"].is_string(), "{changes}");
    assert_eq!(changes["given_up"][0]["conversation"], "Bob 1");
    assert_eq!(changes["given_up"][0]["change"], "archive");
    assert_eq!(changes["given_up"][0]["error"], "HTTP 404");
    let other = all.iter().find(|c| c["id"] == "other").unwrap();
    assert!(other.get("remote_changes").is_none(), "{other}");

    let failing = json!({"last_success": "2026-12-01T10:00:00Z", "consecutive_failures": 3,
        "last_error_at": "2026-12-02T10:00:00Z", "last_error": "HTTP 503"});
    db.set_sync_state("li", "poll_status", &failing.to_string())
        .unwrap();
    let doctor = command(&sb).arg("doctor").output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&doctor.stdout),
        String::from_utf8_lossy(&doctor.stderr)
    );
    assert!(
        text.contains("last successful poll: 2026-12-0") && text.contains("HTTP 503"),
        "{text}"
    );
    assert!(
        text.contains("Bob 1") && text.contains("HTTP 404"),
        "{text}"
    );
}

/// Through Unipile, with a mock: the answer that waits, then another.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_waits_can_be_changed() {
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    let sb = SeededStore::new();
    sb.append_config(&format!(
        "[[connections]]\nid = \"li\"\ntype = \"linkedin\"\napi_key = \"key\"\n\
         dsn = \"{}\"\naccount_id = \"acc\"\n",
        server.uri()
    ));
    let db = sb.db();
    let mut conv = make_conversation("li-invitation-1", "li", "linkedin_li_invitation_1");
    conv.connector = "linkedin".into();
    conv.metadata = Some(json!({"source": "linkedin_invitation", "pending": true,
        "invitation_id": "1"}));
    db.upsert_conversation(&conv).unwrap();
    db.set_sync_state("li", "linkedin_invitation_secret_1", "s3cret")
        .unwrap();

    let invitations = |args: &[&str]| {
        let out = sb
            .cmd()
            .args([&["linkedin", "invitations"], args].concat())
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["data"].take()
    };
    let row = invitations(&["accept", "1"]);
    assert_eq!(row["answer"], "accept");
    assert_eq!(row["remote_synced"], false);
    assert_eq!(row["remote_pending"], true, "{row}");
    assert!(row["remote_retry_at"].is_string(), "{row}");
    assert_eq!(invitations(&["list"]), json!([]));
    // Not a second request right after the failure.
    let row = invitations(&["ignore", "1"]);
    assert_eq!(row["remote_pending"], true, "{row}");
    assert_eq!(
        kinds(&sb),
        [("li-invitation-1".to_string(), ChangeKind::Ignore)]
    );
}

/// Kept like an archive, next to it, and shown at once.
#[test]
fn a_reaction_waits_and_is_taken_back_without_a_request() {
    let sb = store();
    pause(&sb);
    data(&sb, &["archive", "li-m1"]);
    let row = data(&sb, &["react", "li-m1", "--emoji", "thumbsup"]);
    assert_eq!(row["message_id"], "li-m1");
    assert_eq!(row["remote_synced"], false, "{row}");
    assert_eq!(row["remote_pending"], true, "{row}");
    assert!(row["remote_retry_at"].is_string(), "{row}");
    let reactions = || {
        let shown = data(&sb, &["messages", "li-2-1"]);
        shown[0]["metadata"]["reactions"].clone()
    };
    let thumb = json!({"emoji": "👍", "count": 1, "is_from_me": true});
    assert_eq!(reactions(), json!([thumb]));
    let conv = || "li-2-1".to_string();
    use ChangeKind::{Archive, React};
    assert_eq!(kinds(&sb), [(conv(), Archive), (conv(), React)]);
    let status = data(&sb, &["sync", "status"]);
    let all = status["connections"].as_array().unwrap();
    let li = all.iter().find(|c| c["id"] == "li").unwrap();
    assert_eq!(li["remote_changes"]["waiting"], 2);

    let row = data(&sb, &["react", "li-m1", "--remove", "--emoji", "👍"]);
    assert_eq!(row["remote_synced"], true, "{row}");
    assert_eq!(reactions(), json!([]));
    assert_eq!(kinds(&sb), [(conv(), Archive)]);
}

#[test]
fn a_reaction_linkedin_cannot_take_is_an_error() {
    let sb = store();
    let db = sb.db();
    let external_id = "linkedin_li_post_ugcPost-1";
    let mut conv = make_conversation("li-post-1", "li", external_id);
    conv.connector = "linkedin".into();
    db.upsert_conversation(&conv).unwrap();
    let mut comment = make_message("li-comment", &conv.id, "li", "hi", 1_700_000_000);
    comment.connector = "linkedin".into();
    db.upsert_message(&comment).unwrap();
    for (args, expected) in [
        (&["react", "li-m1", "--remove"][..], "--emoji"),
        (&["react", "li-m1", "--emoji", "nope"], "not an emoji"),
        (&["react", "li-comment", "--emoji", "👍"], "not to comments"),
    ] {
        let out = command(&sb).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains(expected), "{args:?}: {error}");
    }
    assert!(kinds(&sb).is_empty());
}

/// Through Unipile, with a mock: a reaction, its removal, and a quote.
#[tokio::test(flavor = "multi_thread")]
async fn unipile_reacts_and_quotes() {
    use wiremock::matchers::{body_json, body_string_contains, method, path};
    let server = MockServer::start().await;
    for verb in ["POST", "DELETE"] {
        Mock::given(method(verb))
            .and(path("/api/v1/messages/m1/reaction"))
            .and(body_json(json!({"reaction": "👍"})))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/api/v1/chats/c1/messages"))
        .and(body_string_contains("name=\"quote_id\"\r\n\r\nm1\r\n"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "m2"})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/messages/m3/reaction"))
        .respond_with(ResponseTemplate::new(403))
        .expect(1)
        .mount(&server)
        .await;
    let sb = SeededStore::new();
    sb.append_config(&format!(
        "[[connections]]\nid = \"li\"\ntype = \"linkedin\"\napi_key = \"key\"\n\
         dsn = \"{}\"\naccount_id = \"acc\"\n",
        server.uri()
    ));
    let db = sb.db();
    let mut conv = make_conversation("li-c1", "li", "linkedin_li_c1");
    conv.connector = "linkedin".into();
    db.upsert_conversation(&conv).unwrap();
    for id in ["m1", "m3"] {
        let mut msg = make_message(&format!("li-{id}"), "li-c1", "li", "hi", 1_700_000_000);
        msg.connector = "linkedin".into();
        msg.external_id = format!("linkedin_li_{id}");
        db.upsert_message(&msg).unwrap();
    }
    let void = |line: &str| {
        let args = line.split(' ');
        sb.cmd().args(args).output().unwrap()
    };
    let ok = |line: &str| {
        let out = void(line);
        assert!(out.status.success(), "{line}: {out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["data"].take()
    };
    let row = ok("react li-m1 --emoji 👍");
    assert_eq!(row["remote_synced"], true, "{row}");
    ok("react li-m1 --remove --emoji 👍");
    let sent = ok("reply li-m1 --message yes --in-thread");
    assert_eq!(sent["id"], "m2");

    let out = void("react li-m3 --emoji 👍");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("refused the reaction"));
    let refused = db.get_message("li-m3").unwrap().unwrap();
    let reactions = refused.metadata.unwrap()["reactions"].clone();
    assert_eq!(reactions, json!([]), "not made: not shown");
}
