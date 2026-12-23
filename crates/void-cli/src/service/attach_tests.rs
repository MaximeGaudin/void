use clap::Parser;

use super::*;

fn parse(line: &str) -> Command {
    let cli = crate::cli::Cli::try_parse_from(line.split(' ')).unwrap();
    cli.command.unwrap()
}

fn files(line: &str) -> FileArgs {
    let line = format!("void send --via slack --to C1 --message x {line}");
    args_of(Some(&parse(&line))).unwrap().clone()
}

fn check(line: &str) -> Result<Option<String>, String> {
    let args = files(line);
    let name = args.check(&AgentContext::default());
    name.map(|n| n.map(String::from)).map_err(|e| e.to_string())
}

#[test]
fn stdin_needs_a_plain_name() {
    assert_eq!(check("--file a.png --file b.png"), Ok(None));
    assert_eq!(
        check("--file - --file-name été.jpg"),
        Ok(Some("été.jpg".into()))
    );
    assert!(check("--file -").unwrap_err().contains("--file-name"));
    assert!(check("--file a --file-name b")
        .unwrap_err()
        .contains("stdin"));
    assert!(check("--file - --file - --file-name b")
        .unwrap_err()
        .contains("once"));
    for name in ["../x", "a/b", "/etc/x", "..", ".", "a\\b", "a\nb", "", " "] {
        let error = check_name(name).unwrap_err().to_string();
        assert!(error.contains("--file-name"), "{name:?}: {error}");
    }
    assert!(check_name(&"a".repeat(256)).is_err());
    assert!(check_name("..hidden.txt").is_ok());
}

#[test]
fn the_type_is_checked() {
    assert!(check("--file - --file-name a --file-type image/svg+xml").is_ok());
    for bad in ["image", "image/", "a/b;x=1", "a/b\r\nX:"] {
        assert!(check_mime_type(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn agents_may_not_send_stdin() {
    let hook = guard::HookAgent {
        name: "h".into(),
        permissions: Ok(Default::default()),
    };
    let hook = AgentContext {
        hook: Some(hook),
        mcp: false,
    };
    let mcp = AgentContext {
        hook: None,
        mcp: true,
    };
    for agent in [hook, mcp] {
        let error = files("--file - --file-name a").check(&agent).unwrap_err();
        assert!(guard::is_refusal(&error), "{error}");
        assert!(files("--file a").check(&agent).is_ok());
    }
    // As the MCP tools read their parameters.
    let args: FileArgs = serde_json::from_value(json!({
        "file": ["a", "b,c"], "file_name": "x", "stdin_framed": true
    }))
    .unwrap();
    assert_eq!(args.file, ["a", "b,c"]);
    assert!(args.file_name.is_none() && !args.stdin_framed);
}

/// `max_actions` of a hook counts messages, not commands.
#[test]
fn a_command_counts_for_the_messages_it_can_send() {
    let count = |line: &str| crate::service::describe::changes(&parse(line)).len();
    let three = "--message x --file a --file b --file c";
    assert_eq!(count("void reply m --message x"), 1);
    assert_eq!(count(&format!("void reply m {three}")), 3);
    assert_eq!(count(&format!("void send --via wa --to 1 {three}")), 3);
    assert_eq!(count(&format!("void send --via slack --to 1 {three}")), 1);
    assert_eq!(count(&format!("void send --via gmail --to 1 {three}")), 1);
}

#[test]
fn a_proxied_stdin_is_framed() {
    let proxied = |line: &str| {
        let args = line.split(' ').skip(1).map(String::from).collect();
        proxied_args(&parse(line), args).join(" ")
    };
    assert_eq!(
        proxied("void reply m --message x --file=- --file-name a"),
        "reply --stdin-framed m --message x --file=- --file-name a"
    );
    let path = "void reply m --message x --file a";
    assert_eq!(format!("void {}", proxied(path)), path);
}

fn message(names: &[&str]) -> (Attachments, MessageContent) {
    let attachments = Attachments {
        files: names
            .iter()
            .map(|n| AttachedFile {
                path: n.into(),
                mime_type: None,
            })
            .collect(),
        per_message: 2,
        stdin: None,
    };
    let content = attachments.attach_to(MessageContent::from_text("hello"));
    (attachments, content)
}

#[tokio::test]
async fn files_are_spread_over_messages_with_the_text_on_the_first() {
    let sent = std::sync::Mutex::new(Vec::new());
    let send = |content: MessageContent| {
        let names: Vec<String> = content.files().iter().map(|f| name_of(&f.path)).collect();
        sent.lock()
            .unwrap()
            .push((names.join("+"), content.text().to_string()));
        let id = format!("id-{}", names[0]);
        async move { Ok(id) }
    };
    let (attachments, content) = message(&["a", "b", "c", "d", "e"]);
    let result = attachments.deliver(content, send).await.unwrap();
    let expected = [("a+b", "hello"), ("c+d", ""), ("e", "")];
    let expected = expected.map(|(n, t)| (n.to_string(), t.to_string()));
    assert_eq!(*sent.lock().unwrap(), expected);
    let envelope = result.cli_envelope();
    assert_eq!(envelope["error"], Value::Null);
    assert_eq!(envelope["data"]["id"], "id-a");
    assert_eq!(envelope["data"]["ids"], json!(["id-a", "id-c", "id-e"]));
    assert_eq!(envelope["data"]["status"], "sent");
}

#[tokio::test]
async fn the_first_failure_stops_the_rest_and_nothing_is_sent_again() {
    let calls = std::sync::Mutex::new(Vec::new());
    let send = |failing: &'static str| {
        let calls = &calls;
        move |content: MessageContent| {
            let name = name_of(&content.files()[0].path);
            calls.lock().unwrap().push(name.clone());
            async move {
                anyhow::ensure!(name != failing, "limit reached");
                Ok(name)
            }
        }
    };
    let (attachments, content) = message(&["a", "b", "c", "d", "e"]);
    let result = attachments.deliver(content, send("c")).await.unwrap();
    assert_eq!(*calls.lock().unwrap(), ["a", "c"]);
    let envelope = result.cli_envelope();
    let error = envelope["error"].as_str().unwrap();
    assert!(
        error.contains("1 of 3") && error.contains("limit reached"),
        "{error}"
    );
    assert_eq!(envelope["data"]["status"], "partial");
    assert_eq!(envelope["data"]["ids"], json!(["a"]));
    let statuses = envelope["data"]["messages"].as_array().unwrap().iter();
    let statuses: Vec<_> = statuses.map(|m| m["status"].as_str().unwrap()).collect();
    assert_eq!(statuses, ["sent", "failed", "not_sent"]);

    // Nothing sent at all: a plain error.
    let (attachments, content) = message(&["a", "b", "c"]);
    let result = attachments.deliver(content, send("a")).await;
    assert_eq!(result.err().unwrap().to_string(), "limit reached");
}

#[tokio::test]
async fn limits_are_checked_before_anything_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    let big = |name: &str, size: u64| {
        let path = dir.path().join(name);
        File::create(&path).unwrap().set_len(size).unwrap();
        path.to_str().unwrap().to_string()
    };
    let prepare = async |via: &str, file: Vec<String>| {
        let args = FileArgs {
            file,
            ..Default::default()
        };
        let plugin = crate::connectors::by_id(via).unwrap();
        let agent = AgentContext::default();
        let result = Attachments::prepare(&args, dir.path(), plugin, &agent).await;
        result.map(|a| a.files.len()).map_err(|e| format!("{e:#}"))
    };
    let mb = 1_000_000;
    let (small, large) = (big("small", mb), big("large.bin", 21 * mb));
    let error = prepare("linkedin", vec![small.clone(), large.clone()]).await;
    let error = error.unwrap_err();
    assert!(
        error.contains("large.bin") && error.contains("20 MB"),
        "{error}"
    );
    assert_eq!(prepare("whatsapp", vec![large.clone(); 2]).await, Ok(2));
    // Gmail: all the files of the message together.
    assert_eq!(prepare("gmail", vec![large.clone()]).await, Ok(1));
    let error = prepare("gmail", vec![large; 2]).await.unwrap_err();
    assert!(error.contains("25 MB for all"), "{error}");
    let error = prepare("reddit", vec![small.clone()]).await.unwrap_err();
    assert!(error.contains("cannot carry a file"), "{error}");
    let error = prepare("slack", vec![small, "/no/such/file".into()]).await;
    assert!(error.unwrap_err().contains("/no/such/file"));
}

#[test]
fn a_copy_stops_at_the_limit() {
    let copy = |size: usize, max| {
        let mut out = Vec::new();
        let copied = copy_up_to(vec![1; size].as_slice(), &mut out, max).unwrap();
        (matches!(copied, Copied::All(_)), out.len())
    };
    assert_eq!(copy(10, Some(10)), (true, 10));
    assert_eq!(copy(1000, Some(10)), (false, 11));
    assert_eq!(copy(1000, None), (true, 1000));
}

#[tokio::test]
async fn a_copy_is_private_and_removed() {
    let store = tempfile::tempdir().unwrap();
    let (staged, out) = Staged::create(store.path(), "a.txt").unwrap();
    drop(out);
    let (dir, path) = (staged.dir.clone(), staged.path.clone());
    assert_eq!(path.file_name().unwrap(), "a.txt");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&path), mode(&dir)), (0o600, 0o700));
        assert_eq!(mode(&store.path().join(OUTGOING)), 0o700);
    }
    // In use: another command leaves it alone.
    sweep(store.path());
    assert!(path.exists());
    drop(staged);
    assert!(!dir.exists());

    // Left by a command that was killed.
    let left = store.path().join(OUTGOING).join("left");
    std::fs::create_dir(&left).unwrap();
    std::fs::write(left.join("a.txt"), "x").unwrap();
    sweep(store.path());
    assert!(!left.exists());
}
