use super::*;

use rusqlite::Connection;

fn column_exists(conn: &Connection, table: &str, column: &str) -> bool {
    conn.prepare(&format!("SELECT {column} FROM {table} LIMIT 0"))
        .is_ok()
}

fn max_version(conn: &Connection) -> i32 {
    conn.query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
        .unwrap()
}

/// Build a database at schema v1 with one conversation and one message.
fn v1_database(path: &std::path::Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL);")
        .unwrap();
    super::schema::MIGRATIONS[0](&conn).unwrap();
    conn.execute_batch(
        "INSERT INTO conversations (id, account_id, external_id, name, kind)
             VALUES ('acme-C1', 'acme', 'C1', 'general', 'channel');
         INSERT INTO messages (id, conversation_id, account_id, external_id, sender, body, timestamp)
             VALUES ('acme-1', 'acme-C1', 'acme', '1', 'alice', 'hello from v1', 1000);",
    )
    .unwrap();
}

#[test]
fn v1_database_migrates_to_current_with_data() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    v1_database(&path);

    let db = Database::open(&path).unwrap();
    assert_eq!(max_version(&db.conn().unwrap()), SCHEMA_VERSION);
    let msg = db.get_message("acme-1").unwrap().expect("message kept");
    assert_eq!(msg.connection_id, "acme");
    assert_eq!(msg.body.as_deref(), Some("hello from v1"));
    let hits = db.search_messages("hello", None, None, 10, true).unwrap();
    assert_eq!(hits.len(), 1, "FTS index survives the migrations");
}

#[test]
fn failed_migration_rolls_back_every_step() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    v1_database(&path);
    // State left by a crash in the old, non-transactional code: v13's column
    // exists although the version says 1. Migration v13 now fails...
    Connection::open(&path)
        .unwrap()
        .execute_batch("ALTER TABLE messages ADD COLUMN is_saved INTEGER NOT NULL DEFAULT 0")
        .unwrap();

    assert!(Database::open(&path).is_err());

    // ...and v2..v12 are rolled back with it: nothing half-applied.
    let conn = Connection::open(&path).unwrap();
    assert_eq!(max_version(&conn), 1);
    assert!(!column_exists(&conn, "messages", "synced_at"));
    assert!(column_exists(&conn, "messages", "account_id"));
}

#[test]
fn concurrent_open_of_fresh_file_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let path = path.clone();
            std::thread::spawn(move || Database::open(&path).map(|_| ()))
        })
        .collect();
    for h in handles {
        h.join().unwrap().unwrap();
    }
    let conn = Connection::open(&path).unwrap();
    assert_eq!(max_version(&conn), SCHEMA_VERSION);
    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM schema_version WHERE version = ?1",
            [SCHEMA_VERSION],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1, "migrations ran once");
}

#[test]
fn newer_schema_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    drop(Database::open(&path).unwrap());
    Connection::open(&path)
        .unwrap()
        .execute(
            "INSERT INTO schema_version (version) VALUES (?1)",
            [SCHEMA_VERSION + 1],
        )
        .unwrap();

    let err = Database::open(&path)
        .err()
        .expect("must refuse")
        .to_string();
    assert!(err.contains("newer"), "{err}");
}

#[test]
fn v19_gives_former_hook_runs_a_status() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL);")
        .unwrap();
    for migration in &super::schema::MIGRATIONS[..18] {
        migration(&conn).unwrap();
    }
    conn.execute_batch(
        "INSERT INTO hook_logs (hook_name, trigger_type, started_at, duration_ms, success, error)
         VALUES ('h', 'schedule', 1, 1, 1, NULL),
                ('h', 'schedule', 2, 1, 0, 'claude timed out after 600s and was killed'),
                ('h', 'schedule', 3, 1, 0, 'claude exited with 1');",
    )
    .unwrap();
    super::schema::MIGRATIONS[18](&conn).unwrap();
    let statuses: Vec<String> = conn
        .prepare("SELECT status FROM hook_logs ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(statuses, ["success", "timeout", "failed"]);
}

/// v24 keeps the counts that were true, and says NULL for the others.
#[test]
fn v24_keeps_what_is_known_of_the_read_state() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL);")
        .unwrap();
    for migration in &super::schema::MIGRATIONS[..23] {
        migration(&conn).unwrap();
    }
    conn.execute_batch(
        r#"INSERT INTO conversations (id, connection_id, connector, external_id, kind, unread_count)
           VALUES ('g', 'g', 'gmail', 'g', 'thread', 1), ('s', 's', 'slack', 's', 'dm', 0),
                  ('l', 'l', 'linkedin', 'l', 'dm', 4);
           INSERT INTO messages (id, conversation_id, connection_id, connector, external_id,
                sender, timestamp, metadata)
           VALUES ('g1', 'g', 'g', 'gmail', 'g1', 'x', 1, '{"unread":true}'),
                  ('g2', 'g', 'g', 'gmail', 'g2', 'x', 2, '{"unread":false}'),
                  ('g3', 'g', 'g', 'gmail', 'g3', 'x', 3, NULL),
                  ('s1', 's', 's', 'slack', 's1', 'x', 1, '{"unread":true}');
           INSERT INTO remote_changes (conversation_id, connection_id, external_id, kind,
                queued_at, rev)
           VALUES ('l', 'l', 'l', 'archive', 1, 'r');"#,
    )
    .unwrap();
    super::schema::MIGRATIONS[23](&conn).unwrap();
    let column = |sql: &str| -> Vec<Option<i64>> {
        let mut stmt = conn.prepare(sql).unwrap();
        let rows = stmt.query_map([], |r| r.get(0)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    };
    assert_eq!(
        column("SELECT unread_count FROM conversations ORDER BY id"),
        [Some(1), Some(4), None]
    );
    assert_eq!(
        column("SELECT is_read FROM messages ORDER BY id"),
        [Some(0), Some(1), None, None]
    );
    assert_eq!(
        column("SELECT message_id = '' AND rev = 'r' FROM remote_changes"),
        [Some(1)]
    );
}

/// The index is filled with the messages that were there before it.
#[test]
fn v26_indexes_the_messages_of_an_older_store() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL);")
        .unwrap();
    for migration in &schema::MIGRATIONS[..25] {
        migration(&conn).unwrap();
    }
    conn.execute_batch(
        r#"INSERT INTO conversations (id, connection_id, connector, external_id, name, kind)
           VALUES ('c', 'x', 'gmail', 'c', 'Hello', 'thread');
           INSERT INTO messages (id, conversation_id, connection_id, connector, external_id,
                                 sender, sender_name, body, timestamp, metadata)
           VALUES ('m1', 'c', 'x', 'gmail', 'm1', 'a@b.c', 'Zoé', 'the R&amp;D team', 1,
                   '{"subject": "Quotation"}'),
                  ('m2', 'c', 'x', 'gmail', 'm2', 'a@b.c', NULL, NULL, 2, '{oops');"#,
    )
    .unwrap();
    schema::run_migrations(&conn).unwrap();
    let count = |query: &str| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM search_index WHERE search_index MATCH ?1",
            [query],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(count(r#""r d" AND quotation AND zoe"#), 1);
    assert_eq!(count("conversation : hello"), 2);
}
