use void_core::models::ConversationKind;

use super::super::theme::Depth;
use super::*;

pub(crate) fn item(id: &str, connector: &str, ids: &[&str]) -> Item {
    Item {
        conversation_id: id.into(),
        connector: connector.into(),
        connection_id: "acc".into(),
        name: format!("Chat {id}"),
        kind: ConversationKind::Dm,
        author: "Alice".into(),
        snippet: "hello".into(),
        at: 1_000,
        message_ids: ids.iter().map(|s| s.to_string()).collect(),
    }
}

pub(crate) fn post(id: &str, body: &str, mine: bool, at: i64) -> Post {
    Post {
        id: id.into(),
        author: if mine { "me" } else { "Alice" }.into(),
        body: body.into(),
        at,
        mine,
        link: None,
    }
}

fn inbox() -> Vec<Item> {
    vec![
        item("a", "slack", &["a2", "a1"]),
        item("b", "gmail", &["b1"]),
        item("c", "slack", &["c1"]),
    ]
}

fn app() -> App {
    let mut app = App::new(Theme::new(Depth::True), None);
    app.on_reply(Reply::Inbox {
        items: inbox(),
        agenda: Vec::new(),
    });
    app.take_effects();
    app
}

fn press(app: &mut App, code: KeyCode) {
    app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
}

fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        press(app, KeyCode::Char(c));
    }
}

fn runs(app: &mut App) -> Vec<(u64, String)> {
    app.take_effects()
        .into_iter()
        .filter_map(|e| match e {
            Effect::Run(id, args) => Some((id, args.join(" "))),
            _ => None,
        })
        .collect()
}

fn names(app: &App) -> Vec<&str> {
    app.items()
        .iter()
        .map(|i| i.conversation_id.as_str())
        .collect()
}

#[test]
fn archiving_waits_and_can_be_undone() {
    let mut app = app();
    press(&mut app, KeyCode::Char('e'));
    assert_eq!(names(&app), ["b", "c"]);
    assert_eq!(app.current().unwrap().conversation_id, "b");
    app.tick(Instant::now());
    assert!(runs(&mut app).is_empty(), "nothing is sent yet");

    press(&mut app, KeyCode::Char('u'));
    assert_eq!(names(&app), ["a", "b", "c"]);
    assert_eq!(app.current().unwrap().conversation_id, "a");
    app.tick(Instant::now() + UNDO_DELAY * 2);
    assert!(runs(&mut app).is_empty());
}

#[test]
fn an_archive_is_carried_out_once_and_comes_back_if_it_fails() {
    let mut app = app();
    press(&mut app, KeyCode::Char('e'));
    app.tick(Instant::now() + UNDO_DELAY * 2);
    let sent = runs(&mut app);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].1, "archive -- a2 a1");
    // The store still lists it for a moment.
    app.on_reply(Reply::Inbox {
        items: inbox(),
        agenda: Vec::new(),
    });
    assert_eq!(names(&app), ["b", "c"]);

    app.job_done(sent[0].0, Err("offline".into()));
    assert_eq!(names(&app), ["a", "b", "c"]);
    assert!(app.toast.as_ref().unwrap().text.contains("offline"));
}

#[test]
fn a_new_message_brings_an_archived_conversation_back() {
    let mut app = app();
    press(&mut app, KeyCode::Char('e'));
    let mut items = inbox();
    items[0].message_ids.insert(0, "a3".into());
    app.on_reply(Reply::Inbox {
        items,
        agenda: Vec::new(),
    });
    assert!(names(&app).contains(&"a"));
}

#[test]
fn quitting_carries_out_the_archives_still_waiting() {
    let mut app = app();
    press(&mut app, KeyCode::Char('e'));
    press(&mut app, KeyCode::Char('q'));
    let effects = app.take_effects();
    assert!(matches!(effects.last(), Some(Effect::Quit)));
    assert!(effects.iter().any(|e| matches!(e, Effect::Run(..))));
    assert_eq!(app.busy(), 1);
}

#[test]
fn a_reply_answers_the_other_person_and_is_shown_until_stored() {
    let mut app = app();
    let posts = vec![
        post("a1", "question?", false, 10),
        post("a2", "one sec", true, 20),
    ];
    app.on_reply(Reply::Thread {
        id: "a".into(),
        posts: posts.clone(),
    });
    press(&mut app, KeyCode::Char('r'));
    type_text(&mut app, "-- yes, qr");
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
    type_text(&mut app, "ok");
    press(&mut app, KeyCode::Enter);
    let sent = runs(&mut app);
    // `--message=` keeps a text starting with a dash from being an option.
    assert_eq!(sent[0].1, "reply --message=-- yes, qr\nok -- a1");
    assert_eq!(app.outbox[0].state, Echo::Sending);

    app.job_done(sent[0].0, Ok(String::new()));
    assert_eq!(app.outbox[0].state, Echo::Sent);
    let mut stored = posts;
    let now = chrono::Utc::now().timestamp();
    stored.push(post("a3", "-- yes, qr\nok", true, now));
    app.on_reply(Reply::Thread {
        id: "a".into(),
        posts: stored,
    });
    assert!(app.outbox.is_empty());
}

#[test]
fn a_reply_that_failed_is_given_back() {
    let mut app = app();
    press(&mut app, KeyCode::Char('r'));
    type_text(&mut app, "hello");
    press(&mut app, KeyCode::Enter);
    let sent = runs(&mut app);
    app.job_done(sent[0].0, Err("refused".into()));
    assert!(app.outbox.is_empty());
    match &app.mode {
        Mode::Reply(e) => assert_eq!(e.text(), "hello"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_empty_reply_or_a_read_only_service_sends_nothing() {
    let mut app = app();
    press(&mut app, KeyCode::Char('r'));
    type_text(&mut app, "  ");
    press(&mut app, KeyCode::Enter);
    assert!(runs(&mut app).is_empty());

    app.on_reply(Reply::Inbox {
        items: vec![item("h", "hackernews", &["h1"])],
        agenda: Vec::new(),
    });
    press(&mut app, KeyCode::Char('r'));
    assert!(matches!(app.mode, Mode::Normal));
}

#[test]
fn tabs_filter_by_service() {
    let mut app = app();
    let tabs = app.tabs();
    assert_eq!(tabs[0], (None, 3));
    assert_eq!(tabs[1], (Some("slack".into()), 2));
    press(&mut app, KeyCode::Tab);
    assert_eq!(names(&app), ["a", "c"]);
    press(&mut app, KeyCode::Char('3'));
    assert_eq!(names(&app), ["b"]);
    // The open tab stays when its last conversation leaves.
    press(&mut app, KeyCode::Char('e'));
    assert!(names(&app).is_empty());
    assert_eq!(app.tab(), Some("gmail"));
    press(&mut app, KeyCode::Char('1'));
    assert_eq!(names(&app), ["a", "c"]);
}

#[test]
fn the_selection_follows_its_conversation() {
    let mut app = app();
    press(&mut app, KeyCode::Down);
    assert_eq!(app.current().unwrap().conversation_id, "b");
    let mut items = inbox();
    items.insert(0, item("new", "whatsapp", &["n1"]));
    app.on_reply(Reply::Inbox {
        items,
        agenda: Vec::new(),
    });
    assert_eq!(app.current().unwrap().conversation_id, "b");
}

#[test]
fn snooze_hides_at_once() {
    let mut app = app();
    press(&mut app, KeyCode::Char('h'));
    press(&mut app, KeyCode::Char('1'));
    assert_eq!(runs(&mut app)[0].1, "snooze --until=1h -- a2 a1");
    assert_eq!(names(&app), ["b", "c"]);
}

#[test]
fn a_new_message_is_checked_before_it_is_sent() {
    let mut app = app();
    press(&mut app, KeyCode::Char('3')); // Gmail
    press(&mut app, KeyCode::Char('c'));
    type_text(&mut app, "bob@x.com");
    press(&mut app, KeyCode::Tab);
    press(&mut app, KeyCode::Tab);
    type_text(&mut app, "hi");
    press(&mut app, KeyCode::Enter);
    assert!(runs(&mut app).is_empty());
    type_text(&mut app, "Hello");
    press(&mut app, KeyCode::Tab);
    press(&mut app, KeyCode::Enter);
    assert_eq!(
        runs(&mut app)[0].1,
        "send --via=gmail --to=bob@x.com --subject=Hello --message=hi"
    );
}

#[test]
fn the_console_runs_commands_but_not_those_needing_the_terminal() {
    let mut app = app();
    let mut run = |line: &str| {
        press(&mut app, KeyCode::Char(':'));
        type_text(&mut app, line);
        press(&mut app, KeyCode::Enter);
        runs(&mut app).into_iter().map(|r| r.1).next()
    };
    assert_eq!(run("void doctor"), Some("doctor".into()));
    assert_eq!(run("sync status"), Some("sync status".into()));
    assert_eq!(run("sync"), None);
    assert_eq!(run("setup"), None);
}

#[test]
fn control_c_leaves_a_field_before_the_program() {
    let mut app = app();
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    press(&mut app, KeyCode::Char('/'));
    app.on_key(ctrl_c);
    assert!(app.take_effects().is_empty());
    app.on_key(ctrl_c);
    assert!(app.take_effects().contains(&Effect::Quit));
}

/// The commands built here must be ones the command line accepts, whatever
/// is typed: a text or an id must never be taken for an option.
#[test]
fn every_command_is_valid_on_the_command_line() {
    use clap::Parser;
    let mut commands = Vec::new();
    let mut run = |keys: &[&str]| {
        let mut app = app();
        app.on_reply(Reply::Inbox {
            items: vec![item("-conv", "gmail", &["-m1", "m2"])],
            agenda: Vec::new(),
        });
        for text in keys {
            match *text {
                "⏎" => press(&mut app, KeyCode::Enter),
                "⇥" => press(&mut app, KeyCode::Tab),
                text => type_text(&mut app, text),
            }
        }
        app.tick(Instant::now() + UNDO_DELAY * 2);
        for effect in app.take_effects() {
            if let Effect::Run(_, args) = effect {
                commands.push(args);
            }
        }
    };
    run(&["e"]);
    run(&["M"]);
    run(&["r", "--help -- \"quoted\"", "⏎"]);
    run(&["f", "--to", "⏎"]);
    run(&["2", "c", "-x", "⇥", "-s", "⇥", "--cc=evil", "⏎"]);
    for choice in ["1", "2", "3", "4", "5", "6"] {
        run(&["h", choice]);
    }
    assert_eq!(commands.len(), 11);
    for args in commands {
        let line = std::iter::once("void".to_string()).chain(args.clone());
        if let Err(e) = crate::cli::Cli::try_parse_from(line) {
            panic!("{args:?}: {e}");
        }
    }
}
