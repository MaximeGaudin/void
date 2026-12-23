//! Emoji reactions, stored in the `reactions` array of a message's metadata.
//!
//! Two shapes exist, one per kind of service:
//!
//! - one entry per person: `{emoji, sender, sender_name, is_from_me}`
//!   (WhatsApp, iMessage);
//! - one entry per emoji: `{name, count, users, is_from_me}` (Slack) or
//!   `{emoji, count, users, is_from_me}` (Telegram, LinkedIn). LinkedIn does
//!   not say who reacted: no `users`.
//!
//! `is_from_me` tells the user's own reaction. An entry without it was stored
//! by an older version, or the service did not say: unknown, not `false`.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// Metadata key of the reactions.
const REACTIONS: &str = "reactions";
/// Metadata key: epoch seconds of the last [`ReactionChange`] applied, so a
/// history page fetched before it does not bring back the previous state.
const UPDATED_AT: &str = "reactions_updated_at";

/// What `void react` asks a connector to do on one message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactionRequest {
    /// The service's id of the message.
    pub external_id: String,
    /// The service's id of its conversation.
    pub conversation_external_id: String,
    /// Author of the message, as stored.
    pub sender: String,
    /// Whether the user wrote the message.
    pub is_from_me: bool,
    /// Emoji character, or short name with or without colons.
    pub emoji: Option<String>,
    /// Take the user's reaction back instead of adding one.
    pub remove: bool,
}

/// A change to the reactions of one message. Applying the same change twice
/// (the command, then the service's echo of it) gives the same result as once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReactionChange {
    /// A service where a person has one reaction per message: `emoji` replaces
    /// the previous one, `None` removes it.
    Single {
        sender: String,
        /// Other ids of the same person (WhatsApp phone number and LID).
        #[serde(default)]
        aliases: Vec<String>,
        sender_name: Option<String>,
        is_from_me: bool,
        emoji: Option<String>,
    },
    /// One person added or removed one named emoji (Slack).
    Named {
        name: String,
        user: String,
        /// `None` when the connector does not know who the user is.
        is_from_me: Option<bool>,
        added: bool,
        /// `false` when the service answered that it was already so.
        changed: bool,
    },
    /// The user added or removed one emoji, on a service where a person can
    /// have several (LinkedIn).
    Own { emoji: String, added: bool },
    /// Every reaction of the message, as the service reports them (Telegram).
    All { reactions: Vec<Value> },
}

impl ReactionChange {
    /// Apply the change to a message's metadata.
    pub(crate) fn apply(&self, metadata: &mut Value) {
        if !metadata.is_object() {
            *metadata = json!({});
        }
        let stored = match metadata.get_mut(REACTIONS).map(Value::take) {
            Some(Value::Array(list)) => list,
            _ => Vec::new(),
        };
        let reactions = match self {
            Self::Single {
                sender,
                aliases,
                sender_name,
                is_from_me,
                emoji,
            } => {
                let same_person = |entry: &Value| {
                    let by = entry.get("sender").and_then(Value::as_str);
                    by == Some(sender)
                        || by.is_some_and(|by| aliases.iter().any(|a| a == by))
                        || (*is_from_me && is_mine(entry) == Some(true))
                };
                let mut list: Vec<Value> = stored.into_iter().filter(|e| !same_person(e)).collect();
                if let Some(emoji) = emoji {
                    let mut entry = json!({
                        "emoji": emoji, "sender": sender, "is_from_me": is_from_me,
                    });
                    if let Some(name) = sender_name {
                        entry["sender_name"] = json!(name);
                    }
                    list.push(entry);
                }
                list
            }
            Self::Named {
                name,
                user,
                is_from_me,
                added,
                changed,
            } => apply_named(stored, name, user, *is_from_me, *added, *changed),
            Self::Own { emoji, added } => apply_own(stored, emoji, *added),
            Self::All { reactions } => {
                let mut list = reactions.clone();
                carry_is_from_me(&mut list, &stored);
                list
            }
        };
        metadata[REACTIONS] = Value::Array(reactions);
        metadata[UPDATED_AT] = json!(chrono::Utc::now().timestamp());
    }
}

/// `❤` is `❤️`: the variation selector is not always there.
fn same_emoji(a: &str, b: &str) -> bool {
    let bare = |c: &char| *c != '\u{FE0F}';
    a.chars().filter(bare).eq(b.chars().filter(bare))
}

fn is_emoji(entry: &Value, emoji: &str) -> bool {
    let stored = entry.get("emoji").and_then(Value::as_str);
    stored.is_some_and(|stored| same_emoji(stored, emoji))
}

/// Whether the reactions in `metadata` have this one of the user.
pub(crate) fn has_own(metadata: &Value, emoji: &str) -> bool {
    let list = metadata.get(REACTIONS).and_then(Value::as_array);
    list.into_iter()
        .flatten()
        .any(|e| is_emoji(e, emoji) && is_mine(e) == Some(true))
}

fn apply_own(mut list: Vec<Value>, emoji: &str, added: bool) -> Vec<Value> {
    let Some(index) = list.iter().position(|e| is_emoji(e, emoji)) else {
        if added {
            list.push(json!({"emoji": emoji, "count": 1, "is_from_me": true}));
        }
        return list;
    };
    let entry = &mut list[index];
    let mine = is_mine(entry) == Some(true);
    let count = entry.get("count").and_then(Value::as_u64).unwrap_or(1);
    let count = match (mine, added) {
        (false, true) => count + 1,
        (true, false) => count.saturating_sub(1),
        _ => count,
    };
    if count == 0 {
        list.remove(index);
        return list;
    }
    entry["count"] = json!(count);
    entry["is_from_me"] = json!(added);
    list
}

fn is_mine(entry: &Value) -> Option<bool> {
    entry.get("is_from_me").and_then(Value::as_bool)
}

fn apply_named(
    mut list: Vec<Value>,
    name: &str,
    user: &str,
    mine: Option<bool>,
    added: bool,
    changed: bool,
) -> Vec<Value> {
    let position = list
        .iter()
        .position(|e| e.get("name").and_then(Value::as_str) == Some(name));
    let Some(index) = position else {
        if added {
            let mut entry = json!({"name": name, "count": 1, "users": [user]});
            if let Some(mine) = mine {
                entry["is_from_me"] = json!(mine);
            }
            list.push(entry);
        }
        return list;
    };
    let unsure = mine.is_none();
    let mine = mine == Some(true);
    let entry = &mut list[index];
    let mut users: Vec<String> = entry
        .get("users")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|u| u.as_str().map(str::to_owned))
        .collect();
    let count = entry.get("count").and_then(Value::as_u64).unwrap_or(0);
    // Services cut long user lists: a missing user proves something only when
    // the list is complete.
    let present = if users.iter().any(|u| u == user) {
        Some(true)
    } else if mine && is_mine(entry).is_some() {
        is_mine(entry)
    } else if users.len() as u64 >= count {
        Some(false)
    } else {
        None
    };
    let differs = present.map_or(changed, |present| present != added);
    let count = match (differs, added) {
        (false, _) => count.max(u64::from(added)),
        (true, true) => count + 1,
        (true, false) => count.saturating_sub(1),
    };
    users.retain(|u| u != user);
    if added {
        users.push(user.to_owned());
    }
    if count == 0 {
        list.remove(index);
        return list;
    }
    entry["count"] = json!(count);
    entry["users"] = json!(users);
    if mine {
        entry["is_from_me"] = json!(added);
    } else if unsure && is_mine(entry) == Some(false) && added {
        // This one may be the user's.
        entry.as_object_mut().map(|e| e.remove("is_from_me"));
    }
    list
}

/// Copy `is_from_me` from the stored entry of the same emoji to the fresh
/// entries whose source did not say.
fn carry_is_from_me(fresh: &mut [Value], stored: &[Value]) {
    const IDENTITY: &[&str] = &["name", "emoji", "custom_emoji_id", "sender"];
    for entry in fresh.iter_mut().filter(|e| is_mine(e).is_none()) {
        let known = stored
            .iter()
            .find(|old| IDENTITY.iter().all(|key| old.get(key) == entry.get(key)))
            .and_then(is_mine);
        if let (Some(mine), Some(entry)) = (known, entry.as_object_mut()) {
            entry.insert("is_from_me".into(), json!(mine));
        }
    }
}

/// The reactions a re-synced message ends up with.
///
/// `fresh` without a `reactions` key says nothing about them (WhatsApp sends
/// them apart from the message): the stored ones stay. With the key, `fresh`
/// wins, an empty array meaning none, unless it was read (`read_at`, epoch
/// seconds) before the last change applied here.
pub(crate) fn merge_on_upsert(
    fresh: &mut Option<Value>,
    stored: Option<&Value>,
    read_at: Option<i64>,
) {
    let stored_list = stored
        .and_then(|m| m.get(REACTIONS))
        .and_then(Value::as_array);
    if let Some(stored_list) = stored_list {
        let updated_at = stored.and_then(|m| m.get(UPDATED_AT));
        let stale = matches!(
            (updated_at.and_then(Value::as_i64), read_at),
            (Some(updated), Some(read)) if updated >= read
        );
        let fresh_list = fresh
            .as_mut()
            .and_then(|m| m.get_mut(REACTIONS))
            .and_then(Value::as_array_mut);
        match fresh_list {
            Some(list) if !stale => carry_is_from_me(list, stored_list),
            _ => {
                let metadata = fresh.get_or_insert_with(|| Value::Object(Map::new()));
                if let Some(metadata) = metadata.as_object_mut() {
                    metadata.insert(REACTIONS.into(), json!(stored_list));
                    if let Some(at) = updated_at {
                        metadata.insert(UPDATED_AT.into(), at.clone());
                    }
                }
            }
        }
    }
    drop_empty(fresh);
}

/// No reaction is stored as no `reactions` key.
pub(crate) fn drop_empty(metadata: &mut Option<Value>) {
    if let Some(metadata) = metadata.as_mut().and_then(Value::as_object_mut) {
        if metadata.get(REACTIONS) == Some(&json!([])) {
            metadata.remove(REACTIONS);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(user: &str, mine: bool, added: bool, changed: bool) -> ReactionChange {
        ReactionChange::Named {
            name: "eyes".into(),
            user: user.into(),
            is_from_me: Some(mine),
            added,
            changed,
        }
    }

    #[test]
    fn a_reaction_of_an_unknown_person_is_not_said_to_be_of_someone_else() {
        let unsure = ReactionChange::Named {
            name: "eyes".into(),
            user: "U1".into(),
            is_from_me: None,
            added: true,
            changed: true,
        };
        let once = json!([{"name": "eyes", "count": 1, "users": ["U1"]}]);
        assert_eq!(after(json!([]), &unsure), once);
        let theirs = json!([{"name": "eyes", "count": 1, "users": ["U2"], "is_from_me": false}]);
        assert!(after(theirs, &unsure)[0].get("is_from_me").is_none());
        let mine = json!([{"name": "eyes", "count": 1, "users": ["U2"], "is_from_me": true}]);
        assert_eq!(after(mine, &unsure)[0]["is_from_me"], true);
    }

    fn after(reactions: Value, change: &ReactionChange) -> Value {
        let mut metadata = json!({"channel_id": "C1", "reactions": reactions});
        change.apply(&mut metadata);
        assert_eq!(metadata["channel_id"], "C1", "other metadata is kept");
        metadata["reactions"].clone()
    }

    #[test]
    fn a_named_reaction_is_counted_once() {
        let mine = named("UME", true, true, true);
        let once = after(json!([]), &mine);
        assert_eq!(
            once,
            json!([{"name": "eyes", "count": 1, "users": ["UME"], "is_from_me": true}])
        );
        assert_eq!(after(once.clone(), &mine), once, "the echo changes nothing");

        let two = after(once, &named("U2", false, true, true));
        assert_eq!(
            two,
            json!([{"name": "eyes", "count": 2, "users": ["UME", "U2"], "is_from_me": true}])
        );
        let left = after(two, &named("UME", true, false, true));
        assert_eq!(
            left,
            json!([{"name": "eyes", "count": 1, "users": ["U2"], "is_from_me": false}])
        );
        assert_eq!(after(left.clone(), &named("UME", true, false, true)), left);
        assert_eq!(after(left, &named("U2", false, false, true)), json!([]));
    }

    #[test]
    fn a_named_reaction_stored_by_an_older_version_is_updated() {
        let old = json!([{"name": "eyes", "count": 3}]);
        let added = after(old.clone(), &named("UME", true, true, true));
        assert_eq!(
            added,
            json!([{"name": "eyes", "count": 4, "users": ["UME"], "is_from_me": true}])
        );
        // Slack answered `already_reacted`: the 3 may include the user's.
        let already = after(old.clone(), &named("UME", true, true, false));
        assert_eq!(already[0]["count"], 3);
        assert_eq!(already[0]["is_from_me"], true);
        let removed = after(old, &named("UME", true, false, true));
        assert_eq!(removed[0]["count"], 2);
        assert_eq!(removed[0]["is_from_me"], false);
    }

    #[test]
    fn already_reacted_corrects_a_stale_store() {
        let stale = json!([{"name": "eyes", "count": 1, "users": ["U2"], "is_from_me": false}]);
        let fixed = after(stale, &named("UME", true, true, false));
        assert_eq!(fixed[0]["count"], 2);
        let gone = json!([{"name": "eyes", "count": 1, "users": ["UME"], "is_from_me": true}]);
        assert_eq!(after(gone, &named("UME", true, false, false)), json!([]));
    }

    fn single(sender: &str, mine: bool, emoji: Option<&str>) -> ReactionChange {
        ReactionChange::Single {
            sender: sender.into(),
            aliases: vec![format!("{sender}-alias")],
            sender_name: None,
            is_from_me: mine,
            emoji: emoji.map(Into::into),
        }
    }

    #[test]
    fn a_single_reaction_replaces_the_previous_one_of_the_person() {
        let stored = json!([
            {"emoji": "A", "sender": "bob-alias"},
            {"emoji": "B", "sender": "me-by-phone", "is_from_me": true},
        ]);
        let list = after(stored, &single("bob", false, Some("C")));
        assert_eq!(list.as_array().unwrap().len(), 2);
        assert_eq!(list[1]["emoji"], "C");
        assert_eq!(list[1]["is_from_me"], false);

        // The user's own reaction is found whatever id it was stored under.
        let list = after(list, &single("me-by-lid", true, Some("D")));
        assert_eq!(list.as_array().unwrap().len(), 2);
        assert_eq!(list[1]["emoji"], "D");
        assert_eq!(list[1]["is_from_me"], true);
        let list = after(list, &single("me-by-lid", true, None));
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert_eq!(list[0]["sender"], "bob");
    }

    fn own(added: bool) -> ReactionChange {
        ReactionChange::Own {
            emoji: "❤️".into(),
            added,
        }
    }

    #[test]
    fn one_of_several_reactions_of_the_user_changes_alone() {
        let stored = json!([
            {"emoji": "👍", "count": 1, "is_from_me": true},
            {"emoji": "❤", "count": 1, "is_from_me": false},
        ]);
        let list = after(stored.clone(), &own(true));
        assert_eq!(list[0], stored[0]);
        let both = json!({"emoji": "❤", "count": 2, "is_from_me": true});
        assert_eq!(list[1], both);
        assert_eq!(after(list.clone(), &own(true)), list, "twice is once");
        let list = after(list, &own(false));
        assert_eq!(list, stored);
        assert_eq!(after(list, &own(false)), stored);
        let alone = after(json!([]), &own(true));
        assert_eq!(alone[0]["count"], 1);
        assert_eq!(after(alone, &own(false)), json!([]));
    }

    #[test]
    fn a_full_state_keeps_what_it_does_not_say() {
        let stored = json!([{"emoji": "A", "count": 1, "is_from_me": true}]);
        let change = ReactionChange::All {
            reactions: vec![
                json!({"emoji": "A", "count": 2}),
                json!({"emoji": "B", "count": 1}),
            ],
        };
        let list = after(stored, &change);
        assert_eq!(
            list[0],
            json!({"emoji": "A", "count": 2, "is_from_me": true})
        );
        assert_eq!(list[1], json!({"emoji": "B", "count": 1}));
    }

    #[test]
    fn a_change_survives_json() {
        for change in [
            named("U", true, true, false),
            single("bob", false, None),
            own(true),
            ReactionChange::All {
                reactions: vec![json!({"emoji": "A"})],
            },
        ] {
            let text = serde_json::to_string(&change).unwrap();
            assert_eq!(
                serde_json::from_str::<ReactionChange>(&text).unwrap(),
                change
            );
        }
    }

    fn merged(fresh: Value, stored: Value, read_at: i64) -> Option<Value> {
        let mut fresh = (!fresh.is_null()).then_some(fresh);
        merge_on_upsert(&mut fresh, Some(&stored), Some(read_at));
        fresh
    }

    #[test]
    fn a_resync_replaces_the_reactions_only_when_it_carries_them() {
        let stored = json!({"reactions": [{"name": "eyes", "count": 1, "is_from_me": true}],
            "reactions_updated_at": 100});
        // No metadata, or none about reactions: kept.
        assert_eq!(merged(Value::Null, stored.clone(), 200).unwrap(), stored);
        let kept = merged(json!({"files": []}), stored.clone(), 200).unwrap();
        assert_eq!(kept["reactions"], stored["reactions"]);
        // Newer list: it wins, and keeps what it does not say.
        let newer =
            json!({"reactions": [{"name": "eyes", "count": 2}, {"name": "tada", "count": 1}]});
        let list = merged(newer.clone(), stored.clone(), 200).unwrap();
        assert_eq!(list["reactions"][0]["count"], 2);
        assert_eq!(list["reactions"][0]["is_from_me"], true);
        assert!(list["reactions"][1].get("is_from_me").is_none());
        assert_eq!(
            merged(json!({"reactions": []}), stored.clone(), 200).unwrap(),
            json!({})
        );
        // Read before the last change: the stored one stays.
        let stale = merged(newer, stored.clone(), 100).unwrap();
        assert_eq!(stale, stored);
        assert_eq!(
            merged(json!({"reactions": []}), stored.clone(), 99).unwrap(),
            stored
        );
    }
}
