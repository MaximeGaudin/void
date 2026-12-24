//! WhatsApp RPC server — serves send/reply/download via the sync daemon connection.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::connector::WhatsAppConnector;

use super::path::endpoint_path;
#[cfg(unix)]
use super::path::{
    endpoint_is_live, endpoint_may_be_pruned, own_uid, prepare_endpoint_dir, remove_stale_endpoint,
};
use super::protocol::{RpcRequest, RpcResponse};

/// How often the running server checks that its socket file is still on disk,
/// when the socket lives in the temporary directory (see
/// `path::endpoint_may_be_pruned`).
#[cfg(unix)]
const DEFAULT_WATCHDOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// What a connection id is served by.
#[derive(Clone)]
enum Handler {
    /// The daemon's live WhatsApp connection: send, reply and media download.
    WhatsApp(Arc<WhatsAppConnector>),
    /// Any other connector: send and reply through the `Connector` trait, so
    /// a CLI write can go through the daemon's single writer for every
    /// connector, not only WhatsApp.
    Generic(Arc<dyn void_core::connector::Connector>),
}

impl Handler {
    fn connector(&self) -> Arc<dyn void_core::connector::Connector> {
        match self {
            Self::WhatsApp(connector) => Arc::clone(connector) as _,
            Self::Generic(connector) => Arc::clone(connector),
        }
    }
}

/// What the daemon needs to send the scheduled messages of its store.
struct ScheduledStore {
    db: Arc<void_core::db::Database>,
    store_path: PathBuf,
    /// Seconds.
    max_late: i64,
}

pub struct Server {
    handlers: Arc<RwLock<HashMap<String, Handler>>>,
    scheduled: Option<Arc<ScheduledStore>>,
    store_path: PathBuf,
    /// Becomes `true` once the endpoint accepts connections.
    listening: tokio::sync::watch::Sender<bool>,
    #[cfg(unix)]
    watchdog_interval: std::time::Duration,
    /// Run the watchdog whatever the socket location (set by
    /// [`Server::with_watchdog_interval`]).
    #[cfg(unix)]
    force_watchdog: bool,
}

/// RAII guard that removes the IPC endpoint when dropped, covering panics and
/// early returns that would otherwise leave a stale socket / named pipe.
#[cfg(unix)]
struct EndpointCleanup(PathBuf);

#[cfg(unix)]
impl Drop for EndpointCleanup {
    fn drop(&mut self) {
        remove_stale_endpoint(&self.0);
    }
}

impl Server {
    pub fn new(store_path: &Path) -> Self {
        Self {
            handlers: Arc::new(RwLock::new(HashMap::new())),
            scheduled: None,
            store_path: store_path.to_path_buf(),
            listening: tokio::sync::watch::channel(false).0,
            #[cfg(unix)]
            watchdog_interval: DEFAULT_WATCHDOG_INTERVAL,
            #[cfg(unix)]
            force_watchdog: false,
        }
    }

    /// Serve `void scheduled send` for the messages of `db`. One that fails
    /// without leaving is tried again until `max_late` seconds have passed.
    pub fn with_scheduled(mut self, db: Arc<void_core::db::Database>, max_late: i64) -> Self {
        self.scheduled = Some(Arc::new(ScheduledStore {
            db,
            store_path: self.store_path.clone(),
            max_late,
        }));
        self
    }

    /// Run the socket-file watchdog at `interval`, wherever the socket is
    /// (tests use a short interval; without this call the daemon runs it every
    /// 30 s, and only for a socket the system may prune).
    #[cfg(unix)]
    pub fn with_watchdog_interval(mut self, interval: std::time::Duration) -> Self {
        self.watchdog_interval = interval;
        self.force_watchdog = true;
        self
    }

    pub async fn register(&self, connection_id: &str, connector: Arc<WhatsAppConnector>) {
        self.handlers
            .write()
            .await
            .insert(connection_id.to_string(), Handler::WhatsApp(connector));
    }

    /// Serve `send` / `reply` / `forward` for any connector through the
    /// daemon, and the media downloads of those that support them.
    pub async fn register_connector(
        &self,
        connection_id: &str,
        connector: Arc<dyn void_core::connector::Connector>,
    ) {
        self.handlers
            .write()
            .await
            .insert(connection_id.to_string(), Handler::Generic(connector));
    }

    /// Resolves once the endpoint is bound, so a caller (or a test) can
    /// connect without sleeping and hoping. Take it before moving the server
    /// into its task.
    pub fn listening(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut rx = self.listening.subscribe();
        async move {
            let _ = rx.wait_for(|bound| *bound).await;
        }
    }

    pub async fn has_handlers(&self) -> bool {
        !self.handlers.read().await.is_empty()
    }

    pub async fn run(&self, cancel: CancellationToken) -> anyhow::Result<()> {
        if !self.has_handlers().await {
            return Ok(());
        }

        let endpoint = endpoint_path(&self.store_path);
        info!(endpoint = %display_endpoint(&endpoint), "starting WhatsApp RPC server");

        let handlers = Arc::clone(&self.handlers);
        let scheduled = self.scheduled.clone();

        #[cfg(unix)]
        {
            // Only unlink an endpoint nobody is serving. Blindly removing it
            // would leave a live daemon bound to an unlinked inode: its socket
            // vanishes from disk and every `void send --via whatsapp` fails
            // with ENOENT until the daemon is restarted.
            if endpoint_is_live(&endpoint).await {
                anyhow::bail!(
                    "another WhatsApp RPC server is already listening at {}",
                    endpoint.display()
                );
            }
            prepare_endpoint_dir(&endpoint)?;
            remove_stale_endpoint(&endpoint);

            let mut listener = bind_owner_only(&endpoint)?;
            let _cleanup = EndpointCleanup(endpoint.clone());
            let uid = own_uid();
            // Only a socket in the temporary directory can be pruned from under
            // us; one in the store directory needs no polling.
            let watchdog = self.force_watchdog || endpoint_may_be_pruned(&endpoint);
            info!(endpoint = %endpoint.display(), "WhatsApp RPC server listening");
            self.listening.send_replace(true);

            loop {
                // `None` means the watchdog fired instead of a connection.
                let accepted = tokio::select! {
                    _ = cancel.cancelled() => {
                        info!("WhatsApp RPC server shutting down");
                        break;
                    }
                    _ = async {
                        if watchdog {
                            tokio::time::sleep(self.watchdog_interval).await
                        } else {
                            std::future::pending::<()>().await
                        }
                    } => None,
                    accept = listener.accept() => Some(accept),
                };

                match accepted {
                    // The socket file can disappear under us when macOS
                    // prunes old files from the temporary directory. Rebind so
                    // the daemon heals itself instead of silently refusing
                    // writes forever.
                    None => {
                        if !endpoint.exists() {
                            warn!(
                                endpoint = %endpoint.display(),
                                "WhatsApp RPC socket disappeared, rebinding"
                            );
                            match bind_owner_only(&endpoint) {
                                Ok(rebound) => listener = rebound,
                                Err(e) => {
                                    warn!("failed to rebind WhatsApp RPC socket: {e}");
                                }
                            }
                        }
                    }
                    Some(Ok((stream, _))) => {
                        // Only this user may drive the daemon's WhatsApp
                        // session, whatever the socket's permissions are.
                        match stream.peer_cred() {
                            Ok(cred) if cred.uid() == uid => {}
                            Ok(cred) => {
                                warn!(
                                    peer_uid = cred.uid(),
                                    "refusing WhatsApp RPC connection from another user"
                                );
                                continue;
                            }
                            Err(e) => {
                                warn!("cannot identify WhatsApp RPC peer, refusing: {e}");
                                continue;
                            }
                        }
                        let handlers = Arc::clone(&handlers);
                        let scheduled = scheduled.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_connection(stream, handlers, scheduled).await {
                                debug!("WhatsApp RPC connection error: {e}");
                            }
                        });
                    }
                    Some(Err(e)) => {
                        warn!("WhatsApp RPC accept error: {e}");
                        // Out of file descriptors, this fails again at once.
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                }
            }
            // _cleanup Drop removes the socket
        }

        #[cfg(windows)]
        {
            use tokio::net::windows::named_pipe::ServerOptions;
            let mut server = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&endpoint)?;
            self.listening.send_replace(true);
            loop {
                let connect = tokio::select! {
                    _ = cancel.cancelled() => {
                        info!("WhatsApp RPC server shutting down");
                        break;
                    }
                    connect = server.connect() => connect,
                };
                let connected = server;
                server = ServerOptions::new().create(&endpoint)?;
                if let Err(e) = connect {
                    warn!("WhatsApp RPC pipe connect error: {e}");
                    continue;
                }
                let handlers = Arc::clone(&handlers);
                let scheduled = scheduled.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_connection(connected, handlers, scheduled).await {
                        debug!("WhatsApp RPC connection error: {e}");
                    }
                });
            }
        }

        Ok(())
    }
}

/// Bind the socket and restrict it to its owner (0600) right away, instead
/// of leaving it at whatever the process umask allows.
#[cfg(unix)]
fn bind_owner_only(endpoint: &Path) -> std::io::Result<tokio::net::UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    let listener = tokio::net::UnixListener::bind(endpoint)?;
    std::fs::set_permissions(endpoint, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn display_endpoint(endpoint: &Endpoint) -> String {
    #[cfg(unix)]
    {
        endpoint.display().to_string()
    }
    #[cfg(windows)]
    {
        endpoint.clone()
    }
}

#[cfg(unix)]
type Endpoint = PathBuf;
#[cfg(windows)]
type Endpoint = String;

#[cfg(unix)]
type RpcStream = tokio::net::UnixStream;
#[cfg(windows)]
type RpcStream = tokio::net::windows::named_pipe::NamedPipeServer;

/// How long a client has to send its request line once connected.
const RESPONSE_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const REQUEST_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Largest request line accepted. A request is one JSON line holding at most
/// a text message body, far below this.
const MAX_REQUEST_LINE: u64 = 1024 * 1024;

/// Read one request line, bounded in time and size: a client that connects
/// and never sends a newline must not park a task forever, and one that
/// streams bytes without a newline must not grow a buffer without bound.
async fn read_request_line<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    timeout: std::time::Duration,
) -> anyhow::Result<String> {
    let mut limited = BufReader::new(reader.take(MAX_REQUEST_LINE + 1));
    let mut buf = Vec::new();
    tokio::time::timeout(timeout, limited.read_until(b'\n', &mut buf))
        .await
        .map_err(|_| anyhow::anyhow!("RPC client sent no request within {timeout:?}"))??;
    if buf.len() as u64 > MAX_REQUEST_LINE {
        anyhow::bail!("RPC request line exceeds {MAX_REQUEST_LINE} bytes");
    }
    Ok(String::from_utf8(buf)?)
}

async fn handle_connection(
    stream: RpcStream,
    handlers: Arc<RwLock<HashMap<String, Handler>>>,
    scheduled: Option<Arc<ScheduledStore>>,
) -> anyhow::Result<()> {
    // `tokio::io::split` works for any AsyncRead+AsyncWrite, including the
    // Windows `NamedPipeServer` (which has no `into_split`). The halves are used
    // in this same task, so the generic split is sufficient.
    let (reader, mut writer) = tokio::io::split(stream);
    let line = read_request_line(reader, REQUEST_READ_TIMEOUT).await?;
    if line.trim().is_empty() {
        anyhow::bail!("empty RPC request");
    }

    let request = RpcRequest::decode_line(&line)?;
    let response = match (&request.method, scheduled) {
        (super::protocol::RpcMethod::SendScheduled { id }, Some(store)) => {
            send_scheduled(&handlers, &store, &request.connection_id, id).await
        }
        _ => dispatch(&handlers, request).await,
    };
    let line = response.encode_line()?;
    let write = async {
        writer.write_all(line.as_bytes()).await?;
        writer.flush().await
    };
    // A client that stopped reading must not hold its response for ever.
    tokio::time::timeout(RESPONSE_WRITE_TIMEOUT, write)
        .await
        .map_err(|_| anyhow::anyhow!("RPC client did not read its response"))??;
    Ok(())
}

fn not_registered(connection_id: &str) -> RpcResponse {
    RpcResponse::error(format!(
        "no connection registered for '{connection_id}' in the sync daemon"
    ))
}

/// The daemon's own sender may be about to take the same message: the store
/// lets only one of them have it.
async fn send_scheduled(
    handlers: &RwLock<HashMap<String, Handler>>,
    store: &ScheduledStore,
    connection_id: &str,
    id: &str,
) -> RpcResponse {
    use void_core::scheduled::{send_now, SentNow};
    let handler = handlers.read().await.get(connection_id).cloned();
    let Some(handler) = handler else {
        return not_registered(connection_id);
    };
    let owner = void_core::sync::daemon_owner();
    let connector = handler.connector();
    let sending = send_now(
        &store.db,
        connector.as_ref(),
        &store.store_path,
        id,
        owner,
        store.max_late,
    );
    match Box::pin(sending).await {
        Ok(sent) => RpcResponse::ok(super::protocol::RpcResult::ScheduledTried {
            held: match sent {
                SentNow::StillHeld(e) => Some(e),
                SentNow::Tried(_) | SentNow::Not(_) => None,
            },
        }),
        Err(e) => RpcResponse::error(format!("{e:#}")),
    }
}

async fn dispatch(handlers: &RwLock<HashMap<String, Handler>>, request: RpcRequest) -> RpcResponse {
    let connection_id = request.connection_id.clone();
    let handler = handlers.read().await.get(&connection_id).cloned();
    let Some(handler) = handler else {
        return not_registered(&connection_id);
    };

    let result = match handler {
        // On the heap: the futures of the WhatsApp library are large.
        Handler::WhatsApp(connector) => Box::pin(connector.dispatch_rpc(request.method)).await,
        Handler::Generic(connector) => dispatch_generic(connector.as_ref(), request.method).await,
    };
    match result {
        Ok(result) => RpcResponse::ok(result),
        Err(e) => {
            error!(connection_id = %connection_id, error = %e, "WhatsApp RPC handler failed");
            // The whole chain: its first line alone often hides the reason.
            RpcResponse::error(format!("{e:#}"))
        }
    }
}

async fn dispatch_generic(
    connector: &dyn void_core::connector::Connector,
    method: super::protocol::RpcMethod,
) -> anyhow::Result<super::protocol::RpcResult> {
    use super::protocol::{check_rpc_content, rpc_to_message_content, RpcMethod, RpcResult};
    let message_id = match method {
        RpcMethod::Send { to, content } => {
            check_rpc_content(&content)?;
            connector
                .send_message(&to, rpc_to_message_content(content))
                .await?
        }
        RpcMethod::Reply {
            message_id,
            content,
            in_thread,
        } => {
            check_rpc_content(&content)?;
            connector
                .reply(&message_id, rpc_to_message_content(content), in_thread)
                .await?
        }
        RpcMethod::Forward {
            external_id,
            conversation_external_id,
            to,
            email,
        } => {
            connector
                .forward(
                    &external_id,
                    &conversation_external_id,
                    &to,
                    email.forward_options(),
                )
                .await?
        }
        RpcMethod::React { request } => {
            let change = connector.react(&request).await?;
            return Ok(RpcResult::Reacted { change });
        }
        RpcMethod::DownloadMessage {
            external_id,
            conversation_external_id,
            path,
        } => {
            let data = connector
                .download_media(&external_id, &conversation_external_id)
                .await?;
            return match path {
                None => Ok(RpcResult::MediaBytes {
                    data_base64: STANDARD.encode(data),
                }),
                Some(path) => {
                    let bytes = write_media(Path::new(&path), &data)?;
                    Ok(RpcResult::FileWritten { path, bytes })
                }
            };
        }
        RpcMethod::MarkRead { request, unread } => {
            let warning = if unread {
                connector.mark_unread(&request).await?
            } else {
                connector.mark_read(&request).await?
            };
            return Ok(RpcResult::Marked { warning });
        }
        RpcMethod::SendMentioning {
            target,
            content,
            mentions,
        } => {
            check_rpc_content(&content)?;
            connector
                .send_mentioning(&target, rpc_to_message_content(content), &mentions)
                .await?
        }
        RpcMethod::Members {
            conversation_external_id,
        } => {
            let members = connector.members(&conversation_external_id).await?;
            return Ok(RpcResult::Members { members });
        }
        RpcMethod::Edit { request } => {
            let edited = connector.edit(&request).await?;
            return Ok(RpcResult::Edited { edited });
        }
        RpcMethod::Delete { request } => {
            connector.delete(&request).await?;
            return Ok(RpcResult::Deleted);
        }
        RpcMethod::Scheduling { op } => {
            let result = void_core::scheduled::run_op(connector, &op).await;
            return Ok(RpcResult::Scheduling { result });
        }
        // Answered before, by a daemon that has a store.
        RpcMethod::SendScheduled { .. } => {
            anyhow::bail!("this daemon cannot send scheduled messages")
        }
        RpcMethod::DownloadMedia { .. } | RpcMethod::DownloadMediaToFile { .. } => {
            anyhow::bail!(
                "this kind of download through the daemon is only available for WhatsApp connections"
            )
        }
    };
    Ok(RpcResult::MessageId { message_id })
}

/// Write a downloaded file: `out` is there whole, or not at all.
fn write_media(out: &Path, data: &[u8]) -> anyhow::Result<u64> {
    use std::io::Write;
    if !out.is_absolute() {
        anyhow::bail!(
            "output path '{}' is relative; the daemon needs an absolute path",
            out.display()
        );
    }
    let (part, mut file) = crate::connector::create_part_file(out)?;
    let written = file
        .write_all(data)
        .and_then(|()| std::fs::rename(&part, out));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&part);
        return Err(e.into());
    }
    Ok(data.len() as u64)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    #[cfg(unix)]
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    use uuid::Uuid;

    use super::*;
    use crate::connector::WhatsAppConnector;
    use crate::rpc::protocol::{RpcContent, RpcMethod, RpcRequest, RpcResponseBody};

    #[tokio::test]
    async fn server_dispatches_send_to_registered_connector() {
        let dir = std::env::temp_dir().join(format!("void-wa-rpc-srv-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = dir.join("whatsapp-test.db");

        let server = Server::new(&dir);
        let connector = Arc::new(WhatsAppConnector::new("test", session.to_str().unwrap()));
        server.register("test", Arc::clone(&connector)).await;

        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();
        let listening = server.listening();
        let server_task = tokio::spawn(async move { server.run(cancel_bg).await.unwrap() });
        listening.await;

        let req = RpcRequest {
            connection_id: "test".into(),
            method: RpcMethod::Send {
                to: "33612345678".into(),
                content: RpcContent::text("hi"),
            },
        };

        let resp = rpc_round_trip(&dir, req).await.unwrap();
        cancel.cancel();
        server_task.await.unwrap();

        match resp.body {
            RpcResponseBody::Error { error } => {
                assert!(
                    error.contains("not connected") || error.contains("WhatsApp"),
                    "unexpected error: {error}"
                );
            }
            RpcResponseBody::Ok { .. } => panic!("expected not-connected error"),
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn server_returns_error_for_unknown_connection() {
        let dir = std::env::temp_dir().join(format!("void-wa-rpc-srv2-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let server = Server::new(&dir);
        let connector = Arc::new(WhatsAppConnector::new(
            "known",
            dir.join("whatsapp-known.db").to_str().unwrap(),
        ));
        server.register("known", connector).await;

        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();
        let listening = server.listening();
        let server_task = tokio::spawn(async move { server.run(cancel_bg).await.unwrap() });
        listening.await;

        let req = RpcRequest {
            connection_id: "missing".into(),
            method: RpcMethod::Send {
                to: "336".into(),
                content: RpcContent::text("x"),
            },
        };
        let resp = rpc_round_trip(&dir, req).await.unwrap();
        cancel.cancel();
        server_task.await.unwrap();

        match resp.body {
            RpcResponseBody::Error { error } => assert!(error.contains("missing")),
            _ => panic!("expected unknown connection error"),
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn has_handlers_reflects_registration() {
        let dir = std::env::temp_dir().join(format!("void-wa-rpc-hh-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let server = Server::new(&dir);
        assert!(!server.has_handlers().await);
        let connector = Arc::new(WhatsAppConnector::new(
            "c",
            dir.join("c.db").to_str().unwrap(),
        ));
        server.register("c", connector).await;
        assert!(server.has_handlers().await);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn run_returns_immediately_without_handlers() {
        let dir = std::env::temp_dir().join(format!("void-wa-rpc-empty-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let server = Server::new(&dir);
        // No handlers registered: run must return Ok without binding an endpoint
        // and without waiting for cancellation.
        let cancel = CancellationToken::new();
        server.run(cancel).await.unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn empty_request_line_yields_error() {
        use tokio::net::UnixStream;

        let dir = std::env::temp_dir().join(format!("void-wa-rpc-emptyline-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let server = Server::new(&dir);
        let connector = Arc::new(WhatsAppConnector::new(
            "c",
            dir.join("c.db").to_str().unwrap(),
        ));
        server.register("c", connector).await;

        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();
        let listening = server.listening();
        let task = tokio::spawn(async move { server.run(cancel_bg).await.unwrap() });
        listening.await;

        // Send a blank line; the server should close the connection with no
        // response (handle_connection bails on the empty request).
        let mut stream = UnixStream::connect(endpoint_path(&dir)).await.unwrap();
        stream.write_all(b"\n").await.unwrap();
        stream.shutdown().await.ok();
        let mut buf = String::new();
        stream.read_to_string(&mut buf).await.unwrap();
        assert!(buf.is_empty(), "expected no response, got: {buf}");

        cancel.cancel();
        task.await.unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_refuses_to_replace_a_live_endpoint() {
        let dir = std::env::temp_dir().join(format!("void-wa-rpc-live-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let running = Server::new(&dir);
        running
            .register(
                "c",
                Arc::new(WhatsAppConnector::new(
                    "c",
                    dir.join("c.db").to_str().unwrap(),
                )),
            )
            .await;
        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();
        let listening = running.listening();
        let task = tokio::spawn(async move { running.run(cancel_bg).await.unwrap() });
        listening.await;

        // A second sync process must not unlink the live daemon's socket.
        let intruder = Server::new(&dir);
        intruder
            .register(
                "c",
                Arc::new(WhatsAppConnector::new(
                    "c",
                    dir.join("c.db").to_str().unwrap(),
                )),
            )
            .await;
        let err = intruder
            .run(CancellationToken::new())
            .await
            .expect_err("must refuse to take over a live endpoint");
        assert!(
            err.to_string().contains("already listening"),
            "unexpected error: {err}"
        );

        let endpoint = endpoint_path(&dir);
        assert!(endpoint.exists(), "live socket must survive the intruder");
        let req = RpcRequest {
            connection_id: "c".into(),
            method: RpcMethod::Send {
                to: "336".into(),
                content: RpcContent::text("x"),
            },
        };
        rpc_round_trip(&dir, req)
            .await
            .expect("running server still reachable");

        cancel.cancel();
        task.await.unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn watchdog_rebinds_a_deleted_socket() {
        let dir = std::env::temp_dir().join(format!("void-wa-rpc-watchdog-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let server = Server::new(&dir).with_watchdog_interval(std::time::Duration::from_millis(50));
        server
            .register(
                "c",
                Arc::new(WhatsAppConnector::new(
                    "c",
                    dir.join("c.db").to_str().unwrap(),
                )),
            )
            .await;
        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();
        let listening = server.listening();
        let task = tokio::spawn(async move { server.run(cancel_bg).await.unwrap() });
        listening.await;

        let endpoint = endpoint_path(&dir);
        assert!(endpoint.exists());
        std::fs::remove_file(&endpoint).unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !endpoint.exists() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(endpoint.exists(), "watchdog must rebind the deleted socket");

        let req = RpcRequest {
            connection_id: "c".into(),
            method: RpcMethod::Send {
                to: "336".into(),
                content: RpcContent::text("x"),
            },
        };
        rpc_round_trip(&dir, req)
            .await
            .expect("rebound socket accepts connections");

        cancel.cancel();
        task.await.unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn socket_is_owner_only_after_bind() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("void-wa-rpc-mode-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let server = Server::new(&dir);
        server
            .register(
                "c",
                Arc::new(WhatsAppConnector::new(
                    "c",
                    dir.join("c.db").to_str().unwrap(),
                )),
            )
            .await;
        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();
        let listening = server.listening();
        let task = tokio::spawn(async move { server.run(cancel_bg).await.unwrap() });
        listening.await;

        let endpoint = endpoint_path(&dir);
        let mode = std::fs::metadata(&endpoint).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "socket mode {mode:o}");
        assert!(!endpoint.starts_with("/tmp/void-wa-"));

        cancel.cancel();
        task.await.unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn silent_client_is_dropped_after_the_read_timeout() {
        let (_client, server_side) = tokio::io::duplex(64);
        let started = std::time::Instant::now();
        let err = read_request_line(server_side, std::time::Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no request"), "{err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[tokio::test]
    async fn oversized_request_line_is_refused() {
        let (mut client, server_side) = tokio::io::duplex(1024 * 1024);
        let writer = tokio::spawn(async move {
            let chunk = vec![b'x'; 64 * 1024];
            for _ in 0..20 {
                if client.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        });
        let err = read_request_line(server_side, std::time::Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("exceeds"), "{err}");
        writer.abort();
    }

    #[tokio::test]
    async fn request_line_is_read_up_to_the_newline() {
        let (mut client, server_side) = tokio::io::duplex(1024);
        client.write_all(b"{\"a\":1}\n").await.unwrap();
        let line = read_request_line(server_side, std::time::Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(line.trim(), "{\"a\":1}");
    }

    async fn rpc_round_trip(dir: &Path, request: RpcRequest) -> anyhow::Result<RpcResponse> {
        crate::rpc::client::transport_round_trip(dir, request).await
    }

    struct EchoConnector;

    #[async_trait::async_trait]
    impl void_core::connector::Connector for EchoConnector {
        fn connector_type(&self) -> void_core::models::ConnectorType {
            void_core::models::ConnectorType::from_static("echo")
        }
        fn connection_id(&self) -> &str {
            "echo"
        }
        async fn authenticate(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn start_sync(
            &self,
            _db: Arc<void_core::db::Database>,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn health_check(&self) -> anyhow::Result<void_core::models::HealthStatus> {
            anyhow::bail!("unused")
        }
        async fn send_message(
            &self,
            to: &str,
            _content: void_core::models::MessageContent,
        ) -> anyhow::Result<String> {
            if to == "nobody" {
                return Err(anyhow::anyhow!("invalid_auth").context("send failed"));
            }
            Ok(format!("sent-to-{to}"))
        }
        async fn reply(
            &self,
            message_id: &str,
            _content: void_core::models::MessageContent,
            in_thread: bool,
        ) -> anyhow::Result<String> {
            Ok(format!("reply-{message_id}-{in_thread}"))
        }
        async fn forward(
            &self,
            external_id: &str,
            conversation_external_id: &str,
            to: &str,
            options: void_core::connector::ForwardOptions<'_>,
        ) -> anyhow::Result<String> {
            Ok(format!(
                "fwd-{conversation_external_id}-{external_id}-{to}-{}",
                options.comment.unwrap_or("")
            ))
        }
        async fn react(
            &self,
            request: &void_core::reactions::ReactionRequest,
        ) -> anyhow::Result<Option<void_core::reactions::ReactionChange>> {
            Ok(Some(void_core::reactions::ReactionChange::Single {
                sender: request.sender.clone(),
                aliases: vec![],
                sender_name: None,
                is_from_me: true,
                emoji: request.emoji.clone(),
            }))
        }
        async fn download_media(&self, id: &str, chat: &str) -> anyhow::Result<Vec<u8>> {
            Ok(format!("{chat}/{id}").into_bytes())
        }
        async fn mark_read(
            &self,
            request: &void_core::read_state::ReadRequest,
        ) -> anyhow::Result<Option<String>> {
            Ok(Some(format!("read {}", request.external_id)))
        }
        async fn edit(
            &self,
            request: &void_core::own_messages::EditRequest,
        ) -> anyhow::Result<void_core::own_messages::EditedMessage> {
            Ok(void_core::own_messages::EditedMessage {
                body: Some(request.text.clone()),
                at: Some(request.sent_at + 1),
            })
        }
        async fn delete(
            &self,
            request: &void_core::own_messages::DeleteRequest,
        ) -> anyhow::Result<()> {
            anyhow::ensure!(!request.for_me, "for everyone only");
            Ok(())
        }
    }

    /// Any connector can be served through the daemon endpoint (WA-16).
    #[tokio::test]
    async fn generic_connector_handles_everything_but_whatsapp_downloads() {
        let handlers = RwLock::new(HashMap::new());
        handlers.write().await.insert(
            "echo".to_string(),
            Handler::Generic(Arc::new(EchoConnector)),
        );
        let call = |method| {
            dispatch(
                &handlers,
                RpcRequest {
                    connection_id: "echo".into(),
                    method,
                },
            )
        };

        let sent = call(RpcMethod::Send {
            to: "bob".into(),
            content: RpcContent::text("x"),
        })
        .await;
        assert_eq!(
            sent.body,
            RpcResponseBody::Ok {
                result: crate::rpc::RpcResult::MessageId {
                    message_id: "sent-to-bob".into()
                }
            }
        );
        // An error comes back with its causes.
        let failed = call(RpcMethod::Send {
            to: "nobody".into(),
            content: RpcContent::text("x"),
        })
        .await;
        assert_eq!(
            failed.body,
            RpcResponseBody::Error {
                error: "send failed: invalid_auth".into()
            }
        );
        let replied = call(RpcMethod::Reply {
            message_id: "m1".into(),
            content: RpcContent::text("x"),
            in_thread: true,
        })
        .await;
        assert!(matches!(replied.body, RpcResponseBody::Ok { .. }));
        let forwarded = call(RpcMethod::Forward {
            external_id: "m1".into(),
            conversation_external_id: "c1".into(),
            to: "bob".into(),
            email: crate::rpc::RpcEmailFields {
                comment: Some("fyi".into()),
                ..Default::default()
            },
        })
        .await;
        assert_eq!(
            forwarded.body,
            RpcResponseBody::Ok {
                result: crate::rpc::RpcResult::MessageId {
                    message_id: "fwd-c1-m1-bob-fyi".into()
                }
            }
        );
        let reacted = call(RpcMethod::React {
            request: void_core::reactions::ReactionRequest {
                external_id: "m1".into(),
                conversation_external_id: "c1".into(),
                sender: "bob".into(),
                is_from_me: false,
                emoji: Some("eyes".into()),
                remove: false,
            },
        })
        .await;
        // The change comes back whole over the wire.
        let line = reacted.encode_line().unwrap();
        assert_eq!(RpcResponse::decode_line(&line).unwrap(), reacted);
        assert!(line.contains("eyes"), "{line}");
        let mark = |unread| RpcMethod::MarkRead {
            request: void_core::read_state::ReadRequest {
                external_id: "m1".into(),
                ..Default::default()
            },
            unread,
        };
        let line = call(mark(false)).await.encode_line().unwrap();
        assert!(line.contains("read m1"), "{line}");
        // This one has no way to mark as unread.
        let unread = call(mark(true)).await;
        assert!(matches!(unread.body, RpcResponseBody::Error { .. }));
        let edited = call(RpcMethod::Edit {
            request: void_core::own_messages::EditRequest {
                external_id: "m1".into(),
                conversation_external_id: "c1".into(),
                sent_at: 1,
                media_type: None,
                text: "new".into(),
            },
        })
        .await;
        let line = edited.encode_line().unwrap();
        assert_eq!(RpcResponse::decode_line(&line).unwrap(), edited);
        assert!(line.contains("new"), "{line}");
        for (for_me, done) in [(false, true), (true, false)] {
            let method = RpcMethod::Delete {
                request: void_core::own_messages::DeleteRequest {
                    external_id: "m1".into(),
                    conversation_external_id: "c1".into(),
                    sent_at: 1,
                    for_me,
                },
            };
            // `for_me` reaches the connector: lost, it would be for everyone.
            let sent = RpcRequest {
                connection_id: "echo".into(),
                method: method.clone(),
            };
            let received = RpcRequest::decode_line(&sent.encode_line().unwrap()).unwrap();
            assert_eq!(received, sent);
            let deleted = call(method).await;
            assert_eq!(
                matches!(deleted.body, RpcResponseBody::Ok { .. }),
                done,
                "{deleted:?}"
            );
        }
        let download = call(RpcMethod::DownloadMedia {
            params: crate::rpc::RpcDownloadParams {
                direct_path: String::new(),
                media_key: String::new(),
                file_sha256: String::new(),
                file_enc_sha256: String::new(),
                file_length: 0,
                media_type: "image".into(),
            },
        })
        .await;
        assert!(matches!(download.body, RpcResponseBody::Error { .. }));
    }

    /// R3-CH-9: a Telegram file comes through the daemon's connection.
    #[tokio::test]
    async fn a_generic_connector_downloads_the_media_of_a_message() {
        let handlers = RwLock::new(HashMap::from([(
            "echo".to_string(),
            Handler::Generic(Arc::new(EchoConnector) as Arc<_>),
        )]));
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("photo.jpg");
        let download = async |path: Option<&Path>| {
            let request = RpcRequest {
                connection_id: "echo".into(),
                method: RpcMethod::DownloadMessage {
                    external_id: "42".into(),
                    conversation_external_id: "-1007".into(),
                    path: path.map(|p| p.to_string_lossy().into_owned()),
                },
            };
            let line = request.encode_line().unwrap();
            let request = RpcRequest::decode_line(&line).unwrap();
            dispatch(&handlers, request).await.body
        };

        let RpcResponseBody::Ok { result } = download(Some(&out)).await else {
            panic!("refused");
        };
        assert!(matches!(
            result,
            crate::rpc::RpcResult::FileWritten { bytes: 8, .. }
        ));
        assert_eq!(std::fs::read(&out).unwrap(), b"-1007/42");
        let files = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(files, 1, "no part file is left");

        let RpcResponseBody::Ok { result } = download(None).await else {
            panic!("refused");
        };
        let data_base64 = STANDARD.encode("-1007/42");
        assert_eq!(result, crate::rpc::RpcResult::MediaBytes { data_base64 });

        let relative = download(Some(Path::new("photo.jpg"))).await;
        assert!(matches!(relative, RpcResponseBody::Error { .. }));
    }
}
