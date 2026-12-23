use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;

use super::super::app::tests::{item, post};
use super::super::data::Reply;
use super::super::theme::Depth;
use super::*;

fn now() -> DateTime<Local> {
    Local.with_ymd_and_hms(2026, 12, 23, 15, 0, 0).unwrap()
}

fn app() -> App {
    let at = now().timestamp();
    let mut first = item("a", "whatsapp", &["a2", "a1"]);
    first.at = at - 600;
    let mut second = item("b", "slack", &["b1"]);
    second.kind = ConversationKind::Channel;
    second.name = "a channel with a name far too long for the list 日本語テキスト".into();
    second.at = at - 90_000;
    let mut app = App::new(Theme::new(Depth::True), Some("server".into()));
    app.on_reply(Reply::Inbox {
        items: vec![first, second],
        agenda: vec![Event {
            title: "Stand-up".into(),
            start: at - 300,
            end: at + 300,
            all_day: false,
            link: None,
        }],
    });
    app.on_reply(Reply::Thread {
        id: "a".into(),
        posts: vec![
            post("a1", "Are you coming tonight?", false, at - 90_000),
            post("a2", "Yes, at eight", true, at - 600),
        ],
    });
    app
}

fn screen(app: &mut App, columns: u16, rows: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(columns, rows)).unwrap();
    terminal.draw(|f| draw(f, app, now())).unwrap();
    terminal.backend().to_string()
}

fn press(app: &mut App, code: KeyCode) {
    app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
}

#[test]
fn a_wide_screen_shows_list_conversation_and_agenda() {
    let text = screen(&mut app(), 160, 30);
    for expected in [
        "void",
        "WhatsApp",
        "server",
        "Chat a",
        "Are you coming tonight?",
        "Yes, at eight ┃",
        "Yesterday",
        "Today",
        "Agenda",
        "▸ 14:55   Stand-up",
    ] {
        assert!(text.contains(expected), "{expected:?} missing in\n{text}");
    }
}

#[test]
fn a_narrow_screen_shows_one_pane_at_a_time() {
    let mut app = app();
    let list = screen(&mut app, 60, 20);
    assert!(list.contains("Chat a") && !list.contains("Are you coming"));
    press(&mut app, KeyCode::Enter);
    let thread = screen(&mut app, 60, 20);
    assert!(thread.contains("Are you coming"), "{thread}");
}

/// Resizing to anything must not panic, in any mode.
#[test]
fn every_window_fits_every_size() {
    for key in ['r', 'h', '/', 'c', 'f', ':', '?', 'q'] {
        for (columns, rows) in [(1, 1), (4, 3), (20, 6), (40, 12), (88, 8), (150, 50)] {
            let mut app = app();
            press(&mut app, KeyCode::Char(key));
            app.on_paste("some text\nwith 日本語 and a longer line than the window is wide");
            screen(&mut app, columns, rows);
        }
    }
}

#[test]
fn scrolling_stops_at_both_ends() {
    let mut app = app();
    let at = now().timestamp();
    let posts = (0..100)
        .map(|i| post(&format!("p{i}"), &format!("line {i}"), false, at - 100 + i))
        .collect();
    app.on_reply(Reply::Thread {
        id: "a".into(),
        posts,
    });
    assert!(screen(&mut app, 120, 20).contains("line 99"));
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Char('g'));
    let top = screen(&mut app, 120, 20);
    assert!(top.contains("line 0 ") && top.contains("more"), "{top}");
    press(&mut app, KeyCode::Char('G'));
    assert!(screen(&mut app, 120, 20).contains("line 99"));
}

#[test]
fn an_empty_inbox_says_so() {
    let mut app = app();
    app.on_reply(Reply::Inbox {
        items: Vec::new(),
        agenda: Vec::new(),
    });
    assert!(screen(&mut app, 100, 20).contains("Inbox zero"));
}

#[test]
fn the_cursor_follows_what_is_typed() {
    assert_eq!(
        editor_rows("abcd", "", 4),
        (vec!["abcd".into(), String::new()], (1, 0))
    );
    assert_eq!(
        editor_rows("ab\nc", "d", 9),
        (vec!["ab".into(), "cd".into()], (1, 1))
    );
    assert_eq!(editor_rows("日本", "", 9).1, (0, 4));
}
