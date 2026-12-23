//! What the interface shows, read from the store on a thread of its own: in
//! remote mode a read may first refresh the snapshot over SSH.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, Sender};

use void_core::db::Database;
use void_core::models::{ConversationKind, Message};

use super::text::{first_link, one_line, sanitize};

/// Messages read for the inbox, and shown of one conversation.
const INBOX_LIMIT: i64 = 500;
const THREAD_LIMIT: i64 = 200;
const SEARCH_LIMIT: i64 = 100;
/// Days of calendar shown.
const AGENDA_DAYS: i64 = 7;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Post {
    pub id: String,
    pub author: String,
    pub body: String,
    pub at: i64,
    pub mine: bool,
    pub link: Option<String>,
}

/// One row of the list: a conversation and its messages waiting in the inbox
/// (or matching the search).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub conversation_id: String,
    pub connector: String,
    pub connection_id: String,
    pub name: String,
    pub kind: ConversationKind,
    pub author: String,
    pub snippet: String,
    pub at: i64,
    /// Newest first.
    pub message_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub title: String,
    pub start: i64,
    pub end: i64,
    pub all_day: bool,
    pub link: Option<String>,
}

#[derive(Debug)]
pub enum Request {
    Inbox { muted: bool },
    Search(String),
    Thread(String),
}

#[derive(Debug)]
pub enum Reply {
    Inbox {
        items: Vec<Item>,
        agenda: Vec<Event>,
    },
    Search {
        query: String,
        items: Vec<Item>,
    },
    Thread {
        id: String,
        posts: Vec<Post>,
    },
    Failed(String),
}

/// Answer requests until the interface is gone. Only the last of several
/// identical kinds waiting is worth answering.
pub fn serve(requests: &Receiver<Request>, replies: &Sender<Reply>) {
    while let Ok(first) = requests.recv() {
        let mut waiting = vec![first];
        waiting.extend(requests.try_iter());
        for i in 0..waiting.len() {
            let kind = std::mem::discriminant(&waiting[i]);
            if waiting[i + 1..]
                .iter()
                .any(|later| std::mem::discriminant(later) == kind)
            {
                continue;
            }
            let reply = answer(&waiting[i]).unwrap_or_else(|e| Reply::Failed(format!("{e:#}")));
            if replies.send(reply).is_err() {
                return;
            }
        }
    }
}

fn answer(request: &Request) -> anyhow::Result<Reply> {
    let db = crate::context::current()?.open_database()?;
    Ok(match request {
        Request::Inbox { muted } => Reply::Inbox {
            items: inbox(&db, *muted)?,
            agenda: agenda(&db, chrono::Local::now())?,
        },
        Request::Search(query) => Reply::Search {
            items: search(&db, query)?,
            query: query.clone(),
        },
        Request::Thread(id) => Reply::Thread {
            posts: thread(&db, id)?,
            id: id.clone(),
        },
    })
}

pub fn inbox(db: &Database, muted: bool) -> anyhow::Result<Vec<Item>> {
    let (messages, _) =
        db.recent_messages_paginated(None, None, INBOX_LIMIT, 0, false, muted, true)?;
    group(db, messages)
}

pub fn search(db: &Database, query: &str) -> anyhow::Result<Vec<Item>> {
    let (messages, _) =
        db.search_messages_paginated(query, None, None, SEARCH_LIMIT, 0, true, false)?;
    group(db, messages)
}

/// One item per conversation, the most recent first.
fn group(db: &Database, mut messages: Vec<Message>) -> anyhow::Result<Vec<Item>> {
    messages.sort_by_key(|m| std::cmp::Reverse(m.timestamp));
    let mut items: Vec<Item> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for msg in messages {
        if let Some(&i) = index.get(&msg.conversation_id) {
            items[i].message_ids.push(msg.id);
            continue;
        }
        let conv = db.get_conversation(&msg.conversation_id)?;
        let post = post(&msg);
        let name = conv
            .as_ref()
            .and_then(|c| c.name.as_deref())
            .map(one_line)
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| post.author.clone());
        index.insert(msg.conversation_id.clone(), items.len());
        items.push(Item {
            name,
            kind: conv.map_or(ConversationKind::Dm, |c| c.kind),
            author: post.author,
            snippet: one_line(&post.body),
            at: msg.timestamp,
            conversation_id: msg.conversation_id,
            connector: msg.connector,
            connection_id: msg.connection_id,
            message_ids: vec![msg.id],
        });
    }
    Ok(items)
}

pub fn thread(db: &Database, conversation_id: &str) -> anyhow::Result<Vec<Post>> {
    let (mut messages, _) =
        db.list_messages_paginated(conversation_id, THREAD_LIMIT, 0, None, None, false)?;
    messages.sort_by_key(|m| m.timestamp);
    Ok(messages.iter().map(post).collect())
}

fn post(msg: &Message) -> Post {
    let meta = |key: &str| msg.metadata.as_ref().and_then(|m| m.get(key));
    let body = msg
        .body
        .as_deref()
        .map(sanitize)
        .filter(|b| !b.trim().is_empty())
        .unwrap_or_else(|| match &msg.media_type {
            Some(kind) => format!("[{}]", one_line(kind)),
            None => "[no text]".to_string(),
        });
    let link = ["html_url", "hn_url", "permalink", "url"]
        .iter()
        .find_map(|key| meta(key)?.as_str())
        .filter(|u| u.starts_with("https://"))
        .or_else(|| first_link(&body))
        .map(str::to_string);
    Post {
        id: msg.id.clone(),
        author: one_line(msg.sender_name.as_deref().unwrap_or(&msg.sender)),
        at: msg.timestamp,
        mine: meta("is_from_me").and_then(|v| v.as_bool()) == Some(true),
        body,
        link,
    }
}

pub fn agenda<Tz: chrono::TimeZone>(
    db: &Database,
    now: chrono::DateTime<Tz>,
) -> anyhow::Result<Vec<Event>> {
    let day = now
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .and_then(|midnight| now.timezone().from_local_datetime(&midnight).earliest())
        .map_or_else(|| now.timestamp(), |t| t.timestamp());
    let events = db.list_events(Some(day), Some(day + AGENDA_DAYS * 86_400), None, None, 200)?;
    Ok(events
        .into_iter()
        .filter(|e| e.status.as_deref() != Some("cancelled"))
        .map(|e| Event {
            title: one_line(&e.title),
            start: e.start_at,
            end: e.end_at,
            all_day: e.all_day,
            link: e.meet_link.filter(|l| l.starts_with("https://")),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use void_core::models::Conversation;

    use super::*;

    fn store() -> Database {
        let db = Database::open_in_memory().unwrap();
        for (id, connector, name) in [("a", "slack", "general"), ("b", "gmail", "Invoice")] {
            db.upsert_conversation(&Conversation {
                id: id.into(),
                connection_id: "acc".into(),
                connector: connector.into(),
                external_id: id.into(),
                name: Some(name.into()),
                kind: ConversationKind::Channel,
                last_message_at: None,
                unread_count: 0,
                is_muted: false,
                metadata: None,
            })
            .unwrap();
        }
        for (id, conv, connector, at, archived) in [
            ("m1", "a", "slack", 10, false),
            ("m2", "b", "gmail", 20, false),
            ("m3", "a", "slack", 30, false),
            ("m4", "a", "slack", 5, true),
        ] {
            db.upsert_message(&Message {
                sender: "u".into(),
                sender_name: Some("Alice\x1b[31m".into()),
                body: Some(format!("body {id}\nsecond line")),
                timestamp: at,
                is_archived: archived,
                ..Message::new(connector, "acc", conv, id, id)
            })
            .unwrap();
        }
        db
    }

    #[test]
    fn the_inbox_has_one_row_per_conversation() {
        let items = inbox(&store(), false).unwrap();
        let rows: Vec<_> = items
            .iter()
            .map(|i| (i.name.as_str(), i.message_ids.join(",")))
            .collect();
        assert_eq!(
            rows,
            [("general", "m3,m1".into()), ("Invoice", "m2".into())]
        );
        assert_eq!(items[0].snippet, "body m3 second line");
        assert_eq!(items[0].author, "Alice[31m");
    }

    #[test]
    fn a_thread_is_read_oldest_first_with_archived_messages() {
        let posts = thread(&store(), "a").unwrap();
        let ids: Vec<_> = posts.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["m4", "m1", "m3"]);
    }

    #[test]
    fn search_finds_archived_messages() {
        let items = search(&store(), "m4").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].message_ids, ["m4"]);
    }
}
