//! `hook_logs` queries for `void hook log`, filtered in SQL so `--hook` and
//! `--id` are not limited to the newest `--limit` rows of all hooks.

use rusqlite::{params_from_iter, OptionalExtension, Row};

use crate::db::Database;
use crate::error::DbError;

use super::hook_fs::slugify;
use super::model::HookLog;

const COLUMNS: &str = "id, hook_name, trigger_type, started_at, duration_ms, success, result, \
                       error, message_id, input_prompt, raw_output";

fn row_to_log(row: &Row<'_>) -> rusqlite::Result<HookLog> {
    Ok(HookLog {
        id: row.get(0)?,
        hook_name: row.get(1)?,
        trigger_type: row.get(2)?,
        started_at: row.get(3)?,
        duration_ms: row.get(4)?,
        success: row.get::<_, i32>(5)? != 0,
        result: row.get(6)?,
        error: row.get(7)?,
        message_id: row.get(8)?,
        input_prompt: row.get(9)?,
        raw_output: row.get(10)?,
    })
}

impl Database {
    /// The newest `limit` executions (returned oldest first), of every hook
    /// or only of `hook`.
    ///
    /// `hook` matches a hook name after [`slugify`] (`"Slack Triage"` finds
    /// `slack-triage`); when no logged name matches that way, it matches
    /// names containing it, case-insensitively.
    pub fn list_hook_logs_for(
        &self,
        limit: usize,
        hook: Option<&str>,
    ) -> Result<Vec<HookLog>, DbError> {
        let conn = self.conn()?;
        let names: Option<Vec<String>> = match hook {
            None => None,
            Some(filter) => {
                let mut stmt = conn.prepare("SELECT DISTINCT hook_name FROM hook_logs")?;
                let all = stmt
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Some(matching_names(&all, filter))
            }
        };
        let (filter_sql, mut args): (String, Vec<rusqlite::types::Value>) = match &names {
            None => (String::new(), Vec::new()),
            Some(names) if names.is_empty() => return Ok(Vec::new()),
            Some(names) => (
                format!("WHERE hook_name IN ({})", vec!["?"; names.len()].join(", ")),
                names.iter().cloned().map(Into::into).collect(),
            ),
        };
        args.push((limit.min(i64::MAX as usize) as i64).into());
        let sql = format!(
            "SELECT {COLUMNS} FROM (SELECT * FROM hook_logs {filter_sql} \
             ORDER BY started_at DESC, id DESC LIMIT ?) ORDER BY started_at ASC, id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(args), row_to_log)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Move the executions logged for the hook `from` to the name `to`.
    pub fn rename_hook_logs(&self, from: &str, to: &str) -> Result<usize, DbError> {
        Ok(self.conn()?.execute(
            "UPDATE hook_logs SET hook_name = ?2 WHERE hook_name = ?1",
            [from, to],
        )?)
    }

    /// One execution by id, whatever its age.
    pub fn get_hook_log(&self, id: i64) -> Result<Option<HookLog>, DbError> {
        let conn = self.conn()?;
        let sql = format!("SELECT {COLUMNS} FROM hook_logs WHERE id = ?1");
        Ok(conn.query_row(&sql, [id], row_to_log).optional()?)
    }
}

/// Logged hook names selected by `filter`: same slug first, else substring.
fn matching_names(all: &[String], filter: &str) -> Vec<String> {
    let slug = slugify(filter);
    let exact: Vec<String> = all
        .iter()
        .filter(|n| !slug.is_empty() && slugify(n) == slug)
        .cloned()
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    let needle = filter.to_lowercase();
    all.iter()
        .filter(|n| n.to_lowercase().contains(&needle))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::HookLogInsert;

    fn log(db: &Database, name: &str, started_at: i64) {
        db.insert_hook_log(&HookLogInsert {
            hook_name: name,
            trigger_type: "new_message",
            started_at,
            duration_ms: 1,
            success: true,
            result: None,
            error: None,
            message_id: None,
            input_prompt: None,
            raw_output: None,
        })
        .unwrap();
    }

    fn seeded() -> Database {
        let db = Database::open_in_memory().unwrap();
        log(&db, "digest", 1);
        for t in 0..120 {
            log(&db, "slack-triage", 10 + t);
        }
        log(&db, "mail-triage", 500);
        db
    }

    #[test]
    fn hook_filter_applies_before_the_limit() {
        let db = seeded();
        let digest = db.list_hook_logs_for(100, Some("digest")).unwrap();
        assert_eq!(digest.len(), 1);
        assert_eq!(digest[0].hook_name, "digest");

        let all = db.list_hook_logs_for(100, None).unwrap();
        assert_eq!(all.len(), 100);
        assert_eq!(all.last().unwrap().hook_name, "mail-triage", "newest last");
    }

    #[test]
    fn hook_filter_matches_by_slug_then_substring() {
        let db = seeded();
        let exact = db.list_hook_logs_for(1000, Some("Slack Triage")).unwrap();
        assert_eq!(exact.len(), 120);
        assert!(exact.iter().all(|l| l.hook_name == "slack-triage"));

        let fuzzy = db.list_hook_logs_for(1000, Some("triage")).unwrap();
        assert_eq!(fuzzy.len(), 121);
        assert!(db.list_hook_logs_for(10, Some("nope")).unwrap().is_empty());
    }

    #[test]
    fn get_hook_log_finds_old_entries() {
        let db = seeded();
        let first = db.get_hook_log(1).unwrap().unwrap();
        assert_eq!(first.hook_name, "digest");
        assert!(db.get_hook_log(10_000).unwrap().is_none());
    }
}
