//! Read-path service functions returning CLI-identical JSON envelopes.

use chrono::{Datelike, Local};
use serde_json::{json, Value};
use void_core::db::{Attached, Database, PageAt, SearchFilter, SearchSort};
use void_core::models::{ConversationKind, Message, Snooze};

use crate::commands::messages::Order;
use crate::commands::pagination::{build_meta, parse_page};
use crate::commands::resolve::{resolve_message, resolve_messages_target, MessagesTarget};
use crate::commands::time_args;
use crate::output::{json_wrap, json_wrap_paginated, resolve_connector_filter, PaginationMeta};
use crate::service::guard::not_found;
use crate::service::threads;
use crate::service::writes::batch_envelope;

pub struct InboxQuery<'a> {
    pub connection: Option<&'a str>,
    pub connector: Option<&'a str>,
    pub size: i64,
    pub page: i64,
    pub all: bool,
    pub include_muted: bool,
    pub unread: bool,
    pub mentions_me: bool,
    pub resolve_mentions: bool,
}

pub struct ConversationsQuery<'a> {
    pub connection: Option<&'a str>,
    pub connector: Option<&'a str>,
    pub size: i64,
    pub page: i64,
    pub include_muted: bool,
    pub unread: bool,
}

pub struct SearchQuery<'a> {
    pub query: Option<&'a str>,
    pub prefix: bool,
    pub connection: Option<&'a str>,
    pub connector: Option<&'a str>,
    pub from: Option<&'a str>,
    pub from_me: bool,
    pub to: Option<&'a str>,
    pub conversation: Option<&'a str>,
    pub since: Option<&'a str>,
    pub until: Option<&'a str>,
    pub has: Vec<Attached>,
    pub file_name: Option<&'a str>,
    pub archived: bool,
    pub inbox: bool,
    pub kind: Option<ConversationKind>,
    pub sort: Option<SearchSort>,
    pub size: i64,
    pub page: i64,
    pub include_muted: bool,
    pub resolve_mentions: bool,
}

pub struct ContactsQuery<'a> {
    pub search: Option<&'a str>,
    pub connection: Option<&'a str>,
    pub connector: Option<&'a str>,
    pub size: i64,
    pub page: i64,
}

pub struct ChannelsQuery<'a> {
    pub search: Option<&'a str>,
    pub connection: Option<&'a str>,
    pub connector: Option<&'a str>,
    pub size: i64,
    pub page: i64,
    pub include_muted: bool,
}

#[derive(Default)]
pub struct MessagesQuery<'a> {
    pub target: Option<&'a str>,
    pub since: Option<&'a str>,
    pub until: Option<&'a str>,
    pub size: i64,
    pub page: i64,
    pub order: Order,
    /// Message ids, at most one of the four.
    pub before: Option<&'a str>,
    pub after: Option<&'a str>,
    pub around: Option<&'a str>,
    pub thread: Option<&'a str>,
    pub resolve_mentions: bool,
}

impl MessagesQuery<'_> {
    fn cursor(&self) -> Option<&str> {
        self.before.or(self.after).or(self.around)
    }
}

pub struct SlackSavedQuery<'a> {
    pub connection: Option<&'a str>,
    pub size: i64,
    pub page: i64,
    pub resolve_mentions: bool,
}

pub struct SlackEmojiQuery<'a> {
    pub connection: Option<&'a str>,
    pub search: Option<&'a str>,
}

pub struct CalendarQuery<'a> {
    pub day: Option<&'a str>,
    pub from: Option<&'a str>,
    pub to: Option<&'a str>,
    /// This week, Monday to Sunday (instead of `day` / `from` / `to`).
    pub week: bool,
    pub connection: Option<&'a str>,
    pub connector: Option<&'a str>,
    pub size: i64,
    pub page: i64,
}

pub fn inbox(db: &Database, query: &InboxQuery<'_>, enrich_context: bool) -> anyhow::Result<Value> {
    let connector = resolve_connector_filter(query.connector)?;
    let offset = parse_page(query.size, query.page)?;

    let include_muted = query.include_muted || query.all;
    let (mut messages, total_elements) = if query.mentions_me {
        db.messages_mentioning_me(
            query.connection,
            connector.as_deref(),
            query.size,
            offset,
            query.all,
            include_muted,
            query.unread,
        )?
    } else {
        db.inbox_page(
            query.connection,
            connector.as_deref(),
            query.size,
            offset,
            query.all,
            include_muted,
            enrich_context,
            query.unread,
        )?
    };
    messages.reverse();
    if enrich_context {
        db.enrich_with_context(&mut messages)?;
    }
    db.fill_mentions(&mut messages, query.resolve_mentions)?;
    let rows = with_snooze_fields(db, &messages)?;
    let meta = build_meta(query.page, query.size, total_elements);
    Ok(json_wrap_paginated(&rows, meta))
}

/// Inbox rows with `snoozed_until` (null unless the item is snoozed) and
/// `resurfaced_at` (set when the item came back from a snooze).
fn with_snooze_fields(db: &Database, messages: &[Message]) -> anyhow::Result<Vec<Value>> {
    let snoozes = db.snoozes_for_messages(messages)?;
    let ts = |t: Option<i64>| -> Value {
        t.and_then(|t| chrono::DateTime::<chrono::Utc>::from_timestamp(t, 0))
            .map(|dt| Value::String(dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)))
            .unwrap_or(Value::Null)
    };
    messages
        .iter()
        .map(|msg| {
            let mut row = serde_json::to_value(msg)?;
            let snooze = snoozes.get(&Snooze::group_key_for(&msg.id, msg.context_id.as_deref()));
            let snoozed_until = snooze.filter(|s| s.is_active()).map(|s| s.snoozed_until);
            let resurfaced_at = snooze.and_then(|s| s.resurfaced_at);
            if let Some(obj) = row.as_object_mut() {
                obj.insert("snoozed_until".into(), ts(snoozed_until));
                obj.insert("resurfaced_at".into(), ts(resurfaced_at));
            }
            Ok(row)
        })
        .collect()
}

pub fn conversations(db: &Database, query: &ConversationsQuery<'_>) -> anyhow::Result<Value> {
    let connector = resolve_connector_filter(query.connector)?;
    let offset = parse_page(query.size, query.page)?;

    let (conversations, total_elements) = db.list_conversations_paginated(
        query.connection,
        connector.as_deref(),
        query.size,
        offset,
        query.include_muted,
        query.unread,
    )?;
    let meta = build_meta(query.page, query.size, total_elements);
    Ok(json_wrap_paginated(&conversations, meta))
}

pub fn messages(
    db: &Database,
    query: &MessagesQuery<'_>,
    enrich_context: bool,
) -> anyhow::Result<Value> {
    let Some(target) = query.target else {
        return message_page(db, query, None);
    };
    let paged = query.cursor().is_some() || query.order == Order::Desc;
    match resolve_messages_target(db, target)? {
        MessagesTarget::Link { .. } if paged => anyhow::bail!(
            "a Slack link is one message: give it to --before, --after or --around, without a \
             conversation"
        ),
        MessagesTarget::Connector { connector } if paged => anyhow::bail!(
            "--order desc, --before, --after and --around need a conversation, not all of \
             {connector} (which already starts with the newest messages)"
        ),
        MessagesTarget::Link {
            message_id,
            conversation_id: _,
        } => {
            let msg = db
                .get_message_exact(&message_id)?
                .ok_or_else(|| anyhow::anyhow!("Message vanished after lookup: {message_id}"))?;
            let mut messages = vec![msg];
            if enrich_context {
                db.enrich_with_context(&mut messages)?;
            }
            db.fill_mentions(&mut messages, query.resolve_mentions)?;
            Ok(json_wrap(threads::with_reply_fields(db, &messages)?))
        }
        MessagesTarget::UnresolvedSlackLink {
            channel_id,
            message_ts,
            workspace,
        } => anyhow::bail!(
            "Slack message not found locally for link (workspace: {workspace}, channel: {channel_id}, ts: {message_ts}). \
            The channel may not be synced yet, or the specific message hasn't been fetched — try `void sync` first."
        ),
        MessagesTarget::ConversationId(conv_id) => {
            let Some(conversation) = db.get_conversation(&conv_id)? else {
                anyhow::bail!("Conversation not found: {conv_id}");
            };
            if paged {
                return message_page(db, query, Some(conversation.id));
            }
            let (since, until) = message_times(query)?;
            let offset = parse_page(query.size, query.page)?;

            let (mut messages, total_elements) = db.list_messages_paginated(
                &conv_id,
                query.size,
                offset,
                since,
                until,
                enrich_context,
            )?;
            if enrich_context {
                db.enrich_with_context(&mut messages)?;
            }
            let meta = build_meta(query.page, query.size, total_elements);
            let pagination = both_directions(meta, Order::Asc)?;
            db.fill_mentions(&mut messages, query.resolve_mentions)?;
            let rows = threads::with_reply_fields(db, &messages)?;
            Ok(json!({ "data": rows, "pagination": pagination, "error": null }))
        }
        MessagesTarget::Connector { connector } => {
            let offset = parse_page(query.size, query.page)?;
            let (mut messages, total_elements) = db.recent_messages_paginated(
                None,
                Some(&connector),
                query.size,
                offset,
                true,
                true,
                enrich_context,
            )?;
            messages.reverse();
            if enrich_context {
                db.enrich_with_context(&mut messages)?;
            }
            let meta = build_meta(query.page, query.size, total_elements);
            // Its first page holds the newest messages.
            let pagination = both_directions(meta, Order::Desc)?;
            db.fill_mentions(&mut messages, query.resolve_mentions)?;
            let rows = threads::with_reply_fields(db, &messages)?;
            Ok(json!({ "data": rows, "pagination": pagination, "error": null }))
        }
    }
}

/// Refuse parameters that do not go together. The command line is already
/// checked by its parser, an MCP client is not.
pub fn check_messages_query(query: &MessagesQuery<'_>) -> anyhow::Result<()> {
    let ids = [query.before, query.after, query.around, query.thread];
    let given = ids.iter().flatten().count();
    let times = query.since.is_some() || query.until.is_some();
    if given > 1 {
        anyhow::bail!("give only one of before, after, around and thread");
    }
    if given == 0 && query.target.is_none() {
        anyhow::bail!("give a conversation (target), or one of before, after, around and thread");
    }
    if given == 1 && query.page != 1 {
        anyhow::bail!("page does not go with before, after, around or thread");
    }
    if times && (query.around.is_some() || query.thread.is_some()) {
        anyhow::bail!("since and until do not go with around or thread");
    }
    if query.thread.is_some() && query.target.is_some() {
        anyhow::bail!("thread needs no conversation: leave target out");
    }
    Ok(())
}

/// `--since` / `--until` in unix seconds, both included.
fn message_times(query: &MessagesQuery<'_>) -> anyhow::Result<(Option<i64>, Option<i64>)> {
    let since = query
        .since
        .map(|s| time_args::range_start(s, "--since"))
        .transpose()?;
    // A day is inclusive; the store compares `timestamp <= until`.
    let until = query
        .until
        .map(|s| time_args::range_end(s, "--until").map(|end| end - 1))
        .transpose()?;
    Ok((since, until))
}

/// `pagination` with what is left in each direction, in time: `has_more_before`
/// (older messages) and `has_more_after` (newer ones).
fn both_directions(meta: PaginationMeta, pages: Order) -> anyhow::Result<Value> {
    let ahead = meta.has_more;
    let behind = meta.current_page > 1 && meta.total_elements > 0;
    let (before, after) = match pages {
        Order::Asc => (behind, ahead),
        Order::Desc => (ahead, behind),
    };
    let mut pagination = serde_json::to_value(meta)?;
    pagination["has_more_before"] = json!(before);
    pagination["has_more_after"] = json!(after);
    Ok(pagination)
}

/// A page from the newest messages of a conversation, or from a message. Each
/// message is a row of its own: with the related ones grouped in the row of the
/// newest, as the default listing does, a reply that arrives would move its
/// group out of the pages still to read.
fn message_page(
    db: &Database,
    query: &MessagesQuery<'_>,
    conversation: Option<String>,
) -> anyhow::Result<Value> {
    let skip = parse_page(query.size, query.page)?;
    let (since, until) = message_times(query)?;
    let cursor = query
        .cursor()
        .map(|id| cursor_message(db, id))
        .transpose()?;
    let conversation = conversation
        .or_else(|| cursor.as_ref().map(|m| m.conversation_id.clone()))
        .ok_or_else(|| anyhow::anyhow!("give a conversation"))?;
    let at = match &cursor {
        Some(m) if query.before.is_some() => PageAt::Before(&m.id),
        Some(m) if query.after.is_some() => PageAt::After(&m.id),
        Some(m) => PageAt::Around(&m.id),
        None => PageAt::Newest { skip },
    };
    let mut page = db.page_messages(&conversation, at, query.size, since, until)?;
    if query.order == Order::Desc {
        page.messages.reverse();
    }
    let mut pagination =
        both_directions(build_meta(query.page, query.size, page.total), Order::Desc)?;
    if cursor.is_some() {
        // The page has no number.
        pagination["current_page"] = Value::Null;
        pagination["total_pages"] = Value::Null;
    }
    pagination["has_more_before"] = json!(page.has_older);
    pagination["has_more_after"] = json!(page.has_newer);
    pagination["has_more"] = json!(match at {
        PageAt::Newest { .. } | PageAt::Before(_) => page.has_older,
        PageAt::After(_) => page.has_newer,
        PageAt::Around(_) => page.has_older || page.has_newer,
    });
    db.fill_mentions(&mut page.messages, query.resolve_mentions)?;
    let rows = threads::with_reply_fields(db, &page.messages)?;
    Ok(json!({ "data": rows, "pagination": pagination, "error": null }))
}

/// The message a page starts from.
fn cursor_message(db: &Database, id: &str) -> anyhow::Result<Message> {
    resolve_message(db, id).map_err(|e| {
        anyhow::anyhow!(
            "{e}. A message deleted by its service or past the retention is not a cursor any \
             more: start again with --order desc, or from another message"
        )
    })
}

/// The messages with these ids, in the order given: inbox rows plus
/// `conversation_name`, whatever their state (archived, snoozed, muted). An id
/// that cannot be resolved gets a `{message_id, error}` row in its place.
pub fn messages_by_id(
    db: &Database,
    ids: &[String],
    enrich_context: bool,
    resolve_mentions: bool,
) -> anyhow::Result<Value> {
    let mut found = Vec::new();
    let mut failed = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        match resolve_message(db, id) {
            Ok(msg) => found.push(msg),
            Err(e) => failed.push((i, json!({ "message_id": id, "error": e.to_string() }))),
        }
    }
    if enrich_context {
        db.enrich_with_context(&mut found)?;
    }
    let mut rows = message_rows(db, &mut found, resolve_mentions)?;
    // Ascending positions: each insert puts the row back at its argument's.
    for (i, row) in failed {
        rows.insert(i, row);
    }
    Ok(batch_envelope(rows))
}

/// Messages as `void message` shows them.
pub fn message_rows(
    db: &Database,
    messages: &mut [Message],
    resolve_mentions: bool,
) -> anyhow::Result<Vec<Value>> {
    db.fill_mentions(messages, resolve_mentions)?;
    let mut rows = with_snooze_fields(db, messages)?;
    for (row, msg) in rows.iter_mut().zip(messages.iter()) {
        let conv = db.get_conversation(&msg.conversation_id)?;
        row["conversation_name"] = json!(conv.and_then(|c| c.name));
    }
    threads::add_reply_fields(db, messages, &mut rows)?;
    Ok(rows)
}

impl SearchQuery<'_> {
    /// Whether something narrows the search besides the text.
    fn has_filter(&self) -> bool {
        self.connection.is_some()
            || self.connector.is_some()
            || self.from.is_some()
            || self.from_me
            || self.to.is_some()
            || self.conversation.is_some()
            || self.since.is_some()
            || self.until.is_some()
            || !self.has.is_empty()
            || self.file_name.is_some()
            || self.archived
            || self.inbox
            || self.kind.is_some()
    }
}

pub fn search(
    db: &Database,
    query: &SearchQuery<'_>,
    enrich_context: bool,
) -> anyhow::Result<Value> {
    let connector = resolve_connector_filter(query.connector)?;
    let offset = parse_page(query.size, query.page)?;
    if query.archived && query.inbox {
        anyhow::bail!("--archived and --inbox cannot be used together");
    }
    for (flag, value) in [
        ("--from", query.from),
        ("--to", query.to),
        ("--file-name", query.file_name),
    ] {
        if value.is_some_and(|v| v.trim().is_empty()) {
            anyhow::bail!("{flag} is empty");
        }
    }
    let text = query.query.unwrap_or_default();
    if !query.has_filter() {
        match query.query {
            None => anyhow::bail!(
                "nothing to search for: give a query, or a filter such as --from or --since"
            ),
            // An empty query finds nothing, it does not list everything.
            Some(q) if q.trim().is_empty() => {
                let meta = build_meta(query.page, query.size, 0);
                let mut value = json_wrap_paginated(Vec::<Value>::new(), meta);
                value["corrections"] = json!([]);
                value["partial"] = json!(false);
                value["events"] = json!({ "data": [], "total_elements": 0 });
                return Ok(value);
            }
            Some(_) => {}
        }
    }
    if let Some(id) = query.conversation {
        if db.get_conversation(id)?.is_none() {
            return Err(not_found(format!("Conversation not found: {id}")));
        }
    }
    let filter = SearchFilter {
        query: text,
        prefix: query.prefix,
        connection: query.connection,
        connector: connector.as_deref(),
        from: query.from,
        from_me: query.from_me,
        to: query.to,
        conversation_id: query.conversation,
        since: query
            .since
            .map(|s| time_args::range_start(s, "--since"))
            .transpose()?,
        // A day is inclusive; the store compares `timestamp <= until`.
        until: query
            .until
            .map(|s| time_args::range_end(s, "--until").map(|end| end - 1))
            .transpose()?,
        has: query.has.clone(),
        file_name: query.file_name,
        archived: (query.archived || query.inbox).then_some(query.archived),
        kind: query.kind,
        // A conversation asked for by its ID is searched even when muted.
        include_muted: query.include_muted || query.conversation.is_some(),
        sort: query.sort,
        dedup_context: false,
    };

    let results = db.search(&filter, query.size, offset)?;
    let mut messages = Vec::with_capacity(results.hits.len());
    let mut found = Vec::with_capacity(results.hits.len());
    for hit in results.hits {
        messages.push(hit.message);
        found.push((hit.matched, hit.snippet));
    }
    if enrich_context {
        db.enrich_with_context(&mut messages)?;
    }
    db.fill_mentions(&mut messages, query.resolve_mentions)?;
    let rows = messages
        .iter()
        .zip(found)
        .map(|(message, (matched, snippet))| {
            let mut row = serde_json::to_value(message)?;
            row["matched"] = json!(matched);
            row["snippet"] = json!(snippet);
            Ok(row)
        })
        .collect::<anyhow::Result<Vec<Value>>>()?;
    let meta = build_meta(query.page, query.size, results.total);
    let mut value = json_wrap_paginated(&rows, meta);
    value["corrections"] = json!(results.corrections);
    value["partial"] = json!(results.partial);
    // Apart from the messages: an event has other fields.
    value["events"] = json!({
        "data": results.events,
        "total_elements": results.total_events,
    });
    Ok(value)
}

/// Who the user is on each connection of the store. `ids` is `null` until the
/// connector knows them, and empty when the connection has no account.
pub fn me(db: &Database) -> anyhow::Result<Value> {
    let connections: Vec<Value> = db
        .list_identities()?
        .into_iter()
        .map(|c| {
            let (ids, name, avatar_url) = match c.identity {
                Some(me) => (Some(me.ids), me.name, me.avatar_url),
                None => (None, None, None),
            };
            serde_json::json!({
                "connection_id": c.connection_id,
                "connector": c.connector,
                "ids": ids,
                "name": name,
                "avatar_url": avatar_url,
            })
        })
        .collect();
    Ok(json_wrap(connections))
}

pub fn contacts(db: &Database, query: &ContactsQuery<'_>) -> anyhow::Result<Value> {
    let connector = resolve_connector_filter(query.connector)?;
    let offset = parse_page(query.size, query.page)?;

    let (contacts, total_elements) = db.list_contacts_paginated(
        query.connection,
        connector.as_deref(),
        query.search,
        query.size,
        offset,
    )?;
    let meta = build_meta(query.page, query.size, total_elements);
    Ok(json_wrap_paginated(&contacts, meta))
}

pub fn channels(db: &Database, query: &ChannelsQuery<'_>) -> anyhow::Result<Value> {
    let connector = resolve_connector_filter(query.connector)?;
    let offset = parse_page(query.size, query.page)?;

    let (channels, total_elements) = db.list_channels_paginated(
        query.connection,
        connector.as_deref(),
        query.search,
        query.size,
        offset,
        query.include_muted,
    )?;
    let meta = build_meta(query.page, query.size, total_elements);
    Ok(json_wrap_paginated(&channels, meta))
}

pub fn slack_saved(db: &Database, query: &SlackSavedQuery<'_>) -> anyhow::Result<Value> {
    let offset = parse_page(query.size, query.page)?;

    let (mut messages, total_elements) =
        db.list_saved_messages(query.connection, Some("slack"), query.size, offset)?;
    messages.reverse();
    db.fill_mentions(&mut messages, query.resolve_mentions)?;
    let meta = build_meta(query.page, query.size, total_elements);
    Ok(json_wrap_paginated(&messages, meta))
}

/// Whether `--search` keeps an emoji.
fn emoji_matches(search: Option<&str>, name: &str, alias_for: Option<&str>) -> bool {
    let Some(search) = search else { return true };
    let wanted = search.trim().trim_matches(':').to_lowercase();
    [Some(name), alias_for]
        .into_iter()
        .flatten()
        .any(|n| n.to_lowercase().contains(&wanted))
}

/// The custom emoji in the store, and what to tell about connections whose
/// list cannot be read. An error when there is no list at all.
pub fn slack_emoji(
    db: &Database,
    query: &SlackEmojiQuery<'_>,
) -> anyhow::Result<(Value, Vec<String>)> {
    use void_slack::connector::{custom_emoji, resolve_emoji, EMOJI_STATUS_KEY};

    let notes: Vec<String> = db
        .sync_states_of_key(EMOJI_STATUS_KEY, query.connection)?
        .iter()
        .filter_map(|(id, _)| super::health::emoji_warning(db, id))
        .collect();
    let lists = custom_emoji(db, query.connection)?;
    if lists.is_empty() {
        if notes.is_empty() {
            anyhow::bail!(
                "no custom emoji in the store for {}: `void sync` reads them from Slack",
                query.connection.unwrap_or("any connection")
            );
        }
        anyhow::bail!("{}", notes.join("\n"));
    }
    let mut rows = Vec::new();
    for (connection_id, list) in &lists {
        for (name, value) in list {
            let emoji = resolve_emoji(list, value);
            if emoji_matches(query.search, name, emoji.alias_for.as_deref()) {
                rows.push(json!({
                    "connection_id": connection_id,
                    "name": name,
                    "url": emoji.url,
                    "character": emoji.character,
                    "alias_for": emoji.alias_for,
                }));
            }
        }
    }
    Ok((json_wrap(rows), notes))
}

/// The standard emoji, under every name Slack gives them.
pub fn standard_emoji(search: Option<&str>) -> Value {
    let rows: Vec<Value> = void_core::emoji::standard()
        .filter(|(_, name, alias_for)| emoji_matches(search, name, *alias_for))
        .map(|(character, name, alias_for)| {
            json!({
                "connection_id": null,
                "name": name,
                "url": null,
                "character": character,
                "alias_for": alias_for,
            })
        })
        .collect();
    json_wrap(rows)
}

/// `[start, end)` of the events `query` asks for, as Unix timestamps.
pub fn calendar_window(query: &CalendarQuery<'_>) -> anyhow::Result<(i64, i64)> {
    // `week`: Monday to Sunday of the current week, as whole days.
    let week = query.week.then(|| week_days(Local::now().date_naive()));
    let (day, from, to) = match &week {
        Some((monday, sunday)) => (None, Some(monday.as_str()), Some(sunday.as_str())),
        None => (query.day, query.from, query.to),
    };
    time_args::calendar_window_at(day, from, to, &Local::now())
}

pub fn calendar_list(db: &Database, query: &CalendarQuery<'_>) -> anyhow::Result<Value> {
    let connector = resolve_connector_filter(query.connector)?;
    let offset = parse_page(query.size, query.page)?;
    let (start, end) = calendar_window(query)?;
    // Both the window and the store's comparison are half-open
    // (`start_at < to`): pass the exclusive end as is.
    let (events, total) = db.list_events_paginated(
        Some(start),
        Some(end),
        query.connection,
        connector.as_deref(),
        query.size,
        offset,
    )?;
    // CLI-12: a window with more events than the page says so
    // (`pagination.has_more`) instead of being cut silently.
    let meta = build_meta(query.page, query.size, total);
    Ok(json_wrap_paginated(&events, meta))
}

/// Calendar connections a `--refresh` asks Google about: the one(s)
/// matching `filter` (exact id, else substring), or all of them.
fn calendar_connections<'c>(
    cfg: &'c void_core::config::VoidConfig,
    filter: Option<&str>,
) -> Vec<&'c void_core::config::ConnectionConfig> {
    let calendars = cfg
        .connections
        .iter()
        .filter(|c| c.connector_type.as_str() == void_calendar::CONNECTOR_ID);
    match filter {
        None => calendars.collect(),
        Some(f) => {
            let all: Vec<_> = calendars.collect();
            let exact: Vec<_> = all.iter().copied().filter(|c| c.id == f).collect();
            if exact.is_empty() {
                all.into_iter().filter(|c| c.id.contains(f)).collect()
            } else {
                exact
            }
        }
    }
}

/// CAL-09: bring the stored events up to date before a read (`calendar
/// list --refresh`): one `events.list?syncToken=` per calendar of each
/// selected connection. A failure is returned as a warning; the read then
/// shows what the store has.
pub async fn refresh_calendars(
    cfg: &void_core::config::VoidConfig,
    store_path: &std::path::Path,
    db: &Database,
    connection: Option<&str>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    for conn in calendar_connections(cfg, connection) {
        let refreshed = match crate::connectors::build_calendar(conn, store_path, &cfg.sync) {
            Ok(connector) => connector.refresh(db).await,
            Err(e) => Err(e),
        };
        if let Err(e) = refreshed {
            warnings.push(format!(
                "calendar refresh failed for '{}', showing stored events: {e:#}",
                conn.id
            ));
        }
    }
    warnings
}

/// Monday and Sunday (`YYYY-MM-DD`) of the week containing `today`.
fn week_days(today: chrono::NaiveDate) -> (String, String) {
    let monday = today - chrono::Duration::days(today.weekday().num_days_from_monday() as i64);
    let sunday = monday + chrono::Duration::days(6);
    (monday.to_string(), sunday.to_string())
}

/// Unix time of the first instant of `date` in the local time zone (also
/// on a day whose DST change skips midnight).
#[cfg(test)]
fn local_midnight(date: chrono::NaiveDate) -> Option<i64> {
    void_core::time::start_of_local_day(&Local, date)
        .ok()
        .map(|dt| dt.timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn calendar_query() -> CalendarQuery<'static> {
        CalendarQuery {
            day: None,
            from: None,
            to: None,
            week: false,
            connection: None,
            connector: None,
            size: 200,
            page: 1,
        }
    }

    /// CLI-12: more events than the page are reported (`has_more`), and the
    /// next page returns the rest.
    #[test]
    fn calendar_list_reports_truncation() {
        let db = test_db();
        let date = chrono::NaiveDate::from_ymd_opt(2026, 3, 10).unwrap();
        let start = local_midnight(date).unwrap() + 3600;
        for i in 0..3 {
            db.upsert_event(&event(&format!("e{i}"), start + i))
                .unwrap();
        }
        let page = |page| {
            calendar_list(
                &db,
                &CalendarQuery {
                    day: Some("2026-03-10"),
                    size: 2,
                    page,
                    ..calendar_query()
                },
            )
            .unwrap()
        };
        let first = page(1);
        assert_eq!(first["data"].as_array().unwrap().len(), 2);
        assert_eq!(first["pagination"]["has_more"], true);
        assert_eq!(first["pagination"]["total_elements"], 3);
        let second = page(2);
        assert_eq!(second["data"].as_array().unwrap().len(), 1);
        assert_eq!(second["pagination"]["has_more"], false);
    }

    /// CAL-09: `--refresh` asks only the selected calendar connections.
    #[test]
    fn refresh_selects_calendar_connections() {
        let cfg = void_core::config::VoidConfig::parse(
            "[[connections]]\nid = \"work-cal\"\ntype = \"calendar\"\n\n\
             [[connections]]\nid = \"home-cal\"\ntype = \"calendar\"\n\n\
             [[connections]]\nid = \"work\"\ntype = \"gmail\"\n",
        )
        .unwrap();
        let ids = |f| -> Vec<String> {
            calendar_connections(&cfg, f)
                .into_iter()
                .map(|c| c.id.clone())
                .collect()
        };
        assert_eq!(ids(None), ["work-cal", "home-cal"]);
        assert_eq!(ids(Some("home-cal")), ["home-cal"]);
        assert_eq!(ids(Some("work")), ["work-cal"]);
        assert!(ids(Some("nope")).is_empty());
    }

    #[test]
    fn week_runs_monday_to_sunday() {
        let wed = chrono::NaiveDate::from_ymd_opt(2026, 12, 23).unwrap();
        assert_eq!(week_days(wed), ("2026-12-21".into(), "2026-12-27".into()));
        let mon = chrono::NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
        assert_eq!(week_days(mon).0, "2026-12-21");
    }

    /// CAL-07 / CMD-17: the day window is [midnight, next midnight); an
    /// event in the day's last second is in it, one at the next midnight is
    /// not.
    #[test]
    fn calendar_day_includes_its_last_second() {
        let db = test_db();
        let date = chrono::NaiveDate::from_ymd_opt(2026, 3, 10).unwrap();
        let next = local_midnight(date + chrono::Duration::days(1)).unwrap();
        db.upsert_event(&event("last-second", next - 1)).unwrap();
        db.upsert_event(&event("next-day", next)).unwrap();
        let v = calendar_list(
            &db,
            &CalendarQuery {
                day: Some("2026-03-10"),
                ..calendar_query()
            },
        )
        .unwrap();
        let ids: Vec<&str> = v["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["last-second"]);
    }

    #[test]
    fn local_midnight_is_the_start_of_the_local_day() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 3, 10).unwrap();
        let ts = local_midnight(date).unwrap();
        let local = chrono::DateTime::from_timestamp(ts, 0)
            .unwrap()
            .with_timezone(&Local);
        assert_eq!(local.date_naive(), date);
        assert_eq!(local.time(), chrono::NaiveTime::MIN);
    }
    use void_core::models::ConversationKind;
    use void_core::test_fixtures::{make_conversation_named, make_message_with_sender};

    fn test_db() -> Database {
        Database::open(std::path::Path::new(":memory:")).expect("in-memory db")
    }

    fn seed_basic(db: &Database) {
        let channel =
            make_conversation_named("c-chan", "C-CHAN-EXT", "general", ConversationKind::Channel);
        db.upsert_conversation(&channel).expect("upsert channel");
        let mut msg = make_message_with_sender(
            "m1",
            "c-chan",
            "alice@example.com",
            "hello saved",
            1_700_000_100,
        );
        msg.is_saved = true;
        db.upsert_message(&msg).expect("upsert saved message");
        let mut unsaved = make_message_with_sender(
            "m2",
            "c-chan",
            "bob@example.com",
            "not saved",
            1_700_000_200,
        );
        unsaved.is_saved = false;
        db.upsert_message(&unsaved).expect("upsert unsaved message");
    }

    #[test]
    fn inbox_envelope_has_data_and_pagination() {
        let db = test_db();
        seed_basic(&db);
        let query = InboxQuery {
            unread: false,
            connection: None,
            connector: None,
            size: 50,
            page: 1,
            all: true,
            include_muted: false,
            mentions_me: false,
            resolve_mentions: false,
        };
        let value = inbox(&db, &query, false).unwrap();
        assert!(value.get("data").is_some());
        assert!(value.get("pagination").is_some());
        assert!(value.get("error").unwrap().is_null());
    }

    #[test]
    fn inbox_rows_carry_snooze_fields() {
        let db = test_db();
        seed_basic(&db);
        let query = InboxQuery {
            unread: false,
            connection: None,
            connector: None,
            size: 50,
            page: 1,
            all: true,
            include_muted: false,
            mentions_me: false,
            resolve_mentions: false,
        };

        let value = inbox(&db, &query, false).unwrap();
        let rows = value["data"].as_array().unwrap();
        assert!(!rows.is_empty());
        assert!(rows.iter().all(|r| r["snoozed_until"].is_null()));
        assert!(rows.iter().all(|r| r["resurfaced_at"].is_null()));

        let m1 = db.get_message("m1").unwrap().unwrap();
        db.mark_message_archived_with_context("m1").unwrap();
        let snooze = db.snooze_message(&m1, 1_000, 2_000_000_000).unwrap();
        let value = inbox(&db, &query, false).unwrap();
        let row = value["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == "m1")
            .unwrap()
            .clone();
        assert_eq!(row["snoozed_until"], "2033-05-18T03:33:20Z");

        db.resurface_snooze(&snooze, 1_700_000_000).unwrap();
        let value = inbox(&db, &query, false).unwrap();
        let row = value["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == "m1")
            .unwrap()
            .clone();
        assert!(row["snoozed_until"].is_null());
        assert_eq!(row["resurfaced_at"], "2023-11-14T22:13:20Z");
    }

    #[test]
    fn slack_emoji_lists_what_is_stored_or_says_what_is_missing() {
        use void_slack::connector::{EMOJI_KEY, EMOJI_STATUS_KEY};
        let db = Database::open_in_memory().unwrap();
        let ask = |connection, search| slack_emoji(&db, &SlackEmojiQuery { connection, search });
        let names = |value: &Value| -> Vec<String> {
            let rows = value["data"].as_array().unwrap().iter();
            rows.map(|r| r["name"].as_str().unwrap().to_string())
                .collect()
        };
        let error = ask(None, None).unwrap_err().to_string();
        assert!(error.contains("void sync"), "{error}");

        db.set_sync_state(
            "work",
            EMOJI_KEY,
            r#"{"blob":"https://e/blob.gif","party":"alias:blob","yes":"alias:+1"}"#,
        )
        .unwrap();
        let (value, notes) = ask(None, None).unwrap();
        assert!(notes.is_empty());
        assert_eq!(names(&value), ["blob", "party", "yes"]);
        assert_eq!(
            value["data"][1],
            json!({
                "connection_id": "work", "name": "party", "url": "https://e/blob.gif",
                "character": null, "alias_for": "blob",
            })
        );
        assert_eq!(value["data"][2]["character"], "👍");
        assert_eq!(value["data"][2]["url"], Value::Null);
        assert_eq!(
            names(&ask(None, Some(":BLOB:")).unwrap().0),
            ["blob", "party"]
        );

        db.set_sync_state(
            "home",
            EMOJI_STATUS_KEY,
            r#"{"checked_at":1,"refreshed_at":null,"error":"missing_scope"}"#,
        )
        .unwrap();
        let error = ask(Some("home"), None).unwrap_err().to_string();
        assert!(
            error.contains("home") && error.contains("emoji:read"),
            "{error}"
        );
        let (value, notes) = ask(None, None).unwrap();
        assert_eq!((names(&value).len(), notes.len()), (3, 1));
    }

    #[test]
    fn standard_emoji_has_every_name_of_slack() {
        let value = standard_emoji(Some("thumbsup"));
        assert_eq!(value["data"][0]["character"], "👍");
        assert_eq!(value["data"][0]["alias_for"], "+1");
    }

    #[test]
    fn slack_saved_filters_to_saved_messages_only() {
        let db = test_db();
        seed_basic(&db);
        let query = SlackSavedQuery {
            connection: None,
            size: 50,
            page: 1,
            resolve_mentions: false,
        };
        let value = slack_saved(&db, &query).unwrap();
        let data = value.get("data").unwrap().as_array().unwrap();
        assert_eq!(data.len(), 1);
        assert_eq!(data[0].get("id").unwrap(), "m1");
    }

    fn messages_query<'a>(target: &'a str, since: Option<&'a str>) -> MessagesQuery<'a> {
        MessagesQuery {
            target: Some(target),
            since,
            size: 50,
            page: 1,
            ..Default::default()
        }
    }

    #[test]
    fn messages_rejects_invalid_dates_and_unknown_conversations() {
        let db = test_db();
        seed_basic(&db);
        let err = messages(&db, &messages_query("c-chan", Some("garbage")), false).unwrap_err();
        assert!(err.to_string().contains("--since"), "{err}");
        let err = messages(&db, &messages_query("nosuchconv", None), false).unwrap_err();
        assert!(err.to_string().contains("Conversation not found"), "{err}");
        let ok = messages(&db, &messages_query("c-chan", Some("2020-01-01")), false).unwrap();
        assert_eq!(ok["data"].as_array().unwrap().len(), 2);
    }

    fn event(id: &str, start_at: i64) -> void_core::models::CalendarEvent {
        void_core::models::CalendarEvent {
            id: id.into(),
            connection_id: "cal".into(),
            connector: "calendar".into(),
            external_id: id.into(),
            title: id.into(),
            description: None,
            location: None,
            start_at,
            end_at: start_at + 1800,
            all_day: false,
            attendees: None,
            status: None,
            calendar_name: None,
            meet_link: None,
            metadata: None,
        }
    }

    #[test]
    fn calendar_list_ranges_include_the_to_day() {
        let db = test_db();
        let local_ts = |y, m, d, h| {
            chrono::NaiveDate::from_ymd_opt(y, m, d)
                .unwrap()
                .and_hms_opt(h, 0, 0)
                .unwrap()
                .and_local_timezone(Local)
                .earliest()
                .unwrap()
                .timestamp()
        };
        db.upsert_event(&event("nye", local_ts(2026, 12, 31, 10)))
            .unwrap();
        db.upsert_event(&event("jan", local_ts(2027, 1, 10, 10)))
            .unwrap();
        let titles = |from: Option<&str>, to: Option<&str>| -> Vec<String> {
            let query = CalendarQuery {
                from,
                to,
                ..calendar_query()
            };
            calendar_list(&db, &query).unwrap()["data"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["title"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(titles(Some("2026-12-31"), Some("2026-12-31")), ["nye"]);
        assert_eq!(titles(Some("2026-12-30"), Some("2026-12-31")), ["nye"]);
        assert_eq!(titles(Some("2027-01-10"), None), ["jan"]);
        assert_eq!(
            titles(Some("2026-12-30"), Some("2027-01-10")),
            ["nye", "jan"]
        );
    }

    #[test]
    fn calendar_list_rejects_invalid_dates() {
        let db = test_db();
        let query = CalendarQuery {
            from: Some("10/01/2027"),
            ..calendar_query()
        };
        assert!(calendar_list(&db, &query).is_err());
    }
}
