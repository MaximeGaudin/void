//! Names of the people, user groups and channels messages mention, who is in
//! a conversation, and which messages mention the user.
//!
//! What a connector learnt is kept in `sync_state`, under the connection of
//! the messages: it goes with it, and a hook limited to some connections does
//! not see the others. Reading a message never asks the service.
//!
//! - `name/<kind>/<id>`: a [`KnownName`];
//! - `members/<conversation id>`: the [`Member`]s of a conversation whose
//!   service gives them with it.

use std::collections::{HashMap, HashSet};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use tracing::debug;

use super::filter::Filter;
use super::{messages, Database};
use crate::error::DbError;
use crate::mentions::{
    clean_name, mentions_of, resolve_body, Member, Mention, MentionKind, Mentioned,
};
use crate::models::{comparable, Identity, Message};

const NAME: &str = "name/";
const MEMBERS: &str = "members/";

/// Latest messages of a connection searched for the name of someone who wrote.
const SENDERS_SCAN: i64 = 20_000;

/// What the service said of an id. All `None` when it does not know it: it is
/// not asked again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownName {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `@backend` of a user group, a Telegram username; without the `@`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    /// The person's own id, for a row named after a username.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Whether the user is in the group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_me: Option<bool>,
}

fn name_key(kind: MentionKind, id: &str) -> String {
    format!("{NAME}{}/{id}", kind.as_str())
}

/// Whether a `sync_state` key holds a name or members: too many to show with
/// the state of a connection.
pub fn is_directory_key(key: &str) -> bool {
    key.starts_with(NAME) || key.starts_with(MEMBERS)
}

fn state(conn: &Connection, connection_id: &str, key: &str) -> Result<Option<String>, DbError> {
    Ok(conn
        .prepare_cached("SELECT value FROM sync_state WHERE connection_id = ?1 AND key = ?2")?
        .query_row(params![connection_id, key], |row| row.get(0))
        .optional()?)
}

fn known_name(
    conn: &Connection,
    connection_id: &str,
    kind: MentionKind,
    id: &str,
) -> Result<Option<KnownName>, DbError> {
    let json = state(conn, connection_id, &name_key(kind, id))?;
    Ok(json.and_then(|json| serde_json::from_str(&json).ok()))
}

fn identity(conn: &Connection, connection_id: &str) -> Result<Option<Identity>, DbError> {
    let json = state(conn, connection_id, super::IDENTITY_KEY)?;
    Ok(json.and_then(|json| serde_json::from_str(&json).ok()))
}

/// The other WhatsApp address (phone number or LID) known for `jid`.
fn whatsapp_alias(
    conn: &Connection,
    connection_id: &str,
    jid: &str,
) -> Result<Option<String>, DbError> {
    state(conn, &format!("{connection_id}/jid-alias"), jid)
}

/// Whether `id` or one of its other forms is the user. `None` when it cannot
/// be told.
fn is_me<'a>(me: Option<&Identity>, ids: impl IntoIterator<Item = &'a str>) -> Option<bool> {
    let me = me?;
    let said: Vec<bool> = ids.into_iter().filter_map(|id| me.is_sender(id)).collect();
    if said.contains(&true) {
        return Some(true);
    }
    (!said.is_empty()).then_some(false)
}

/// What is read once for all the messages of a connection.
#[derive(Default)]
struct Directory {
    connection_id: String,
    connector: String,
    me: Option<Identity>,
    /// The user's own Telegram username, `Some(None)` for none.
    own_handle: Option<Option<String>>,
    /// Names of the mentioned people found among the senders.
    senders: HashMap<String, String>,
}

/// A mention with what the store knows of its id.
struct Found {
    said: Mentioned,
    known: Option<KnownName>,
    alias: Option<String>,
}

impl Found {
    fn ids(&self) -> impl Iterator<Item = &str> {
        [
            Some(&self.said.id),
            self.said.alt.as_ref(),
            self.alias.as_ref(),
        ]
        .into_iter()
        .flatten()
        .map(String::as_str)
    }
}

impl Directory {
    fn open(conn: &Connection, connection_id: &str, connector: &str) -> Result<Self, DbError> {
        let me = identity(conn, connection_id)?;
        let mut own_handle = None;
        if connector == "telegram" {
            for id in me.iter().flat_map(|me| &me.ids) {
                if let Some(own) = known_name(conn, connection_id, MentionKind::User, id)? {
                    own_handle = Some(own.handle);
                }
            }
        }
        Ok(Self {
            connection_id: connection_id.to_string(),
            connector: connector.to_string(),
            me,
            own_handle,
            senders: HashMap::new(),
        })
    }

    fn look_up(&self, conn: &Connection, said: Mentioned) -> Result<Found, DbError> {
        let mut found = Found {
            known: known_name(conn, &self.connection_id, said.kind, &said.id)?,
            alias: None,
            said,
        };
        if self.connector == "whatsapp" && found.said.alt.is_none() {
            found.alias = whatsapp_alias(conn, &self.connection_id, &found.said.id)?;
        }
        Ok(found)
    }

    /// Find the names of `people` among the latest senders.
    fn read_senders(&mut self, conn: &Connection, people: &HashSet<String>) -> Result<(), DbError> {
        if people.is_empty() {
            return Ok(());
        }
        let ids = serde_json::to_string(people).map_err(|e| DbError::Other(e.to_string()))?;
        // MAX() makes the other columns those of the latest message.
        let mut stmt = conn.prepare_cached(
            "SELECT sender, sender_name, MAX(timestamp) FROM (
                 SELECT sender, sender_name, timestamp FROM messages
                 WHERE connection_id = ?1 AND connector = ?2
                 ORDER BY timestamp DESC LIMIT ?3)
             WHERE sender IN (SELECT value FROM json_each(?4))
               AND sender_name != '' AND sender_name != sender
             GROUP BY sender",
        )?;
        let rows = stmt.query_map(
            params![self.connection_id, self.connector, SENDERS_SCAN, ids],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        self.senders = rows.collect::<Result<_, _>>()?;
        Ok(())
    }

    /// The name of the conversation with this service id.
    fn conversation_name(&self, conn: &Connection, id: &str) -> Result<Option<String>, DbError> {
        let name: Option<Option<String>> = conn
            .prepare_cached(
                "SELECT name FROM conversations
                 WHERE connector = ?2 AND external_id = ?3 AND connection_id = ?1",
            )?
            .query_row(params![self.connection_id, self.connector, id], |row| {
                row.get(0)
            })
            .optional()?;
        // Without a name, connectors use the id.
        Ok(name.flatten().filter(|name| !shows_id(name, id)))
    }

    fn describe(&self, conn: &Connection, found: Found) -> Result<Mention, DbError> {
        let known = found.known.clone().unwrap_or_default();
        let kind = found.said.kind;
        let mut name = match kind {
            MentionKind::Everyone => Some(found.said.id.clone()),
            // `@backend` is how people know the group.
            MentionKind::Group => known.handle.clone().or(known.name.clone()),
            _ => known.name.clone(),
        };
        if name.is_none() && matches!(kind, MentionKind::User | MentionKind::Channel) {
            for id in found.ids() {
                name = match self.senders.get(id) {
                    Some(name) if !shows_id(name, id) => Some(name.clone()),
                    _ => self.conversation_name(conn, id)?,
                };
                if name.is_some() {
                    break;
                }
            }
        }
        let is_me = match kind {
            MentionKind::User => self.is_user_me(&found, &known),
            MentionKind::Group => known.is_me,
            MentionKind::Channel | MentionKind::Everyone => Some(false),
        };
        let own_name = || {
            self.me
                .as_ref()
                .filter(|_| is_me == Some(true))?
                .name
                .clone()
        };
        let name = name.or_else(own_name).or(found.said.label);
        Ok(Mention {
            raw: found.said.raw,
            kind,
            name: name.as_deref().and_then(clean_name),
            id: known.id.unwrap_or(found.said.id),
            is_me,
        })
    }

    fn is_user_me(&self, found: &Found, known: &KnownName) -> Option<bool> {
        if let Some(id) = &known.id {
            return is_me(self.me.as_ref(), [id.as_str()]);
        }
        if let Some(username) = found.said.id.strip_prefix('@') {
            let own = self.own_handle.as_ref()?.as_deref();
            return Some(own.is_some_and(|own| own.eq_ignore_ascii_case(username)));
        }
        is_me(self.me.as_ref(), found.ids())
    }
}

/// `33612345678@s.whatsapp.net` shown as `33612345678` or `+33612345678`.
fn shows_id(name: &str, id: &str) -> bool {
    let user = id.split_once('@').map_or(id, |(user, _)| user);
    let name = name.trim();
    name.is_empty() || name == id || (!user.is_empty() && name.trim_start_matches('+') == user)
}

/// Every message of the list and of their contexts.
fn for_each(messages: &mut [Message], act: &mut impl FnMut(&mut Message)) {
    for message in messages {
        act(message);
        if let Some(context) = &mut message.context {
            for_each(context, act);
        }
    }
}

type Said = HashMap<(String, String), HashMap<String, Vec<Mentioned>>>;

impl Database {
    /// Say who each message, and each message of its context, mentions. With
    /// `resolve`, the names take the place of the mentions in the bodies.
    pub fn fill_mentions(&self, messages: &mut [Message], resolve: bool) -> Result<(), DbError> {
        let mut said: Said = HashMap::new();
        for_each(messages, &mut |m| {
            m.mentions =
                mentions_of(&m.connector, m.body.as_deref(), m.metadata.as_ref()).map(|mentions| {
                    if !mentions.is_empty() {
                        said.entry((m.connection_id.clone(), m.connector.clone()))
                            .or_default()
                            .insert(m.id.clone(), mentions);
                    }
                    Vec::new()
                });
        });
        if said.is_empty() {
            return Ok(());
        }

        let mut described: HashMap<String, Vec<Mention>> = HashMap::new();
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        for ((connection_id, connector), by_message) in said {
            let mut directory = Directory::open(conn, &connection_id, &connector)?;
            let mut found: HashMap<String, Vec<Found>> = HashMap::new();
            let mut unnamed = HashSet::new();
            for (id, mentions) in by_message {
                let mentions = mentions
                    .into_iter()
                    .map(|said| directory.look_up(conn, said))
                    .collect::<Result<Vec<_>, _>>()?;
                for m in &mentions {
                    let named = m.known.as_ref().is_some_and(|k| k.name.is_some());
                    if m.said.kind == MentionKind::User && !named {
                        unnamed.extend(m.ids().map(str::to_string));
                    }
                }
                found.insert(id, mentions);
            }
            directory.read_senders(conn, &unnamed)?;
            for (id, mentions) in found {
                let mentions = mentions
                    .into_iter()
                    .map(|found| directory.describe(conn, found))
                    .collect::<Result<Vec<_>, _>>()?;
                described.insert(id, mentions);
            }
        }
        drop(guard);

        for_each(messages, &mut |m| {
            let Some(mentions) = described.get(&m.id) else {
                return;
            };
            if resolve {
                m.body = m.body.as_deref().map(|body| resolve_body(body, mentions));
            }
            m.mentions = Some(mentions.clone());
        });
        Ok(())
    }

    /// What the service said of an id; `None` when it was not asked.
    pub fn known_name(
        &self,
        connection_id: &str,
        kind: MentionKind,
        id: &str,
    ) -> Result<Option<KnownName>, DbError> {
        known_name(&*self.conn()?, connection_id, kind, id)
    }

    /// Remember what the service said of an id. Nothing is written when it is
    /// already so.
    pub fn remember_name(
        &self,
        connection_id: &str,
        kind: MentionKind,
        id: &str,
        name: &KnownName,
    ) -> Result<(), DbError> {
        self.remember(connection_id, &name_key(kind, id), name)
    }

    fn remember(
        &self,
        connection_id: &str,
        key: &str,
        value: &impl Serialize,
    ) -> Result<(), DbError> {
        let value = serde_json::to_string(value).map_err(|e| DbError::Other(e.to_string()))?;
        self.conn()?.execute(
            "INSERT INTO main.sync_state (connection_id, key, value) VALUES (?1, ?2, ?3)
             ON CONFLICT(connection_id, key) DO UPDATE SET value = excluded.value
             WHERE value != excluded.value",
            params![connection_id, key, value],
        )?;
        Ok(())
    }

    /// The ids of a kind whose name was asked, found or not.
    pub fn known_ids(
        &self,
        connection_id: &str,
        kind: MentionKind,
    ) -> Result<Vec<String>, DbError> {
        let prefix = name_key(kind, "");
        let conn = self.conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT substr(key, length(?2) + 1) FROM sync_state
             WHERE connection_id = ?1 AND substr(key, 1, length(?2)) = ?2",
        )?;
        let rows = stmt.query_map(params![connection_id, prefix], |row| row.get(0))?;
        rows.collect::<Result<_, _>>().map_err(Into::into)
    }

    /// Bodies of the latest messages of a connection that contain `text`,
    /// newest first.
    pub fn recent_bodies_with(
        &self,
        connection_id: &str,
        connector: &str,
        text: &str,
    ) -> Result<Vec<String>, DbError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT body FROM (
                 SELECT body FROM messages WHERE connection_id = ?1 AND connector = ?2
                 ORDER BY timestamp DESC LIMIT ?3)
             WHERE instr(body, ?4) > 0",
        )?;
        let rows = stmt.query_map(
            params![connection_id, connector, SENDERS_SCAN, text],
            |row| row.get(0),
        )?;
        rows.collect::<Result<_, _>>().map_err(Into::into)
    }

    /// Remember who is in a conversation, when its service says it with the
    /// conversation itself.
    pub fn remember_members(
        &self,
        connection_id: &str,
        conversation_id: &str,
        members: &[Member],
    ) -> Result<(), DbError> {
        self.remember(
            connection_id,
            &format!("{MEMBERS}{conversation_id}"),
            &members,
        )
    }

    /// Who is in a conversation, as last read; `None` when that was not kept.
    pub fn known_members(
        &self,
        connection_id: &str,
        conversation_id: &str,
    ) -> Result<Option<Vec<Member>>, DbError> {
        let json = state(
            &*self.conn()?,
            connection_id,
            &format!("{MEMBERS}{conversation_id}"),
        )?;
        Ok(json.and_then(|json| serde_json::from_str(&json).ok()))
    }

    /// Complete the members a connector listed: names void knows from their
    /// messages, `is_me` where it is not said, and names safe to show.
    pub fn complete_members(
        &self,
        connection_id: &str,
        connector: &str,
        members: &mut [Member],
    ) -> Result<(), DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        let mut directory = Directory::open(conn, connection_id, connector)?;
        let mut found = Vec::with_capacity(members.len());
        for member in members.iter() {
            found.push(directory.look_up(conn, Mentioned::user("", member.id.clone()))?);
        }
        let unnamed = found
            .iter()
            .zip(members.iter())
            .filter(|(_, m)| m.name.is_none())
            .flat_map(|(f, _)| f.ids().map(str::to_string))
            .collect();
        directory.read_senders(conn, &unnamed)?;
        for (member, found) in members.iter_mut().zip(found) {
            let known = directory.describe(conn, found)?;
            let clean = |text: &Option<String>| text.as_deref().and_then(clean_name);
            member.name = clean(&member.name).or(known.name);
            member.handle = clean(&member.handle);
            member.is_me = member.is_me.or(known.is_me);
        }
        Ok(())
    }

    /// [`recent_messages_paginated`](Self::recent_messages_paginated), for the
    /// messages that mention the user or a user group the user is in. Each is
    /// listed, even when its thread went on. A connection where the user's own
    /// ids are not known gives none. `unread`: only those known to be unread.
    #[allow(clippy::too_many_arguments)]
    pub fn messages_mentioning_me(
        &self,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        limit: i64,
        offset: i64,
        include_archived: bool,
        include_muted: bool,
        unread: bool,
    ) -> Result<(Vec<Message>, i64), DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        let mut f = messages::recent_filter(
            conn,
            connection_filter,
            connector_filter,
            include_archived,
            include_muted,
            false,
        )?;
        let mentions_me = mentions_me_condition(conn, &mut f)?;
        f.raw(&format!(" AND ({mentions_me})"));
        if unread {
            f.raw(" AND is_read = 0");
        }
        Ok((
            messages::select_page(conn, &f, "timestamp DESC", limit, offset)?,
            messages::count(conn, &f)?,
        ))
    }
}

/// SQL condition on `messages`: it mentions the user of its connection.
fn mentions_me_condition(conn: &Connection, f: &mut Filter) -> Result<String, DbError> {
    let rows: Vec<(String, String)> = conn
        .prepare("SELECT connection_id, value FROM sync_state WHERE key = ?1")?
        .query_map([super::IDENTITY_KEY], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut any = Vec::new();
    for (connection_id, json) in rows {
        let Ok(me) = serde_json::from_str::<Identity>(&json) else {
            continue;
        };
        let connector = serde_json::from_str::<serde_json::Value>(&json)
            .ok()
            .and_then(|v| v["connector"].as_str().map(str::to_string))
            .unwrap_or_default();
        let condition = match connector.as_str() {
            "slack" => {
                let mut forms: Vec<String> = me.ids.iter().map(|id| format!("<@{id}")).collect();
                forms.extend(
                    own_groups(conn, &connection_id)?
                        .iter()
                        .map(|id| format!("<!subteam^{id}")),
                );
                let each: Vec<String> = forms
                    .iter()
                    .flat_map(|form| [format!("{form}>"), format!("{form}|")])
                    .map(|form| format!("instr(messages.body, {}) > 0", f.param(form)))
                    .collect();
                each.join(" OR ")
            }
            "whatsapp" | "telegram" => {
                let directory = Directory::open(conn, &connection_id, &connector)?;
                let mut ids: Vec<String> = me.ids.iter().map(|id| comparable(id)).collect();
                if let Some(own) = directory.own_handle.flatten() {
                    ids.push(format!("@{}", own.to_lowercase()));
                }
                let ids = serde_json::to_string(&ids).map_err(|e| DbError::Other(e.to_string()))?;
                let ids = f.param(ids);
                format!(
                    "messages.metadata LIKE '%\"mentions\"%' AND EXISTS (
                         SELECT 1 FROM json_each(CASE WHEN json_valid(messages.metadata)
                             THEN messages.metadata ELSE '{{}}' END, '$.mentions') m
                         WHERE json_extract(m.value, '$.id') IN (SELECT value FROM json_each({ids}))
                            OR json_extract(m.value, '$.alt') IN (SELECT value FROM json_each({ids})))"
                )
            }
            _ => continue,
        };
        if condition.is_empty() {
            continue;
        }
        let connection = f.param(connection_id);
        any.push(format!(
            "(messages.connection_id = {connection} AND ({condition}))"
        ));
    }
    debug!(connections = any.len(), "mentions of the user");
    if any.is_empty() {
        return Ok("0".into());
    }
    Ok(any.join(" OR "))
}

/// The user groups of a Slack workspace the user is in.
fn own_groups(conn: &Connection, connection_id: &str) -> Result<Vec<String>, DbError> {
    let prefix = name_key(MentionKind::Group, "");
    let rows: Vec<(String, String)> = conn
        .prepare_cached(
            "SELECT substr(key, length(?2) + 1), value FROM sync_state
             WHERE connection_id = ?1 AND substr(key, 1, length(?2)) = ?2",
        )?
        .query_map(params![connection_id, prefix], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows
        .into_iter()
        .filter(|(_, json)| {
            serde_json::from_str::<KnownName>(json).is_ok_and(|k| k.is_me == Some(true))
        })
        .map(|(id, _)| id)
        .collect())
}
