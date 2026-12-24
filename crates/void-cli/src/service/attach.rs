//! Files of `void send` and `void reply`: their options, the copy of stdin,
//! and their delivery, in several messages when the service takes one file per
//! message.
//!
//! Connectors, the sync daemon and Messages.app all take the path of a file,
//! so stdin (`--file -`) is copied to `<store>/outgoing/<uuid>/<name>`, owner
//! only. The copy goes when the command ends, a signal included. After a kill,
//! the next void command removes it ([`sweep`]).

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::Args;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};
use void_core::models::{AttachedFile, MessageContent};
use void_core::scheduled::{ScheduledContent, ScheduledFile, ScheduledPart};
use void_core::store::{FrameReader, STDIN_FRAMED_FLAG};

use crate::connectors::{ConnectorPlugin, FileLimits};
use crate::service::guard::{self, AgentContext};
use crate::service::journal;
use crate::service::writes::OutboundResult;
use crate::Command;

/// `--file` value that means stdin.
const STDIN: &str = "-";

/// The files of a message, for `send` and `reply`. The MCP tools have `file`
/// only: their stdin is the MCP connection.
#[derive(Debug, Clone, Default, Args, Deserialize, JsonSchema)]
pub struct FileArgs {
    /// File to attach, or `-` to read it from stdin (with --file-name).
    /// Repeat for several files
    #[arg(long)]
    #[serde(default, deserialize_with = "crate::output::de_list")]
    #[schemars(with = "Option<String>", transform = crate::output::no_schema_default)]
    pub file: Vec<String>,
    /// Name of the file read from stdin, required with `--file -`
    #[arg(long, requires = "file")]
    #[serde(skip)]
    pub file_name: Option<String>,
    /// MIME type of the file read from stdin (default: from its name)
    #[arg(long, requires = "file")]
    #[serde(skip)]
    pub file_type: Option<String>,
    /// See `void_core::store::STDIN_FRAMED_FLAG`.
    #[arg(long, hide = true, requires = "file")]
    #[serde(skip)]
    pub stdin_framed: bool,
}

impl FileArgs {
    pub fn is_empty(&self) -> bool {
        self.file.is_empty()
    }

    fn reads_stdin(&self) -> bool {
        self.file.iter().any(|f| f == STDIN)
    }

    /// Most messages these files can take: how many changes a hook's agent
    /// asks for. `limits` is `None` when the service is not known yet.
    pub fn max_messages(&self, limits: Option<FileLimits>) -> usize {
        let per_message = limits.map_or(1, |l| l.per_message);
        self.file.len().div_ceil(per_message).max(1)
    }

    /// Check the options, before anything is looked up or read. Returns the
    /// name of the file on stdin.
    fn check(&self, agent: &AgentContext) -> anyhow::Result<Option<&str>> {
        if !self.reads_stdin() {
            if self.file_name.is_some() || self.file_type.is_some() {
                anyhow::bail!("--file-name and --file-type are for `--file -` (stdin)");
            }
            return Ok(None);
        }
        if agent.hook.is_some() || agent.mcp {
            guard::refuse!(
                "`--file -` refused: an agent started by a hook or connected through MCP may not \
                 send its stdin"
            );
        }
        if self.file.iter().filter(|f| *f == STDIN).count() > 1 {
            anyhow::bail!("stdin holds one file: `--file -` can be given once per command");
        }
        let name = self
            .file_name
            .as_deref()
            .context("`--file -` needs the name of the file: add --file-name <NAME>")?;
        check_name(name)?;
        if let Some(mime) = &self.file_type {
            check_mime_type(mime)?;
        }
        Ok(Some(name))
    }
}

/// The name comes from the caller and becomes a path: one plain file name.
fn check_name(name: &str) -> anyhow::Result<()> {
    // `:` names a hidden stream of a file on Windows, which refuses the others.
    let forbidden = |c: char| {
        c.is_control()
            || matches!(c, '/' | '\\')
            || cfg!(windows) && matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*')
    };
    if name.trim().is_empty() || matches!(name, "." | "..") || name.contains(forbidden) {
        anyhow::bail!("invalid --file-name {name:?}: give a file name, without any folder");
    }
    if name.len() > 255 {
        anyhow::bail!("invalid --file-name: longer than 255 bytes");
    }
    Ok(())
}

fn check_mime_type(mime: &str) -> anyhow::Result<()> {
    let token = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
    };
    if !mime
        .split_once('/')
        .is_some_and(|(top, sub)| token(top) && token(sub))
    {
        anyhow::bail!("invalid --file-type {mime:?}: expected type/subtype, like image/jpeg");
    }
    Ok(())
}

fn args_of(command: Option<&Command>) -> Option<&FileArgs> {
    match command {
        Some(Command::Send(a)) => Some(&a.files),
        Some(Command::Reply(a)) => Some(&a.files),
        _ => None,
    }
}

/// Check the file options of `command` before it runs, here or on the server
/// of a remote store.
pub fn check_command(command: Option<&Command>) -> anyhow::Result<()> {
    let Some(args) = args_of(command).filter(|a| !a.is_empty()) else {
        return Ok(());
    };
    args.check(&AgentContext::detect())?;
    if args.reads_stdin() && io::IsTerminal::is_terminal(&io::stdin()) {
        anyhow::bail!("`--file -` reads the file from stdin: pipe it, as in `cat FILE | void ...`");
    }
    Ok(())
}

/// The arguments to run `command` on the server of a remote store: a file on
/// stdin is sent so that the server notices when it is cut.
pub fn proxied_args(command: &Command, mut args: Vec<String>) -> Vec<String> {
    let framed = args_of(Some(command)).is_some_and(|a| a.reads_stdin() && !a.stdin_framed);
    if framed && !args.is_empty() {
        // After the name of the command, before a possible `--`.
        args.insert(1, STDIN_FRAMED_FLAG.to_string());
    }
    args
}

/// The files of a message, checked and on disk.
#[derive(Default)]
pub struct Attachments {
    files: Vec<AttachedFile>,
    per_message: usize,
    /// Removes the copy of stdin when it is dropped.
    stdin: Option<Staged>,
}

impl Attachments {
    /// Check the files of `args` against the limits of the service, then copy
    /// stdin to `store`.
    pub async fn prepare(
        args: &FileArgs,
        store: &Path,
        service: &ConnectorPlugin,
        agent: &AgentContext,
    ) -> anyhow::Result<Self> {
        let stdin_name = args.check(agent)?;
        if args.is_empty() {
            return Ok(Self::default());
        }
        let label = service.menu_label.split(" (").next().unwrap_or_default();
        let limits = service
            .files
            .with_context(|| format!("a message on {label} cannot carry a file"))?;

        let mut total = 0;
        for path in args.file.iter().filter(|f| *f != STDIN) {
            let meta = std::fs::metadata(path).with_context(|| format!("cannot read {path}"))?;
            if meta.is_dir() {
                anyhow::bail!("cannot attach {path}: it is a folder");
            }
            total += meta.len();
            let counted = if limits.total { total } else { meta.len() };
            if limits.max_bytes.is_some_and(|max| counted > max) {
                return Err(too_large(path, label, limits));
            }
        }

        let stdin = match stdin_name {
            Some(name) => {
                let room = limits
                    .max_bytes
                    .map(|max| if limits.total { max - total } else { max });
                let (staged, out) = Staged::create(store, name)
                    .with_context(|| format!("cannot copy stdin to {}", store.display()))?;
                let mut attachments = Self {
                    stdin: Some(staged),
                    ..Self::default()
                };
                let copy = copy_stdin(out, room, args.stdin_framed);
                match attachments.or_interrupted(copy).await? {
                    Copied::All(0) => anyhow::bail!("stdin is empty: nothing was sent"),
                    Copied::All(_) => {}
                    Copied::TooLarge => return Err(too_large(name, label, limits)),
                }
                attachments.stdin
            }
            None => None,
        };
        let files = args.file.iter().map(|f| match &stdin {
            Some(staged) if f == STDIN => AttachedFile {
                path: staged.path.clone(),
                mime_type: args.file_type.clone(),
            },
            _ => AttachedFile {
                path: f.into(),
                mime_type: None,
            },
        });
        Ok(Self {
            files: files.collect(),
            per_message: limits.per_message,
            stdin,
        })
    }

    /// `text` with the files attached to it.
    pub fn attach_to(&self, text: MessageContent) -> MessageContent {
        let MessageContent::Text {
            body,
            subject,
            append_signature,
            signature_from,
            cc,
            bcc,
        } = text
        else {
            return text;
        };
        let Some((first, more)) = self.files.split_first() else {
            return MessageContent::Text {
                body,
                subject,
                append_signature,
                signature_from,
                cc,
                bcc,
            };
        };
        MessageContent::File {
            path: first.path.clone(),
            caption: Some(body),
            mime_type: first.mime_type.clone(),
            subject,
            append_signature,
            signature_from,
            cc,
            bcc,
            more_files: more.to_vec(),
        }
    }

    /// Copy the files of `content` to `dir`, for a message that leaves later,
    /// and say what each message to send holds. `dir` is only created for
    /// files; the caller removes it when anything fails.
    pub async fn keep(
        mut self,
        content: MessageContent,
        dir: &Path,
    ) -> anyhow::Result<ScheduledContent> {
        let mut parts = Vec::new();
        let mut copies = Vec::new();
        for message in split(content, self.per_message) {
            let mut files = Vec::new();
            for file in message.files() {
                let path = format!("{}/{}", copies.len(), name_of(&file.path));
                copies.push((file.path.clone(), dir.join(&path)));
                files.push(ScheduledFile {
                    path,
                    mime_type: file.mime_type.clone(),
                });
            }
            parts.push(scheduled_part(message, files));
        }
        if !copies.is_empty() {
            self.or_interrupted(async {
                tokio::task::spawn_blocking(move || keep_copies(&copies)).await?
            })
            .await?;
        }
        Ok(ScheduledContent {
            parts,
            ..Default::default()
        })
    }

    /// Send `content` with `send`, called once per message. Nothing is ever
    /// sent again: the first failure stops the rest, and when messages were
    /// sent before it, the result says which.
    pub async fn deliver<F, Fut>(
        mut self,
        content: MessageContent,
        send: F,
    ) -> anyhow::Result<OutboundResult>
    where
        F: Fn(MessageContent) -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<String>>,
    {
        let asked = self.files.len();
        let messages = split(content, self.per_message);
        let count = messages.len();
        let mut rows: Vec<Value> = Vec::with_capacity(count);
        let mut ids = Vec::new();
        let mut failure = None;
        for (index, message) in messages.into_iter().enumerate() {
            let names: Vec<String> = message.files().iter().map(|f| name_of(&f.path)).collect();
            if failure.is_some() {
                journal::delivery(index, None, Some("not sent: a message before it failed"));
                rows.push(json!({ "files": names, "id": null, "status": "not_sent" }));
                continue;
            }
            match self.or_interrupted(send(message)).await {
                Ok(id) => {
                    if count > 1 {
                        eprintln!(
                            "Message {} of {count} sent (id: {id}): {}",
                            index + 1,
                            names.join(", ")
                        );
                        journal::delivery(index, Some(&id), None);
                    }
                    rows.push(json!({ "files": names, "id": id, "status": "sent" }));
                    ids.push(id);
                }
                // Nothing was sent: a plain failure.
                Err(e) if ids.is_empty() => return Err(e),
                Err(e) => {
                    let e = format!("{e:#}");
                    journal::delivery(index, None, Some(&e));
                    rows.push(json!({
                        "files": names, "id": null, "status": "failed", "error": e,
                    }));
                    failure = Some(e);
                }
            }
        }
        journal::unused_from(count);
        let mut result = OutboundResult::immediate(ids[0].clone());
        if asked > 1 {
            result.failure = failure.map(|e| {
                format!(
                    "{} of {count} messages sent, then: {e}. Do not run the same command again, \
                     it would send the first ones twice: see `messages`",
                    ids.len()
                )
            });
            result.ids = Some(ids);
            result.messages = Some(rows);
        }
        Ok(result)
    }

    /// `work`, or an error when the user or the system stops the command while
    /// there is a copy of stdin to remove.
    async fn or_interrupted<T>(
        &mut self,
        work: impl std::future::Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        let Some(staged) = &mut self.stdin else {
            return work.await;
        };
        tokio::select! {
            result = work => result,
            () = staged.interrupt.wait() => anyhow::bail!(
                "interrupted: check whether the message was sent before you send it again"
            ),
        }
    }
}

/// Most bytes of files void keeps for one scheduled message.
const MAX_KEPT_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Copy each file, for its owner only. On disk when this returns, like the
/// row that will name them.
fn keep_copies(copies: &[(PathBuf, PathBuf)]) -> anyhow::Result<()> {
    let mut room = MAX_KEPT_BYTES;
    for (from, to) in copies {
        let shown = from.display();
        if let Some(parent) = to.parent() {
            create_private_dir(parent)?;
        }
        let source = File::open(from).with_context(|| format!("cannot read {shown}"))?;
        let out = private_file().create_new(true).open(to)?;
        let copied = copy_up_to(source, &out, Some(room))
            .with_context(|| format!("cannot copy {shown} to the store"))?;
        match copied {
            Copied::All(bytes) => room -= bytes,
            Copied::TooLarge => anyhow::bail!(
                "the files are too large to keep until the message leaves: the limit is {}. \
                 Nothing was scheduled",
                shown_size(MAX_KEPT_BYTES)
            ),
        }
        out.sync_all()?;
    }
    Ok(())
}

fn scheduled_part(message: MessageContent, files: Vec<ScheduledFile>) -> ScheduledPart {
    let (text, subject, append_signature, signature_from, cc, bcc) = match message {
        MessageContent::Text {
            body,
            subject,
            append_signature,
            signature_from,
            cc,
            bcc,
        } => (
            Some(body),
            subject,
            append_signature,
            signature_from,
            cc,
            bcc,
        ),
        MessageContent::File {
            caption,
            subject,
            append_signature,
            signature_from,
            cc,
            bcc,
            ..
        } => (caption, subject, append_signature, signature_from, cc, bcc),
    };
    ScheduledPart {
        text,
        files,
        subject,
        append_signature,
        signature_from,
        cc,
        bcc,
    }
}

fn too_large(name: &str, label: &str, limits: FileLimits) -> anyhow::Error {
    let max = shown_size(limits.max_bytes.unwrap_or_default());
    if limits.total {
        anyhow::anyhow!("too large for {label} with {name}: the limit is {max} for all the files of a message. Nothing was sent")
    } else {
        anyhow::anyhow!(
            "{name} is too large for {label}: the limit is {max} per file. Nothing was sent"
        )
    }
}

fn shown_size(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    let mb = if bytes.is_multiple_of(MIB) {
        bytes / MIB
    } else {
        bytes / 1_000_000
    };
    if mb == 1024 {
        "1 GB".into()
    } else {
        format!("{mb} MB")
    }
}

fn name_of(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// One message per `per_message` files, the text with the first.
fn split(content: MessageContent, per_message: usize) -> Vec<MessageContent> {
    let files = content.files();
    if files.len() <= per_message.max(1) {
        return vec![content];
    }
    files
        .chunks(per_message.max(1))
        .enumerate()
        .map(|(index, files)| {
            let mut message = content.clone();
            if let MessageContent::File {
                path,
                caption,
                mime_type,
                more_files,
                ..
            } = &mut message
            {
                *path = files[0].path.clone();
                *mime_type = files[0].mime_type.clone();
                *more_files = files[1..].to_vec();
                if index > 0 {
                    *caption = None;
                }
            }
            message
        })
        .collect()
}

/// Folder of the store with the copies of stdin.
const OUTGOING: &str = "outgoing";
/// Held shared by the commands with a copy there, and exclusively by
/// [`sweep`]. It stays: removing it would let two commands lock two files.
const LOCK: &str = ".lock";

/// A copy of stdin. Dropping it removes it.
struct Staged {
    dir: PathBuf,
    path: PathBuf,
    interrupt: Interrupt,
    _lock: File,
}

impl Staged {
    fn create(store: &Path, name: &str) -> anyhow::Result<(Self, File)> {
        // First: from here on, a signal does not end the process by itself.
        let interrupt = Interrupt::listen()?;
        let root = store.join(OUTGOING);
        create_private_dir(&root)?;
        let lock = open_lock(&root)?;
        lock.lock_shared()?;
        let dir = root.join(uuid::Uuid::new_v4().to_string());
        create_private_dir(&dir)?;
        let staged = Self {
            path: dir.join(name),
            dir,
            interrupt,
            _lock: lock,
        };
        let file = private_file().create_new(true).open(&staged.path)?;
        Ok((staged, file))
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.dir) {
            tracing::warn!(dir = %self.dir.display(), error = %e, "the copy of stdin is not removed");
        }
    }
}

fn open_lock(root: &Path) -> io::Result<File> {
    private_file()
        .create(true)
        .truncate(false)
        .open(root.join(LOCK))
}

fn private_file() -> std::fs::OpenOptions {
    let mut options = File::options();
    options.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Remove the copies left by commands that were killed. Does nothing while a
/// command is sending one: the next command does it.
pub fn sweep(store: &Path) {
    let root = store.join(OUTGOING);
    if !root.is_dir() {
        return;
    }
    let result = (|| -> io::Result<()> {
        let lock = open_lock(&root)?;
        if lock.try_lock().is_err() {
            return Ok(());
        }
        for entry in std::fs::read_dir(&root)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(())
    })();
    if let Err(e) = result {
        eprintln!("[warn] cannot clean {}: {e}", root.display());
    }
}

enum Copied {
    All(u64),
    TooLarge,
}

/// Copy stdin to `out`, up to `max` bytes.
async fn copy_stdin(out: File, max: Option<u64>, framed: bool) -> anyhow::Result<Copied> {
    let (done, result) = tokio::sync::oneshot::channel();
    // Not a thread of the runtime, which waits for its own when it stops: this
    // one can be left waiting for stdin.
    std::thread::Builder::new()
        .name("stdin".into())
        .spawn(move || {
            let stdin = io::stdin().lock();
            let _ = done.send(if framed {
                copy_up_to(FrameReader::new(stdin), out, max)
            } else {
                copy_up_to(stdin, out, max)
            });
        })?;
    result
        .await
        .context("the copy of stdin stopped")?
        .context("cannot read the file from stdin, nothing was sent")
}

fn copy_up_to(from: impl Read, mut out: impl Write, max: Option<u64>) -> io::Result<Copied> {
    // One more byte tells that it is too large.
    let mut from = from.take(max.map_or(u64::MAX, |max| max.saturating_add(1)));
    let copied = io::copy(&mut from, &mut out)?;
    out.flush()?;
    Ok(if max.is_some_and(|max| copied > max) {
        Copied::TooLarge
    } else {
        Copied::All(copied)
    })
}

/// The signals that ask the command to stop.
#[cfg(unix)]
struct Interrupt([tokio::signal::unix::Signal; 3]);

#[cfg(unix)]
impl Interrupt {
    fn listen() -> io::Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        Ok(Self([
            signal(SignalKind::interrupt())?,
            signal(SignalKind::terminate())?,
            signal(SignalKind::hangup())?,
        ]))
    }

    async fn wait(&mut self) {
        let [int, term, hup] = &mut self.0;
        tokio::select! {
            _ = int.recv() => {}
            _ = term.recv() => {}
            _ = hup.recv() => {}
        }
    }
}

#[cfg(windows)]
struct Interrupt(tokio::signal::windows::CtrlC);

#[cfg(windows)]
impl Interrupt {
    fn listen() -> io::Result<Self> {
        Ok(Self(tokio::signal::windows::ctrl_c()?))
    }

    async fn wait(&mut self) {
        self.0.recv().await;
    }
}

#[cfg(test)]
#[path = "attach_tests.rs"]
mod tests;
