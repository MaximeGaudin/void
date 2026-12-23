use super::fixtures::*;
use crate::db::{ChangeAuthor, ChangeTarget, Database, KnownName, MessageChange};
use crate::mentions::{set_mentions, Member, Mention, MentionKind, Mentioned};
use crate::models::{Identity, Message};
use crate::test_fixtures::make_conversation;

fn message(connector: &str, connection: &str, id: &str, body: &str) -> Message {
    Message {
        sender: "someone".into(),
        body: Some(body.into()),
        timestamp: 1_700_000_000,
        ..Message::new(connector, connection, format!("{connection}-c"), id, id)
    }
}

fn store(db: &Database, msg: &Message) {
    let mut conv = make_conversation(&msg.conversation_id, &msg.connection_id, "C-EXT");
    conv.connector = msg.connector.clone();
    db.upsert_conversation(&conv).unwrap();
    db.upsert_message(msg).unwrap();
}

fn read(db: &Database, id: &str, resolve: bool) -> Message {
    let mut msg = [db.get_message_exact(id).unwrap().unwrap()];
    db.fill_mentions(&mut msg, resolve).unwrap();
    let [msg] = msg;
    msg
}

fn learn(db: &Database, connection: &str, connector: &str, ids: &[&str]) {
    let me = Identity::new(ids.iter().map(|id| id.to_string()));
    db.record_identity(connection, connector, &me).unwrap();
}

fn named(name: &str) -> KnownName {
    KnownName {
        name: Some(name.into()),
        ..Default::default()
    }
}

fn shown(m: &Mention) -> (Option<&str>, &str, &str, Option<&str>, Option<bool>) {
    let raw = m.raw.as_deref();
    (raw, m.kind.as_str(), &m.id, m.name.as_deref(), m.is_me)
}

const EVERY_KIND: &str = "<@U1> <@UME> <@U9> <!subteam^S1> <!subteam^S9> <#C1> <!channel>";

fn slack_store() -> Database {
    let db = test_db();
    store(&db, &message("slack", "ws", "m1", EVERY_KIND));
    db.remember_name("ws", MentionKind::User, "U1", &named("Alice\n<@U2>"))
        .unwrap();
    let group = KnownName {
        name: Some("Backend team".into()),
        handle: Some("backend".into()),
        is_me: Some(true),
        ..Default::default()
    };
    db.remember_name("ws", MentionKind::Group, "S1", &group)
        .unwrap();
    let mut general = make_conversation("ws-C1", "ws", "C1");
    general.connector = "slack".into();
    general.name = Some("general".into());
    db.upsert_conversation(&general).unwrap();
    db
}

#[test]
fn slack_mentions_cover_users_groups_channels_and_everyone() {
    let db = slack_store();
    // Who the user is is not known yet.
    let msg = read(&db, "m1", false);
    assert_eq!(msg.mentions.as_ref().unwrap()[1].is_me, None);

    learn(&db, "ws", "slack", &["UME"]);
    let msg = read(&db, "m1", false);
    assert_eq!(msg.body.as_deref(), Some(EVERY_KIND));
    let mentions = msg.mentions.as_ref().unwrap();
    assert_eq!(
        mentions.iter().map(shown).collect::<Vec<_>>(),
        [
            (Some("<@U1>"), "user", "U1", Some("Alice U2"), Some(false)),
            (Some("<@UME>"), "user", "UME", None, Some(true)),
            (Some("<@U9>"), "user", "U9", None, Some(false)),
            (
                Some("<!subteam^S1>"),
                "group",
                "S1",
                Some("backend"),
                Some(true)
            ),
            (Some("<!subteam^S9>"), "group", "S9", None, None),
            (Some("<#C1>"), "channel", "C1", Some("general"), Some(false)),
            (
                Some("<!channel>"),
                "everyone",
                "channel",
                Some("channel"),
                Some(false)
            ),
        ]
    );
    assert_eq!(msg.mentions_me(), Some(true));

    let resolved = read(&db, "m1", true);
    assert_eq!(
        resolved.body.as_deref(),
        Some("@Alice U2 <@UME> <@U9> @backend <!subteam^S9> #general @channel")
    );
    assert_eq!(resolved.mentions, msg.mentions, "raw is kept");
}

#[test]
fn a_sender_seen_before_needs_no_lookup() {
    let db = slack_store();
    let mut from_u9 = message("slack", "ws", "m2", "hi");
    from_u9.sender = "U9".into();
    from_u9.sender_name = Some("Zoé".into());
    store(&db, &from_u9);
    let msg = read(&db, "m1", false);
    assert_eq!(msg.mentions.unwrap()[2].name.as_deref(), Some("Zoé"));
}

#[test]
fn the_context_is_filled_too_and_other_services_say_nothing() {
    let db = slack_store();
    let mut msg = message("slack", "ws", "m2", "no one");
    msg.context = Some(vec![message("slack", "ws", "m3", "<@U1>")]);
    let mut rows = [msg, message("gmail", "g", "m4", "<@U1> @bob")];
    db.fill_mentions(&mut rows, true).unwrap();
    assert_eq!(rows[0].mentions.as_deref(), Some(&[][..]));
    let context = &rows[0].context.as_ref().unwrap()[0];
    assert_eq!(context.body.as_deref(), Some("@Alice U2"));
    assert_eq!(rows[1].mentions, None);
    assert_eq!(rows[1].body.as_deref(), Some("<@U1> @bob"));
}

fn whatsapp(id: &str, body: &str, mentions: &[Mentioned]) -> Message {
    let mut msg = message("whatsapp", "wa", id, body);
    set_mentions(&mut msg.metadata, mentions);
    msg
}

#[test]
fn whatsapp_ids_are_told_apart_from_mine_whatever_their_form() {
    let db = test_db();
    let mine = Mentioned::user("@940040", "940040@lid");
    let other = Mentioned::user("@33611", "33611@s.whatsapp.net");
    store(&db, &whatsapp("m1", "@940040 @33611", &[mine, other]));
    let mut alice = whatsapp("m2", "hi", &[]);
    alice.sender = "33611@s.whatsapp.net".into();
    alice.sender_name = Some("Alice".into());
    store(&db, &alice);

    learn(&db, "wa", "whatsapp", &["33600@s.whatsapp.net"]);
    let of = |id: &str| read(&db, id, true);
    let is_me = |m: &Message| -> Vec<_> { m.mentions.iter().flatten().map(|m| m.is_me).collect() };
    // Only my phone number is known: the LID may be mine.
    assert_eq!(is_me(&of("m1")), [None, Some(false)]);
    assert_eq!(of("m1").mentions_me(), None);
    assert_eq!(of("m1").body.as_deref(), Some("@940040 @Alice"));

    db.set_sync_state("wa/jid-alias", "940040@lid", "33600@s.whatsapp.net")
        .unwrap();
    assert_eq!(is_me(&of("m1")), [Some(true), Some(false)]);
    assert_eq!(of("m2").mentions.as_deref(), Some(&[][..]));

    // Stored by an earlier version: nobody looked.
    store(&db, &message("whatsapp", "wa", "m3", "@33611 hi"));
    store(&db, &message("whatsapp", "wa", "m4", "hi"));
    assert_eq!(of("m3").mentions, None);
    assert_eq!(of("m4").mentions.as_deref(), Some(&[][..]));
}

#[test]
fn an_edit_replaces_the_mentions_and_a_deletion_leaves_none() {
    let db = test_db();
    let mention = |id: &str| Mentioned::user(format!("@{id}"), format!("{id}@lid"));
    store(&db, &whatsapp("m1", "@1", &[mention("1")]));
    let change = |change| {
        let target = ChangeTarget {
            connection_id: "wa",
            external_id: "m1",
            conversation_id: "wa-c",
        };
        db.apply_message_change(target, &ChangeAuthor::Trusted, &change)
            .unwrap();
        read(&db, "m1", false).mentions
    };
    let edited = |body: &str, at, mentions| MessageChange::Edited {
        body: body.into(),
        at,
        mentions,
    };
    let mentions = change(edited("@2", 10, Some(vec![mention("2")])));
    assert_eq!(mentions.unwrap()[0].id, "2@lid");
    assert_eq!(change(edited("@3", 20, None)), None);
    assert_eq!(change(MessageChange::Deleted { at: 30 }), Some(vec![]));
}

#[test]
fn a_telegram_username_is_a_person_once_void_met_them() {
    let db = test_db();
    let mut msg = message("telegram", "tg", "m1", "@Bob @me_too");
    let by_name = |raw: &str| Mentioned::user(raw, raw.to_lowercase());
    set_mentions(&mut msg.metadata, &[by_name("@Bob"), by_name("@me_too")]);
    store(&db, &msg);
    learn(&db, "tg", "telegram", &["42"]);
    let read = || read(&db, "m1", false).mentions.unwrap();
    assert_eq!(read()[1].is_me, None);

    let own = KnownName {
        handle: Some("Me_Too".into()),
        ..named("Me")
    };
    db.remember_name("tg", MentionKind::User, "42", &own)
        .unwrap();
    let bob = KnownName {
        id: Some("7".into()),
        ..named("Bob B")
    };
    db.remember_name("tg", MentionKind::User, "@bob", &bob)
        .unwrap();
    let mentions = read();
    assert_eq!(
        shown(&mentions[0]),
        (Some("@Bob"), "user", "7", Some("Bob B"), Some(false))
    );
    assert_eq!(mentions[1].is_me, Some(true));
}

#[test]
fn the_inbox_can_be_limited_to_what_mentions_me() {
    let db = slack_store();
    learn(&db, "wa", "whatsapp", &["33600@s.whatsapp.net", "9@lid"]);
    for (id, body) in [
        ("direct", "hey <@UME>"),
        ("labelled", "hey <@UME|me>"),
        ("other", "hey <@UMEX> UME"),
        ("everyone", "<!here>"),
    ] {
        store(&db, &message("slack", "ws", id, body));
    }
    store(
        &db,
        &whatsapp("wa1", "@9", &[Mentioned::user("@9", "9@lid")]),
    );
    store(
        &db,
        &whatsapp("wa2", "@8", &[Mentioned::user("@8", "8@lid")]),
    );
    let ids = |connector: Option<&str>| {
        let (rows, total) = db
            .messages_mentioning_me(None, connector, 50, 0, false, false, false)
            .unwrap();
        assert_eq!(rows.len() as i64, total);
        let mut ids: Vec<String> = rows.into_iter().map(|m| m.id).collect();
        ids.sort();
        ids
    };
    assert_eq!(ids(Some("slack")), Vec::<String>::new(), "unknown identity");
    learn(&db, "ws", "slack", &["UME"]);
    // `m1` names a group the user is in.
    assert_eq!(ids(None), ["direct", "labelled", "m1", "wa1"]);
    assert_eq!(ids(Some("whatsapp")), ["wa1"]);
}

#[test]
fn a_hook_limited_to_a_connection_sees_no_name_of_another() {
    let db = slack_store();
    learn(&db, "ws", "slack", &["UME"]);
    db.remember_members("ws", "ws-c", &[Member::default()])
        .unwrap();
    let mut msg = [message("slack", "ws", "m1", "<@U1> <@UME>")];
    db.restrict_to_connections(&["other".into()]).unwrap();
    db.fill_mentions(&mut msg, true).unwrap();
    assert_eq!(msg[0].body.as_deref(), Some("<@U1> <@UME>"));
    assert!(msg[0].mentions.iter().flatten().all(|m| m.is_me.is_none()));
    assert_eq!(db.known_members("ws", "ws-c").unwrap(), None);
    let (rows, _) = db
        .messages_mentioning_me(None, None, 50, 0, true, true, false)
        .unwrap();
    assert!(rows.is_empty());
}

#[test]
fn members_get_the_names_void_knows() {
    let db = slack_store();
    learn(&db, "ws", "slack", &["UME"]);
    let member = |id: &str, name: Option<&str>| Member {
        id: id.into(),
        name: name.map(str::to_string),
        ..Default::default()
    };
    let mut members = [
        member("U1", None),
        member("UME", Some("Me\n!")),
        member("U5", None),
    ];
    db.complete_members("ws", "slack", &mut members).unwrap();
    let shown: Vec<_> = members
        .iter()
        .map(|m| (m.name.as_deref(), m.is_me))
        .collect();
    assert_eq!(
        shown,
        [
            (Some("Alice U2"), Some(false)),
            (Some("Me !"), Some(true)),
            (None, Some(false)),
        ]
    );
}
