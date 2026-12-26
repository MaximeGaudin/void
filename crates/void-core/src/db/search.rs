//! Full-text search over the messages, with filters.

use rusqlite::Connection;
use serde::Serialize;
use tracing::debug;

use super::filter::Filter;
use super::messages::dedup_context_clause;
use super::row::{self, MESSAGE_COLUMNS_M};
use super::search_text::{self, Query, Scope, Snippet, Term};
use super::{search_events, search_words, Database};
use crate::error::DbError;
use crate::models::{CalendarEvent, ConversationKind, Message};

/// Escape `%`, `_`, and `\` for SQL `LIKE ... ESCAPE '\'` patterns.
pub fn like_escape(input: &str) -> String {
    input
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// What a message must have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attached {
    /// Any attached file: document, image, audio, video.
    File,
    Image,
    /// An `http(s)` link in the text.
    Link,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchSort {
    /// Best match first: see [`BY_RELEVANCE`].
    Relevance,
    /// Newest first.
    Date,
    /// Oldest first.
    Oldest,
}

/// What [`Database::search`] returns. Every condition given must hold.
#[derive(Debug, Clone, Default)]
pub struct SearchFilter<'a> {
    /// Words, `"exact phrases"`, `-excluded` and `OR`: see
    /// `search_text::parse_query`. Blank: no condition on the text.
    pub query: &'a str,
    /// The last word may be the start of a longer one.
    pub prefix: bool,
    pub connection: Option<&'a str>,
    pub connector: Option<&'a str>,
    /// Name, address or id of the sender, without regard to case and accents.
    pub from: Option<&'a str>,
    pub from_me: bool,
    /// Name, address or id of a recipient: of an email, or the other person of
    /// a private conversation, for the messages of the user.
    pub to: Option<&'a str>,
    pub conversation_id: Option<&'a str>,
    /// Bounds on the date of the message, both inclusive (Unix time).
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub has: Vec<Attached>,
    /// Part of the name of an attached file, without regard to case and accents.
    pub file_name: Option<&'a str>,
    pub archived: Option<bool>,
    pub kind: Option<ConversationKind>,
    pub include_muted: bool,
    /// Default: relevance with a query, else date.
    pub sort: Option<SearchSort>,
    /// One message per context group.
    pub dedup_context: bool,
}

/// Where the query was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Matched {
    Body,
    /// Not in the text, but in the subject of the email.
    Subject,
    /// Only in the name of an attached file.
    File,
    /// Only in the name or the address of the sender.
    Sender,
    /// Only in the name or the address of someone the user sent it to.
    Recipient,
    /// Only in the name of the conversation.
    Conversation,
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub message: Message,
    /// `None` without a query.
    pub matched: Option<Matched>,
    /// `None` when the message has no text.
    pub snippet: Option<Snippet>,
}

/// A word that no message nor event has, and the words searched in its place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Correction {
    pub typed: String,
    pub used: Vec<String>,
}

/// One page of what a search found.
#[derive(Debug, Clone, Default)]
pub struct SearchResults {
    pub hits: Vec<SearchHit>,
    /// How many messages there are in all the pages.
    pub total: i64,
    /// The same page of the calendar events found.
    pub events: Vec<CalendarEvent>,
    pub total_events: i64,
    pub corrections: Vec<Correction>,
    /// Nothing has every word of the query: these have the most of them.
    pub partial: bool,
}

/// SQL condition: message `m` was written by the user (`db/identity.rs`). An
/// unknown author is not the user.
fn from_me_clause() -> &'static str {
    " AND m.is_from_me = 1"
}

/// Every condition but the query, on `messages m`.
fn add_filters(f: &mut Filter, conn: &Connection, filter: &SearchFilter) -> Result<(), DbError> {
    let conversation_is = |condition: &str| {
        format!(
            " AND EXISTS (SELECT 1 FROM conversations c
                          WHERE c.id = m.conversation_id AND {condition})"
        )
    };
    f.connection(conn, "m.connection_id", filter.connection)?
        .bind_opt(" AND m.connector = ?", filter.connector.map(str::to_owned))
        .bind_opt(
            " AND m.conversation_id = ?",
            filter.conversation_id.map(str::to_owned),
        )
        .bind_opt(" AND m.timestamp >= ?", filter.since)
        .bind_opt(" AND m.timestamp <= ?", filter.until)
        .bind_opt(" AND m.is_archived = ?", filter.archived)
        .bind_opt(
            &conversation_is("c.kind = ?"),
            filter.kind.as_ref().map(ToString::to_string),
        );
    // A deleted message still matches by its sender, date or conversation.
    f.raw(&format!(" AND {}", row::not_deleted("m")));
    if !filter.include_muted {
        f.raw(
            " AND NOT EXISTS (SELECT 1 FROM conversations c
                              WHERE c.id = m.conversation_id AND c.is_muted = 1)",
        );
    }
    if filter.dedup_context {
        f.raw(&dedup_context_clause("m", false));
    }
    if filter.from_me {
        f.raw(from_me_clause());
    }
    if let Some(from) = filter.from {
        let from = search_text::fold(from.trim());
        // Every word is in the name, or the whole is the address or the id.
        let words = f.contains_all("m.sender_name", from.split_whitespace());
        let address = f.param(from);
        f.raw(&format!(
            " AND ({words} OR void_is_address(m.sender, {address}))"
        ));
    }
    if let Some(to) = filter.to {
        let to = search_text::fold(to.trim());
        let words = f.contains_all("c.name", to.split_whitespace());
        let person = f.param(to);
        f.raw(&format!(
            " AND (void_sent_to(m.metadata, {person})
                   OR (m.is_from_me = 1 AND EXISTS (
                       SELECT 1 FROM conversations c
                       WHERE c.id = m.conversation_id AND c.kind = 'dm'
                         AND ({words} OR void_is_address(c.external_id, {person})))))"
        ));
    }
    for has in &filter.has {
        f.raw(match has {
            Attached::File => " AND void_has_file(m.media_type, m.metadata, 0)",
            Attached::Image => " AND void_has_file(m.media_type, m.metadata, 1)",
            Attached::Link => " AND (m.body LIKE '%http://_%' OR m.body LIKE '%https://_%')",
        });
    }
    f.bind_opt(
        " AND void_file_named(m.media_type, m.metadata, ?)",
        filter.file_name.map(|n| search_text::fold(n.trim())),
    );
    Ok(())
}

/// The first place, in the order of [`Matched`], where a term is.
fn place(message: &Message, terms: &[Term]) -> Matched {
    let has = |text: &str| !search_text::find(terms, text).is_empty();
    let null = serde_json::Value::Null;
    let metadata = message.metadata.as_ref().unwrap_or(&null);
    let files = search_text::file_names(message.media_type.as_deref(), metadata);
    if message.body.as_deref().is_some_and(has) {
        Matched::Body
    } else if search_text::subject(metadata).is_some_and(has) {
        Matched::Subject
    } else if files.into_iter().any(has) {
        Matched::File
    } else if message.sender_name.as_deref().is_some_and(has)
        || search_text::names_address(terms, &message.sender)
    {
        Matched::Sender
    } else if message.is_from_me == Some(true) && {
        let sent_to = search_text::recipients(metadata);
        has(&search_text::names_of(&sent_to)) || search_text::names_address(terms, &sent_to)
    } {
        Matched::Recipient
    } else {
        Matched::Conversation
    }
}

/// One page of what has the words of `query` and meets every condition.
fn find_page(
    conn: &Connection,
    query: &Query,
    filter: &SearchFilter,
    limit: i64,
    offset: i64,
) -> Result<SearchResults, DbError> {
    let terms = &query.terms;
    let mut f = Filter::new();
    let cte = if terms.is_empty() {
        String::new()
    } else {
        add_query(&mut f, query)
    };
    if !query.excluded.is_empty() {
        f.bind(
            " AND m.rowid NOT IN (SELECT rowid FROM search_index WHERE search_index MATCH ?)",
            search_text::any_of(&query.excluded, Scope::Typed),
        );
    }
    add_filters(&mut f, conn, filter)?;

    let count_sql = format!("{cte}SELECT COUNT(*) FROM messages m WHERE 1=1{}", f.sql());
    let total: i64 = conn.query_row(&count_sql, f.params().as_slice(), |row| row.get(0))?;

    let sort = match filter.sort {
        // Without words, no message is a better match than another.
        None | Some(SearchSort::Relevance) if terms.is_empty() => SearchSort::Date,
        sort => sort.unwrap_or(SearchSort::Relevance),
    };
    let (tail, params) = f.page(
        match sort {
            SearchSort::Relevance => BY_RELEVANCE,
            SearchSort::Date => "m.timestamp DESC, m.id DESC",
            SearchSort::Oldest => "m.timestamp, m.id",
        },
        &limit,
        &offset,
    );
    let join = if sort == SearchSort::Relevance {
        "JOIN fts ON fts.rid = m.rowid"
    } else {
        ""
    };
    let sql = format!(
        "{cte}SELECT {MESSAGE_COLUMNS_M} FROM messages m {join} WHERE 1=1{}{tail}",
        f.sql()
    );
    let messages: Vec<Message> = conn
        .prepare(&sql)?
        .query_map(params.as_slice(), row::row_to_message)?
        .collect::<Result<_, _>>()?;

    let hits: Vec<SearchHit> = messages
        .into_iter()
        .map(|message| SearchHit {
            snippet: (message.body.as_deref())
                .map(|body| search_text::snippet(body, &search_text::find(terms, body))),
            matched: (!terms.is_empty()).then(|| place(&message, terms)),
            message,
        })
        .collect();

    let (events, total_events) = search_events::search(conn, query, filter, sort, limit, offset)?;

    Ok(SearchResults {
        hits,
        total,
        events,
        total_events,
        ..Default::default()
    })
}

impl Database {
    /// Messages that meet every condition of `filter`.
    ///
    /// Every term of the query must be found, each one in any place: the text,
    /// the subject, the sender, the names of the attached files or that of the
    /// conversation. "aubin budget" finds the budget in the DM with Aubin. A
    /// word that no message has is replaced by the closest ones. When nothing
    /// has every word, what has most of them is given.
    pub fn search(
        &self,
        filter: &SearchFilter,
        limit: i64,
        offset: i64,
    ) -> Result<SearchResults, DbError> {
        let conn = &*self.conn()?;
        let mut query = search_text::parse_query(filter.query, filter.prefix);
        if query == Query::default() && !filter.query.trim().is_empty() {
            // Punctuation only: there is nothing to find.
            return Ok(SearchResults::default());
        }
        search_words::add_names(conn, &mut query.terms)?;
        search_words::add_names(conn, &mut query.excluded)?;
        search_words::add_forms(conn, &mut query.terms)?;
        let corrections = search_words::correct(conn, &mut query.terms)?;

        let mut found = find_page(conn, &query, filter, limit, offset)?;
        if found.total + found.total_events == 0 {
            if let Some(loose) = query.loosened() {
                found = find_page(conn, &loose, filter, limit, offset)?;
                found.partial = found.total + found.total_events > 0;
            }
        }
        found.corrections = corrections;
        debug!(
            query = filter.query,
            result_count = found.hits.len(),
            total = found.total,
            partial = found.partial,
            "search messages"
        );
        Ok(found)
    }

    /// Test shorthand for [`Database::search`].
    #[cfg(test)]
    pub fn search_messages(
        &self,
        query: &str,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        limit: i64,
        include_muted: bool,
    ) -> Result<Vec<Message>, DbError> {
        let (results, _) = self.search_messages_paginated(
            query,
            connection_filter,
            connector_filter,
            limit,
            0,
            include_muted,
            false,
        )?;
        Ok(results)
    }

    /// Test shorthand for [`Database::search`].
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn search_messages_paginated(
        &self,
        query: &str,
        connection: Option<&str>,
        connector: Option<&str>,
        limit: i64,
        offset: i64,
        include_muted: bool,
        dedup_context: bool,
    ) -> Result<(Vec<Message>, i64), DbError> {
        let filter = SearchFilter {
            query,
            connection,
            connector,
            include_muted,
            dedup_context,
            ..Default::default()
        };
        let found = self.search(&filter, limit, offset)?;
        let messages = found.hits.into_iter().map(|h| h.message).collect();
        Ok((messages, found.total))
    }
}

/// Weight of each column of the index in the score: body, subject, sender,
/// address, conversation, files, recipients, variants. The conversation's name is on each of its
/// messages, and says little of any of them.
const WEIGHTS: &str = "1.0, 3.0, 1.5, 1.0, 0.1, 1.5, 1.0, 1.0";

/// The best match first: the one that lacks the fewest words, what is said before where it is said, the words as
/// typed before their other forms, then the score. FTS5 gives a better match a
/// lower, negative one; it is multiplied
/// - by 1.5 when the words are side by side;
/// - by 2 for a message of today, 1.5 after a month, near 1 after a year: the
///   recent one wins between similar matches, not over a much better one.
const BY_RELEVANCE: &str = "
    fts.missing,
    m.rowid NOT IN (SELECT rid FROM said),
    m.rowid NOT IN (SELECT rid FROM typed),
    fts.score
        * (CASE WHEN m.rowid IN (SELECT rid FROM side_by_side) THEN 1.5 ELSE 1.0 END)
        * (1.0 + 1.0 / (1.0 + MAX(0, (unixepoch() - m.timestamp) / 86400) / 30.0)),
    m.timestamp DESC, m.id DESC";

/// The CTE `fts(rid, score, missing)`: the rows of `index` that have every word
/// of the query, or `query.least` of them, and how many they lack.
pub(super) fn matching(
    f: &mut Filter,
    query: &Query,
    index: &str,
    weights: &str,
    scope: Scope,
) -> String {
    let find = |f: &mut Filter, terms: &[Term]| {
        let words = f.param(search_text::fts5_query(terms, scope));
        format!("SELECT rowid, bm25({index}, {weights}) FROM {index} WHERE {index} MATCH {words}")
    };
    let Some(least) = query.least else {
        let all = find(f, &query.terms);
        return format!(
            "found(rid, score) AS MATERIALIZED ({all}),
             fts(rid, score, missing) AS (SELECT rid, score, 0 FROM found)"
        );
    };
    let each: Vec<String> = query.groups().map(|group| find(f, group)).collect();
    let ctes: Vec<String> = (each.iter().enumerate())
        .map(|(i, sql)| format!("word{i}(rid, score) AS MATERIALIZED ({sql})"))
        .collect();
    let all: Vec<String> = (0..each.len())
        .map(|i| format!("SELECT rid, score FROM word{i}"))
        .collect();
    format!(
        "{}, fts(rid, score, missing) AS MATERIALIZED (
            SELECT rid, SUM(score), {} - COUNT(*) FROM ({})
            GROUP BY rid HAVING COUNT(*) >= {least}
         )",
        ctes.join(", "),
        each.len(),
        all.join(" UNION ALL ")
    )
}

/// Add the query to the conditions and return the `WITH` clause they need:
/// `fts`, the messages found; `said`, those found without the help of the
/// conversation's name; `typed`, those that have the words as they were typed;
/// `side_by_side`, those that have them together.
fn add_query(f: &mut Filter, query: &Query) -> String {
    let terms = &query.terms;
    let fts = matching(f, query, "search_index", WEIGHTS, Scope::All);
    let [said, typed] =
        [Scope::Said, Scope::Typed].map(|scope| f.param(search_text::fts5_query(terms, scope)));
    let side_by_side = match search_text::side_by_side(terms) {
        Some(near) => {
            let near = f.param(near);
            format!("SELECT rowid FROM search_index WHERE search_index MATCH {near}")
        }
        None => "SELECT NULL WHERE 0".to_string(),
    };
    f.raw(" AND m.rowid IN (SELECT rid FROM fts)");
    format!(
        "WITH {fts}, said(rid) AS MATERIALIZED (
            SELECT rowid FROM search_index WHERE search_index MATCH {said}
         ), typed(rid) AS MATERIALIZED (
            SELECT rowid FROM search_index WHERE search_index MATCH {typed}
         ), side_by_side(rid) AS MATERIALIZED ({side_by_side}) "
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_escape_wildcards() {
        assert_eq!(like_escape("100%"), "100\\%");
        assert_eq!(like_escape("a_b"), "a\\_b");
    }

    #[test]
    fn like_escape_backslash() {
        assert_eq!(like_escape(r"path\to\file"), r"path\\to\\file");
    }

    #[test]
    fn like_escape_combined_wildcards() {
        assert_eq!(like_escape(r"50%_off\deal"), r"50\%\_off\\deal");
    }

    #[test]
    fn like_escape_empty_string() {
        assert_eq!(like_escape(""), "");
    }
}
