use super::{
    cache_is_fresh, format_remote_scp_path, invalidate_database_snapshot, now_secs, CacheMeta,
    SshTarget,
};

#[test]
fn invalidate_snapshot_marks_database_stale_but_keeps_config() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_secs();
    CacheMeta {
        config_fetched_at: now,
        database_fetched_at: now,
    }
    .save(dir.path())
    .unwrap();
    assert!(cache_is_fresh(now, 60));

    invalidate_database_snapshot(dir.path()).unwrap();

    let meta = CacheMeta::load(dir.path()).unwrap();
    assert_eq!(meta.database_fetched_at, 0);
    assert_eq!(meta.config_fetched_at, now);
    assert!(!cache_is_fresh(meta.database_fetched_at, 60));
}

#[test]
fn invalidate_snapshot_without_meta_is_noop() {
    let dir = tempfile::tempdir().unwrap();
    invalidate_database_snapshot(dir.path()).unwrap();
    assert!(CacheMeta::load(dir.path()).is_none());
}

#[test]
fn scp_path_keeps_tilde_unquoted() {
    assert_eq!(
        format_remote_scp_path("~/.config/void/config.toml"),
        "~/.config/void/config.toml"
    );
}

#[test]
fn scp_path_quotes_spaces() {
    assert_eq!(
        format_remote_scp_path("/path/with spaces/file"),
        "'/path/with spaces/file'"
    );
}

#[test]
fn scp_path_keeps_tilde_for_upload_destination() {
    assert_eq!(
        format_remote_scp_path("~/.local/share/void/staging/uuid-file.pdf"),
        "~/.local/share/void/staging/uuid-file.pdf"
    );
}

// Fake ssh/scp integration tests. `run_remote`, `scp_to` and `scp_from` shell
// out to PATH-resolved `ssh`/`scp`, so we can drop fake scripts into a tempdir,
// prepend it to PATH, and observe argv + error surfacing. PATH is process-global,
// so these tests serialize on a shared mutex.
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
        }
    }

    #[test]
    fn run_remote_argv_includes_destination_and_command() {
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

        let out = with_path_prefix(dir.path(), || target(2222).run_remote("echo hi").unwrap());
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "REMOTE_OK");

        let logged = std::fs::read_to_string(&argv_log).unwrap();
        let args: Vec<&str> = logged.lines().collect();
        // base_ssh_args: -o BatchMode=yes -o StrictHostKeyChecking=accept-new -p <port>
        assert!(args.contains(&"BatchMode=yes"), "argv: {args:?}");
        assert!(
            args.contains(&"StrictHostKeyChecking=accept-new"),
            "argv: {args:?}"
        );
        let port_idx = args.iter().position(|a| *a == "-p").unwrap();
        assert_eq!(args[port_idx + 1], "2222", "port forwarded as -p value");
        assert!(args.contains(&"bob@fakehost"), "destination present");
        assert!(args.contains(&"echo hi"), "remote command is last arg");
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
    fn scp_to_argv_orders_local_then_remote_and_uses_capital_p_port() {
        let dir = tempfile::tempdir().unwrap();
        let argv_log = dir.path().join("scp-argv.txt");
        write_script(
            dir.path(),
            "scp",
            &format!(
                "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{}'\nexit 0\n",
                argv_log.display()
            ),
        );

        let local = dir.path().join("payload.bin");
        std::fs::write(&local, b"data").unwrap();

        with_path_prefix(dir.path(), || {
            target(2200)
                .scp_to(&local, "/remote/dir/payload.bin")
                .unwrap()
        });

        let logged = std::fs::read_to_string(&argv_log).unwrap();
        let args: Vec<&str> = logged.lines().collect();
        // scp uses -P (capital) for port, unlike ssh's -p.
        let p_idx = args.iter().position(|a| *a == "-P").unwrap();
        assert_eq!(args[p_idx + 1], "2200");
        // Last two positionals: local source, then remote dest.
        let last = args.last().unwrap();
        let second_last = &args[args.len() - 2];
        assert_eq!(*second_last, local.to_string_lossy());
        assert_eq!(*last, "bob@fakehost:/remote/dir/payload.bin");
    }

    #[test]
    fn scp_to_uploads_names_with_spaces_and_accents_via_ssh() {
        let dir = tempfile::tempdir().unwrap();
        // Fake ssh runs the remote command locally (stdin passes through).
        write_script(
            dir.path(),
            "ssh",
            "#!/bin/sh\nfor last; do :; done\nexec sh -c \"$last\"\n",
        );
        // SFTP-mode scp would keep shell quotes literally; it must not be used.
        write_script(dir.path(), "scp", "#!/bin/sh\nexit 1\n");

        let remote_dir = dir.path().join("staging");
        std::fs::create_dir_all(&remote_dir).unwrap();
        for name in ["my file.pdf", "devis_signé.pdf", "it's.pdf"] {
            let local = dir.path().join(format!("local-{name}"));
            std::fs::write(&local, name.as_bytes()).unwrap();
            let remote = remote_dir.join(name);

            with_path_prefix(dir.path(), || {
                target(22).scp_to(&local, remote.to_str().unwrap()).unwrap()
            });

            assert_eq!(std::fs::read(&remote).unwrap(), name.as_bytes(), "{name}");
        }
    }

    #[test]
    fn scp_to_ssh_upload_surfaces_remote_error() {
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
                .scp_to(&local, "/remote/my file.pdf")
                .unwrap_err()
        });
        let msg = err.to_string();
        assert!(msg.contains("ssh upload failed"), "msg: {msg}");
        assert!(msg.contains("disk full"), "stderr surfaced: {msg}");
    }

    #[test]
    fn cleanup_remote_staging_removes_file_then_its_dir() {
        use crate::store::proxy_files::cleanup_remote_staging;

        let dir = tempfile::tempdir().unwrap();
        write_script(
            dir.path(),
            "ssh",
            "#!/bin/sh\nfor last; do :; done\nexec sh -c \"$last\"\n",
        );
        let staging = dir.path().join("staging");
        let upload_dir = staging.join("u1");
        let other_dir = staging.join("u2");
        std::fs::create_dir_all(&upload_dir).unwrap();
        std::fs::create_dir_all(&other_dir).unwrap();
        let file = upload_dir.join("my file.pdf");
        std::fs::write(&file, b"x").unwrap();
        std::fs::write(other_dir.join("b.pdf"), b"y").unwrap();

        with_path_prefix(dir.path(), || {
            cleanup_remote_staging(
                &target(22),
                &[file.to_string_lossy().into_owned()],
                &[upload_dir.to_string_lossy().into_owned()],
            )
        });

        assert!(!upload_dir.exists(), "own upload dir removed");
        assert!(other_dir.join("b.pdf").exists(), "sibling upload untouched");
        assert!(staging.exists(), "staging root kept");
    }

    #[test]
    fn scp_to_surfaces_error_when_fake_exits_nonzero() {
        let dir = tempfile::tempdir().unwrap();
        write_script(
            dir.path(),
            "scp",
            "#!/bin/sh\necho 'permission denied' 1>&2\nexit 1\n",
        );
        let local = dir.path().join("f.bin");
        std::fs::write(&local, b"x").unwrap();

        let err = with_path_prefix(dir.path(), || {
            target(22).scp_to(&local, "/remote/f.bin").unwrap_err()
        });
        let msg = err.to_string();
        assert!(msg.contains("scp failed"), "msg: {msg}");
        assert!(msg.contains("permission denied"), "stderr surfaced: {msg}");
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
        // Fake scp copies `host:path` to the local destination.
        write_script(
            dir.path(),
            "scp",
            "#!/bin/sh\nn=$#; i=0\nfor a; do i=$((i+1)); [ $i -eq $((n-1)) ] && src=\"$a\"; dst=\"$a\"; done\ncp \"${src#*:}\" \"$dst\"\n",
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

    /// Fake ssh for proxied commands: answers the target lookup, records each
    /// remote command line in `ssh.log`, copies its stdin to `stdin.bin`,
    /// prints binary bytes and exits 7.
    fn proxy_ssh(dir: &std::path::Path) {
        write_script(
            dir,
            "ssh",
            &format!(
                "#!/bin/sh\nfor last; do :; done\nprintf '%s\\n' \"$last\" >> '{log}'\n\
                 case \"$last\" in\n\
                 *'command -v void'*) printf '/home/bob\\n/home/bob/bin/void\\nvoid {ver}\\n'; exit 0;;\n\
                 *'printf %s \"$HOME\"'*) printf /home/bob; exit 0;;\n\
                 *) cat > '{stdin}'; printf '\\377\\330\\377\\340'; echo remote-err >&2; exit 7;;\n\
                 esac\n",
                log = dir.join("ssh.log").display(),
                stdin = dir.join("stdin.bin").display(),
                ver = env!("CARGO_PKG_VERSION"),
            ),
        );
    }

    #[test]
    fn proxy_command_streams_io_relays_exit_code_and_invalidates_snapshot() {
        use crate::store::{CacheMeta, ProxyStdio, RefreshPolicy};

        let dir = tempfile::tempdir().unwrap();
        proxy_ssh(dir.path());
        let ctx = remote_context(dir.path(), RefreshPolicy::ProxyOnly);
        let cache = dir.path().join("cache");
        CacheMeta {
            config_fetched_at: 1,
            database_fetched_at: crate::store::now_secs(),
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
        };
        let args: Vec<String> = ["hook", "create", "--name", "it's", "--prompt-file", "-"]
            .into_iter()
            .map(String::from)
            .collect();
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
            main.ends_with(
                "/home/bob/bin/void --config /home/bob/.config/void/config.toml \
                 --local-store --store /srv/void hook create --name 'it'\\''s' --prompt-file -"
            ),
            "{main}"
        );
        assert_eq!(CacheMeta::load(&cache).unwrap().database_fetched_at, 0);
    }

    #[test]
    fn execute_proxy_uploads_runs_mkdir_then_scp_in_order() {
        use crate::store::proxy_files::{execute_proxy_uploads, StagedUpload};

        let dir = tempfile::tempdir().unwrap();
        let order_log = dir.path().join("order.txt");
        // ssh handles the mkdir -p staging step; record that it ran.
        write_script(
            dir.path(),
            "ssh",
            &format!(
                "#!/bin/sh\nprintf 'ssh\\n' >> '{}'\nexit 0\n",
                order_log.display()
            ),
        );
        write_script(
            dir.path(),
            "scp",
            &format!(
                "#!/bin/sh\nprintf 'scp\\n' >> '{}'\nexit 0\n",
                order_log.display()
            ),
        );

        let local = dir.path().join("attach.pdf");
        std::fs::write(&local, b"pdf").unwrap();
        let uploads = vec![StagedUpload {
            local_path: local,
            remote_path: "/store/staging/x/attach.pdf".into(),
        }];

        with_path_prefix(dir.path(), || {
            execute_proxy_uploads(&target(22), &uploads).unwrap();
        });

        let order = std::fs::read_to_string(&order_log).unwrap();
        let steps: Vec<&str> = order.lines().collect();
        // ensure_remote_dir (ssh mkdir) must precede the scp upload.
        assert_eq!(steps.first(), Some(&"ssh"), "mkdir before scp: {steps:?}");
        assert!(steps.contains(&"scp"), "scp upload ran: {steps:?}");
        let ssh_pos = steps.iter().position(|s| *s == "ssh").unwrap();
        let scp_pos = steps.iter().position(|s| *s == "scp").unwrap();
        assert!(ssh_pos < scp_pos, "staging mkdir precedes scp: {steps:?}");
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
        };
        assert_eq!(target.destination(), "alice@homeserver");
    }

    #[test]
    fn cache_freshness_respects_ttl() {
        let now = now_secs();
        assert!(cache_is_fresh(now, 30));
        assert!(!cache_is_fresh(now.saturating_sub(60), 30));
        assert!(!cache_is_fresh(now, 0));
    }
}
