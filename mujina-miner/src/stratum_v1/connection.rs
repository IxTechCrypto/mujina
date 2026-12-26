//! TCP and TLS connection management with line-delimited I/O.
//!
//! Stratum v1 uses newline-delimited JSON over TCP. This module provides a
//! wrapper around tokio's TCP stream that handles buffered reading and writing
//! of complete JSON-RPC messages. The [`Transport`] trait abstracts message
//! I/O, allowing channel-based mocks for deterministic testing.

use async_trait::async_trait;

use super::error::{StratumError, StratumResult};
use super::messages::JsonRpcMessage;
use crate::tracing::prelude::*;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;
use std::sync::{Arc, LazyLock};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter, ReadHalf,
    WriteHalf,
};
use tokio::net::{TcpStream, lookup_host};
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::{
    CertificateError, ClientConfig, Error as TlsError, RootCertStore, pki_types::ServerName,
};

/// Message-level I/O for Stratum protocol.
///
/// Abstracts reading and writing JSON-RPC messages so the client can
/// run over TCP (production) or channels (tests).
#[async_trait]
pub trait Transport: Send {
    /// Read one complete JSON-RPC message.
    ///
    /// Returns `None` on clean connection close (EOF).
    async fn read_message(&mut self) -> StratumResult<Option<JsonRpcMessage>>;

    /// Write a JSON-RPC message.
    async fn write_message(&mut self, msg: &JsonRpcMessage) -> StratumResult<()>;
}

/// A plain or TLS byte stream to a pool.
trait PoolStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> PoolStream for T {}

/// Buffered connection for Stratum protocol, over TCP or TLS.
///
/// Wraps the stream with buffered readers/writers optimized for
/// line-delimited JSON messages. Messages are automatically serialized
/// and deserialized, with newlines added/stripped.
pub struct Connection {
    /// Buffered reader for incoming messages
    reader: BufReader<ReadHalf<Box<dyn PoolStream>>>,

    /// Buffered writer for outgoing messages
    writer: BufWriter<WriteHalf<Box<dyn PoolStream>>>,

    /// Line buffer for reading messages
    line_buf: String,
}

impl Connection {
    /// Create a new connection from a TCP stream.
    pub fn new(stream: TcpStream) -> Self {
        Self::from_stream(Box::new(stream))
    }

    fn from_stream(stream: Box<dyn PoolStream>) -> Self {
        // Split the stream for independent reading and writing
        let (read_half, write_half) = tokio::io::split(stream);

        Self {
            reader: BufReader::new(read_half),
            writer: BufWriter::new(write_half),
            line_buf: String::with_capacity(4096),
        }
    }

    /// Connect to a Stratum pool.
    ///
    /// `stratum+tcp://` and `tcp://` are plain TCP. `stratum+ssl://` and
    /// `stratum+tls://` are TLS: the pool's certificate must chain to a
    /// public root and match the host name, and nothing is sent if it does
    /// not. There is no fallback to plaintext.
    pub async fn connect(url: &str) -> StratumResult<Self> {
        Self::connect_with(url, &TLS_CONFIG).await
    }

    async fn connect_with(url: &str, tls: &Arc<ClientConfig>) -> StratumResult<Self> {
        let secure = strip_tls_scheme(url);
        let hostport = secure
            .or_else(|| url.strip_prefix("stratum+tcp://"))
            .or_else(|| url.strip_prefix("tcp://"))
            .unwrap_or(url);
        let (host, port) = split_host_port(hostport)
            .ok_or_else(|| StratumError::ConnectionFailed(format!("dns: bad pool url {url}")))?;

        debug!(url = %url, "Connecting to pool");

        let addrs = if host.parse::<IpAddr>().is_ok() {
            vec![SocketAddr::new(host.parse().unwrap(), port)]
        } else {
            let looked = lookup_host((host.as_str(), port))
                .await
                .map_err(|e| StratumError::ConnectionFailed(format!("dns: {e}")))?;
            prefer_ipv4(looked.collect())
        };
        if addrs.is_empty() {
            return Err(StratumError::ConnectionFailed(format!(
                "dns: {host} has no addresses"
            )));
        }

        let mut last = format!("dns: {host} has no addresses");
        for addr in addrs {
            match timeout(Duration::from_secs(8), TcpStream::connect(addr)).await {
                Ok(Ok(stream)) => {
                    debug!(%addr, tls = secure.is_some(), "Connected to pool");
                    if secure.is_none() {
                        return Ok(Self::new(stream));
                    }
                    // A bad certificate is the answer; another address of the
                    // same host would only hide it behind a vaguer error.
                    return match tls_handshake(stream, &host, tls).await {
                        Ok(stream) => Ok(Self::from_stream(stream)),
                        Err(e) => Err(StratumError::ConnectionFailed(format!("tls {addr}: {e}"))),
                    };
                }
                Ok(Err(e)) => last = format!("connect {addr}: {e}"),
                Err(_) => last = format!("connect {addr}: timed out"),
            }
            debug!(%addr, error = %last, "Pool address failed");
        }
        Err(StratumError::ConnectionFailed(last))
    }
}

/// The part after a TLS pool scheme, or `None` for a plaintext URL. Both
/// spellings are in use; pools mostly document `stratum+ssl://`.
pub(crate) fn strip_tls_scheme(url: &str) -> Option<&str> {
    url.strip_prefix("stratum+ssl://")
        .or_else(|| url.strip_prefix("stratum+tls://"))
}

/// Mozilla's public roots, compiled in: the Nano 3S has no system store.
static TLS_CONFIG: LazyLock<Arc<ClientConfig>> = LazyLock::new(|| {
    tls_config(public_roots())
});

/// Mozilla's list without eMudhra/emSign. In October 2026 private keys of
/// eMudhra intermediates turned out to be guessable. The root they chained to
/// is gone since webpki-roots 1.0.10; browsers are phasing the last one out by
/// issue date, which this verifier cannot do, so it is left out entirely.
fn public_roots() -> RootCertStore {
    let distrusted = |subject: &[u8]| {
        let name = String::from_utf8_lossy(subject).to_ascii_lowercase();
        name.contains("emudhra") || name.contains("emsign")
    };
    webpki_roots::TLS_SERVER_ROOTS
        .iter()
        .filter(|root| !distrusted(root.subject.as_ref()))
        .cloned()
        .collect()
}

fn tls_config(roots: RootCertStore) -> Arc<ClientConfig> {
    // Named explicitly so another crate's choice of provider cannot matter.
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    Arc::new(
        ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("ring supports TLS 1.2 and 1.3")
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

async fn tls_handshake(
    stream: TcpStream,
    host: &str,
    config: &Arc<ClientConfig>,
) -> Result<Box<dyn PoolStream>, String> {
    let name = ServerName::try_from(host.to_owned()).map_err(|e| e.to_string())?;
    let connector = TlsConnector::from(config.clone());
    match timeout(Duration::from_secs(10), connector.connect(name, stream)).await {
        Ok(Ok(stream)) => Ok(Box::new(stream)),
        Ok(Err(e)) => {
            let early = e.get_ref().and_then(|e| e.downcast_ref::<TlsError>()).is_some_and(|e| {
                matches!(
                    e,
                    TlsError::InvalidCertificate(
                        CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. }
                    )
                )
            });
            let e = e.to_string();
            // The Nano 3S has no battery-backed clock, so right after power-on
            // every certificate looks "not valid yet". The caller retries.
            Err(if early {
                format!("{e} (is the clock set yet?)")
            } else {
                e
            })
        }
        Err(_) => Err("handshake timed out".into()),
    }
}

/// IPv4 addresses first, then IPv6, keeping each family's original order.
pub(crate) fn prefer_ipv4(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    for addr in addrs {
        if addr.is_ipv4() {
            v4.push(addr);
        } else {
            v6.push(addr);
        }
    }
    v4.extend(v6);
    v4
}

fn split_host_port(hostport: &str) -> Option<(String, u16)> {
    if let Some(rest) = hostport.strip_prefix('[') {
        let (host, port) = rest.split_once("]:")?;
        return Some((host.to_string(), port.parse().ok()?));
    }
    let (host, port) = hostport.rsplit_once(':')?;
    if host.is_empty() {
        return None;
    }
    Some((host.to_string(), port.parse().ok()?))
}

#[async_trait]
impl Transport for Connection {
    async fn read_message(&mut self) -> StratumResult<Option<JsonRpcMessage>> {
        loop {
            self.line_buf.clear();

            let n = self
                .reader
                .read_line(&mut self.line_buf)
                .await
                .map_err(StratumError::Io)?;

            if n == 0 {
                // EOF - connection closed
                return Ok(None);
            }

            let line = self.line_buf.trim();
            if line.is_empty() {
                // Empty line, skip and read next
                continue;
            }

            trace!(rx = %line, "Received message");

            let msg = serde_json::from_str(line).map_err(|e| {
                StratumError::InvalidMessage(format!("Failed to parse JSON: {}, line: {}", e, line))
            })?;

            return Ok(Some(msg));
        }
    }

    async fn write_message(&mut self, msg: &JsonRpcMessage) -> StratumResult<()> {
        let json = serde_json::to_string(msg)?;
        trace!(tx = %json, "Sending message");

        self.writer.write_all(json.as_bytes()).await?;
        self.writer.write_all(b"\n").await?;
        self.writer.flush().await?;

        Ok(())
    }
}

/// Forwards `Transport` methods through a `Box<dyn Transport>`.
#[async_trait]
impl Transport for Box<dyn Transport> {
    async fn read_message(&mut self) -> StratumResult<Option<JsonRpcMessage>> {
        (**self).read_message().await
    }

    async fn write_message(&mut self, msg: &JsonRpcMessage) -> StratumResult<()> {
        (**self).write_message(msg).await
    }
}

/// Factory for creating transport connections.
///
/// Production code uses [`TcpConnector`] (TCP via [`Connection::connect`]);
/// tests use [`MockConnector`] to inject channel-backed transports.
#[async_trait]
pub trait Connector: Send {
    /// Create a new transport connection.
    async fn connect(&mut self) -> StratumResult<Box<dyn Transport>>;
}

/// Connects to a Stratum pool over TCP.
pub struct TcpConnector {
    url: String,
}

impl TcpConnector {
    pub fn new(url: String) -> Self {
        Self { url }
    }
}

#[async_trait]
impl Connector for TcpConnector {
    async fn connect(&mut self) -> StratumResult<Box<dyn Transport>> {
        let conn = Connection::connect(&self.url).await?;
        Ok(Box::new(conn))
    }
}

/// Channel-based transport backed by tokio mpsc channels instead of TCP.
///
/// Create a pair with [`MockTransport::pair()`]; the transport is the
/// client's side, the handle is the test's side.
#[cfg(test)]
pub(crate) struct MockTransport {
    rx: tokio::sync::mpsc::UnboundedReceiver<JsonRpcMessage>,
    tx: tokio::sync::mpsc::UnboundedSender<JsonRpcMessage>,
}

/// Test-side handle for a [`MockTransport`].
///
/// Use `send()` to feed messages to the client and `recv()` to read
/// messages the client wrote.
#[cfg(test)]
pub(crate) struct MockTransportHandle {
    tx: tokio::sync::mpsc::UnboundedSender<JsonRpcMessage>,
    rx: tokio::sync::mpsc::UnboundedReceiver<JsonRpcMessage>,
}

#[cfg(test)]
impl MockTransport {
    /// Create a linked (transport, handle) pair.
    pub fn pair() -> (Self, MockTransportHandle) {
        let (client_tx, handle_rx) = tokio::sync::mpsc::unbounded_channel();
        let (handle_tx, client_rx) = tokio::sync::mpsc::unbounded_channel();

        let transport = MockTransport {
            rx: client_rx,
            tx: client_tx,
        };
        let handle = MockTransportHandle {
            tx: handle_tx,
            rx: handle_rx,
        };
        (transport, handle)
    }
}

#[cfg(test)]
#[async_trait]
impl Transport for MockTransport {
    async fn read_message(&mut self) -> StratumResult<Option<JsonRpcMessage>> {
        match self.rx.recv().await {
            Some(msg) => Ok(Some(msg)),
            None => Ok(None),
        }
    }

    async fn write_message(&mut self, msg: &JsonRpcMessage) -> StratumResult<()> {
        self.tx
            .send(msg.clone())
            .map_err(|_| StratumError::Disconnected)
    }
}

#[cfg(test)]
impl MockTransportHandle {
    /// Send a message to the client.
    pub fn send(&self, msg: JsonRpcMessage) {
        self.tx.send(msg).expect("transport dropped");
    }

    /// Receive a message the client wrote.
    pub async fn recv(&mut self) -> JsonRpcMessage {
        self.rx.recv().await.expect("transport dropped")
    }
}

/// Connector that pulls pre-built transports from a channel.
///
/// Each call to `connect()` receives the next `MockTransport` from the
/// channel, letting tests supply exactly the transports they need.
#[cfg(test)]
pub(crate) struct MockConnector {
    rx: tokio::sync::mpsc::Receiver<MockTransport>,
}

#[cfg(test)]
impl MockConnector {
    pub fn new(rx: tokio::sync::mpsc::Receiver<MockTransport>) -> Self {
        Self { rx }
    }
}

#[cfg(test)]
#[async_trait]
impl Connector for MockConnector {
    async fn connect(&mut self) -> StratumResult<Box<dyn Transport>> {
        match self.rx.recv().await {
            Some(transport) => Ok(Box::new(transport)),
            None => Err(StratumError::ConnectionFailed(
                "no more mock transports".into(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use tokio::net::TcpListener;

    #[test]
    fn hostname_pool_tries_ipv4_before_ipv6() {
        let v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(166, 117, 239, 148)), 3333);
        let v6a = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 3333);
        let v6b = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 3333);
        let ordered = prefer_ipv4(vec![v6a, v4, v6b]);
        assert!(ordered[0].is_ipv4());
        assert_eq!(ordered.len(), 3);
        assert!(split_host_port("solo.atlaspool.io:3333").unwrap().0 == "solo.atlaspool.io");
        assert_eq!(split_host_port("solo.atlaspool.io:3333").unwrap().1, 3333);
    }

    /// A throwaway self-signed certificate for `localhost`, valid to 2126.
    const TEST_CERT: &[u8] = include_bytes!("testdata/localhost.der");
    const TEST_KEY: &[u8] = include_bytes!("testdata/localhost.key.der");

    /// A TLS server that echoes one message. Returns its port and whether
    /// the client got as far as sending application data.
    async fn tls_echo() -> (u16, tokio::task::JoinHandle<bool>) {
        use tokio_rustls::rustls::{ServerConfig, pki_types::PrivatePkcs8KeyDer};
        let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![TEST_CERT.into()],
                PrivatePkcs8KeyDer::from(TEST_KEY).into(),
            )
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
            let Ok(stream) = acceptor.accept(socket).await else {
                return false;
            };
            let mut conn = Connection::from_stream(Box::new(stream));
            match conn.read_message().await {
                Ok(Some(msg)) => {
                    conn.write_message(&msg).await.unwrap();
                    true
                }
                _ => false,
            }
        });
        (port, task)
    }

    fn trusting_test_cert() -> Arc<ClientConfig> {
        let mut roots = RootCertStore::empty();
        roots.add(TEST_CERT.into()).unwrap();
        tls_config(roots)
    }

    #[tokio::test]
    async fn tls_pool_roundtrip() {
        for scheme in ["stratum+ssl", "stratum+tls"] {
            let (port, server) = tls_echo().await;
            let url = format!("{scheme}://localhost:{port}");
            let mut conn = Connection::connect_with(&url, &trusting_test_cert()).await.unwrap();
            conn.write_message(&JsonRpcMessage::request(7, "mining.subscribe", json!([])))
                .await
                .unwrap();
            assert_eq!(conn.read_message().await.unwrap().unwrap().id(), Some(7));
            assert!(server.await.unwrap());
        }
    }

    #[test]
    fn emudhra_roots_are_not_trusted() {
        let roots = public_roots();
        assert!(roots.len() > 90, "{}", roots.len());
        for root in &roots.roots {
            let name = String::from_utf8_lossy(root.subject.as_ref()).to_lowercase();
            assert!(!name.contains("emudhra") && !name.contains("emsign"), "{name}");
        }
    }

    /// The login must never reach a pool that cannot prove who it is.
    #[tokio::test]
    async fn untrusted_or_misnamed_certificates_are_refused() {
        let (port, server) = tls_echo().await;
        let url = format!("stratum+ssl://localhost:{port}");
        let err = Connection::connect(&url).await.err().unwrap().to_string();
        assert!(err.contains("UnknownIssuer"), "{err}");
        assert!(!server.await.unwrap());

        let (port, server) = tls_echo().await;
        let url = format!("stratum+ssl://127.0.0.1:{port}");
        let err = Connection::connect_with(&url, &trusting_test_cert()).await.err().unwrap();
        assert!(err.to_string().contains("not valid for name"), "{err}");
        assert!(!server.await.unwrap());
    }

    #[tokio::test]
    async fn tls_never_falls_back_to_plaintext() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut first = [0u8; 1];
            socket.read_exact(&mut first).await.unwrap();
            socket.write_all(b"{}\n").await.unwrap();
            first[0]
        });
        let url = format!("stratum+ssl://localhost:{port}");
        assert!(Connection::connect(&url).await.is_err());
        // 0x16 is a TLS handshake record, not a JSON message.
        assert_eq!(server.await.unwrap(), 0x16);
    }

    #[tokio::test]
    async fn plain_pool_over_ipv6() {
        // Hosts without IPv6 have nothing to test here.
        let Ok(listener) = TcpListener::bind("[::1]:0").await else {
            return;
        };
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut conn = Connection::new(socket);
            let msg = conn.read_message().await.unwrap().unwrap();
            conn.write_message(&msg).await.unwrap();
        });
        let mut conn = Connection::connect(&format!("stratum+tcp://[::1]:{port}")).await.unwrap();
        conn.write_message(&JsonRpcMessage::request(1, "m", json!([]))).await.unwrap();
        assert_eq!(conn.read_message().await.unwrap().unwrap().id(), Some(1));
    }

    #[tokio::test]
    async fn test_message_roundtrip() {
        // Create a local test server
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Spawn server task
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut conn = Connection::new(socket);

            // Echo messages back
            while let Ok(Some(msg)) = conn.read_message().await {
                conn.write_message(&msg).await.unwrap();
            }
        });

        // Connect client
        let stream = TcpStream::connect(addr).await.unwrap();
        let mut conn = Connection::new(stream);

        // Send a message
        let request = JsonRpcMessage::request(1, "test.method", json!(["param1", "param2"]));
        conn.write_message(&request).await.unwrap();

        // Read it back
        let response = conn.read_message().await.unwrap().unwrap();
        assert_eq!(response.id(), Some(1));
        assert_eq!(response.method(), Some("test.method"));
    }
}
