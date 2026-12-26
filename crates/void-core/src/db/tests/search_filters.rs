//! Filters, sort, phrases, prefix and snippets of [`Database::search`].

use serde_json::json;

use super::fixtures::*;
use super::*;
use crate::models::ConversationKind;

/// Six messages in three conversations.
fn seeded() -> Database {
    let db = test_db();
    for (id, name, kind) in [
        ("dm", "Éloïse Martin", ConversationKind::Dm),
        ("team", "Équipe Café", ConversationKind::Channel),
        ("quiet", "Quiet group", ConversationKind::Group),
    ] {
        let mut conv = make_conversation(id, "work", &format!("ext-{id}"));
        conv.name = Some(name.into());
        conv.kind = kind;
        conv.is_muted = id == "quiet";
        db.upsert_conversation(&conv).unwrap();
    }
    let pdf = json!({"files": [{"name": "Résumé 2026.pdf", "mimetype": "application/pdf"}]});
    let png = json!({"attachments": [{"filename": "plan.png", "mime_type": "image/png"}]});
    for (id, conv, sender, name, body, metadata, archived) in [
        (
            "m1",
            "dm",
            "eloise@x.com",
            "Éloïse Martin",
            "the invoice is late",
            pdf,
            true,
        ),
        (
            "m2",
            "dm",
            "me@x.com",
            "Me",
            "invoice paid, see https://x.com/a",
            json!({"is_from_me": true}),
            false,
        ),
        (
            "m3",
            "team",
            "eloise@x.com",
            "Éloïse Martin",
            "weekly report",
            png,
            false,
        ),
        (
            "m4",
            "team",
            "big.eloise@x.com",
            "Bob",
            "report of the weekly invoice",
            json!({"is_from_me": false}),
            true,
        ),
        (
            "m5",
            "quiet",
            "eloise@x.com",
            "Éloïse Martin",
            "muted invoice",
            json!(null),
            false,
        ),
        (
            "m6",
            "team",
            "U1",
            "Zoé",
            "",
            json!({"is_from_me": "true"}),
            false,
        ),
    ] {
        let n: i64 = id[1..].parse().unwrap();
        let mut m = make_message(id, conv, "work", body, n * 100);
        m.sender = sender.into();
        m.sender_name = Some(name.into());
        m.metadata = Some(metadata);
        m.is_archived = archived;
        db.upsert_message(&m).unwrap();
    }
    db
}

/// The ids found, sorted; checks that the total and every page agree.
fn ids(db: &Database, filter: &SearchFilter) -> Vec<String> {
    let SearchResults { hits, total, .. } = db.search(filter, 50, 0).unwrap();
    assert_eq!(hits.len() as i64, total, "{filter:?}");
    let mut paged = Vec::new();
    for page in 0..total {
        let SearchResults { hits, total: t, .. } = db.search(filter, 1, page).unwrap();
        assert_eq!((hits.len(), t), (1, total), "{filter:?}");
        paged.push(hits[0].message.id.clone());
    }
    let all: Vec<String> = hits.into_iter().map(|h| h.message.id).collect();
    assert_eq!(paged, all, "{filter:?}");
    let mut all = all;
    all.sort();
    all
}

#[test]
fn each_filter_alone_and_with_a_query() {
    let db = seeded();
    let d = SearchFilter::default;
    #[rustfmt::skip]
    let cases = [
        (SearchFilter { from: Some("eloise"), ..d() }, "m1 m3 m4", "m1 m4"),
        (SearchFilter { from: Some("MARTIN éloïse"), ..d() }, "m1 m3", "m1"),
        (SearchFilter { from: Some("Eloise@X.com"), ..d() }, "m1 m3", "m1"),
        (SearchFilter { from: Some("u1"), ..d() }, "m6", ""),
        (SearchFilter { from: Some("%"), ..d() }, "", ""),
        (SearchFilter { from: Some("' OR 1=1 --"), ..d() }, "", ""),
        (SearchFilter { from: Some(" "), ..d() }, "", ""),
        (SearchFilter { from_me: true, ..d() }, "m2", "m2"),
        (SearchFilter { conversation_id: Some("dm"), ..d() }, "m1 m2", "m1 m2"),
        (SearchFilter { since: Some(200), ..d() }, "m2 m3 m4 m6", "m2 m4"),
        (SearchFilter { until: Some(200), ..d() }, "m1 m2", "m1 m2"),
        (SearchFilter { has: vec![Attached::File], ..d() }, "m1 m3", "m1"),
        (SearchFilter { has: vec![Attached::Image], ..d() }, "m3", ""),
        (SearchFilter { has: vec![Attached::Link], ..d() }, "m2", "m2"),
        (SearchFilter { has: vec![Attached::Link, Attached::File], ..d() }, "", ""),
        (SearchFilter { file_name: Some("RESUME 2026"), ..d() }, "m1", "m1"),
        (SearchFilter { archived: Some(true), ..d() }, "m1 m4", "m1 m4"),
        (SearchFilter { archived: Some(false), ..d() }, "m2 m3 m6", "m2"),
        (SearchFilter { kind: Some(ConversationKind::Channel), ..d() }, "m3 m4 m6", "m4"),
        (SearchFilter { include_muted: true, ..d() }, "m1 m2 m3 m4 m5 m6", "m1 m2 m4 m5"),
        (SearchFilter { connection: Some("work"), connector: Some("slack"), ..d() }, "m1 m2 m3 m4 m6", "m1 m2 m4"),
        (SearchFilter { connector: Some("gmail"), ..d() }, "", ""),
    ];
    for (filter, alone, with_query) in cases {
        assert_eq!(ids(&db, &filter).join(" "), alone, "{filter:?}");
        for sort in [None, Some(SearchSort::Date)] {
            let filter = SearchFilter {
                query: "invoice",
                sort,
                ..filter.clone()
            };
            assert_eq!(ids(&db, &filter).join(" "), with_query, "{filter:?}");
        }
    }
}

#[test]
fn filters_combine() {
    let db = seeded();
    let filter = SearchFilter {
        query: "invoice",
        from: Some("eloise"),
        conversation_id: Some("dm"),
        since: Some(100),
        until: Some(100),
        has: vec![Attached::File],
        file_name: Some("pdf"),
        archived: Some(true),
        kind: Some(ConversationKind::Dm),
        ..Default::default()
    };
    assert_eq!(ids(&db, &filter), ["m1"]);
    let me = SearchFilter {
        from_me: true,
        ..filter
    };
    assert!(ids(&db, &me).is_empty());
}

/// Metadata that is not JSON must not make the whole search fail.
#[test]
fn unreadable_metadata_is_no_match() {
    let db = seeded();
    db.conn()
        .unwrap()
        .execute("UPDATE messages SET metadata = '{oops' WHERE id = 'm1'", [])
        .unwrap();
    let d = SearchFilter::default;
    let me = SearchFilter {
        from_me: true,
        ..d()
    };
    assert_eq!(ids(&db, &me), ["m2"]);
    let file = SearchFilter {
        has: vec![Attached::File],
        ..d()
    };
    assert_eq!(ids(&db, &file), ["m3"]);
}

#[test]
fn phrases_and_prefix() {
    let db = seeded();
    let find = |query, prefix| {
        ids(
            &db,
            &SearchFilter {
                query,
                prefix,
                ..Default::default()
            },
        )
        .join(" ")
    };
    assert_eq!(find("weekly report", false), "m3 m4");
    assert_eq!(find("\"weekly report\"", false), "m3");
    assert_eq!(find("\"weekly invoice\" report", false), "m4");
    assert_eq!(find("invo", false), "");
    assert_eq!(find("invo", true), "m1 m2 m4");
    assert_eq!(find("weekly rep", true), "m3 m4");
    assert_eq!(find("\"weekly rep\"", true), "");
    assert_eq!(find("invo*", false), "");
}

#[test]
fn sort_by_date_is_newest_first() {
    let db = seeded();
    let order = |query, sort| {
        let filter = SearchFilter {
            query,
            sort,
            ..Default::default()
        };
        let hits = db.search(&filter, 50, 0).unwrap().hits;
        hits.into_iter()
            .map(|h| h.message.id)
            .collect::<Vec<_>>()
            .join(" ")
    };
    assert_eq!(order("invoice", Some(SearchSort::Date)), "m4 m2 m1");
    assert_eq!(order("", None), "m6 m4 m3 m2 m1");
    assert_eq!(order("", Some(SearchSort::Relevance)), "m6 m4 m3 m2 m1");
    // Text matches stay ahead of matches on the name of the conversation.
    let by_relevance = order("martin", None);
    assert!(by_relevance.ends_with("m2"), "{by_relevance}");
    assert_eq!(order("martin", Some(SearchSort::Date)), "m3 m2 m1");
}

#[test]
fn hits_say_where_the_query_was_found() {
    let db = seeded();
    let matched = |query| {
        let filter = SearchFilter {
            query,
            sort: Some(SearchSort::Date),
            ..Default::default()
        };
        let hits = db.search(&filter, 50, 0).unwrap().hits;
        hits.into_iter()
            .map(|h| (h.message.id, h.matched))
            .collect::<Vec<_>>()
    };
    let is = |id: &str, m| (id.to_string(), Some(m));
    assert_eq!(
        matched("eloise"),
        [
            is("m3", Matched::Sender),
            is("m2", Matched::Conversation),
            is("m1", Matched::Sender)
        ]
    );
    // Case and accents do not matter for the name of the conversation.
    assert_eq!(matched("EQUIPE cafe").len(), 3);
    assert_eq!(matched("late"), [is("m1", Matched::Body)]);
    assert!(matched("").iter().all(|(_, m)| m.is_none()));
}

#[test]
fn snippets_point_at_the_matches_in_characters() {
    let db = seeded();
    let body = "👩‍👩‍👧 Été à la plage\u{e000}: la CRÈME brûlée, puis crème";
    db.upsert_message(&make_message("s", "dm", "work", body, 900))
        .unwrap();
    let find = |query, prefix| {
        let filter = SearchFilter {
            query,
            prefix,
            ..Default::default()
        };
        let mut hits = db.search(&filter, 1, 0).unwrap().hits;
        let snippet = hits.remove(0).snippet.unwrap();
        let chars: Vec<char> = snippet.text.chars().collect();
        snippet
            .matches
            .iter()
            .map(|s| chars[s.start..s.end].iter().collect())
            .collect::<Vec<String>>()
    };
    assert_eq!(find("creme", false), ["CRÈME", "crème"]);
    assert_eq!(find("\"creme brulee\"", false), ["CRÈME brûlée"]);
    assert_eq!(find("été pla", true), ["Été", "plage"]);
}

/// A handle limited to some connections finds nothing of the others, through
/// any filter.
#[test]
fn scope_applies_to_every_filter() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    let db = Database::open(&path).unwrap();
    for c in ["mine", "other"] {
        db.upsert_conversation(&make_conversation(&format!("{c}-c"), c, c))
            .unwrap();
        let mut m = make_message(&format!("{c}-m"), &format!("{c}-c"), c, "invoice", 1);
        m.media_type = Some("image".into());
        m.metadata = Some(json!({"is_from_me": true, "file_name": "a.png"}));
        db.upsert_message(&m).unwrap();
    }
    db.restrict_to_connections(&["mine".into()]).unwrap();
    let d = SearchFilter::default;
    for filter in [
        d(),
        SearchFilter {
            query: "invoice",
            ..d()
        },
        SearchFilter {
            from: Some("sender"),
            ..d()
        },
        SearchFilter {
            from_me: true,
            ..d()
        },
        SearchFilter {
            has: vec![Attached::Image],
            ..d()
        },
        SearchFilter {
            file_name: Some("a"),
            ..d()
        },
        SearchFilter {
            kind: Some(ConversationKind::Dm),
            ..d()
        },
    ] {
        assert_eq!(ids(&db, &filter), ["mine-m"], "{filter:?}");
    }
    let other = SearchFilter {
        conversation_id: Some("other-c"),
        ..d()
    };
    assert!(ids(&db, &other).is_empty());
    let hits = db
        .search(
            &SearchFilter {
                query: "invoice",
                ..d()
            },
            5,
            0,
        )
        .unwrap()
        .hits;
    assert_eq!(hits[0].snippet.as_ref().unwrap().matches.len(), 1);
}

/// The same store for every case: the search only reads it.
fn read_only_db() -> &'static Database {
    static DB: std::sync::OnceLock<Database> = std::sync::OnceLock::new();
    DB.get_or_init(seeded)
}

proptest::proptest! {
    /// No input is read as SQL or FTS5 syntax, in any text filter.
    #[test]
    fn arbitrary_text_never_fails(
        query in "[a-z \"*(){}:^+~'%_\\\\é会📄\u{0}-]{0,30}",
        other in "[a-z \"*@'%_\\\\é\u{0}-]{0,12}",
        prefix: bool,
    ) {
        let db = read_only_db();
        let filter = SearchFilter {
            query: &query,
            prefix,
            from: Some(&other),
            file_name: Some(&other),
            conversation_id: None,
            ..Default::default()
        };
        proptest::prop_assert!(db.search(&filter, 50, 0).is_ok());
        let text_only = SearchFilter { query: &query, prefix, ..Default::default() };
        let found = db.search(&text_only, 50, 0);
        proptest::prop_assert!(found.is_ok(), "{:?}", found.err());
    }
}
