//! Full-text search over the messages, with filters.

use rusqlite::Connection;
use serde::Serialize;
use tracing::debug;

use super::filter::Filter;
use super::messages::dedup_context_clause;
use super::row::{self, MESSAGE_COLUMNS_M};
use super::search_text::{self, Matcher, Query, Scope, Snippet, Term};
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
        f.raw(" AND m.conversation_id NOT IN (SELECT id FROM conversations WHERE is_muted = 1)");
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

/// Says where the terms of a query are in a message.
struct Places<'a> {
    terms: Matcher<'a>,
    /// Those written like an address or an id.
    addresses: Matcher<'a>,
}

impl<'a> Places<'a> {
    fn new(terms: &'a [Term]) -> Self {
        Self {
            terms: Matcher::new(terms),
            addresses: Matcher::new(terms.iter().filter(|t| t.address)),
        }
    }

    fn hit(&self, message: Message) -> SearchHit {
        let found = (message.body.as_deref()).map_or_else(Vec::new, |body| self.terms.find(body));
        SearchHit {
            snippet: (message.body.as_deref()).map(|body| search_text::snippet(body, &found)),
            matched: Some(if found.is_empty() {
                self.besides_body(&message)
            } else {
                Matched::Body
            }),
            message,
        }
    }

    /// The first place, in the order of [`Matched`], where a term is.
    fn besides_body(&self, message: &Message) -> Matched {
        let has = |text: &str| self.terms.is_in(text);
        let null = serde_json::Value::Null;
        let metadata = message.metadata.as_ref().unwrap_or(&null);
        let files = search_text::file_names(message.media_type.as_deref(), metadata);
        if search_text::subject(metadata).is_some_and(has) {
            Matched::Subject
        } else if files.into_iter().any(has) {
            Matched::File
        } else if message.sender_name.as_deref().is_some_and(has)
            || self.addresses.is_in(&message.sender)
        {
            Matched::Sender
        } else if message.is_from_me == Some(true) && {
            let sent_to = search_text::recipients(metadata);
            has(&search_text::names_of(&sent_to)) || self.addresses.is_in(&sent_to)
        } {
            Matched::Recipient
        } else {
            Matched::Conversation
        }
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
    if !query.excluded.is_empty() {
        f.bind(
            " AND m.rowid NOT IN (SELECT rowid FROM search_index WHERE search_index MATCH ?)",
            search_text::any_of(&query.excluded, Scope::Typed),
        );
    }
    add_filters(&mut f, conn, filter)?;

    let sort = match filter.sort {
        // Without words, no message is a better match than another.
        None | Some(SearchSort::Relevance) if terms.is_empty() => SearchSort::Date,
        sort => sort.unwrap_or(SearchSort::Relevance),
    };
    let from = if terms.is_empty() {
        format!(
            "SELECT {{}} FROM (SELECT m.rowid AS rid, m.timestamp AS at FROM messages m
                               WHERE 1=1{})",
            f.sql()
        )
    } else {
        let cte = add_query(&mut f, query, sort == SearchSort::Relevance);
        format!("{cte}SELECT {{}} FROM fts")
    };
    let order = match sort {
        SearchSort::Relevance => BY_RELEVANCE,
        SearchSort::Date => "at DESC, rid DESC",
        SearchSort::Oldest => "at, rid",
    };
    let (page, total) = read_page(conn, &f, &from, order, limit, offset)?;

    let places = (!terms.is_empty()).then(|| Places::new(terms));
    let mut read = conn.prepare_cached(&format!(
        "SELECT {MESSAGE_COLUMNS_M} FROM messages m WHERE m.rowid = ?1"
    ))?;
    let mut hits = Vec::with_capacity(page.len());
    for rowid in page {
        let message = read.query_row([rowid], row::row_to_message)?;
        hits.push(match &places {
            Some(places) => places.hit(message),
            None => SearchHit {
                snippet: (message.body.as_deref()).map(|body| search_text::snippet(body, &[])),
                matched: None,
                message,
            },
        });
    }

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
        conn.pragma_update(None, "cache_size", CACHE_KIB)?;
        let mut query = search_text::parse_query(filter.query, filter.prefix);
        if query == Query::default() && !filter.query.trim().is_empty() {
            // Punctuation only: there is nothing to find.
            return Ok(SearchResults::default());
        }
        search_words::add_names(conn, &mut query.terms)?;
        search_words::add_names(conn, &mut query.excluded)?;
        search_words::add_forms(conn, &mut query.terms)?;
        search_words::add_synonyms(conn, &mut query.terms)?;
        let corrections = search_words::correct(conn, &mut query.terms)?;
        if !corrections.is_empty() {
            search_words::add_synonyms(conn, &mut query.terms)?;
        }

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

/// Memory for the pages of the store, at most, as SQLite writes it: negative
/// for KiB. With the 2 MB it takes by default, a search reads the same pages
/// from the file again and again.
const CACHE_KIB: i64 = -8_000;

/// Weight of each column of the index in the score: body, subject, sender,
/// address, conversation, files, recipients, variants. The conversation's name is on each of its
/// messages, and says little of any of them.
const WEIGHTS: &str = "1.0, 3.0, 1.5, 1.0, 0.1, 1.5, 1.0, 1.0";

/// The best match first: the one that lacks the fewest words, what is said before where it is said, the words as
/// typed before their other forms and synonyms, then the score. What needs the name of its
/// conversation to be found has none: the newest first. FTS5 gives a better match a
/// lower, negative one; it is multiplied
/// - by 1.5 when the words are side by side;
/// - by 2 for a message of today, 1.5 after a month, near 1 after a year: the
///   recent one wins between similar matches, not over a much better one.
const BY_RELEVANCE: &str = "
    missing,
    unscored,
    rid IN (SELECT rid FROM only_other_forms),
    score
        * (CASE WHEN rid IN (SELECT rid FROM side_by_side) THEN 1.5 ELSE 1.0 END)
        * (1.0 + 1.0 / (1.0 + MAX(0, (unixepoch() - at) / 86400) / 30.0)),
    at DESC, rid DESC";

/// An index to search.
pub(super) struct Index {
    pub table: &'static str,
    pub weights: &'static str,
    /// The table of the texts, its alias, and its date.
    pub rows: &'static str,
    pub alias: &'static str,
    pub date: &'static str,
    /// What is ranked by its score.
    pub scored: Scope,
    /// Everything that answers, when it is more: the rest has no score.
    pub all: Option<Scope>,
}

const MESSAGES: Index = Index {
    table: "search_index",
    weights: WEIGHTS,
    rows: "messages",
    alias: "m",
    date: "m.timestamp",
    scored: Scope::Said,
    all: Some(Scope::All),
};

/// The CTE `fts(rid, score, at, missing, unscored)`: the rows of `index` that
/// meet the conditions in `f` and have every word of the query, or
/// `query.least` of them; when they are, and how many words they lack.
///
/// The score is what takes time. The conditions are checked before it, so that
/// a muted channel costs nothing; it is left at 0 when `ranked` is false; and
/// what needs the name of its conversation, which comes last whatever its
/// score, has none.
pub(super) fn matching(f: &mut Filter, query: &Query, index: &Index, ranked: bool) -> String {
    let Index {
        table,
        weights,
        rows,
        alias,
        date,
        ..
    } = index;
    let conditions = f.sql().to_string();
    let select = |score: &str, words: &str| {
        // CROSS JOIN: the words first, they leave far fewer rows.
        format!(
            "SELECT {table}.rowid AS rid, {score} AS score, {date} AS at
             FROM {table} CROSS JOIN {rows} {alias} ON {alias}.rowid = {table}.rowid
             WHERE {table} MATCH {words}{conditions}"
        )
    };
    let score = if ranked {
        format!("bm25({table}, {weights})")
    } else {
        "0.0".to_string()
    };
    let mut find = |terms: &[Term]| {
        let scored = search_text::fts5_query(terms, index.scored);
        let rest = index.all.map(|scope| {
            let all = search_text::fts5_query(terms, scope);
            select("0.0", &f.param(format!("({all}) NOT ({scored})")))
        });
        (select(&score, &f.param(scored)), rest)
    };
    let Some(least) = query.least else {
        let (scored, rest) = find(&query.terms);
        let rest = rest.map_or_else(String::new, |rest| {
            format!(" UNION ALL SELECT rid, score, at, 0, 1 FROM ({rest})")
        });
        return format!(
            "scored(rid, score, at) AS MATERIALIZED ({scored}),
             fts(rid, score, at, missing, unscored) AS (
                SELECT rid, score, at, 0, 0 FROM scored{rest})"
        );
    };
    let each: Vec<(String, Option<String>)> = query.groups().map(find).collect();
    let mut ctes = Vec::new();
    let mut found = Vec::new();
    for (i, (scored, rest)) in each.iter().enumerate() {
        ctes.push(format!(
            "word{i}(rid, score, at) AS MATERIALIZED ({scored})"
        ));
        found.push(format!("SELECT rid, score, at FROM word{i}"));
        if let Some(rest) = rest {
            found.push(format!("SELECT rid, score, at FROM ({rest})"));
        }
    }
    format!(
        "{}, fts(rid, score, at, missing, unscored) AS MATERIALIZED (
            SELECT rid, SUM(score), MAX(at), {} - COUNT(*), 0 FROM ({})
            GROUP BY rid HAVING COUNT(*) >= {least}
         )",
        ctes.join(", "),
        each.len(),
        found.join(" UNION ALL ")
    )
}

/// One page of the rows of `from`, a query that selects `{}`, in this order,
/// and how many there are in all: the ranking and the count need
/// the same rows, which are read once.
pub(super) fn read_page(
    conn: &Connection,
    f: &Filter,
    from: &str,
    order: &str,
    limit: i64,
    offset: i64,
) -> Result<(Vec<i64>, i64), DbError> {
    let (tail, params) = f.page(order, &limit, &offset);
    let sql = from.replacen("{}", "rid, COUNT(*) OVER ()", 1) + &tail;
    let page: Vec<(i64, i64)> = conn
        .prepare(&sql)?
        .query_map(params.as_slice(), |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let total = match page.first() {
        Some((_, total)) => *total,
        None if offset == 0 => 0,
        // Past the last page.
        None => conn.query_row(
            &from.replacen("{}", "COUNT(*)", 1),
            f.params().as_slice(),
            |row| row.get(0),
        )?,
    };
    Ok((page.into_iter().map(|(rid, _)| rid).collect(), total))
}

/// The `WITH` clause of a query: `fts`, the messages found (see [`matching`]);
/// `only_other_forms`, those with other forms or synonyms of the words typed;
/// `side_by_side`, those that have them together.
fn add_query(f: &mut Filter, query: &Query, ranked: bool) -> String {
    let terms = &query.terms;
    let fts = matching(f, query, &MESSAGES, ranked);
    let only_other_forms = if terms
        .iter()
        .any(|t| !(t.forms.is_empty() && t.synonyms.is_empty()))
    {
        // Rather than those with the words as typed: they are less.
        let rest = f.param(format!(
            "({}) NOT ({})",
            search_text::fts5_query(terms, Scope::All),
            search_text::fts5_query(terms, Scope::Typed)
        ));
        format!("SELECT rowid FROM search_index WHERE search_index MATCH {rest}")
    } else {
        "SELECT NULL WHERE 0".to_string()
    };
    let side_by_side = match &query.side_by_side {
        Some(near) => {
            let near = f.param(near.clone());
            format!("SELECT rowid FROM search_index WHERE search_index MATCH {near}")
        }
        None => "SELECT NULL WHERE 0".to_string(),
    };
    format!(
        "WITH {fts}, only_other_forms(rid) AS MATERIALIZED ({only_other_forms}),
         side_by_side(rid) AS MATERIALIZED ({side_by_side}) "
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
