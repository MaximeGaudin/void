use super::{
    cache_is_fresh, failed_recently, invalidate_cached_copies, now_secs, shell_quote_remote_path,
    CacheMeta, SshTarget,
};

#[test]
fn invalidate_marks_the_config_and_the_database_stale() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_secs();
    CacheMeta {
        config_fetched_at: now,
        database_fetched_at: now,
        database_failed_at: now,
        ..Default::default()
    }
    .save(dir.path())
    .unwrap();
    assert!(cache_is_fresh(now, 60));

    invalidate_cached_copies(dir.path()).unwrap();

    let meta = CacheMeta::load(dir.path()).unwrap();
    assert_eq!(meta.database_fetched_at, 0);
    assert_eq!(meta.database_failed_at, 0, "a write proves the host is up");
    assert_eq!(meta.config_fetched_at, 0);
    assert!(!cache_is_fresh(meta.database_fetched_at, 60));
}

/// The refresh wrote its own time over the invalidation: `inbox` listed what
/// had just been archived.
#[test]
fn a_download_begun_before_a_write_is_not_fresh() {
    let dir = tempfile::tempdir().unwrap();
    CacheMeta::default().save(dir.path()).unwrap();
    let started = now_secs();
    invalidate_cached_copies(dir.path()).unwrap();
    let fetched = |started| {
        CacheMeta::update(dir.path(), |m| {
            m.config_fetched("c", started);
            m.database_fetched("/srv", started);
        })
        .unwrap()
    };
    let meta = fetched(started);
    assert_eq!((meta.config_fetched_at, meta.database_fetched_at), (0, 0));
    let meta = fetched(now_secs() + 1);
    assert!(cache_is_fresh(meta.config_fetched_at, 60));
    assert!(cache_is_fresh(meta.database_fetched_at, 60));
}

#[test]
fn invalidate_snapshot_without_meta_is_noop() {
    let dir = tempfile::tempdir().unwrap();
    invalidate_cached_copies(dir.path()).unwrap();
    assert!(CacheMeta::load(dir.path()).is_none());
}

#[test]
fn old_meta_files_still_load() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(".meta.json"),
        r#"{"config_fetched_at": 5, "database_fetched_at": 6}"#,
    )
    .unwrap();
    let meta = CacheMeta::load(dir.path()).unwrap();
    assert_eq!(meta.database_fetched_at, 6);
    assert!(meta.targets.is_none());
}

#[test]
fn failed_recently_is_a_short_window() {
    assert!(!failed_recently(0));
    assert!(failed_recently(now_secs()));
    assert!(!failed_recently(now_secs() - 3600));
}

#[test]
fn remote_path_keeps_tilde_unquoted() {
    assert_eq!(
        shell_quote_remote_path("~/.config/void/config.toml"),
        "~/.config/void/config.toml"
    );
    assert_eq!(shell_quote_remote_path("~/my store/x"), "~/'my store/x'");
    assert_eq!(
        shell_quote_remote_path("/path/with spaces/file"),
        "'/path/with spaces/file'"
    );
}

/// Every argument void sends to the remote shell goes through `shell_quote`;
/// the shell must get back exactly the original bytes.
#[cfg(unix)]
#[test]
fn shell_quote_round_trips_hostile_strings_through_sh() {
    use super::shell_quote;

    for s in [
        "plain",
        "",
        "with space",
        "it's",
        "''",
        "$(touch /tmp/void-pwned)",
        "`id`",
        "a;b && c | d",
        "line1\nline2",
        "~/not-expanded",
        "~",
        "-n",
        "back\\slash",
        "\"double\"",
        "*?[glob]",
        "Société Générale 🎉",
    ] {
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("printf %s {}", shell_quote(s)))
            .output()
            .unwrap();
        assert!(out.status.success(), "{s:?}");
        assert_eq!(String::from_utf8(out.stdout).unwrap(), s, "{s:?}");
    }
}

// Fake ssh integration tests. Every remote operation shells out to the
// PATH-resolved `ssh`, so we drop fake scripts into a tempdir, prepend it to
// PATH, and observe argv, side effects and error surfacing. PATH is
// process-global, so these tests serialize on a shared mutex.
#[cfg(unix)]
#[cfg(test)]
mod fake_ssh_tests {
    use super::SshTarget;

    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    // Serializes PATH mutation across tests in this module.
    static PATH_GUARD: Mutex<()> = Mutex::new(());

    fn write_script(dir: &std::path::Path, name: &str, body: &str) {
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(body.as_bytes()).unwrap();
        f.flush().unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
    }

    /// Run `f` with `dir` prepended to PATH, restoring PATH afterwards.
    fn with_path_prefix<T>(dir: &std::path::Path, f: impl FnOnce() -> T) -> T {
        let _guard = PATH_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let original = std::env::var_os("PATH");
        let mut new_path = std::ffi::OsString::from(dir);
        if let Some(orig) = &original {
            new_path.push(":");
            new_path.push(orig);
        }
        std::env::set_var("PATH", &new_path);
        let result = f();
        match original {
            Some(p) => std::env::set_var("PATH", p),
            None => std::env::remove_var("PATH"),
        }
        result
    }

    fn target(port: u16) -> SshTarget {
        SshTarget {
            host: "fakehost".into(),
            user: Some("bob".into()),
            port,
            identity_file: None,
            control_dir: None,
        }
    }

    /// Number of ssh invocations recorded by a fake that logs one line each.
    fn ssh_calls(dir: &std::path::Path) -> usize {
        std::fs::read_to_string(dir.join("ssh.log"))
            .map(|l| l.lines().count())
            .unwrap_or(0)
    }

    #[test]
    fn run_remote_argv_has_timeouts_keepalive_and_connection_sharing() {
        let dir = tempfile::tempdir().unwrap();
        let argv_log = dir.path().join("ssh-argv.txt");
        // Fake ssh records its argv (one per line) and prints fixed stdout.
        write_script(
            dir.path(),
            "ssh",
            &format!(
                "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{}'\necho REMOTE_OK\nexit 0\n",
                argv_log.display()
            ),
        );
        let control = std::path::PathBuf::from(format!("/tmp/void-cm-{}", std::process::id()));
        let mut t = target(2222);
        t.control_dir = Some(control.clone());

        let out = with_path_prefix(dir.path(), || t.run_remote("echo hi").unwrap());
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "REMOTE_OK");

        let logged = std::fs::read_to_string(&argv_log).unwrap();
        let args: Vec<&str> = logged.lines().collect();
        for option in [
            "BatchMode=yes",
            "StrictHostKeyChecking=accept-new",
            "ConnectTimeout=10",
            "ServerAliveInterval=15",
            "ServerAliveCountMax=2",
            "ControlMaster=auto",
            "ControlPersist=60",
        ] {
            assert!(args.contains(&option), "{option} missing: {args:?}");
        }
        let control_path = format!("ControlPath={}/cm-%C", control.display());
        assert!(args.contains(&control_path.as_str()), "argv: {args:?}");
        let port_idx = args.iter().position(|a| *a == "-p").unwrap();
        assert_eq!(args[port_idx + 1], "2222", "port forwarded as -p value");
        assert!(args.contains(&"bob@fakehost"), "destination present");
        assert_eq!(args.last(), Some(&"echo hi"), "remote command is last arg");
        let _ = std::fs::remove_dir_all(control);
    }

    /// ssh binds `<ControlPath>.<16 random characters>` before renaming it, so
    /// that longer path is the one that must fit in a Unix socket address.
    #[test]
    fn control_socket_path_fits_with_the_ssh_temporary_suffix() {
        let shared = |len: usize| {
            let dir = tempfile::Builder::new()
                .prefix("v")
                .tempdir_in("/tmp")
                .unwrap();
            let base = dir.path().as_os_str().len() + 1;
            let mut t = target(22);
            t.control_dir = Some(dir.path().join("x".repeat(len - base)));
            t.ssh_args().iter().any(|a| a.starts_with("ControlPath"))
        };
        // 42 + "/cm-" + 40 hex digits + "." + 16 characters = 103 bytes.
        assert_eq!(shared(42), cfg!(unix));
        assert!(!shared(43));
    }

    #[test]
    fn long_cache_dir_moves_the_control_socket_to_a_short_directory() {
        let short = std::path::Path::new("/tmp/cache");
        assert_eq!(super::super::control_dir_for(short), short);
        let long = std::path::Path::new("/Users/somebody/.cache/void/remote/store.example.com");
        let dir = super::super::control_dir_for(long);
        assert!(dir.ends_with(".cache/void/ssh"), "{}", dir.display());
    }

    #[test]
    fn long_control_dir_disables_connection_sharing() {
        let mut t = target(22);
        t.control_dir = Some(std::path::PathBuf::from(format!("/tmp/{}", "x".repeat(80))));
        assert!(!t.ssh_args().iter().any(|a| a.starts_with("ControlPath")));
        assert!(t.ssh_args().iter().any(|a| a == "ConnectTimeout=10"));
    }

    #[test]
    fn run_remote_surfaces_nonzero_exit_via_output_status() {
        let dir = tempfile::tempdir().unwrap();
        write_script(
            dir.path(),
            "ssh",
            "#!/bin/sh\necho 'connection refused' 1>&2\nexit 255\n",
        );

        let out = with_path_prefix(dir.path(), || target(22).run_remote("whoami").unwrap());
        assert!(!out.status.success(), "non-zero exit propagated");
        assert!(String::from_utf8_lossy(&out.stderr).contains("connection refused"));
    }

    #[test]
    fn upload_creates_the_directory_and_keeps_awkward_names() {
        let dir = tempfile::tempdir().unwrap();
        local_ssh(dir.path());
        let remote_dir = dir.path().join("staging").join("u 1");
        for name in ["my file.pdf", "devis_signé.pdf", "it's.pdf"] {
            let local = dir.path().join(format!("local-{name}"));
            std::fs::write(&local, name.as_bytes()).unwrap();
            let remote = remote_dir.join(name);

            with_path_prefix(dir.path(), || {
                target(22).upload(&local, remote.to_str().unwrap()).unwrap()
            });

            assert_eq!(std::fs::read(&remote).unwrap(), name.as_bytes(), "{name}");
            let mode = std::fs::metadata(&remote).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "staged file is owner-only: {mode:o}");
        }
    }

    #[test]
    fn upload_surfaces_remote_error() {
        let dir = tempfile::tempdir().unwrap();
        write_script(
            dir.path(),
            "ssh",
            "#!/bin/sh\necho 'disk full' 1>&2\nexit 1\n",
        );
        let local = dir.path().join("my file.pdf");
        std::fs::write(&local, b"x").unwrap();

        let err = with_path_prefix(dir.path(), || {
            target(22)
                .upload(&local, "/remote/my file.pdf")
                .unwrap_err()
        });
        let msg = err.to_string();
        assert!(msg.contains("ssh upload failed"), "msg: {msg}");
        assert!(msg.contains("disk full"), "stderr surfaced: {msg}");
    }

    #[test]
    fn download_is_atomic_and_can_remove_the_source() {
        let dir = tempfile::tempdir().unwrap();
        local_ssh(dir.path());
        let remote = dir.path().join("remote file.bin");
        std::fs::write(&remote, [0u8, 1, 2, 255]).unwrap();
        let local = dir.path().join("out").join("copy.bin");

        with_path_prefix(dir.path(), || {
            target(22)
                .download(remote.to_str().unwrap(), &local, true)
                .unwrap()
        });
        assert_eq!(std::fs::read(&local).unwrap(), [0u8, 1, 2, 255]);
        assert!(!remote.exists(), "source removed after a complete read");

        // A failed download leaves the previous local file and no partial file.
        let err = with_path_prefix(dir.path(), || {
            target(22)
                .download("/no/such/file", &local, false)
                .unwrap_err()
        });
        assert!(err.to_string().contains("download of /no/such/file failed"));
        assert_eq!(std::fs::read(&local).unwrap(), [0u8, 1, 2, 255]);
        let names: Vec<_> = std::fs::read_dir(local.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["copy.bin"]);
    }

    #[test]
    fn cleanup_remote_staging_removes_everything_in_one_session() {
        use crate::store::proxy_files::cleanup_remote_staging;

        let dir = tempfile::tempdir().unwrap();
        write_script(
            dir.path(),
            "ssh",
            &format!(
                "#!/bin/sh\nfor last; do :; done\nprintf '%s\\n' \"$last\" >> '{}'\nexec sh -c \"$last\"\n",
                dir.path().join("ssh.log").display()
            ),
        );
        let staging = dir.path().join("staging");
        let a = staging.join("u1");
        let b = staging.join("u 2");
        let other = staging.join("u3");
        for d in [&a, &b, &other] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("f.pdf"), b"x").unwrap();
        }

        with_path_prefix(dir.path(), || {
            cleanup_remote_staging(
                &target(22),
                &[
                    a.to_string_lossy().into_owned(),
                    b.to_string_lossy().into_owned(),
                ],
            )
        });

        assert!(!a.exists() && !b.exists(), "own upload dirs removed");
        assert!(other.join("f.pdf").exists(), "sibling upload untouched");
        assert_eq!(ssh_calls(dir.path()), 1);
    }

    /// Fake ssh that runs the remote command locally.
    fn local_ssh(dir: &std::path::Path) {
        write_script(
            dir,
            "ssh",
            "#!/bin/sh\nfor last; do :; done\nexec sh -c \"$last\"\n",
        );
    }

    /// A WAL-mode "server" database whose last rows are still in the WAL.
    fn server_db(store: &std::path::Path) -> rusqlite::Connection {
        std::fs::create_dir_all(store).unwrap();
        drop(crate::db::Database::open(&store.join("void.db")).unwrap());
        let conn = rusqlite::Connection::open(store.join("void.db")).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
             CREATE TABLE t(x INTEGER); CREATE TABLE counter(n INTEGER);
             INSERT INTO counter VALUES (0);",
        )
        .unwrap();
        conn
    }

    fn insert(conn: &rusqlite::Connection) {
        conn.execute_batch(
            "BEGIN; INSERT INTO t VALUES (1); UPDATE counter SET n = n + 1; COMMIT;",
        )
        .unwrap();
    }

    fn count(path: &std::path::Path) -> (i64, i64) {
        let conn =
            rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        let counter: i64 = conn
            .query_row("SELECT n FROM counter", [], |r| r.get(0))
            .unwrap();
        (rows, counter)
    }

    #[test]
    fn snapshot_is_one_self_contained_file_including_wal_content() {
        use crate::store::refresh_database_snapshot;

        let dir = tempfile::tempdir().unwrap();
        local_ssh(dir.path());
        let store = dir.path().join("server store");
        let server = server_db(&store);
        insert(&server);
        insert(&server);
        assert!(store.join("void.db-wal").exists(), "rows still in the WAL");
        let cache = dir.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        // Stale sidecars from an older copy must not be paired with the new file.
        std::fs::write(cache.join("void.db-wal"), b"stale").unwrap();

        with_path_prefix(dir.path(), || {
            refresh_database_snapshot(&target(22), store.to_str().unwrap(), &cache).unwrap()
        });

        assert_eq!(count(&cache.join("void.db")), (2, 2));
        assert!(!cache.join("void.db-wal").exists());
        assert!(!cache.join("void.db-shm").exists());
        let leftovers: Vec<_> = std::fs::read_dir(&cache)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n != "void.db")
            .collect();
        assert!(leftovers.is_empty(), "no temp files left: {leftovers:?}");
        let staging: Vec<_> = std::fs::read_dir(store.join("staging")).unwrap().collect();
        assert!(staging.is_empty(), "remote snapshot file deleted");
    }

    #[test]
    fn snapshot_replaces_the_file_so_open_readers_keep_their_copy() {
        use crate::store::refresh_database_snapshot;

        let dir = tempfile::tempdir().unwrap();
        local_ssh(dir.path());
        let store = dir.path().join("store");
        let server = server_db(&store);
        insert(&server);
        let cache = dir.path().join("cache");
        let refresh = || {
            with_path_prefix(dir.path(), || {
                refresh_database_snapshot(&target(22), store.to_str().unwrap(), &cache).unwrap()
            })
        };
        refresh();
        let reader = rusqlite::Connection::open_with_flags(
            cache.join("void.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        insert(&server);
        refresh();
        let old: i64 = reader
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(old, 1, "open reader still sees its own snapshot");
        assert_eq!(count(&cache.join("void.db")), (2, 2));
    }

    #[test]
    fn snapshot_is_consistent_under_a_concurrent_writer() {
        use crate::store::refresh_database_snapshot;
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().unwrap();
        local_ssh(dir.path());
        let store = dir.path().join("store");
        drop(server_db(&store));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let writer = {
            let stop = stop.clone();
            let path = store.join("void.db");
            std::thread::spawn(move || {
                let conn = rusqlite::Connection::open(path).unwrap();
                conn.busy_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                conn.execute_batch("PRAGMA wal_autocheckpoint=20;").unwrap();
                while !stop.load(Ordering::SeqCst) {
                    insert(&conn);
                }
            })
        };
        let cache = dir.path().join("cache");
        for _ in 0..5 {
            with_path_prefix(dir.path(), || {
                refresh_database_snapshot(&target(22), store.to_str().unwrap(), &cache).unwrap()
            });
            let (rows, counter) = count(&cache.join("void.db"));
            assert_eq!(rows, counter, "no torn transaction");
        }
        stop.store(true, Ordering::SeqCst);
        writer.join().unwrap();
    }

    #[test]
    fn snapshot_without_sqlite_tools_falls_back_to_a_checked_file_copy() {
        use crate::store::refresh_database_snapshot;

        let dir = tempfile::tempdir().unwrap();
        // The server lacks sqlite3/python3: the snapshot script exits 3.
        write_script(
            dir.path(),
            "ssh",
            "#!/bin/sh\nfor last; do :; done\ncase \"$last\" in *.backup*) exit 3;; esac\nexec sh -c \"$last\"\n",
        );
        let store = dir.path().join("store");
        let server = server_db(&store);
        insert(&server);
        let cache = dir.path().join("cache");

        with_path_prefix(dir.path(), || {
            refresh_database_snapshot(&target(22), store.to_str().unwrap(), &cache).unwrap()
        });

        assert_eq!(count(&cache.join("void.db")), (1, 1));
        assert!(!cache.join("void.db-wal").exists());
    }

    #[test]
    fn snapshot_rejects_an_older_schema_and_a_missing_database() {
        use crate::store::refresh_database_snapshot;

        let dir = tempfile::tempdir().unwrap();
        local_ssh(dir.path());
        let cache = dir.path().join("cache");

        let missing = dir.path().join("empty");
        std::fs::create_dir_all(&missing).unwrap();
        let err = with_path_prefix(dir.path(), || {
            refresh_database_snapshot(&target(22), missing.to_str().unwrap(), &cache).unwrap_err()
        });
        assert!(err.to_string().contains("no database"), "{err}");

        let old = dir.path().join("old");
        std::fs::create_dir_all(&old).unwrap();
        rusqlite::Connection::open(old.join("void.db"))
            .unwrap()
            .execute_batch(
                "CREATE TABLE schema_version (version INTEGER NOT NULL);
                 INSERT INTO schema_version VALUES (1);",
            )
            .unwrap();
        let err = with_path_prefix(dir.path(), || {
            refresh_database_snapshot(&target(22), old.to_str().unwrap(), &cache).unwrap_err()
        });
        assert!(err.to_string().contains("schema v1"), "{err}");
        assert!(!cache.join("void.db").exists(), "nothing installed");
    }

    /// A client profile in remote mode whose cache lives in `dir/cache`.
    pub(super) fn remote_context(
        dir: &std::path::Path,
        refresh: crate::store::RefreshPolicy,
    ) -> crate::store::ResolvedContext {
        let config = dir.join("client.toml");
        std::fs::write(
            &config,
            format!(
                "[store]\nmode = \"remote\"\n[store.remote]\nhost = \"fakehost\"\nuser = \"bob\"\n\
                 remote_store_path = \"/srv/void\"\n[store.remote.cache]\npath = \"{}\"\n",
                dir.join("cache").display()
            ),
        )
        .unwrap();
        crate::store::ResolvedContext::load(Some(&config), None, refresh, false).unwrap()
    }

    /// Fake ssh for proxied commands: logs each remote command line in
    /// `ssh.log`, answers the target lookup, runs uploads and staging shell
    /// commands locally, and for the `void` command copies its stdin to
    /// `stdin.bin`, prints binary bytes and exits `code`.
    fn proxy_ssh(dir: &std::path::Path, code: i32) {
        write_script(
            dir,
            "ssh",
            &format!(
                "#!/bin/sh\nfor last; do :; done\n\
                 printf '%s' \"$last\" | tr '\\n' ' ' >> '{log}'; echo >> '{log}'\n\
                 case \"$last\" in\n\
                 *'command -v void'*) printf '/home/bob\\n/home/bob/bin/void\\nvoid {ver}\\n'; exit 0;;\n\
                 *'void --config'*) cat > '{stdin}'; printf '\\377\\330\\377\\340'; echo remote-err >&2; exit {code};;\n\
                 *) exec sh -c \"$last\";;\n\
                 esac\n",
                log = dir.join("ssh.log").display(),
                stdin = dir.join("stdin.bin").display(),
                ver = env!("CARGO_PKG_VERSION"),
            ),
        );
    }

    fn null_io() -> crate::store::ProxyStdio {
        crate::store::ProxyStdio {
            stdin: std::process::Stdio::null(),
            stdout: std::process::Stdio::null(),
            stderr: std::process::Stdio::null(),
            framed_stdin: None,
        }
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn proxy_command_streams_io_relays_exit_code_and_invalidates_snapshot() {
        use crate::store::{CacheMeta, ProxyStdio, RefreshPolicy};

        let dir = tempfile::tempdir().unwrap();
        proxy_ssh(dir.path(), 7);
        let ctx = remote_context(dir.path(), RefreshPolicy::ProxyOnly);
        let cache = dir.path().join("cache");
        CacheMeta {
            config_fetched_at: 1,
            database_fetched_at: crate::store::now_secs(),
            ..Default::default()
        }
        .save(&cache)
        .unwrap();

        std::fs::write(dir.path().join("in.txt"), b"prompt from stdin").unwrap();
        let out_path = dir.path().join("out.bin");
        let err_path = dir.path().join("err.txt");
        let io = ProxyStdio {
            stdin: std::fs::File::open(dir.path().join("in.txt"))
                .unwrap()
                .into(),
            stdout: std::fs::File::create(&out_path).unwrap().into(),
            stderr: std::fs::File::create(&err_path).unwrap().into(),
            framed_stdin: None,
        };
        let args = strings(&["hook", "create", "--name", "it's", "--prompt-file", "-"]);
        let code = with_path_prefix(dir.path(), || ctx.proxy_command_with(&args, io).unwrap());

        assert_eq!(code, 7, "remote exit code relayed");
        assert_eq!(std::fs::read(&out_path).unwrap(), [0xff, 0xd8, 0xff, 0xe0]);
        assert_eq!(std::fs::read_to_string(&err_path).unwrap(), "remote-err\n");
        assert_eq!(
            std::fs::read(dir.path().join("stdin.bin")).unwrap(),
            b"prompt from stdin",
            "caller's stdin reaches the remote command"
        );
        let log = std::fs::read_to_string(dir.path().join("ssh.log")).unwrap();
        let main = log.lines().last().unwrap();
        assert!(
            main.contains(
                "void --config /home/bob/.config/void/config.toml \
                 --local-store --store /srv/void hook create --name 'it'\\''s' --prompt-file -"
            ),
            "{main}"
        );
        let meta = CacheMeta::load(&cache).unwrap();
        assert_eq!(meta.database_fetched_at, 0);
        assert_eq!(
            meta.config_fetched_at, 0,
            "`void config add` was proxied too"
        );
    }

    #[test]
    fn proxied_archive_costs_one_ssh_session_once_targets_are_cached() {
        use crate::store::RefreshPolicy;

        let dir = tempfile::tempdir().unwrap();
        proxy_ssh(dir.path(), 0);
        let ctx = remote_context(dir.path(), RefreshPolicy::ProxyOnly);
        let args = strings(&["archive", "m1"]);

        let first = with_path_prefix(dir.path(), || ctx.proxy_command_with(&args, null_io()));
        assert_eq!(first.unwrap(), 0);
        assert_eq!(ssh_calls(dir.path()), 2, "targets lookup + command");

        let second = with_path_prefix(dir.path(), || ctx.proxy_command_with(&args, null_io()));
        assert_eq!(second.unwrap(), 0);
        assert_eq!(ssh_calls(dir.path()), 3, "cached targets: command only");
    }

    #[test]
    fn proxied_send_with_file_uploads_runs_and_cleans_up_in_three_sessions() {
        use crate::store::RefreshPolicy;

        let dir = tempfile::tempdir().unwrap();
        proxy_ssh(dir.path(), 0);
        let store = dir.path().join("srv");
        let ctx = {
            let config = dir.path().join("client.toml");
            std::fs::write(
                &config,
                format!(
                    "[store]\nmode = \"remote\"\n[store.remote]\nhost = \"h\"\n\
                     remote_store_path = \"{}\"\n[store.remote.cache]\npath = \"{}\"\n",
                    store.display(),
                    dir.path().join("cache").display()
                ),
            )
            .unwrap();
            crate::store::ResolvedContext::load(
                Some(&config),
                None,
                RefreshPolicy::ProxyOnly,
                false,
            )
            .unwrap()
        };
        let attachment = dir.path().join("report.pdf");
        std::fs::write(&attachment, b"%PDF").unwrap();
        let args = strings(&[
            "send",
            "--to",
            "a@b.c",
            &format!("--file={}", attachment.display()),
        ]);

        let code = with_path_prefix(dir.path(), || ctx.proxy_command_with(&args, null_io()));
        assert_eq!(code.unwrap(), 0);
        assert_eq!(ssh_calls(dir.path()), 3, "targets + upload + command");
        let log = std::fs::read_to_string(dir.path().join("ssh.log")).unwrap();
        assert!(log.contains("--file="), "{log}");
        // The fake `void` does not run the trap; check the script asks for it.
        assert!(log.contains("trap 'rm -rf "), "{log}");
        let staged: Vec<_> = std::fs::read_dir(store.join("staging")).unwrap().collect();
        assert_eq!(staged.len(), 1, "one per-upload directory was created");
    }

    #[test]
    fn missing_remote_void_is_a_clear_error() {
        use crate::store::RefreshPolicy;

        let dir = tempfile::tempdir().unwrap();
        proxy_ssh(dir.path(), 127);
        let ctx = remote_context(dir.path(), RefreshPolicy::ProxyOnly);
        let err = with_path_prefix(dir.path(), || {
            ctx.proxy_command_with(&strings(&["archive", "m1"]), null_io())
                .unwrap_err()
        });
        assert!(err.to_string().contains("void not found"), "{err}");
        let meta = crate::store::CacheMeta::load(&dir.path().join("cache")).unwrap();
        assert!(meta.targets.is_none(), "cached targets dropped");
    }

    #[test]
    fn remote_status_asks_the_server_instead_of_trusting_the_lock_file() {
        use crate::store::RefreshPolicy;

        let dir = tempfile::tempdir().unwrap();
        // The store has a LOCK left by a crashed daemon, but the server's
        // `void sync --status` (which checks the PID) says it is not running.
        write_script(
            dir.path(),
            "ssh",
            "#!/bin/sh\nfor last; do :; done\ncase \"$last\" in\n\
             *'command -v void'*) printf '/home/bob\\n/home/bob/bin/void\\nvoid 0\\n';;\n\
             *'sync --status'*) printf '{\"daemon\":{\"running\":false,\"location\":\"local\"}}';;\n\
             *'test -f'*) echo running;;\n\
             *) exec sh -c \"$last\";;\nesac\n",
        );
        let ctx = remote_context(dir.path(), RefreshPolicy::ProxyOnly);
        let status = with_path_prefix(dir.path(), || ctx.remote_status().unwrap());
        assert_eq!(status["ssh_reachable"], true);
        assert_eq!(status["remote_daemon_running"], false);
    }

    /// A logging fake ssh that runs every remote command locally.
    fn logging_local_ssh(dir: &std::path::Path) {
        write_script(
            dir,
            "ssh",
            &format!(
                "#!/bin/sh\nfor last; do :; done\nprintf 'x\\n' >> '{}'\nexec sh -c \"$last\"\n",
                dir.join("ssh.log").display()
            ),
        );
    }

    /// Client profile pointing at a "server" config and store in `dir`.
    fn local_server_profile(dir: &std::path::Path, database_ttl: u64) -> std::path::PathBuf {
        let server_cfg = dir.join("server-config.toml");
        std::fs::write(
            &server_cfg,
            "[[connections]]\nid = \"work\"\ntype = \"slack\"\n",
        )
        .unwrap();
        let config = dir.join("client.toml");
        std::fs::write(
            &config,
            format!(
                "[store]\nmode = \"remote\"\n[store.remote]\nhost = \"h\"\n\
                 remote_config_path = \"{}\"\nremote_store_path = \"{}\"\n\
                 [store.remote.cache]\npath = \"{}\"\ndatabase_ttl_secs = {database_ttl}\n",
                server_cfg.display(),
                dir.join("store").display(),
                dir.join("cache").display()
            ),
        )
        .unwrap();
        config
    }

    #[test]
    fn load_refreshes_expired_caches_and_then_uses_them() {
        use crate::store::{RefreshPolicy, ResolvedContext};

        let dir = tempfile::tempdir().unwrap();
        logging_local_ssh(dir.path());
        let server = server_db(&dir.path().join("store"));
        insert(&server);
        let config = local_server_profile(dir.path(), 300);

        let ctx = with_path_prefix(dir.path(), || {
            ResolvedContext::load(Some(&config), None, RefreshPolicy::UseCache, false).unwrap()
        });
        assert!(ctx.is_remote());
        assert_eq!(ctx.config().connections[0].id, "work", "remote config read");
        assert_eq!(ctx.db_path(), dir.path().join("cache").join("void.db"));
        assert_eq!(count(&ctx.db_path()), (1, 1));
        let calls = ssh_calls(dir.path());
        assert_eq!(calls, 2, "config + snapshot");

        // Within both TTLs: no SSH at all.
        with_path_prefix(dir.path(), || {
            ResolvedContext::load(Some(&config), None, RefreshPolicy::UseCache, false).unwrap()
        });
        assert_eq!(ssh_calls(dir.path()), calls);

        // Force refreshes both again.
        insert(&server);
        let ctx = with_path_prefix(dir.path(), || {
            ResolvedContext::load(Some(&config), None, RefreshPolicy::Force, false).unwrap()
        });
        assert_eq!(ssh_calls(dir.path()), calls + 2);
        assert_eq!(count(&ctx.db_path()), (2, 2));
    }

    /// `--store` names another store on the server: its snapshot is not the
    /// one of the default store, fresh or not.
    #[test]
    fn a_snapshot_is_only_used_for_the_store_it_comes_from() {
        use crate::store::{RefreshPolicy, ResolvedContext};

        let dir = tempfile::tempdir().unwrap();
        logging_local_ssh(dir.path());
        insert(&server_db(&dir.path().join("store")));
        let other = dir.path().join("other");
        drop(server_db(&other));
        let config = local_server_profile(dir.path(), 300);
        let load = |store: Option<&str>| {
            with_path_prefix(dir.path(), || {
                ResolvedContext::load(Some(&config), store, RefreshPolicy::UseCache, false)
            })
        };
        assert_eq!(count(&load(None).unwrap().db_path()), (1, 1));
        assert_eq!(count(&load(other.to_str()).unwrap().db_path()), (0, 0));
        assert_eq!(count(&load(None).unwrap().db_path()), (1, 1));

        // Offline too.
        write_script(dir.path(), "ssh", "#!/bin/sh\nexit 255\n");
        assert!(load(other.to_str()).is_err());
        assert_eq!(count(&load(None).unwrap().db_path()), (1, 1));
    }

    #[test]
    fn load_with_a_zero_ttl_refreshes_the_snapshot_every_time() {
        use crate::store::{RefreshPolicy, ResolvedContext};

        let dir = tempfile::tempdir().unwrap();
        logging_local_ssh(dir.path());
        drop(server_db(&dir.path().join("store")));
        let config = local_server_profile(dir.path(), 0);
        for _ in 0..2 {
            with_path_prefix(dir.path(), || {
                ResolvedContext::load(Some(&config), None, RefreshPolicy::UseCache, false).unwrap()
            });
        }
        assert_eq!(ssh_calls(dir.path()), 3, "config once, snapshot twice");
    }

    #[test]
    fn proxy_only_never_touches_ssh_even_without_a_cache() {
        use crate::store::RefreshPolicy;

        let dir = tempfile::tempdir().unwrap();
        logging_local_ssh(dir.path());
        let ctx = with_path_prefix(dir.path(), || {
            remote_context(dir.path(), RefreshPolicy::ProxyOnly)
        });
        assert!(ctx.config().connections.is_empty());
        assert_eq!(ssh_calls(dir.path()), 0);
    }

    #[test]
    fn unreachable_host_without_any_cache_is_an_error() {
        use crate::store::{RefreshPolicy, ResolvedContext};

        let dir = tempfile::tempdir().unwrap();
        write_script(
            dir.path(),
            "ssh",
            "#!/bin/sh\necho 'ssh: connect to host h: Connection timed out' >&2\nexit 255\n",
        );
        let config = local_server_profile(dir.path(), 30);
        let err = with_path_prefix(dir.path(), || {
            ResolvedContext::load(Some(&config), None, RefreshPolicy::UseCache, false).unwrap_err()
        });
        assert!(err.to_string().contains("Connection timed out"), "{err}");
    }

    #[test]
    fn a_failed_upload_removes_the_files_already_staged() {
        use crate::store::proxy_files::{upload_all, StagedUpload};

        let dir = tempfile::tempdir().unwrap();
        logging_local_ssh(dir.path());
        let staging = dir.path().join("staging");
        let good = dir.path().join("a.pdf");
        std::fs::write(&good, b"a").unwrap();
        let uploads = vec![
            StagedUpload {
                local_path: good,
                remote_path: staging.join("u1/a.pdf").to_string_lossy().into_owned(),
            },
            StagedUpload {
                local_path: dir.path().join("missing.pdf"),
                remote_path: staging
                    .join("u2/missing.pdf")
                    .to_string_lossy()
                    .into_owned(),
            },
        ];
        let err = with_path_prefix(dir.path(), || {
            upload_all(&target(22), &uploads).unwrap_err()
        });
        assert!(err.to_string().contains("missing.pdf"), "{err}");
        assert!(!staging.join("u1").exists(), "first upload cleaned up");
    }

    #[test]
    fn failed_refresh_uses_the_stale_copy_without_retrying_at_once() {
        use crate::store::{CacheMeta, RefreshPolicy};

        let dir = tempfile::tempdir().unwrap();
        // An unreachable host: every ssh fails like a connect timeout.
        write_script(
            dir.path(),
            "ssh",
            &format!(
                "#!/bin/sh\nprintf 'x\\n' >> '{}'\necho 'Connection timed out' >&2\nexit 255\n",
                dir.path().join("ssh.log").display()
            ),
        );
        let cache = dir.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("config.toml"), "").unwrap();
        drop(crate::db::Database::open(&cache.join("void.db")).unwrap());
        CacheMeta::default().save(&cache).unwrap();

        let first = with_path_prefix(dir.path(), || {
            remote_context(dir.path(), RefreshPolicy::UseCache)
        });
        assert!(first.is_remote());
        assert_eq!(ssh_calls(dir.path()), 2, "config + database attempted once");

        with_path_prefix(dir.path(), || {
            remote_context(dir.path(), RefreshPolicy::UseCache)
        });
        assert_eq!(
            ssh_calls(dir.path()),
            2,
            "stale copies used, no new attempt"
        );
    }
}

#[cfg(test)]
mod ssh_tests {
    use super::{cache_is_fresh, now_secs, SshTarget};

    #[test]
    fn ssh_destination_with_user() {
        let target = SshTarget {
            host: "homeserver".into(),
            user: Some("alice".into()),
            port: 22,
            identity_file: None,
            control_dir: None,
        };
        assert_eq!(target.destination(), "alice@homeserver");
    }

    #[test]
    fn cache_freshness_respects_ttl() {
        let now = now_secs();
        assert!(cache_is_fresh(now, 30));
        assert!(!cache_is_fresh(now.saturating_sub(60), 30));
        assert!(!cache_is_fresh(now, 0));
        assert!(
            !cache_is_fresh(now + 3600, 30),
            "a timestamp from a clock that was ahead is stale"
        );
    }
}
