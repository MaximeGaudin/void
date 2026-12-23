//! `--connection` filters: exact when the value is a stored connection id.

use super::fixtures::*;

/// `two_connections` plus one channel per connection.
fn with_channels() -> crate::db::Database {
    let db = two_connections();
    for conn_id in ["tg", "perso-tg", "work", "homework"] {
        let mut c = make_conversation(&format!("{conn_id}-CH"), conn_id, "CH");
        c.kind = crate::models::ConversationKind::Channel;
        db.upsert_conversation(&c).unwrap();
    }
    db
}

fn connections<T>(rows: &[T], f: impl Fn(&T) -> &str) -> Vec<String> {
    let mut v: Vec<String> = rows.iter().map(|r| f(r).to_string()).collect();
    v.sort();
    v.dedup();
    v
}

#[test]
fn known_connection_id_does_not_match_overlapping_ids() {
    let db = with_channels();

    let msgs = db
        .recent_messages(Some("work"), None, 50, true, true)
        .unwrap();
    assert_eq!(connections(&msgs, |m| &m.connection_id), ["work"]);

    let convs = db.list_conversations(Some("tg"), None, 50, true).unwrap();
    assert_eq!(connections(&convs, |c| &c.connection_id), ["tg"]);

    let (contacts, total) = db
        .list_contacts_paginated(Some("work"), None, None, 50, 0)
        .unwrap();
    assert_eq!(total, 1);
    assert_eq!(contacts.len(), 1);

    let (channels, total) = db
        .list_channels_paginated(Some("work"), None, None, 50, 0, true)
        .unwrap();
    assert_eq!(total, 1);
    assert_eq!(connections(&channels, |c| &c.connection_id), ["work"]);

    let (hits, total) = db
        .search_messages_paginated("account", Some("tg"), None, 50, 0, true, false)
        .unwrap();
    assert_eq!(total, 1);
    assert_eq!(hits[0].connection_id, "tg");
}

#[test]
fn unknown_value_still_matches_as_a_literal_substring() {
    let db = two_connections();
    let msgs = db
        .recent_messages(Some("home"), None, 50, true, true)
        .unwrap();
    assert_eq!(connections(&msgs, |m| &m.connection_id), ["homework"]);

    let msgs = db.recent_messages(Some("%"), None, 50, true, true).unwrap();
    assert!(msgs.is_empty(), "% is not a wildcard");
    let msgs = db
        .recent_messages(Some("w_rk"), None, 50, true, true)
        .unwrap();
    assert!(msgs.is_empty(), "_ is not a wildcard");
}

#[test]
fn contact_and_channel_search_escape_wildcards() {
    let db = with_channels();
    let (contacts, _) = db
        .list_contacts_paginated(None, None, Some("%"), 50, 0)
        .unwrap();
    assert!(contacts.is_empty());
    let (channels, _) = db
        .list_channels_paginated(None, None, Some("_"), 50, 0, true)
        .unwrap();
    assert!(channels.is_empty());
    let (channels, _) = db
        .list_channels_paginated(None, None, Some("Conv"), 50, 0, true)
        .unwrap();
    assert_eq!(channels.len(), 4);
}
