//! FTS5 search and query escaping for messages.

use super::row::MESSAGE_COLUMNS_M;
use tracing::debug;

use super::filter::Filter;
use super::messages::dedup_context_clause;
use super::row;
use super::Database;
use crate::models::Message;

/// Escape a user query for FTS5 MATCH by quoting each term.
/// Characters like `@`, `-`, `*` are FTS5 operators and cause syntax errors
/// if passed raw.
pub fn fts5_escape(query: &str) -> String {
    let terms: Vec<&str> = query.split_whitespace().collect();
    if terms.is_empty() {
        return "\"\"".to_string();
    }
    terms
        .iter()
        .map(|t| {
            let escaped = t.replace('"', "\"\"");
            format!("\"{escaped}\"")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Escape `%`, `_`, and `\` for SQL `LIKE ... ESCAPE '\'` patterns.
pub fn like_escape(input: &str) -> String {
    input
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

impl Database {
    /// Test shorthand; production code uses the paginated variant.
    #[cfg(test)]
    pub fn search_messages(
        &self,
        query: &str,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        limit: i64,
        include_muted: bool,
    ) -> Result<Vec<Message>, crate::error::DbError> {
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

    /// Full-text search over message bodies, plus messages of conversations whose
    /// display name contains every query term (e.g. searching "Aubin" finds the DM
    /// with Aubin).
    ///
    /// Both sources are combined in **one** query, so `limit`/`offset` apply to the
    /// union and `total` counts each matching message once. FTS hits come first
    /// (by `bm25` rank), then name-only matches, newest first.
    #[allow(clippy::too_many_arguments)]
    pub fn search_messages_paginated(
        &self,
        query: &str,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        limit: i64,
        offset: i64,
        include_muted: bool,
        dedup_context: bool,
    ) -> Result<(Vec<Message>, i64), crate::error::DbError> {
        let conn = self.conn()?;
        let mut f = Filter::new();
        let fts_param = f.param(fts5_escape(query));

        // `MATCH` cannot sit under an `OR` in a WHERE clause, so the FTS hits are
        // materialised first and the union is expressed on `messages`: body
        // matches, or conversations whose name contains every term
        // (case-insensitive `LIKE`).
        let mut matcher = String::from("m.rowid IN (SELECT rid FROM fts)");
        let terms: Vec<&str> = query.split_whitespace().collect();
        if !terms.is_empty() {
            let conds: Vec<String> = terms
                .iter()
                .map(|t| {
                    let p = f.param(format!("%{}%", like_escape(t)));
                    format!("c.name LIKE {p} ESCAPE '\\'")
                })
                .collect();
            matcher = format!(
                "({matcher} OR m.conversation_id IN (SELECT c.id FROM conversations c WHERE {}))",
                conds.join(" AND ")
            );
        }
        f.raw(&format!(" AND {matcher}"));
        // A deleted message still matches by its sender or conversation name.
        f.raw(&format!(" AND {}", row::not_deleted("m")));
        if !include_muted {
            f.raw(" AND NOT EXISTS (SELECT 1 FROM conversations c WHERE c.id = m.conversation_id AND c.is_muted = 1)");
        }
        if dedup_context {
            f.raw(&dedup_context_clause("m", false));
        }
        f.connection(&conn, "m.connection_id", connection_filter)?
            .bind_opt(" AND m.connector = ?", connector_filter.map(str::to_owned));

        let fts_cte = format!(
            "WITH fts(rid, score) AS MATERIALIZED (
                SELECT rowid, bm25(messages_fts) FROM messages_fts WHERE messages_fts MATCH {fts_param}
             ) "
        );
        let count_sql = format!(
            "{fts_cte}SELECT COUNT(*) FROM messages m WHERE 1=1{}",
            f.sql()
        );
        let total: i64 = conn.query_row(&count_sql, f.params().as_slice(), |row| row.get(0))?;

        let (tail, params) = f.page(
            "fts.score IS NULL, fts.score, m.timestamp DESC, m.id DESC",
            &limit,
            &offset,
        );
        let sql = format!(
            "{fts_cte}SELECT {MESSAGE_COLUMNS_M}
             FROM messages m
             LEFT JOIN fts ON fts.rid = m.rowid
             WHERE 1=1{}{tail}",
            f.sql()
        );
        let mut stmt = conn.prepare(&sql)?;
        let results: Vec<Message> = stmt
            .query_map(params.as_slice(), row::row_to_message)?
            .collect::<Result<_, _>>()?;

        debug!(
            query,
            result_count = results.len(),
            total,
            "search messages"
        );
        Ok((results, total))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fts5_escape_simple_word() {
        assert_eq!(fts5_escape("hello"), "\"hello\"");
    }

    #[test]
    fn fts5_escape_multiple_words() {
        assert_eq!(fts5_escape("hello world"), "\"hello\" \"world\"");
    }

    #[test]
    fn fts5_escape_at_symbol() {
        assert_eq!(fts5_escape("@MadMax"), "\"@MadMax\"");
    }

    #[test]
    fn fts5_escape_at_symbol_multi_term() {
        assert_eq!(fts5_escape("@MadMax hello"), "\"@MadMax\" \"hello\"");
    }

    #[test]
    fn fts5_escape_double_quotes_in_input() {
        assert_eq!(fts5_escape(r#"say "hi""#), "\"say\" \"\"\"hi\"\"\"");
    }

    #[test]
    fn fts5_escape_asterisk_wildcard() {
        assert_eq!(fts5_escape("test*"), "\"test*\"");
    }

    #[test]
    fn fts5_escape_dash_negation() {
        assert_eq!(fts5_escape("-excluded"), "\"-excluded\"");
    }

    #[test]
    fn fts5_escape_plus_operator() {
        assert_eq!(fts5_escape("+required"), "\"+required\"");
    }

    #[test]
    fn fts5_escape_fts5_boolean_operators() {
        assert_eq!(fts5_escape("NOT"), "\"NOT\"");
        assert_eq!(fts5_escape("AND"), "\"AND\"");
        assert_eq!(fts5_escape("OR"), "\"OR\"");
        assert_eq!(fts5_escape("NEAR"), "\"NEAR\"");
    }

    #[test]
    fn fts5_escape_boolean_in_phrase() {
        assert_eq!(fts5_escape("this AND that"), "\"this\" \"AND\" \"that\"");
    }

    #[test]
    fn fts5_escape_parentheses() {
        assert_eq!(
            fts5_escape("(hello OR world)"),
            "\"(hello\" \"OR\" \"world)\""
        );
    }

    #[test]
    fn fts5_escape_colon_column_syntax() {
        assert_eq!(fts5_escape("body:secret"), "\"body:secret\"");
    }

    #[test]
    fn fts5_escape_empty_string() {
        assert_eq!(fts5_escape(""), "\"\"");
    }

    #[test]
    fn fts5_escape_whitespace_only() {
        assert_eq!(fts5_escape("   "), "\"\"");
    }

    #[test]
    fn fts5_escape_unicode() {
        assert_eq!(fts5_escape("café résumé"), "\"café\" \"résumé\"");
    }

    #[test]
    fn fts5_escape_cjk() {
        assert_eq!(fts5_escape("会議"), "\"会議\"");
    }

    #[test]
    fn fts5_escape_emoji() {
        assert_eq!(fts5_escape("📄 report"), "\"📄\" \"report\"");
    }

    #[test]
    fn fts5_escape_curly_braces() {
        assert_eq!(fts5_escape("{hello}"), "\"{hello}\"");
    }

    #[test]
    fn fts5_escape_carets() {
        assert_eq!(fts5_escape("^prefix"), "\"^prefix\"");
    }

    #[test]
    fn fts5_escape_sql_injection_attempt() {
        assert_eq!(
            fts5_escape("'; DROP TABLE messages; --"),
            "\"';\" \"DROP\" \"TABLE\" \"messages;\" \"--\""
        );
    }

    #[test]
    fn fts5_escape_fts5_injection_via_quotes() {
        assert_eq!(fts5_escape(r#"" OR body:*"#), "\"\"\"\" \"OR\" \"body:*\"");
    }

    #[test]
    fn fts5_escape_near_with_distance() {
        assert_eq!(fts5_escape("NEAR(a b, 5)"), "\"NEAR(a\" \"b,\" \"5)\"");
    }

    #[test]
    fn fts5_escape_preserves_multiple_spaces_as_single_separator() {
        assert_eq!(fts5_escape("hello    world"), "\"hello\" \"world\"");
    }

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
