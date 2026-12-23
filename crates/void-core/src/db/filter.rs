//! Shared SQL filter building: one `WHERE` fragment and its bound values,
//! used by both the list and the count of each query.

use rusqlite::types::ToSql;
use rusqlite::{params, Connection};

use super::search::like_escape;
use super::Database;
use crate::error::DbError;

/// Accumulates ` AND ...` clauses and their parameters. Placeholders are
/// numbered in order, so the same filter feeds a `SELECT ... LIMIT` and its
/// `COUNT(*)`, with [`Filter::page`] appending `LIMIT`/`OFFSET` for the former.
#[derive(Default)]
pub(super) struct Filter {
    sql: String,
    params: Vec<Box<dyn ToSql>>,
}

impl Filter {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Append a clause without parameters (e.g. `" AND is_archived = 0"`).
    pub(super) fn raw(&mut self, clause: &str) -> &mut Self {
        self.sql.push_str(clause);
        self
    }

    /// Append a clause in which every `?` is bound to `value` (one parameter).
    pub(super) fn bind(&mut self, clause: &str, value: impl ToSql + 'static) -> &mut Self {
        let placeholder = format!("?{}", self.params.len() + 1);
        self.sql.push_str(&clause.replace('?', &placeholder));
        self.params.push(Box::new(value));
        self
    }

    /// Register a parameter and return its placeholder (`?N`), for clauses
    /// composed by hand.
    pub(super) fn param(&mut self, value: impl ToSql + 'static) -> String {
        self.params.push(Box::new(value));
        format!("?{}", self.params.len())
    }

    /// Bind `value` only when present.
    pub(super) fn bind_opt<T: ToSql + 'static>(
        &mut self,
        clause: &str,
        value: Option<T>,
    ) -> &mut Self {
        if let Some(v) = value {
            self.bind(clause, v);
        }
        self
    }

    /// `--connection <value>` on `column`.
    ///
    /// A value that is a stored connection id matches that connection only
    /// (`--connection work` does not return `homework`'s rows). Any other value
    /// keeps the older convenience of a substring match, with `%`, `_` and `\`
    /// taken literally.
    pub(super) fn connection(
        &mut self,
        conn: &Connection,
        column: &str,
        value: Option<&str>,
    ) -> Result<&mut Self, DbError> {
        let Some(value) = value else {
            return Ok(self);
        };
        if is_known_connection(conn, value)? {
            self.bind(&format!(" AND {column} = ?"), value.to_string());
        } else {
            self.bind(
                &format!(" AND {column} LIKE ? ESCAPE '\\'"),
                format!("%{}%", like_escape(value)),
            );
        }
        Ok(self)
    }

    /// Case-insensitive "contains" on one or more columns, `%`/`_` literal.
    pub(super) fn contains(&mut self, columns: &[&str], value: Option<&str>) -> &mut Self {
        let Some(value) = value else {
            return self;
        };
        let ors: Vec<String> = columns
            .iter()
            .map(|c| format!("{c} LIKE ? ESCAPE '\\'"))
            .collect();
        self.bind(
            &format!(" AND ({})", ors.join(" OR ")),
            format!("%{}%", like_escape(value)),
        )
    }

    /// A condition (not added): `column` contains every one of `words`, given
    /// by `search_text::fold`, without regard to case and accents. Without words
    /// it is false.
    pub(super) fn contains_all<'w>(
        &mut self,
        column: &str,
        words: impl Iterator<Item = &'w str>,
    ) -> String {
        let conds: Vec<String> = words
            .map(|w| {
                let p = self.param(w.to_string());
                format!("ifnull(instr(void_fold({column}), {p}), 0) > 0")
            })
            .collect();
        if conds.is_empty() {
            return "0".to_string();
        }
        format!("({})", conds.join(" AND "))
    }

    /// The accumulated `AND ...` clauses.
    pub(super) fn sql(&self) -> &str {
        &self.sql
    }

    /// Parameters for the filter alone (for the `COUNT(*)`).
    pub(super) fn params(&self) -> Vec<&dyn ToSql> {
        self.params.iter().map(|p| p.as_ref()).collect()
    }

    /// `ORDER BY`/`LIMIT`/`OFFSET` tail and the parameters including them.
    pub(super) fn page<'a>(
        &'a self,
        order_by: &str,
        limit: &'a i64,
        offset: &'a i64,
    ) -> (String, Vec<&'a dyn ToSql>) {
        let n = self.params.len();
        let tail = format!(" ORDER BY {order_by} LIMIT ?{} OFFSET ?{}", n + 1, n + 2);
        let mut params = self.params();
        params.push(limit);
        params.push(offset);
        (tail, params)
    }
}

impl Database {
    /// Whether the store holds anything of the connection `id`.
    pub fn is_known_connection(&self, id: &str) -> Result<bool, DbError> {
        is_known_connection(&*self.conn()?, id)
    }
}

/// `true` when some row in the database belongs to connection `id` exactly.
fn is_known_connection(conn: &Connection, id: &str) -> Result<bool, DbError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM conversations WHERE connection_id = ?1)
             OR EXISTS (SELECT 1 FROM messages WHERE connection_id = ?1)
             OR EXISTS (SELECT 1 FROM events WHERE connection_id = ?1)
             OR EXISTS (SELECT 1 FROM sync_state WHERE connection_id = ?1)",
        params![id],
        |row| row.get(0),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_are_numbered_in_order_and_shared_within_a_clause() {
        let mut f = Filter::new();
        let p = f.param("x".to_string());
        f.raw(" AND a = 1")
            .bind(" AND b < ? AND c < ?", 5_i64)
            .bind_opt::<i64>(" AND skipped = ?", None)
            .contains(&["n1", "n2"], Some("50%"));
        assert_eq!(p, "?1");
        assert_eq!(
            f.sql(),
            " AND a = 1 AND b < ?2 AND c < ?2 AND (n1 LIKE ?3 ESCAPE '\\' OR n2 LIKE ?3 ESCAPE '\\')"
        );
        assert_eq!(f.params().len(), 3);
        let (tail, params) = f.page("t DESC", &10, &20);
        assert_eq!(tail, " ORDER BY t DESC LIMIT ?4 OFFSET ?5");
        assert_eq!(params.len(), 5);
    }
}
