//! FTS5 search and query escaping for messages.

use tracing::debug;

use super::messages::DEDUP_CONTEXT_CLAUSE_ALIASED;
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

/// Build the "conversation name contains every term" predicate.
///
/// Returns `m.conversation_id IN (SELECT id FROM conversations WHERE name LIKE ?a
/// AND name LIKE ?b ...)` and the bound patterns. `LIKE` is case-insensitive for
/// ASCII in SQLite.
fn conversation_name_match_sql(terms: &[&str], next_param: usize) -> (String, Vec<String>) {
    if terms.is_empty() {
        return (String::new(), Vec::new());
    }
    let conds: Vec<String> = (0..terms.len())
        .map(|i| format!("c.name LIKE ?{} ESCAPE '\\'", next_param + i))
        .collect();
    let clause = format!(
        "m.conversation_id IN (SELECT c.id FROM conversations c WHERE {})",
        conds.join(" AND ")
    );
    let patterns = terms
        .iter()
        .map(|t| format!("%{}%", like_escape(t)))
        .collect();
    (clause, patterns)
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
        let terms: Vec<&str> = query.split_whitespace().collect();
        let escaped = fts5_escape(query);
        let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(escaped)];

        // `MATCH` cannot sit under an `OR` in a WHERE clause, so the FTS hits are
        // materialised first and the union is expressed on `messages`.
        let mut match_clause = String::from("m.rowid IN (SELECT rid FROM fts)");
        let (name_clause, name_patterns) = conversation_name_match_sql(&terms, 2);
        if !name_clause.is_empty() {
            match_clause = format!("({match_clause} OR {name_clause})");
            for pattern in name_patterns {
                param_values.push(Box::new(pattern));
            }
        }

        let mut where_sql = format!(" WHERE {match_clause}");
        if !include_muted {
            where_sql.push_str(" AND NOT EXISTS (SELECT 1 FROM conversations c WHERE c.id = m.conversation_id AND c.is_muted = 1)");
        }
        if dedup_context {
            where_sql.push_str(DEDUP_CONTEXT_CLAUSE_ALIASED);
        }
        if let Some(acct) = connection_filter {
            let (clause, value) = super::filter::connection_clause(
                &conn,
                "m.connection_id",
                acct,
                param_values.len() + 1,
            )?;
            where_sql.push_str(&clause);
            param_values.push(Box::new(value));
        }
        if let Some(conn_type) = connector_filter {
            where_sql.push_str(&format!(" AND m.connector = ?{}", param_values.len() + 1));
            param_values.push(Box::new(conn_type.to_string()));
        }

        const FTS_CTE: &str = "WITH fts(rid, score) AS MATERIALIZED (
                SELECT rowid, bm25(messages_fts) FROM messages_fts WHERE messages_fts MATCH ?1
             ) ";
        let count_sql = format!("{FTS_CTE}SELECT COUNT(*) FROM messages m{where_sql}");
        let sql = format!(
            "{FTS_CTE}SELECT m.id, m.conversation_id, m.connection_id, m.connector, m.external_id, m.sender, m.sender_name, m.sender_avatar_url, m.body, m.timestamp, m.synced_at, m.is_archived, m.reply_to_id, m.media_type, m.metadata, m.context_id, m.is_saved
             FROM messages m
             LEFT JOIN fts ON fts.rid = m.rowid{where_sql}
             ORDER BY fts.score IS NULL, fts.score, m.timestamp DESC, m.id DESC
             LIMIT ?{} OFFSET ?{}",
            param_values.len() + 1,
            param_values.len() + 2
        );

        let count_params_ref: Vec<&dyn rusqlite::types::ToSql> =
            param_values.iter().map(|p| p.as_ref()).collect();
        let total: i64 = conn
            .prepare(&count_sql)?
            .query_row(count_params_ref.as_slice(), |row| row.get(0))?;

        param_values.push(Box::new(limit));
        param_values.push(Box::new(offset));
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            param_values.iter().map(|p| p.as_ref()).collect();
        let mut stmt = conn.prepare(&sql)?;
        let results: Vec<Message> = stmt
            .query_map(params_ref.as_slice(), row::row_to_message)?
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
