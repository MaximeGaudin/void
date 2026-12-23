use super::fixtures::*;

#[test]
fn get_message_prefers_the_exact_id() {
    let db = two_connections();
    // "tg-100" is also a dash-suffix of "perso-tg-100".
    let m = db.get_message("tg-100").unwrap().unwrap();
    assert_eq!(m.id, "tg-100");
    assert_eq!(m.body.as_deref(), Some("tg account msg"));
}

#[test]
fn get_message_unique_suffix_still_resolves() {
    let db = two_connections();
    assert_eq!(
        db.get_message("perso-tg-100").unwrap().unwrap().id,
        "perso-tg-100"
    );
    let db = test_db();
    db.upsert_conversation(&make_conversation("acme-C1", "acme", "C1"))
        .unwrap();
    db.upsert_message(&make_message("acme-42", "acme-C1", "acme", "x", 1))
        .unwrap();
    assert_eq!(db.get_message("42").unwrap().unwrap().id, "acme-42");
}

#[test]
fn get_message_ambiguous_suffix_is_an_error() {
    let db = two_connections();
    let err = db.get_message("100").unwrap_err().to_string();
    assert!(err.contains("ambiguous"), "{err}");
}

#[test]
fn get_message_treats_like_wildcards_literally() {
    let db = two_connections();
    assert!(db.get_message("%").unwrap().is_none());
    assert!(db.get_message("1_0").unwrap().is_none());
    assert!(db.get_message("tg-1%").unwrap().is_none());
}

#[test]
fn get_message_exact_does_not_fall_back_to_suffix() {
    let db = two_connections();
    assert!(db.get_message_exact("100").unwrap().is_none());
    assert_eq!(
        db.get_message_exact("tg-100").unwrap().unwrap().id,
        "tg-100"
    );
}

#[test]
fn list_messages_does_not_merge_conversations_sharing_a_suffix() {
    let db = two_connections();
    let rows = db.list_messages("tg-C1", 50, None, None).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, "tg-100");
    let (rows, total) = db
        .list_messages_paginated("tg-C1", 50, 0, None, None, false)
        .unwrap();
    assert_eq!((rows.len(), total), (1, 1));
}

#[test]
fn list_messages_ambiguous_conversation_suffix_is_an_error() {
    let db = two_connections();
    assert!(db.list_messages("C1", 50, None, None).is_err());
    assert!(db.list_messages("%", 50, None, None).unwrap().is_empty());
}

#[test]
fn get_message_is_a_primary_key_lookup() {
    let db = test_db();
    let conn = db.conn().unwrap();
    let plan: String = conn
        .prepare("EXPLAIN QUERY PLAN SELECT id FROM messages WHERE id = ?1")
        .unwrap()
        .query_map(["x"], |r| r.get::<_, String>(3))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .join("\n");
    assert!(plan.contains("SEARCH messages"), "{plan}");
}

/// SLK-14: a Slack permalink finds messages stored as `channel:ts` and
/// legacy rows stored with the bare `ts`.
#[test]
fn slack_link_matches_channel_ts_and_legacy_ids() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("sl-C1", "sl", "C1"))
        .unwrap();
    db.upsert_conversation(&make_conversation("sl-C2", "sl", "C2"))
        .unwrap();
    let mut new = make_message("sl-C1-1.5", "sl-C1", "sl", "new", 1);
    new.connector = "slack".into();
    new.external_id = "C1:1.5".into();
    db.upsert_message(&new).unwrap();
    let mut legacy = make_message("sl-2.5", "sl-C2", "sl", "legacy", 2);
    legacy.connector = "slack".into();
    legacy.external_id = "2.5".into();
    db.upsert_message(&legacy).unwrap();

    assert_eq!(
        db.find_slack_message_by_link("C1", "1.5")
            .unwrap()
            .unwrap()
            .id,
        "sl-C1-1.5"
    );
    assert_eq!(
        db.find_slack_message_by_link("C2", "2.5")
            .unwrap()
            .unwrap()
            .id,
        "sl-2.5"
    );
    assert!(db
        .find_slack_message_by_link("C2", "1.5")
        .unwrap()
        .is_none());
}
