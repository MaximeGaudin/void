//! One conversation per contact, whichever JID WhatsApp uses for it.
//!
//! WhatsApp addresses a 1:1 chat either by the contact's phone-number JID
//! (`<pn>@s.whatsapp.net`) or by their LID (`<lid>@lid`), and wa-rs reports the
//! other form, when it knows it, as `sender_alt` / `recipient_alt`. Keying the
//! conversation on the JID as received split one contact over two
//! conversations: a `void send --to <phone>` was filed under the phone JID and
//! the answer under the LID.
//!
//! Every PN <-> LID pair seen is remembered in `sync_state` (under the
//! pseudo-connection `<connection>/jid-alias`, so `void sync --status` does not
//! list one entry per contact), and a 1:1 chat is
//! filed under the form that already has a conversation. When neither has
//! one, the JID as received is used. This is correct whichever form WhatsApp
//! sends: it only merges JIDs WhatsApp itself reported as the same person.

use void_core::db::Database;

fn alias_namespace(connection_id: &str) -> String {
    format!("{connection_id}/jid-alias")
}

fn is_user_jid(jid: &str) -> bool {
    jid.ends_with("@s.whatsapp.net") || jid.ends_with("@lid")
}

/// Remember that `a` and `b` are the same contact. Only PN <-> LID pairs of
/// user JIDs are recorded.
pub(super) fn remember(db: &Database, connection_id: &str, a: &str, b: &str) {
    if a == b || !is_user_jid(a) || !is_user_jid(b) {
        return;
    }
    let namespace = alias_namespace(connection_id);
    for (from, to) in [(a, b), (b, a)] {
        if let Err(e) = db.set_sync_state(&namespace, from, to) {
            tracing::debug!(error = %e, "could not record WhatsApp JID alias");
        }
    }
    merge_pair(db, connection_id, a, b);
}

/// Key, in the alias namespace, marking that the one-off sweep ran.
const SWEEP_DONE_KEY: &str = "merge-sweep-v1";

/// If both forms of a contact already have a conversation (created before
/// the pair was known), fold the LID one into the phone-number one: the
/// messages, snoozes and unread count move, the LID conversation goes.
/// Idempotent: after a merge only one conversation is left.
pub(super) fn merge_pair(db: &Database, connection_id: &str, a: &str, b: &str) -> bool {
    let (pn, lid) = match (a.ends_with("@lid"), b.ends_with("@lid")) {
        (false, true) => (a, b),
        (true, false) => (b, a),
        _ => return false,
    };
    let into_id = format!("wa_{connection_id}_{pn}");
    let from_id = format!("wa_{connection_id}_{lid}");
    let (Ok(Some(mut into)), Ok(Some(from))) =
        (db.get_conversation(&into_id), db.get_conversation(&from_id))
    else {
        return false;
    };
    // Keep a real name over a JID placeholder.
    if into.name.as_deref().is_none_or(|n| n == pn) {
        if let Some(name) = from.name.filter(|n| n != lid) {
            into.name = Some(name);
            if let Err(e) = db.upsert_conversation(&into) {
                tracing::debug!(error = %e, "could not keep the merged conversation name");
            }
        }
    }
    match db.merge_conversation(&from_id, &into_id) {
        Ok(merged) => {
            if merged {
                tracing::info!(connection_id, %pn, %lid, "merged duplicate WhatsApp conversations");
            }
            merged
        }
        Err(e) => {
            tracing::warn!(connection_id, error = %e, "could not merge duplicate WhatsApp conversations");
            false
        }
    }
}

/// One-off sweep over every PN <-> LID pair already recorded, merging the
/// duplicates created before pairs were tracked. Runs once per connection;
/// later pairs are merged as they are learnt ([`remember`]). Returns the
/// number of merges.
pub(super) fn merge_known_duplicates(db: &Database, connection_id: &str) -> usize {
    let namespace = alias_namespace(connection_id);
    if db
        .get_sync_state(&namespace, SWEEP_DONE_KEY)
        .ok()
        .flatten()
        .is_some()
    {
        return 0;
    }
    let pairs: Vec<(String, String)> = db
        .list_sync_states()
        .unwrap_or_default()
        .into_iter()
        .filter(|(ns, key, _)| *ns == namespace && key.ends_with("@lid"))
        .map(|(_, lid, pn)| (pn, lid))
        .collect();
    let merged = pairs
        .iter()
        .filter(|(pn, lid)| merge_pair(db, connection_id, pn, lid))
        .count();
    if let Err(e) = db.set_sync_state(&namespace, SWEEP_DONE_KEY, &merged.to_string()) {
        tracing::debug!(error = %e, "could not record the WhatsApp duplicate sweep");
    }
    merged
}

/// The other JID known for `jid`, if any.
pub(super) fn lookup(db: &Database, connection_id: &str, jid: &str) -> Option<String> {
    db.get_sync_state(&alias_namespace(connection_id), jid)
        .ok()
        .flatten()
}

pub(super) fn conversation_exists(db: &Database, connection_id: &str, jid: &str) -> bool {
    db.get_conversation(&format!("wa_{connection_id}_{jid}"))
        .ok()
        .flatten()
        .is_some()
}

/// The JID to file a 1:1 chat under: `chat_jid` unless only its alias (given
/// as `alt`, or remembered earlier) already has a conversation.
pub(super) fn canonical_chat_jid(
    db: &Database,
    connection_id: &str,
    chat_jid: &str,
    alt: Option<&str>,
) -> String {
    if !is_user_jid(chat_jid) {
        return chat_jid.to_string();
    }
    if let Some(alt) = alt {
        remember(db, connection_id, chat_jid, alt);
    }
    if conversation_exists(db, connection_id, chat_jid) {
        return chat_jid.to_string();
    }
    let alias = alt
        .map(str::to_string)
        .or_else(|| lookup(db, connection_id, chat_jid));
    match alias {
        Some(alias) if conversation_exists(db, connection_id, &alias) => alias,
        _ => chat_jid.to_string(),
    }
}
