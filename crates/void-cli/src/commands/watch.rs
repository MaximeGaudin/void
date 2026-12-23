//! `void watch`: the changes of the store as they happen, for a client.
//!
//! The triggers of `void_core::db::changes` log every change, whichever void
//! process makes it. This command reads the log from a position and prints it.
//! It looks four times a second at a counter SQLite keeps in shared memory
//! (`PRAGMA data_version`), and reads the log only when it moved: no
//! notification to miss, the same on every system, and next to nothing when
//! idle. No lock nor transaction is held between two reads, nor while a slow
//! client takes its lines.

use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::Args;
use serde_json::{json, Value};
use tracing::debug;
use void_core::config::VoidConfig;
use void_core::db::{Change, Changes, Database, CHANGE_TYPES, RESET};
use void_core::sync::SUPERVISOR_STATUS_KEY;

use crate::service::guard::not_found;
use crate::service::reads;

/// Time between two looks at the counter.
const POLL: Duration = Duration::from_millis(250);
/// Changes read at once.
const BATCH: usize = 500;
/// How long the database may stay unreadable: it is being replaced, or
/// `void sync clear` is making a new one.
const REOPEN_FOR: Duration = Duration::from_secs(60);

#[derive(Debug, Args)]
pub struct WatchArgs {
    /// Start after this `seq`: what happened since comes first
    #[arg(long, value_name = "SEQ")]
    pub since: Option<i64>,
    #[arg(long, help = crate::output::CONNECTOR_FILTER_HELP, value_parser = crate::output::connector_arg)]
    pub connector: Option<String>,
    /// Filter by connection (partial match on connection_id)
    #[arg(long)]
    pub connection: Option<String>,
    /// Only this conversation (ID)
    #[arg(long)]
    pub conversation: Option<String>,
    /// Only these types of changes (repeat or comma-separate)
    #[arg(long = "type", value_name = "TYPE", value_delimiter = ',', value_parser = CHANGE_TYPES.to_vec())]
    pub types: Vec<String>,
    /// Add the message, the conversation or the sync status, as it is now
    #[arg(long)]
    pub full: bool,
    /// Seconds without any line before a `ping`
    #[arg(long, value_name = "SECONDS", default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..=3600))]
    pub ping: u64,
}

pub fn run(args: &WatchArgs) -> anyhow::Result<()> {
    debug!(?args, "watch");
    let ctx = crate::context::get();
    // Creates or migrates the store when needed; what follows only reads.
    let db = crate::context::open_db()?;
    let filter = Filter::new(args, &db, ctx.config())?;
    drop(db);
    let mut watch = Watch {
        store: Store {
            path: ctx.db_path(),
            open: &|| Ok(ctx.open_database_readonly()?),
            current: None,
        },
        filter,
        ping: Duration::from_secs(args.ping),
        out: io::stdout().lock(),
        gone: &stdout_reader_is_gone,
    };
    match watch.follow(args.since) {
        // The client left: nobody to tell.
        Err(e) if is_closed(&e) => Ok(()),
        other => other,
    }
}

fn is_closed(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == ErrorKind::BrokenPipe)
}

/// Whether nobody reads stdout any more, known without writing to it: over
/// SSH, this ends the command as soon as the connection is closed, not at the
/// next ping.
#[cfg(unix)]
fn stdout_reader_is_gone() -> bool {
    let mut fd = libc::pollfd {
        fd: libc::STDOUT_FILENO,
        // macOS says nothing of a closed pipe unless asked for something.
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: one valid `pollfd`, and no wait.
    let ready = unsafe { libc::poll(&mut fd, 1, 0) };
    ready > 0 && fd.revents & (libc::POLLERR | libc::POLLHUP) != 0
}

/// The next line, a ping at the latest, tells.
#[cfg(not(unix))]
fn stdout_reader_is_gone() -> bool {
    false
}

/// What the options leave in.
struct Filter {
    connector: Option<String>,
    connection: Option<Connection>,
    conversation: Option<String>,
    types: Vec<String>,
    /// Connector of each configured connection, for the changes that do not
    /// know it.
    connectors: Vec<(String, String)>,
    /// Add the object to each line.
    full: bool,
}

enum Connection {
    Exactly(String),
    Containing(String),
}

impl Filter {
    fn new(args: &WatchArgs, db: &Database, config: &VoidConfig) -> anyhow::Result<Self> {
        if let Some(id) = &args.conversation {
            if db.get_conversation(id)?.is_none() {
                return Err(not_found(format!("Conversation not found: {id}")));
            }
        }
        let configured = config.connections.iter();
        let connectors: Vec<_> = configured
            .map(|c| (c.id.clone(), c.connector_type.to_string()))
            .collect();
        // As the read commands do: an exact id, else a part of it.
        let connection = args.connection.as_ref().map(|value| {
            let known = connectors.iter().any(|(id, _)| id == value)
                || db.is_known_connection(value).unwrap_or(false);
            if known {
                Connection::Exactly(value.clone())
            } else {
                Connection::Containing(value.to_lowercase())
            }
        });
        Ok(Self {
            connector: args.connector.clone(),
            connection,
            conversation: args.conversation.clone(),
            types: args.types.clone(),
            connectors,
            full: args.full,
        })
    }

    fn connector_of<'a>(&'a self, change: &'a Change) -> Option<&'a str> {
        let known = |id: &String| {
            let found = self.connectors.iter().find(|(known, _)| known == id);
            found.map(|(_, connector)| connector.as_str())
        };
        change
            .connector
            .as_deref()
            .or_else(|| change.connection_id.as_ref().and_then(known))
    }

    fn keeps(&self, change: &Change) -> bool {
        let reset = change.kind == RESET;
        // A reset that does not say of what is about everything.
        let connector = match (&self.connector, self.connector_of(change)) {
            (Some(wanted), Some(connector)) => wanted == connector,
            (Some(_), None) => reset,
            (None, _) => true,
        };
        let connection = match (&self.connection, &change.connection_id) {
            (Some(Connection::Exactly(wanted)), Some(id)) => wanted == id,
            (Some(Connection::Containing(part)), Some(id)) => id.to_lowercase().contains(part),
            (Some(_), None) => reset,
            (None, _) => true,
        };
        let conversation =
            self.conversation.is_none() || self.conversation == change.conversation_id;
        let kind = self.types.is_empty() || self.types.contains(&change.kind);
        connector && connection && (reset || conversation && kind)
    }

    /// `{"seq", "type", ...}` with the ids that apply.
    fn line(&self, db: &Database, change: &Change) -> anyhow::Result<Value> {
        let mut line = json!({ "seq": change.seq, "type": change.kind });
        for (key, id) in [
            ("message_id", &change.message_id),
            ("conversation_id", &change.conversation_id),
        ] {
            if let Some(id) = id {
                line[key] = json!(id);
            }
        }
        if change.kind == RESET {
            return Ok(line);
        }
        line["connector"] = json!(self.connector_of(change));
        line["connection_id"] = json!(change.connection_id);
        if !self.full {
            return Ok(line);
        }
        if let Some(id) = &change.message_id {
            let mut message = db.get_message_exact(id)?;
            let rows = reads::message_rows(db, message.as_mut_slice(), false)?;
            line["message"] = json!(rows.first());
        } else if let Some(id) = &change.conversation_id {
            line["conversation"] = json!(db.get_conversation(id)?);
        } else if let Some(id) = &change.connection_id {
            line["status"] = json!(db.get_sync_state(id, SUPERVISOR_STATUS_KEY)?);
        }
        Ok(line)
    }
}

/// The database, opened again when its file is replaced: this process would
/// otherwise keep reading the former one.
struct Store<'a> {
    path: PathBuf,
    open: &'a dyn Fn() -> anyhow::Result<Database>,
    current: Option<Open>,
}

struct Open {
    db: Database,
    id: FileId,
    /// Counter of commits when the log was last read to its end.
    seen: Option<i64>,
}

/// Device and number of the database file and of its shared memory.
type FileId = [Option<(u64, u64)>; 2];

#[cfg(unix)]
fn file_id(path: &Path) -> FileId {
    use std::os::unix::fs::MetadataExt;
    let id = |path: &Path| std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()));
    let mut shared = path.as_os_str().to_os_string();
    shared.push("-shm");
    [id(path), id(Path::new(&shared))]
}

/// Windows does not replace a file that is open.
#[cfg(not(unix))]
fn file_id(_: &Path) -> FileId {
    [None, None]
}

impl Store<'_> {
    fn get(&mut self) -> anyhow::Result<&mut Open> {
        let open = match self.current.take() {
            Some(open) if open.id == file_id(&self.path) => open,
            former => {
                if former.is_some() {
                    debug!("the database was replaced");
                }
                drop(former);
                let db = (self.open)()?;
                // The first read creates the shared memory.
                db.data_version()?;
                let id = file_id(&self.path);
                let seen = None;
                Open { db, id, seen }
            }
        };
        Ok(self.current.insert(open))
    }
}

struct Watch<'a, W: Write> {
    store: Store<'a>,
    filter: Filter,
    ping: Duration,
    out: W,
    /// Whether the client left, known without writing.
    gone: &'a dyn Fn() -> bool,
}

impl<W: Write> Watch<'_, W> {
    /// Print what follows `since`, or what happens from now on, until the
    /// client leaves.
    fn follow(&mut self, since: Option<i64>) -> anyhow::Result<()> {
        let mut position = match since {
            Some(seq) => seq,
            None => self.store.get()?.db.last_change()?,
        };
        // Says that the watch is on, and from where it can be taken up.
        self.print(&json!({ "seq": position, "type": "ping" }))?;
        let mut last_line = Instant::now();
        let mut failing_since: Option<Instant> = None;
        loop {
            match self.lines(&mut position) {
                Ok(lines) => {
                    failing_since = None;
                    if !lines.is_empty() {
                        for line in &lines {
                            self.print(line)?;
                        }
                        last_line = Instant::now();
                    }
                }
                Err(e) => {
                    debug!(error = %e, "cannot read the changes");
                    self.store.current = None;
                    if failing_since.get_or_insert_with(Instant::now).elapsed() > REOPEN_FOR {
                        return Err(e);
                    }
                }
            }
            if last_line.elapsed() >= self.ping {
                self.print(&json!({ "seq": position, "type": "ping" }))?;
                last_line = Instant::now();
            }
            if (self.gone)() {
                return Ok(());
            }
            let more = matches!(&self.store.current, Some(open) if open.seen.is_none());
            if !more {
                std::thread::sleep(POLL);
            }
        }
    }

    /// The next lines, none when nothing changed. Moves `position` past what
    /// it read.
    fn lines(&mut self, position: &mut i64) -> anyhow::Result<Vec<Value>> {
        let open = self.store.get()?;
        // Before the log: a commit between the two is seen next time.
        let version = open.db.data_version()?;
        if open.seen == Some(version) {
            return Ok(Vec::new());
        }
        let (changes, next) = match open.db.changes_since(*position, BATCH)? {
            Changes::Next { changes, position } => (changes, position),
            Changes::Lost { position: next } => {
                *position = next;
                return Ok(vec![json!({ "seq": next, "type": RESET })]);
            }
        };
        let lines = changes
            .iter()
            .filter(|c| self.filter.keeps(c))
            .map(|c| self.filter.line(&open.db, c))
            .collect::<anyhow::Result<_>>()?;
        *position = next;
        // More may be waiting after a full batch.
        open.seen = (changes.len() < BATCH).then_some(version);
        Ok(lines)
    }

    /// One line, whole and at once.
    fn print(&mut self, line: &Value) -> io::Result<()> {
        let mut bytes = line.to_string().into_bytes();
        bytes.push(b'\n');
        self.out.write_all(&bytes)?;
        self.out.flush()
    }
}
