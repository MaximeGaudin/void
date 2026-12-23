//! Changes LinkedIn could make to its API, applied to the recorded responses:
//! each must be reported, and what is still readable must still be read.
//!
//! The cases are generated from the [`Field`] tables and from every value of
//! the fixtures, so a new field or a new fixture is covered by adding it.

use std::path::Path;

use serde_json::{json, Value};

use super::contract::{
    read_object, read_page, visit, Field, Issue, Kind, Need, Page, PageSpec, Severity, COMMENTS,
    CONVERSATIONS, INVITATIONS, ME, MESSAGES_BEFORE, MESSAGES_PREVIOUS, POSTS,
};
use super::shape::shape;
use super::types::{Collection, Comment, Conversation, InvitationView, Me, Message, Post};

/// `(file name, content)` of the fixtures of one response.
fn fixtures(name: &str) -> Vec<(String, Value)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/voyager");
    let mut found: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .filter_map(|path| {
            let file = path.file_name()?.to_str()?.to_string();
            (file.split('.').next() == Some(name)).then(|| {
                let text = std::fs::read_to_string(&path).unwrap();
                (file, serde_json::from_str(&text).unwrap())
            })
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(!found.is_empty(), "no fixture for {name}");
    found
}

/// What void keeps of a response, element by element.
#[derive(Debug, PartialEq)]
struct Outcome {
    elements: Vec<String>,
    skipped: usize,
    cursor: Option<String>,
    issues: Vec<Issue>,
}

impl Outcome {
    fn has(&self, severity: Severity) -> bool {
        self.issues.iter().any(|i| i.severity == severity)
    }
}

fn outcome<T>(page: Page<T>, summary: impl Fn(&T) -> String) -> Option<Outcome> {
    match page {
        Page::Read(
            Collection {
                metadata,
                elements,
                skipped,
            },
            issues,
        ) => Some(Outcome {
            elements: elements.iter().map(summary).collect(),
            skipped,
            cursor: metadata.next_cursor.or(metadata.prev_cursor),
            issues,
        }),
        Page::NoData => None,
        Page::Changed(issues) => Some(Outcome {
            elements: Vec::new(),
            skipped: usize::MAX,
            cursor: None,
            issues,
        }),
    }
}

fn conversations(root: Value) -> Option<Outcome> {
    outcome(read_page(root, &CONVERSATIONS), |c: &Conversation| {
        let people: Vec<_> = c
            .conversation_participants
            .iter()
            .map(|p| (p.id(), p.name(), p.profile_url(), p.avatar_url()))
            .collect();
        let last = c.messages.elements.iter();
        let last: Vec<_> = last.map(|m| (m.id(), m.reactions())).collect();
        format!(
            "{:?}",
            (
                c.id(),
                c.last_activity_at,
                c.display_name("ID1"),
                c.group_chat,
                c.unread(),
                people,
                last
            )
        )
    })
}

fn messages(root: Value, spec: &PageSpec) -> Option<Outcome> {
    outcome(read_page(root, spec), |m: &Message| {
        format!(
            "{:?}",
            (
                m.id(),
                m.delivered_at,
                m.text(),
                (m.media_type(), m.attachments()),
                (m.reactions(), m.quoted_id()),
                m.is_recalled(),
                (
                    m.sender.id(),
                    m.sender.name(),
                    m.sender.profile_url(),
                    m.sender.avatar_url()
                )
            )
        )
    })
}

fn posts(root: Value) -> Option<Outcome> {
    outcome(read_page(root, &POSTS), |p: &Post| {
        format!(
            "{:?}",
            (
                (p.thread(), p.url(), p.text(), p.comment_count()),
                (&p.actor.urn, &p.social_detail.dash_entity_urn),
            )
        )
    })
}

fn comments(root: Value) -> Option<Outcome> {
    outcome(read_page(root, &COMMENTS), |c: &Comment| {
        let who = &c.commenter;
        format!(
            "{:?}",
            (
                (c.id(), c.created_at, &c.commentary.text, c.reply_count()),
                (who.id(), &who.title.text, &who.navigation_url),
                (who.avatar_url(), &c.social_detail.entity_urn),
            )
        )
    })
}

fn invitations(root: Value) -> Option<Outcome> {
    outcome(read_page(root, &INVITATIONS), |v: &InvitationView| {
        let (i, from) = (&v.invitation, &v.invitation.from_member);
        format!(
            "{:?}",
            (
                (i.id(), &i.shared_secret, i.sent_time, &i.message),
                (from.id(), &from.first_name, &from.last_name),
                (&from.occupation, from.profile_url(), from.avatar_url()),
                v.is_connection(),
            )
        )
    })
}

type Reader = fn(Value) -> Option<Outcome>;

const PAGES: &[(&PageSpec, Reader)] = &[
    (&CONVERSATIONS, conversations),
    (&MESSAGES_BEFORE, |v| messages(v, &MESSAGES_BEFORE)),
    (&POSTS, posts),
    (&COMMENTS, comments),
    (&INVITATIONS, invitations),
    (&MESSAGES_PREVIOUS, |v| messages(v, &MESSAGES_PREVIOUS)),
];

/// Every fixture of every page, with how it reads before any change.
fn cases() -> impl Iterator<Item = (&'static PageSpec, Reader, String, Value, Outcome)> {
    PAGES.iter().flat_map(|(spec, read)| {
        fixtures(spec.name).into_iter().map(|(file, root)| {
            let before = read(root.clone()).unwrap();
            (*spec, *read, file, root, before)
        })
    })
}

/// The same cases, one element per page: every value of every element is
/// covered without reading the whole page again for each.
fn single_element_cases(
) -> impl Iterator<Item = (&'static PageSpec, Reader, String, Value, Outcome)> {
    cases().flat_map(|(spec, read, file, root, _)| {
        let elements = root["data"][spec.collection]["elements"].clone();
        let elements = elements.as_array().unwrap().clone();
        elements.into_iter().enumerate().map(move |(i, element)| {
            let mut root = root.clone();
            root["data"][spec.collection]["elements"] = json!([element]);
            let before = read(root.clone()).unwrap();
            (spec, read, format!("{file}#{i}"), root, before)
        })
    })
}

fn one_of_each_type() -> [Value; 5] {
    [json!("x"), json!(7), json!(true), json!([]), json!({})]
}

fn same_type(a: &Value, b: &Value) -> bool {
    std::mem::discriminant(a) == std::mem::discriminant(b)
}

/// Apply `f` to field `path` of every element.
fn on_field(root: &mut Value, spec: &PageSpec, path: &str, f: &mut dyn FnMut(&mut Value)) {
    let path = format!("data.{}.elements[].{path}", spec.collection);
    visit(root, &path, f);
}

/// Remove field `path` from every element, or give it another name.
fn move_field(root: &mut Value, spec: &PageSpec, path: &str, new_name: Option<&str>) {
    let (parent, key) = path.rsplit_once('.').unwrap_or(("", path));
    on_field(root, spec, parent, &mut |parent| {
        if let Some(value) = parent.as_object_mut().and_then(|p| p.remove(key)) {
            if let Some(name) = new_name {
                parent[name] = value;
            }
        }
    });
}

fn count_present(root: &Value, spec: &PageSpec, path: &str) -> usize {
    let mut n = 0;
    on_field(&mut root.clone(), spec, path, &mut |v| {
        n += usize::from(!v.is_null());
    });
    n
}

#[test]
fn recorded_responses_are_read_without_an_issue() {
    for (_, _, file, _, before) in cases() {
        assert_eq!(before.issues, [], "{file}");
        assert_eq!(before.skipped, 0, "{file}");
        assert!(!before.elements.is_empty(), "{file}");
    }
    for (file, root) in fixtures("me") {
        let (me, issues) = read_object::<Me>(root, ME);
        assert!(!me.unwrap().id().is_empty(), "{file}");
        assert_eq!(issues, [], "{file}");
    }
}

/// The exact content of the hand-written fixtures.
#[test]
fn what_is_read_from_the_fixtures() {
    let read = |name: &str| {
        let all = fixtures(name);
        all.into_iter()
            .find(|(f, _)| *f == format!("{name}.json"))
            .unwrap()
            .1
    };
    let Page::Read(inbox, _) = read_page::<Conversation>(read("conversations"), &CONVERSATIONS)
    else {
        panic!("not read")
    };
    let names: Vec<_> = inbox
        .elements
        .iter()
        .map(|c| c.display_name("ID1").unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "Bob Lee",
            "Team",
            "Bob Lee, Eve Doe",
            "Acme",
            "Support",
            "Assistant"
        ]
    );
    let Page::Read(page, _) = read_page::<Message>(read("messages"), &MESSAGES_BEFORE) else {
        panic!("not read")
    };
    let texts: Vec<_> = page
        .elements
        .iter()
        .map(|m| (m.text().unwrap_or_default(), m.media_type().unwrap_or("")))
        .collect();
    let texts: Vec<_> = texts.iter().map(|(t, m)| (t.as_str(), *m)).collect();
    assert_eq!(
        texts,
        [
            ("Hello", ""),
            ("Hi Bob", ""),
            ("Edited", ""),
            ("", ""),
            ("Bob joined", ""),
            ("InMail subject\n\nAn offer", ""),
            ("cv.pdf", "document"),
            ("", "image"),
            ("", "audio"),
            ("Look", "video"),
            ("Unsupported content", ""),
            ("Custom", ""),
            ("Agent", ""),
            ("", "image"),
        ]
    );
    assert_eq!(page.elements.iter().filter(|m| m.is_recalled()).count(), 1);
    let quoted = page.elements.iter().map(Message::quoted_id);
    let quoted: Vec<_> = quoted.enumerate().filter(|(_, q)| q.is_some()).collect();
    assert_eq!(quoted, [(1, Some("2-ID20"))]);
    let thumb = |count: i64| json!({"emoji": "👍", "count": count, "is_from_me": true});
    let tada = json!({"emoji": "🎉", "count": 1, "is_from_me": false});
    assert_eq!(page.elements[0].reactions().unwrap(), [thumb(2), tada]);
    assert_eq!(page.elements[2].reactions().unwrap(), [json!(null); 0]);
    let last = &inbox.elements[1].messages.elements[0];
    assert_eq!(
        (last.id(), last.reactions().unwrap()),
        ("2-ID21", vec![thumb(2)])
    );
}

/// The table covers what the fixtures hold, or its cases would be empty.
#[test]
fn every_field_of_the_contract_is_in_a_fixture() {
    for (spec, _) in PAGES.iter().take(5) {
        for field in spec.fields {
            let present: usize = fixtures(spec.name)
                .iter()
                .map(|(_, root)| count_present(root, spec, field.path))
                .sum();
            assert!(present > 0, "{}: {}", spec.name, field.path);
        }
    }
}

#[test]
fn a_removed_or_renamed_field_is_reported() {
    let mut tested = 0;
    for (spec, read, file, root, before) in cases() {
        for Field { path, need, .. } in spec.fields {
            if path.ends_with("[]") || count_present(&root, spec, path) == 0 {
                continue;
            }
            for new_name in [None, Some("renamedByLinkedIn")] {
                let mut root = root.clone();
                move_field(&mut root, spec, path, new_name);
                let after = read(root).unwrap();
                let case = format!("{file}: {path} -> {new_name:?}");
                match need {
                    Need::Required => {
                        assert!(after.has(Severity::Breaking), "{case}");
                        assert_eq!(after.skipped, before.elements.len(), "{case}");
                    }
                    Need::Common => {
                        // Too few elements to tell removed from unused.
                        let conclusive = before.elements.len() >= 3;
                        assert!(
                            !conclusive || after.issues.iter().any(|i| i.path == *path),
                            "{case}: {:?}",
                            after.issues
                        );
                        assert_eq!(after.elements.len(), before.elements.len(), "{case}");
                    }
                    Need::Optional => {
                        assert_eq!(after.skipped, 0, "{case}");
                        assert_eq!(after.elements.len(), before.elements.len(), "{case}");
                    }
                }
                tested += 1;
            }
        }
    }
    assert!(tested > 150, "{tested}");
}

#[test]
fn a_field_of_another_type_is_reported_and_costs_only_itself() {
    let mut tested = 0;
    for (spec, read, file, root, before) in cases() {
        for Field { path, need, kind } in spec.fields {
            if count_present(&root, spec, path) == 0 {
                continue;
            }
            for new in one_of_each_type() {
                let mut root = root.clone();
                let mut changed = false;
                on_field(&mut root, spec, path, &mut |v| {
                    if !v.is_null() && !same_type(v, &new) {
                        *v = new.clone();
                        changed = true;
                    }
                });
                if !changed {
                    continue;
                }
                let after = read(root).unwrap();
                let case = format!("{file}: {path} ({kind:?}) = {new}");
                let issue = after.issues.iter().find(|i| i.path == *path);
                let issue = issue.unwrap_or_else(|| panic!("{case}: {:?}", after.issues));
                if *need == Need::Required {
                    assert_eq!(issue.severity, Severity::Breaking, "{case}");
                    assert_eq!(after.skipped, before.elements.len(), "{case}");
                } else {
                    assert_eq!(after.skipped, 0, "{case}");
                    assert_eq!(after.elements.len(), before.elements.len(), "{case}");
                }
                tested += 1;
            }
        }
    }
    assert!(tested > 350, "{tested}");
}

/// JSON pointers of every value under `value`.
fn pointers(value: &Value, at: String, out: &mut Vec<String>) {
    match value {
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                pointers(item, format!("{at}/{i}"), out);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                pointers(item, format!("{at}/{key}"), out);
            }
        }
        _ => {}
    }
    out.push(at);
}

/// No silent loss: change the type of any single value of a response, known
/// to void or not. Either void reads the same thing, or it says something.
#[test]
fn no_single_change_of_type_goes_unnoticed() {
    let mut tested = 0;
    for (_, read, file, root, before) in single_element_cases() {
        let mut all = Vec::new();
        pointers(&root, String::new(), &mut all);
        for pointer in all {
            for new in one_of_each_type() {
                let mut root = root.clone();
                let target = root.pointer_mut(&pointer).unwrap();
                if target.is_null() || same_type(target, &new) {
                    continue;
                }
                *target = new.clone();
                tested += 1;
                let Some(after) = read(root) else {
                    // Taken for a limit: the client pauses, then reports it.
                    continue;
                };
                let same = after.elements == before.elements && after.cursor == before.cursor;
                assert!(
                    same || !after.issues.is_empty(),
                    "{file}: {pointer} = {new} changed what is read without an issue"
                );
                assert!(
                    after.elements.len() + after.skipped.min(1000) >= before.elements.len(),
                    "{file}: {pointer} = {new} lost an element"
                );
            }
        }
    }
    assert!(tested > 5_000, "{tested}");
}

/// Same for a value that disappears: an element is never dropped silently.
#[test]
fn no_single_null_drops_an_element_silently() {
    for (_, read, file, root, before) in single_element_cases() {
        let mut all = Vec::new();
        pointers(&root, String::new(), &mut all);
        for pointer in all {
            let mut root = root.clone();
            *root.pointer_mut(&pointer).unwrap() = Value::Null;
            let Some(after) = read(root) else { continue };
            assert!(
                after.elements.len() == before.elements.len() || after.has(Severity::Breaking),
                "{file}: {pointer} = null"
            );
        }
    }
}

#[test]
fn one_bad_element_does_not_hide_the_others() {
    for (spec, read, file, root, before) in cases() {
        for bad in [json!(null), json!("x"), json!({}), json!([])] {
            let mut root = root.clone();
            root["data"][spec.collection]["elements"]
                .as_array_mut()
                .unwrap()
                .insert(1, bad.clone());
            let after = read(root).unwrap();
            assert_eq!(after.elements, before.elements, "{file}: {bad}");
            assert_eq!(after.skipped, 1, "{file}: {bad}");
            assert!(after.has(Severity::Breaking), "{file}: {bad}");
        }
    }
}

#[test]
fn a_changed_envelope_is_told_from_a_limit() {
    for (spec, read, file, root, _) in cases() {
        // Limits: the collection is null or absent, and nothing else is there.
        for data in [
            json!(null),
            json!({}),
            json!({spec.collection: null, "_type": "x"}),
        ] {
            let limited = read(json!({"data": data.clone()}));
            assert_eq!(limited, None, "{file}: {data}");
        }
        let mut renamed = root.clone();
        let data = renamed["data"].as_object_mut().unwrap();
        let collection = data.remove(spec.collection).unwrap();
        data.insert("messengerSomethingElse".into(), collection);
        let mut no_elements = root.clone();
        no_elements["data"][spec.collection]["elements"] = json!(null);
        for changed in [
            renamed,
            no_elements,
            json!({}),
            json!([]),
            json!("x"),
            json!(null),
            json!({"data": []}),
            json!({"data": {spec.collection: []}}),
            json!({"data": {spec.collection: "x"}}),
        ] {
            let after = read(changed.clone());
            let after = after.unwrap_or_else(|| panic!("{file}: taken for a limit"));
            assert!(after.has(Severity::Breaking), "{file}");
            assert!(after.elements.is_empty(), "{file}");
        }
    }
}

/// An empty inbox or conversation is not a change of the API.
#[test]
fn an_empty_page_is_fine() {
    for (spec, read) in PAGES {
        let root = json!({"data": {spec.collection: {"metadata": {}, "elements": []}}});
        let after = read(root).unwrap();
        assert_eq!((after.issues, after.skipped), (vec![], 0));
    }
}

#[test]
fn an_unreadable_cursor_leaves_the_walk_incomplete() {
    for (spec, read, file, root, before) in cases() {
        for bad in [json!(7), json!({}), json!([])] {
            let mut root = root.clone();
            root["data"][spec.collection]["metadata"][spec.cursor] = bad;
            let after = read(root).unwrap();
            assert_eq!(after.elements, before.elements, "{file}");
            assert!(after.skipped > 0 && after.has(Severity::Breaking), "{file}");
        }
    }
}

#[test]
fn times_in_another_unit_are_refused() {
    for (spec, read, file, root, before) in cases() {
        for field in spec.fields.iter().filter(|f| f.kind == Kind::Millis) {
            let units: [fn(i64) -> i64; 3] = [|t| t / 1000, |t| t * 1000, |_| 0];
            for unit in units {
                let mut root = root.clone();
                on_field(&mut root, spec, field.path, &mut |v| {
                    *v = unit(v.as_i64().unwrap()).into();
                });
                let after = read(root).unwrap();
                if field.need != Need::Required {
                    assert!(!after.issues.is_empty(), "{file}");
                    continue;
                }
                assert_eq!(after.skipped, before.elements.len(), "{file}");
                assert!(after.has(Severity::Breaking), "{file}");
            }
        }
    }
}

#[test]
fn ids_of_another_kind_are_reported() {
    for (spec, read, file, root, _) in cases() {
        for field in spec.fields {
            let known = matches!(field.kind, Kind::Urn(_));
            if !known || count_present(&root, spec, field.path) == 0 {
                continue;
            }
            let mut root = root.clone();
            on_field(&mut root, spec, field.path, &mut |v| {
                *v = "urn:other:ID1".into();
            });
            let after = read(root).unwrap();
            let reported = after.issues.iter().any(|i| i.path == field.path);
            assert!(reported, "{file}: {}", field.path);
            let breaking = field.need == Need::Required;
            assert_eq!(after.has(Severity::Breaking), breaking, "{file}");
        }
    }
}

/// Whatever happens to them, the messages and the inbox are read.
#[test]
fn an_unknown_shape_disables_the_reactions_only() {
    let list = |spec: &PageSpec| match spec.name {
        "conversations" => "messages.elements[].reactionSummaries",
        _ => "reactionSummaries",
    };
    let bad: [fn(&mut Value); 6] = [
        |l| *l = Value::Null,
        |l| *l = json!({"elements": []}),
        |l| l[0] = json!("👍"),
        |l| l[0]["emoji"] = json!({"text": "👍"}),
        |l| l[0]["count"] = json!("1"),
        |l| l[0]["viewerReacted"] = Value::Null,
    ];
    for spec in [&CONVERSATIONS, &MESSAGES_BEFORE] {
        let name = format!("{}.json", spec.name);
        let root = fixtures(spec.name).into_iter().find(|f| f.0 == name);
        let root = root.unwrap().1;
        for change in bad {
            let mut root = root.clone();
            on_field(&mut root, spec, list(spec), &mut |l| {
                if l.as_array().is_some_and(|l| !l.is_empty()) {
                    change(l);
                }
            });
            // `None`: not known, which is not "no reaction".
            let known: Vec<_> = if spec.name == "conversations" {
                let Page::Read(page, issues) = read_page::<Conversation>(root, spec) else {
                    panic!("not read")
                };
                assert!(issues.iter().all(|i| i.severity == Severity::Notice));
                assert_eq!((page.elements.len(), page.skipped), (6, 0));
                let last = page.elements.iter().flat_map(|c| &c.messages.elements);
                last.map(|m| m.reactions().is_some()).collect()
            } else {
                let Page::Read(page, issues) = read_page::<Message>(root, spec) else {
                    panic!("not read")
                };
                assert!(issues.iter().all(|i| i.severity == Severity::Notice));
                assert_eq!((page.elements.len(), page.skipped), (14, 0));
                let first = page.elements.iter().take(2);
                first.map(|m| m.reactions().is_some()).collect()
            };
            assert!(known.iter().all(|k| !k), "{name}: {known:?}");
        }
    }
}

#[test]
fn new_constants_and_kinds_are_noticed_once_and_do_not_stop_reading() {
    let (_, read, _, root, before) = cases().find(|c| c.0.name == "messages").unwrap();
    let mut format = root.clone();
    on_field(
        &mut format,
        &MESSAGES_BEFORE,
        "messageBodyRenderFormat",
        &mut |v| {
            if v == "DEFAULT" {
                *v = "TRANSLATED".into();
            }
        },
    );
    let mut kind = root.clone();
    on_field(&mut kind, &MESSAGES_BEFORE, "renderContent[]", &mut |v| {
        v["hologram"] = json!({"url": "https://x"});
        // Not a kind: a type marker, or a kind that is not used here.
        v["$marker"] = json!("x");
        v["unused"] = Value::Null;
    });
    let mut sender = root;
    on_field(
        &mut sender,
        &MESSAGES_BEFORE,
        "sender.participantType",
        &mut |v| {
            v["robot"] = json!({});
        },
    );
    for (root, name) in [
        (format, "TRANSLATED"),
        (kind, "hologram"),
        (sender, "robot"),
    ] {
        let after = read(root).unwrap();
        assert_eq!(after.elements.len(), before.elements.len());
        assert_eq!(after.issues.len(), 1, "{:?}", after.issues);
        assert!(after.issues[0].problem.contains(name));
        assert_eq!(after.issues[0].severity, Severity::Notice);
    }
}

#[test]
fn an_inbox_in_another_order_is_noticed() {
    for (_, root) in fixtures("conversations") {
        let mut root = root;
        root["data"][CONVERSATIONS.collection]["elements"]
            .as_array_mut()
            .unwrap()
            .reverse();
        let after = conversations(root).unwrap();
        assert!(after.issues.iter().any(|i| i.problem.contains("sorted")));
    }
}

/// Reports are logged and shown: they must not quote messages or names.
#[test]
fn issues_never_quote_content() {
    const SECRET: &str = "Jane Doe 06 12 34 56 78";
    for (spec, read, file, root, _) in cases() {
        for field in spec.fields {
            let mut root = root.clone();
            on_field(&mut root, spec, field.path, &mut |v| *v = SECRET.into());
            let after = read(root).unwrap();
            let text = format!("{:?}", after.issues);
            assert!(!text.contains("Jane"), "{file}: {}: {text}", field.path);
        }
    }
    let root = json!({"data": {SECRET: {"elements": []}}});
    let after = conversations(root).unwrap();
    assert!(!format!("{:?}", after.issues).contains("Jane"));
}

#[test]
fn the_profile_is_checked_too() {
    for (file, root) in fixtures("me") {
        for Field { path, need, .. } in ME {
            for new in [json!(null), json!(7), json!([])] {
                let mut root = root.clone();
                visit(&mut root, path, &mut |v| *v = new.clone());
                let (me, issues) = read_object::<Me>(root, ME);
                let case = format!("{file}: {path} = {new}");
                if *need == Need::Required {
                    assert!(me.is_none(), "{case}");
                    assert!(issues.iter().any(|i| i.severity == Severity::Breaking));
                } else {
                    assert!(me.is_some(), "{case}");
                }
            }
        }
    }
    for root in [json!(null), json!([]), json!("x"), json!({})] {
        let (me, issues) = read_object::<Me>(root, ME);
        assert!(me.is_none() && !issues.is_empty());
    }
}

/// A saved shape reads like the response it comes from.
#[test]
fn a_shape_still_follows_the_contract() {
    for (_, read, file, root, before) in cases() {
        let after = read(shape(&root)).unwrap();
        assert_eq!(after.issues, [], "{file}");
        assert_eq!(after.elements.len(), before.elements.len(), "{file}");
    }
}

/// And holds none of its content.
#[test]
fn a_shape_holds_no_content() {
    let root = json!({
        "data": {"elements": [{
            "entityUrn": "urn:li:msg_message:(urn:li:fsd_profile:ACoAASecret,2-MTcSecret==)",
            "vanity": "urn:li:member:janesecret",
            "messageBodyRenderFormat": "EDITED",
            "body": {"text": "SECRET", "attributes": []},
            "firstName": {"text": "Secret"},
            "category": "a secret, in a sentence",
            "url": "https://media.example/secret?token=secret",
            "deliveredAt": 1_766_000_000_000_i64,
            "phone": 612_345_678,
            "ACoAAB2secret9": {"x": 1},
        }]}
    });
    let shaped = shape(&root);
    let text = shaped.to_string();
    for secret in [
        "ecret",
        "SECRET",
        "612345678",
        "1766000000000",
        "media.example",
    ] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
    let element = &shaped["data"]["elements"][0];
    assert_eq!(element["messageBodyRenderFormat"], "EDITED");
    assert_eq!(element["deliveredAt"], 1_750_000_000_000_i64);
    let urn = element["entityUrn"].as_str().unwrap();
    assert!(urn.starts_with("urn:li:msg_message:(urn:li:fsd_profile:ID"));
}
