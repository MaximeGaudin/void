//! One wa-rs client per session file, for the life of the process.
//!
//! wa-rs never frees a client: its history worker, its background saver and
//! its event handler each keep a reference to it, and none of them can be
//! stopped from outside. The daemon starts a new sync run at every
//! `config.toml` change and after every failure, so building a client per run
//! kept them all, each with its caches and its pool of session database
//! connections. A disconnected client can be run again: keep it, and point
//! its events at the sink of the current run.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, RwLock};

use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::task::JoinHandle;
use tracing::{debug, info};
use wa_rs::bot::Bot;
use wa_rs::client::Client;
use wa_rs::store::traits::DeviceStore;
use wa_rs_sqlite_storage::SqliteStore;
use wa_rs_ureq_http::UreqHttpClient;

use super::events::EventSink;
use crate::transport::WebSocketTransportFactory;

static HOSTS: LazyLock<Mutex<HashMap<String, Arc<Host>>>> = LazyLock::new(Default::default);

/// One lock per session file, see [`turn`].
static TURNS: LazyLock<std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    LazyLock::new(Default::default);

/// Wait until no other operation uses the session at `path`. They share one
/// client, which can only be started once and reports to one sink.
pub(crate) async fn turn(path: &str) -> OwnedMutexGuard<()> {
    let turn = Arc::clone(
        TURNS
            .lock()
            .expect("mutex")
            .entry(path.to_string())
            .or_default(),
    );
    turn.lock_owned().await
}

pub(crate) struct Host {
    client: Arc<Client>,
    store: Arc<SqliteStore>,
    /// Receives the events of the current run.
    sink: Arc<RwLock<Arc<EventSink>>>,
    /// Taken by the first [`Host::run`], which also starts wa-rs's workers.
    bot: Mutex<Option<Bot>>,
    session: Session,
}

/// What tells that the session file still holds the session the client has
/// in memory. `void setup` can pair the account again while the daemon runs.
#[derive(Debug, PartialEq, Eq)]
struct Session {
    file: Option<u64>,
    registration_id: Option<u32>,
}

impl Session {
    async fn read(path: &str, store: &SqliteStore) -> Self {
        Self {
            file: file_id(Path::new(path)),
            registration_id: store
                .load()
                .await
                .ok()
                .flatten()
                .map(|device| device.registration_id),
        }
    }
}

#[cfg(unix)]
fn file_id(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| m.ino())
}

/// Windows does not allow replacing a file that is open.
#[cfg(not(unix))]
fn file_id(_path: &Path) -> Option<u64> {
    None
}

/// The client of the session at `path`, with its events going to `sink`.
pub(crate) async fn acquire(path: &str, sink: EventSink) -> anyhow::Result<Arc<Host>> {
    let sink = Arc::new(sink);
    let mut hosts = HOSTS.lock().await;
    if let Some(host) = hosts.get(path) {
        if Session::read(path, &host.store).await == host.session {
            debug!("reusing the WhatsApp client of this session");
            *host.sink.write().unwrap_or_else(|e| e.into_inner()) = sink;
            return Ok(Arc::clone(host));
        }
        info!("the WhatsApp session was paired again, starting a new client");
        hosts.remove(path);
    }
    let host = Arc::new(Host::build(path, sink).await?);
    hosts.insert(path.to_string(), Arc::clone(&host));
    Ok(host)
}

/// Forget the client of `path`: the next run starts from the session file.
/// For a client whose session is over, or that did not stop.
pub(crate) async fn forget(path: &str) {
    HOSTS.lock().await.remove(path);
}

impl Host {
    async fn build(path: &str, sink: Arc<EventSink>) -> anyhow::Result<Self> {
        let store = super::open_session_store(path).await?;
        let sink = Arc::new(RwLock::new(sink));
        let current = Arc::clone(&sink);
        let bot = Bot::builder()
            .with_backend(store.clone())
            .with_transport_factory(WebSocketTransportFactory::new())
            .with_http_client(UreqHttpClient::new())
            .on_event(move |event, client| {
                let sink = Arc::clone(&current.read().unwrap_or_else(|e| e.into_inner()));
                async move { sink.handle(event, client).await }
            })
            .build()
            .await?;
        Ok(Self {
            client: bot.client(),
            session: Session::read(path, &store).await,
            store,
            sink,
            bot: Mutex::new(Some(bot)),
        })
    }

    pub(crate) fn client(&self) -> Arc<Client> {
        Arc::clone(&self.client)
    }

    /// Connect and stay connected until `Client::disconnect`.
    pub(crate) async fn run(&self) -> anyhow::Result<JoinHandle<()>> {
        if let Some(mut bot) = self.bot.lock().await.take() {
            return bot.run().await;
        }
        // wa-rs turns this off when WhatsApp ends the session's stream.
        let client = self.client();
        client.enable_auto_reconnect.store(true, Ordering::Relaxed);
        client.auto_reconnect_errors.store(0, Ordering::Relaxed);
        Ok(tokio::spawn(async move { client.run().await }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sink(name: &str) -> EventSink {
        EventSink::new(name, None, Arc::default(), Arc::default(), None)
    }

    #[tokio::test]
    async fn runs_of_a_session_share_one_client() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wa.db").to_string_lossy().into_owned();
        let first = acquire(&path, sink("first")).await.unwrap();
        let second = acquire(&path, sink("second")).await.unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(second.sink.read().unwrap().config_id, "second");

        // Another session has its own client.
        let other = dir.path().join("other.db").to_string_lossy().into_owned();
        let other = acquire(&other, sink("other")).await.unwrap();
        assert!(!Arc::ptr_eq(&first, &other));

        forget(&path).await;
        let fresh = acquire(&path, sink("third")).await.unwrap();
        assert!(!Arc::ptr_eq(&first, &fresh));
    }

    /// A client must not go on with keys that are no longer in the file, nor
    /// write them over those of a new pairing.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_replaced_session_file_gets_a_new_client() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wa.db").to_string_lossy().into_owned();
        let first = acquire(&path, sink("a")).await.unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{path}{suffix}"));
        }
        // Keeps the freed inode from being used again for the new file.
        let _placeholder = std::fs::File::create(dir.path().join("placeholder")).unwrap();
        drop(super::super::open_session_store(&path).await.unwrap());
        let second = acquire(&path, sink("b")).await.unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
    }
}
