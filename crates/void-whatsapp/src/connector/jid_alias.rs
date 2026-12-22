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
}

/// The other JID known for `jid`, if any.
pub(super) fn lookup(db: &Database, connection_id: &str, jid: &str) -> Option<String> {
    db.get_sync_state(&alias_namespace(connection_id), jid)
        .ok()
        .flatten()
}

fn conversation_exists(db: &Database, connection_id: &str, jid: &str) -> bool {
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
