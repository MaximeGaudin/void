//! WhatsApp RPC server — serves send/reply/download via the sync daemon connection.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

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

pub struct Server {
    handlers: Arc<RwLock<HashMap<String, Arc<WhatsAppConnector>>>>,
    store_path: PathBuf,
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
            store_path: store_path.to_path_buf(),
            #[cfg(unix)]
            watchdog_interval: DEFAULT_WATCHDOG_INTERVAL,
            #[cfg(unix)]
            force_watchdog: false,
        }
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
            .insert(connection_id.to_string(), connector);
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
                                warn!(peer_uid = cred.uid(), "refusing WhatsApp RPC connection from another user");
                                continue;
                            }
                            Err(e) => {
                                warn!("cannot identify WhatsApp RPC peer, refusing: {e}");
                                continue;
                            }
                        }
                        let handlers = Arc::clone(&handlers);
                        tokio::spawn(async move {
                            if let Err(e) = handle_connection(stream, handlers).await {
                                debug!("WhatsApp RPC connection error: {e}");
                            }
                        });
                    }
                    Some(Err(e)) => {
                        warn!("WhatsApp RPC accept error: {e}");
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
                tokio::spawn(async move {
                    if let Err(e) = handle_connection(connected, handlers).await {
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
    handlers: Arc<RwLock<HashMap<String, Arc<WhatsAppConnector>>>>,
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
    let response = dispatch(&handlers, request).await;
    writer.write_all(response.encode_line()?.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

async fn dispatch(
    handlers: &RwLock<HashMap<String, Arc<WhatsAppConnector>>>,
    request: RpcRequest,
) -> RpcResponse {
    let id = request.id;
    let connection_id = request.connection_id.clone();
    let handler = handlers.read().await.get(&connection_id).cloned();
    let Some(connector) = handler else {
        return RpcResponse::error(
            id,
            format!("no WhatsApp connection registered for '{connection_id}'"),
        );
    };

    match connector.dispatch_rpc(request.method).await {
        Ok(result) => RpcResponse::ok(id, result),
        Err(e) => {
            error!(connection_id = %connection_id, error = %e, "WhatsApp RPC handler failed");
            RpcResponse::error(id, e.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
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
        let server_task = tokio::spawn(async move { server.run(cancel_bg).await.unwrap() });

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let req = RpcRequest {
            id: 42,
            connection_id: "test".into(),
            method: RpcMethod::Send {
                to: "33612345678".into(),
                content: RpcContent::Text { text: "hi".into() },
            },
        };

        let resp = rpc_round_trip(&dir, req).await.unwrap();
        cancel.cancel();
        server_task.await.unwrap();

        assert_eq!(resp.id, 42);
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
        let server_task = tokio::spawn(async move { server.run(cancel_bg).await.unwrap() });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let req = RpcRequest {
            id: 1,
            connection_id: "missing".into(),
            method: RpcMethod::Send {
                to: "336".into(),
                content: RpcContent::Text { text: "x".into() },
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
        let task = tokio::spawn(async move { server.run(cancel_bg).await.unwrap() });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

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
        let task = tokio::spawn(async move { running.run(cancel_bg).await.unwrap() });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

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
            id: 7,
            connection_id: "c".into(),
            method: RpcMethod::Send {
                to: "336".into(),
                content: RpcContent::Text { text: "x".into() },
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
        let task = tokio::spawn(async move { server.run(cancel_bg).await.unwrap() });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let endpoint = endpoint_path(&dir);
        assert!(endpoint.exists());
        std::fs::remove_file(&endpoint).unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !endpoint.exists() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(endpoint.exists(), "watchdog must rebind the deleted socket");

        let req = RpcRequest {
            id: 8,
            connection_id: "c".into(),
            method: RpcMethod::Send {
                to: "336".into(),
                content: RpcContent::Text { text: "x".into() },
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
        let task = tokio::spawn(async move { server.run(cancel_bg).await.unwrap() });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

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

    #[cfg(unix)]
    async fn rpc_round_trip(dir: &Path, request: RpcRequest) -> anyhow::Result<RpcResponse> {
        use tokio::net::UnixStream;
        let path = endpoint_path(dir);
        let mut stream = UnixStream::connect(&path).await?;
        stream.write_all(request.encode_line()?.as_bytes()).await?;
        stream.shutdown().await.ok();
        let mut buf = String::new();
        stream.read_to_string(&mut buf).await?;
        RpcResponse::decode_line(&buf)
    }

    #[cfg(windows)]
    async fn rpc_round_trip(dir: &Path, request: RpcRequest) -> anyhow::Result<RpcResponse> {
        use tokio::net::windows::named_pipe::ClientOptions;
        let pipe = endpoint_path(dir);
        let mut client = ClientOptions::new().open(&pipe)?;
        client.write_all(request.encode_line()?.as_bytes()).await?;
        client.flush().await?;
        let mut buf = String::new();
        client.read_to_string(&mut buf).await?;
        RpcResponse::decode_line(&buf)
    }
}
