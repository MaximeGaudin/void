//! Full-text search over the messages, with filters.

use std::collections::HashMap;

use rusqlite::Connection;
use serde::Serialize;
use tracing::debug;

use super::filter::Filter;
use super::messages::dedup_context_clause;
use super::row::{self, MESSAGE_COLUMNS_M};
use super::search_text::{self, Snippet, Span, Term};
use super::Database;
use crate::error::DbError;
use crate::models::{ConversationKind, Message};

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
    /// Best match first, then the matches on the conversation's name.
    Relevance,
    /// Newest first.
    Date,
}

/// What [`Database::search`] returns. Every condition given must hold.
#[derive(Debug, Clone, Default)]
pub struct SearchFilter<'a> {
    /// Words and `"exact phrases"`. Blank: no condition on the text.
    pub query: &'a str,
    /// The last word may be the start of a longer one.
    pub prefix: bool,
    pub connection: Option<&'a str>,
    pub connector: Option<&'a str>,
    /// Name, address or id of the sender, without regard to case and accents.
    pub from: Option<&'a str>,
    pub from_me: bool,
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
    /// Only in the name of the sender.
    Sender,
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

/// SQL condition: message `m` was written by the user. The only place that
/// knows how the store tells; an unknown author is not the user.
fn from_me_clause() -> &'static str {
    " AND CASE WHEN json_valid(m.metadata)
          THEN json_type(m.metadata, '$.is_from_me') = 'true' ELSE 0 END"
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

/// Positions of the matches in the bodies of the messages found by their
/// text, by rowid.
fn body_spans(
    conn: &Connection,
    bodies: &HashMap<i64, &str>,
    fts: &str,
) -> Result<HashMap<i64, Vec<Span>>, DbError> {
    let Some(marker) = search_text::unused_marker(bodies.values()) else {
        return Ok(HashMap::new());
    };
    // One pass over the matches: `+` keeps SQLite from running the query again
    // for each rowid, which takes seconds on a large page.
    let rowids: Vec<String> = bodies.keys().map(i64::to_string).collect();
    let mut stmt = conn.prepare(&format!(
        "SELECT rowid, highlight(messages_fts, 0, ?1, ?1) FROM messages_fts
         WHERE messages_fts MATCH ?2 AND +rowid IN ({})",
        rowids.join(",")
    ))?;
    let mut rows = stmt.query((marker.to_string(), fts))?;
    let mut spans = HashMap::new();
    while let Some(row) = rows.next()? {
        let rowid: i64 = row.get(0)?;
        let marked: Option<String> = row.get(1)?;
        if let (Some(body), Some(marked)) = (bodies.get(&rowid), marked) {
            spans.insert(rowid, search_text::spans(body, &marked, marker));
        }
    }
    Ok(spans)
}

impl Database {
    /// Messages that meet every condition of `filter`, one page of them, and
    /// how many there are in all.
    ///
    /// The query is searched in the message bodies and the sender names (every
    /// term must be found), and in the names of the conversations: "Aubin"
    /// finds the messages of the DM with Aubin. Both sources are combined in
    /// **one** query, so `limit`/`offset` apply to the union and the total
    /// counts each matching message once.
    pub fn search(
        &self,
        filter: &SearchFilter,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<SearchHit>, i64), DbError> {
        let conn = self.conn()?;
        let terms = search_text::parse_query(filter.query);
        let fts_query = search_text::fts5_query(&terms, filter.prefix);
        let mut f = Filter::new();
        let mut cte = String::new();
        if !terms.is_empty() {
            cte = add_query(&mut f, &terms, &fts_query);
        }
        add_filters(&mut f, &conn, filter)?;

        let count_sql = format!("{cte}SELECT COUNT(*) FROM messages m WHERE 1=1{}", f.sql());
        let total: i64 = conn.query_row(&count_sql, f.params().as_slice(), |row| row.get(0))?;

        let by_relevance = !terms.is_empty() && filter.sort != Some(SearchSort::Date);
        let (tail, params) = f.page(
            if by_relevance {
                "fts.score IS NULL, fts.score, m.timestamp DESC, m.id DESC"
            } else {
                "m.timestamp DESC, m.id DESC"
            },
            &limit,
            &offset,
        );
        let (in_text, join) = if terms.is_empty() {
            ("0", "")
        } else {
            ("fts.rid IS NOT NULL", "LEFT JOIN fts ON fts.rid = m.rowid")
        };
        let sql = format!(
            "{cte}SELECT {MESSAGE_COLUMNS_M}, m.rowid, {in_text}
             FROM messages m {join}
             WHERE 1=1{}{tail}",
            f.sql()
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows: Vec<(Message, i64, bool)> = stmt
            .query_map(params.as_slice(), |row| {
                Ok((row::row_to_message(row)?, row.get(17)?, row.get(18)?))
            })?
            .collect::<Result<_, _>>()?;

        let bodies: HashMap<i64, &str> = rows
            .iter()
            .filter(|(_, _, in_text)| *in_text)
            .filter_map(|(message, rowid, _)| Some((*rowid, message.body.as_deref()?)))
            .collect();
        let mut spans = if bodies.is_empty() {
            HashMap::new()
        } else {
            body_spans(&conn, &bodies, &fts_query)?
        };

        let mut hits = Vec::with_capacity(rows.len());
        for (message, rowid, in_text) in rows {
            let spans = spans.remove(&rowid).unwrap_or_default();
            let matched = match (terms.is_empty(), in_text) {
                (true, _) => None,
                (_, false) => Some(Matched::Conversation),
                _ if spans.is_empty() => Some(Matched::Sender),
                _ => Some(Matched::Body),
            };
            hits.push(SearchHit {
                snippet: (message.body.as_deref()).map(|body| search_text::snippet(body, &spans)),
                matched,
                message,
            });
        }

        debug!(
            query = filter.query,
            result_count = hits.len(),
            total,
            "search messages"
        );
        Ok((hits, total))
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
        let (hits, total) = self.search(&filter, limit, offset)?;
        Ok((hits.into_iter().map(|h| h.message).collect(), total))
    }
}

/// Add the query to the conditions and return the `WITH` clause they need.
///
/// `MATCH` cannot sit under an `OR` in a WHERE clause, so the FTS hits are
/// materialised first and the union is expressed on `messages`: text matches,
/// or conversations whose name contains every term.
fn add_query(f: &mut Filter, terms: &[Term], fts_query: &str) -> String {
    let fts = f.param(fts_query.to_string());
    let folded: Vec<String> = terms.iter().map(|t| search_text::fold(&t.text)).collect();
    let named = f.contains_all("c.name", folded.iter().map(String::as_str));
    f.raw(&format!(
        " AND (m.rowid IN (SELECT rid FROM fts)
               OR m.conversation_id IN (SELECT c.id FROM conversations c WHERE {named}))"
    ));
    format!(
        "WITH fts(rid, score) AS MATERIALIZED (
            SELECT rowid, bm25(messages_fts) FROM messages_fts WHERE messages_fts MATCH {fts}
         ) "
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
