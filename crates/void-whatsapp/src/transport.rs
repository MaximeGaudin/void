//! WebSocket transport of the WhatsApp connection.
//!
//! Replaces `wa-rs-tokio-transport`, whose socket is never released: closing
//! the sending half of a tokio-websockets stream also reads it to its end, so
//! the task reading the other half is not woken again and keeps the socket
//! for as long as the process runs. Here that task is stopped with the
//! connection.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::task::AbortHandle;
use tokio_websockets::{ClientBuilder, Connector, MaybeTlsStream, Message, WebSocketStream};
use tracing::{debug, warn};
use wa_rs_core::net::{Transport, TransportEvent, TransportFactory, WHATSAPP_WEB_WS_URL};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Events waiting for the client before reading pauses. Allocated up front.
const EVENT_QUEUE: usize = 256;
/// Longest wait for the server to answer a close.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// A byte pipe to WhatsApp, without knowledge of its framing.
struct WebSocketTransport {
    sink: Mutex<Option<SplitSink<Socket, Message>>>,
    reader: AbortHandle,
}

#[async_trait]
impl Transport for WebSocketTransport {
    async fn send(&self, data: Vec<u8>) -> anyhow::Result<()> {
        let mut sink = self.sink.lock().await;
        let sink = sink
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Socket is closed"))?;
        sink.send(Message::binary(data))
            .await
            .map_err(|e| anyhow::anyhow!("WebSocket send error: {e}"))
    }

    async fn disconnect(&self) {
        if let Some(mut sink) = self.sink.lock().await.take() {
            match tokio::time::timeout(CLOSE_TIMEOUT, sink.close()).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => debug!(error = %e, "error closing the WhatsApp WebSocket"),
                Err(_) => debug!("WhatsApp did not answer the WebSocket close"),
            }
        }
        self.reader.abort();
    }
}

impl Drop for WebSocketTransport {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// Forward what the server sends until the connection ends.
async fn read(mut stream: SplitStream<Socket>, events: async_channel::Sender<TransportEvent>) {
    while let Some(message) = stream.next().await {
        match message {
            Ok(message) if message.is_binary() => {
                let data = Bytes::from(message.into_payload());
                if events
                    .send(TransportEvent::DataReceived(data))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Ok(message) if message.is_close() => break,
            Ok(_) => {}
            Err(e) => {
                warn!(error = %e, "error reading the WhatsApp WebSocket");
                break;
            }
        }
    }
    let _ = events.send(TransportEvent::Disconnected).await;
}

/// Opens [`WebSocketTransport`]s.
pub(crate) struct WebSocketTransportFactory {
    url: String,
}

impl WebSocketTransportFactory {
    pub(crate) fn new() -> Self {
        Self {
            url: WHATSAPP_WEB_WS_URL.to_string(),
        }
    }

    #[cfg(test)]
    pub(crate) fn to(url: &str) -> Self {
        Self { url: url.into() }
    }

    async fn open(
        &self,
    ) -> anyhow::Result<(WebSocketTransport, async_channel::Receiver<TransportEvent>)> {
        let uri: http::Uri = self.url.parse()?;
        let connector = if uri.scheme_str() == Some("wss") {
            Connector::Rustls(tls_connector()?)
        } else {
            Connector::Plain
        };
        let (socket, _response) = ClientBuilder::from_uri(uri)
            .connector(&connector)
            .connect()
            .await
            .map_err(|e| anyhow::anyhow!("WebSocket connect failed: {e}"))?;
        let (sink, stream) = socket.split();
        let (events_tx, events_rx) = async_channel::bounded(EVENT_QUEUE);
        events_tx.send(TransportEvent::Connected).await?;
        let reader = tokio::spawn(read(stream, events_tx)).abort_handle();
        let transport = WebSocketTransport {
            sink: Mutex::new(Some(sink)),
            reader,
        };
        Ok((transport, events_rx))
    }
}

#[async_trait]
impl TransportFactory for WebSocketTransportFactory {
    async fn create_transport(
        &self,
    ) -> anyhow::Result<(Arc<dyn Transport>, async_channel::Receiver<TransportEvent>)> {
        let (transport, events) = self.open().await?;
        Ok((Arc::new(transport), events))
    }
}

/// TLS with Mozilla's root certificates.
fn tls_connector() -> anyhow::Result<tokio_rustls::TlsConnector> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // Deprecated for its lack of post-quantum algorithms. Kept: it is the TLS
    // setup of wa-rs, and another one is to be tried on a real account first.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config).into())
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;
    use tokio_websockets::ServerBuilder;

    use super::*;

    /// A server echoing every binary message.
    async fn echo_server() -> WebSocketTransportFactory {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (_request, mut socket) = ServerBuilder::new().accept(stream).await.unwrap();
            while let Some(Ok(message)) = socket.next().await {
                if message.is_binary() {
                    socket.send(message).await.unwrap();
                }
            }
        });
        WebSocketTransportFactory { url }
    }

    async fn wait_until_stopped(reader: &AbortHandle) -> bool {
        for _ in 0..100 {
            if reader.is_finished() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    /// #167: the reading task owns half of the socket, which stays open until
    /// that task ends.
    #[tokio::test]
    async fn disconnect_releases_the_socket() {
        let (transport, events) = echo_server().await.open().await.unwrap();
        assert!(matches!(events.recv().await, Ok(TransportEvent::Connected)));
        transport.send(b"ping".to_vec()).await.unwrap();
        match events.recv().await {
            Ok(TransportEvent::DataReceived(data)) => assert_eq!(&data[..], b"ping"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(!transport.reader.is_finished());
        transport.disconnect().await;
        assert!(wait_until_stopped(&transport.reader).await);
        assert!(transport.send(b"late".to_vec()).await.is_err());
        transport.disconnect().await;
    }

    #[tokio::test]
    async fn dropping_the_transport_releases_the_socket() {
        let (transport, _events) = echo_server().await.open().await.unwrap();
        let reader = transport.reader.clone();
        drop(transport);
        assert!(wait_until_stopped(&reader).await);
    }

    #[test]
    fn tls_is_configured_without_a_global_provider() {
        assert!(tls_connector().is_ok());
    }
}
