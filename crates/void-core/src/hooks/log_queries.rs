//! `hook_logs` queries for `void hook log`, filtered in SQL so `--hook` and
//! `--id` are not limited to the newest `--limit` rows of all hooks.

use rusqlite::{params_from_iter, OptionalExtension, Row};

use crate::db::Database;
use crate::error::DbError;

use super::hook_fs::slugify;
use super::model::{HookLog, RunStatus};

const COLUMNS: &str = "id, run_id, hook_name, trigger_type, started_at, duration_ms, status, \
                       result, error, message_id";

fn row_to_log(row: &Row<'_>) -> rusqlite::Result<HookLog> {
    let status = RunStatus::parse(&row.get::<_, String>(6)?);
    Ok(HookLog {
        id: row.get(0)?,
        run_id: row.get(1)?,
        hook_name: row.get(2)?,
        trigger_type: row.get(3)?,
        started_at: row.get(4)?,
        duration_ms: row.get(5)?,
        status,
        success: status == RunStatus::Success,
        result: row.get(7)?,
        error: row.get(8)?,
        message_id: row.get(9)?,
        input_prompt: row.get(10)?,
        raw_output: row.get(11)?,
    })
}

/// Which executions [`Database::list_hook_logs`] returns.
#[derive(Debug, Clone, Copy, Default)]
pub struct HookLogQuery<'a> {
    pub limit: usize,
    /// Only this hook: a name compared after [`slugify`] (`"Slack Triage"`
    /// finds `slack-triage`); when no logged name matches that way, names
    /// containing it, case-insensitively.
    pub hook: Option<&'a str>,
    /// Only executions older than this log ID.
    pub before: Option<i64>,
    /// Read `input_prompt` and `raw_output` too (up to several MB each).
    pub full: bool,
}

impl Database {
    /// Executions, the newest first.
    pub fn list_hook_logs(&self, query: &HookLogQuery<'_>) -> Result<Vec<HookLog>, DbError> {
        let conn = self.conn()?;
        let mut filter = String::from("1 = 1");
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(hook) = query.hook {
            let mut stmt = conn.prepare("SELECT DISTINCT hook_name FROM hook_logs")?;
            let all = stmt
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            let names = matching_names(&all, hook);
            filter += &format!(" AND hook_name IN ({})", vec!["?"; names.len()].join(", "));
            args.extend(names.into_iter().map(Into::into));
        }
        if let Some(id) = query.before {
            filter += " AND id < ?";
            args.push(id.into());
        }
        args.push((query.limit.min(i64::MAX as usize) as i64).into());
        let texts = if query.full {
            "input_prompt, raw_output"
        } else {
            "NULL, NULL"
        };
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS}, {texts} FROM hook_logs WHERE {filter} ORDER BY id DESC LIMIT ?"
        ))?;
        let rows = stmt
            .query_map(params_from_iter(args), row_to_log)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Move the executions logged for the hook `from` to the name `to`. Their
    /// actions follow: they belong to the run, not to the name.
    pub fn rename_hook_logs(&self, from: &str, to: &str) -> Result<usize, DbError> {
        Ok(self.conn()?.execute(
            "UPDATE hook_logs SET hook_name = ?2 WHERE hook_name = ?1",
            [from, to],
        )?)
    }

    /// One execution by id, whatever its age.
    pub fn get_hook_log(&self, id: i64) -> Result<Option<HookLog>, DbError> {
        let conn = self.conn()?;
        let sql =
            format!("SELECT {COLUMNS}, input_prompt, raw_output FROM hook_logs WHERE id = ?1");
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

    fn list(db: &Database, limit: usize, hook: Option<&str>) -> Vec<HookLog> {
        db.list_hook_logs(&HookLogQuery {
            limit,
            hook,
            ..Default::default()
        })
        .unwrap()
    }

    #[test]
    fn hook_filter_applies_before_the_limit() {
        let db = seeded();
        let digest = list(&db, 100, Some("digest"));
        assert_eq!(digest.len(), 1);
        assert_eq!(digest[0].hook_name, "digest");

        let all = list(&db, 100, None);
        assert_eq!(all.len(), 100);
        assert_eq!(all[0].hook_name, "mail-triage", "newest first");
        let next = db
            .list_hook_logs(&HookLogQuery {
                limit: 100,
                before: all.last().map(|l| l.id),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(next.len(), 22);
        assert_eq!(next.last().unwrap().hook_name, "digest");
    }

    #[test]
    fn hook_filter_matches_by_slug_then_substring() {
        let db = seeded();
        let exact = list(&db, 1000, Some("Slack Triage"));
        assert_eq!(exact.len(), 120);
        assert!(exact.iter().all(|l| l.hook_name == "slack-triage"));

        let fuzzy = list(&db, 1000, Some("triage"));
        assert_eq!(fuzzy.len(), 121);
        assert!(list(&db, 10, Some("nope")).is_empty());
    }

    #[test]
    fn get_hook_log_finds_old_entries() {
        let db = seeded();
        let first = db.get_hook_log(1).unwrap().unwrap();
        assert_eq!(first.hook_name, "digest");
        assert!(db.get_hook_log(10_000).unwrap().is_none());
    }
}
