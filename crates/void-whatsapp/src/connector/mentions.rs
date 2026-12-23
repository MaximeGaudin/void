//! People mentioned in messages, received and sent.
//!
//! WhatsApp lists the JIDs of the people to notify (`mentioned_jid`) beside
//! the text, which holds `@` and the user part of the JID. Either can be a
//! phone number or a LID.

use wa_rs::client::Client;
use wa_rs::types::message::AddressingMode;
use wa_rs::Jid;
use wa_rs_binary::jid::JidExt;
use wa_rs_proto::whatsapp::{ContextInfo, Message as WaMessage};

use void_core::db::Database;
use void_core::mentions::{
    contains_mention, place_mentions, set_mentions, Member, Mentioned, MAX_MENTIONS,
};
use void_core::models::MessageContent;

use super::changes::QUERY_TIMEOUT;
use super::extract::context_info;
use super::jid_alias;
use super::media::determine_media_type;
use super::self_chat::OwnIdentity;
use super::send::{normalize_recipient, parse_jid};

/// What WhatsApp writes in the text to notify the whole group.
const EVERYONE: &[&str] = &["@all", "@everyone"];
const PHONE_SERVER: &str = "s.whatsapp.net";

fn shown(jid: &str) -> String {
    format!("@{}", jid.split('@').next().unwrap_or(jid))
}

fn in_text(body: &str, jid: &str) -> Option<String> {
    Some(shown(jid)).filter(|raw| contains_mention(body, raw))
}

/// The mentions `msg` says, `body` being its text.
pub(super) fn said(msg: &WaMessage, body: &str) -> Vec<Mentioned> {
    let Some(context) = context_info(msg) else {
        return Vec::new();
    };
    let mut found: Vec<Mentioned> = Vec::new();
    if context.non_jid_mentions.is_some_and(|n| n > 0) {
        let raw = EVERYONE.iter().find(|raw| contains_mention(body, raw));
        found.push(Mentioned::everyone(
            raw.map(|raw| raw.to_string()),
            "everyone",
        ));
    }
    for jid in &context.mentioned_jid {
        let Ok(jid) = jid.parse::<Jid>() else {
            continue;
        };
        let id = jid.to_non_ad().to_string();
        if found.iter().any(|m| m.id == id) {
            continue;
        }
        found.push(Mentioned {
            raw: in_text(body, &id),
            id,
            ..Mentioned::default()
        });
    }
    found
}

/// Add the other address of each person, and look for it in the text.
pub(super) fn complete(db: &Database, connection_id: &str, body: &str, found: &mut Vec<Mentioned>) {
    let me = db.identity(connection_id).ok().flatten();
    // A message can notify a whole large group without showing it. Keep the
    // user, then what is in the text.
    if found.len() > MAX_MENTIONS {
        found.sort_by_key(|m| {
            let mine = me.as_ref().and_then(|me| me.is_sender(&m.id));
            (mine != Some(true), m.raw.is_none())
        });
        found.truncate(MAX_MENTIONS);
    }
    for mention in found.iter_mut().filter(|m| m.id.contains('@')) {
        mention.alt = jid_alias::lookup(db, connection_id, &mention.id);
        if mention.raw.is_none() {
            mention.raw = mention.alt.as_deref().and_then(|alt| in_text(body, alt));
        }
    }
}

pub(super) fn read(
    db: &Database,
    connection_id: &str,
    msg: &WaMessage,
    body: &str,
) -> Vec<Mentioned> {
    let mut found = said(msg, body);
    complete(db, connection_id, body, &mut found);
    found
}

/// Put the mentions of `msg` in the metadata of the message to store.
pub(super) fn store(
    db: &Database,
    connection_id: &str,
    msg: &WaMessage,
    body: Option<&str>,
    metadata: &mut Option<serde_json::Value>,
) {
    let found = read(db, connection_id, msg, body.unwrap_or_default());
    // Without a `@` there is nothing to say: no metadata is needed for that.
    if !found.is_empty() || body.is_some_and(|b| b.contains('@')) {
        set_mentions(metadata, &found);
    }
}

/// Someone to mention, given as a phone number or a JID.
fn person(id: &str) -> anyhow::Result<Jid> {
    let jid = normalize_recipient(id)?;
    if !matches!(jid.server.as_ref(), PHONE_SERVER | "lid") {
        anyhow::bail!("cannot mention '{id}' on WhatsApp: it is not a person");
    }
    Ok(jid)
}

/// Refuse an id that is not a person's.
pub fn check_mention(id: &str) -> anyhow::Result<()> {
    person(id).map(drop)
}

/// [`check_mentions`], with an error that says it will never be possible.
pub(super) fn check_all(content: &MessageContent, mentions: &[String]) -> anyhow::Result<()> {
    check_mentions(content, mentions)
        .map_err(|e| void_core::scheduled::RefusedError(e.to_string()).into())
}

/// Refuse what cannot carry a mention, before anything is uploaded.
pub fn check_mentions(content: &MessageContent, mentions: &[String]) -> anyhow::Result<()> {
    for id in mentions {
        person(id)?;
    }
    if let MessageContent::File { path, .. } = content {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        use wa_rs::download::MediaType;
        if !matches!(
            determine_media_type(name).0,
            MediaType::Image | MediaType::Video
        ) {
            anyhow::bail!(
                "a WhatsApp document or audio file has no caption to mention someone in: \
                 send the text as its own message"
            );
        }
    }
    Ok(())
}

/// `content` with the mentions in its text, and the JIDs to notify.
/// `people`: the id asked for and the address to use for it.
pub(super) fn render(
    mut content: MessageContent,
    people: &[(String, Jid)],
) -> (MessageContent, Vec<String>) {
    let forms: Vec<(String, String)> = people
        .iter()
        .map(|(id, jid)| (id.clone(), shown(&jid.to_string())))
        .collect();
    match &mut content {
        MessageContent::Text { body, .. } => *body = place_mentions(body, &forms).0,
        MessageContent::File { caption, .. } => {
            let text = caption.as_deref().unwrap_or_default();
            *caption = Some(place_mentions(text, &forms).0);
        }
    }
    let mut jids: Vec<String> = Vec::new();
    for (_, jid) in people {
        let jid = jid.to_string();
        if !jids.contains(&jid) {
            jids.push(jid);
        }
    }
    (content, jids)
}

pub(super) fn notifying(context: Option<ContextInfo>, jids: Vec<String>) -> Option<ContextInfo> {
    if jids.is_empty() {
        return context;
    }
    Some(ContextInfo {
        mentioned_jid: jids,
        ..context.unwrap_or_default()
    })
}

/// The address each mentioned person has in the chat `chat`: a group uses
/// either phone numbers or LIDs, and a phone only recognises itself in the
/// one it uses. The address as given when the other is not known.
pub(super) async fn addresses(
    client: &Client,
    db: Option<&Database>,
    connection_id: &str,
    chat: &Jid,
    mentions: &[String],
) -> anyhow::Result<Vec<(String, Jid)>> {
    let group = if chat.is_group() {
        let info = client.groups();
        match tokio::time::timeout(QUERY_TIMEOUT, info.query_info(chat)).await {
            Ok(Ok(info)) => Some(info),
            _ => {
                anyhow::bail!("WhatsApp did not say who is in the group; the message was not sent")
            }
        }
    } else {
        None
    };
    let wants_lid = match &group {
        Some(group) => group.addressing_mode == AddressingMode::Lid,
        None => chat.is_lid(),
    };
    let mut people = Vec::new();
    for id in mentions {
        let jid = person(id)?;
        let other = if jid.is_lid() == wants_lid {
            None
        } else {
            let in_group = group.as_ref().and_then(|group| {
                if wants_lid {
                    group.lid_jid_for_phone_user(&jid.user)
                } else {
                    group.phone_jid_for_lid_user(&jid.user)
                }
                .map(|j| j.to_non_ad())
            });
            let stored = || {
                let alias = jid_alias::lookup(db?, connection_id, &jid.to_string())?;
                parse_jid(&alias).ok()
            };
            match in_group.or_else(stored) {
                None if !wants_lid => client
                    .get_phone_number_from_lid(&jid.user)
                    .await
                    .map(|phone| Jid::new(&phone, PHONE_SERVER)),
                found => found,
            }
        };
        people.push((id.clone(), other.unwrap_or(jid)));
    }
    Ok(people)
}

fn member(jid: String, me: &OwnIdentity) -> Member {
    let known = me.phone_jid.is_some() || me.lid_jid.is_some();
    let mine = me.is_own_address(&jid);
    // A LID says nothing when only my phone number is known, and the reverse.
    let comparable = if jid.ends_with("@lid") {
        me.lid_jid.is_some()
    } else {
        me.phone_jid.is_some()
    };
    Member {
        is_me: (known && (mine || comparable)).then_some(mine),
        id: jid,
        ..Member::default()
    }
}

/// Who is in `chat`. A group is asked to WhatsApp.
pub(super) async fn members(
    client: &Client,
    db: Option<&Database>,
    connection_id: &str,
    me: &OwnIdentity,
    chat: &str,
) -> anyhow::Result<Vec<Member>> {
    let jid = normalize_recipient(chat)?;
    if !jid.is_group() {
        return members_of_direct_chat(me, connection_id, &jid);
    }
    let metadata = tokio::time::timeout(QUERY_TIMEOUT, client.groups().get_metadata(&jid))
        .await
        .map_err(|_| anyhow::anyhow!("WhatsApp did not say who is in the group in time"))??;
    let people = metadata
        .participants
        .into_iter()
        .map(|p| {
            (
                p.jid.to_non_ad().to_string(),
                p.phone_number.map(|j| j.to_non_ad().to_string()),
            )
        })
        .collect();
    Ok(group_members(db, connection_id, me, people))
}

fn members_of_direct_chat(
    me: &OwnIdentity,
    connection_id: &str,
    jid: &Jid,
) -> anyhow::Result<Vec<Member>> {
    if !matches!(jid.server.as_ref(), PHONE_SERVER | "lid") {
        anyhow::bail!("WhatsApp does not say who follows a channel or a broadcast list");
    }
    let mut members = vec![member(jid.to_string(), me)];
    if members[0].is_me != Some(true) && (me.lid_jid.is_some() || me.phone_jid.is_some()) {
        members.push(member(me.own_sender(connection_id), me));
    }
    Ok(members)
}

/// `people`: the address in the group, and the phone number when it is a LID.
fn group_members(
    db: Option<&Database>,
    connection_id: &str,
    me: &OwnIdentity,
    people: Vec<(String, Option<String>)>,
) -> Vec<Member> {
    people
        .into_iter()
        .map(|(id, phone)| {
            if let (Some(db), Some(phone)) = (db, &phone) {
                jid_alias::remember(db, connection_id, &id, phone);
            }
            let mut member = member(id, me);
            if phone.is_some_and(|phone| me.is_own_address(&phone)) {
                member.is_me = Some(true);
            }
            member
        })
        .collect()
}

#[cfg(test)]
#[path = "mentions_tests.rs"]
mod tests;
