//! QUIC and TCP + TLS 1.3 behind one stream type.

use crate::{tls, tunnel};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls_pki_types::ServerName;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransportKind {
    #[default]
    Quic,
    Tcp,
    /// Through the port of the web panel, see [`crate::tunnel`].
    Web,
}

/// Any stream below or above TLS.
pub trait Io: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}

/// An encrypted, bidirectional byte stream.
pub enum BiStream {
    Quic { send: quinn::SendStream, recv: quinn::RecvStream },
    Tls(Box<dyn Io>),
}

impl AsyncRead for BiStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Quic { recv, .. } => AsyncRead::poll_read(Pin::new(recv), cx, buf),
            Self::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for BiStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Quic { send, .. } => AsyncWrite::poll_write(Pin::new(send), cx, buf),
            Self::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Quic { send, .. } => AsyncWrite::poll_flush(Pin::new(send), cx),
            Self::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Quic { send, .. } => AsyncWrite::poll_shutdown(Pin::new(send), cx),
            Self::Tls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Opens streams to one server.
#[async_trait]
pub trait Connector: Send + Sync {
    async fn open(&self) -> Result<BiStream>;
}

fn quic_transport() -> Result<Arc<quinn::TransportConfig>> {
    let mut t = quinn::TransportConfig::default();
    t.max_idle_timeout(Some(Duration::from_secs(20).try_into()?));
    t.keep_alive_interval(Some(Duration::from_secs(5)));
    t.max_concurrent_bidi_streams(256u32.into());
    t.max_concurrent_uni_streams(0u32.into());
    t.stream_receive_window((8u32 * 1024 * 1024).into());
    t.receive_window((64u32 * 1024 * 1024).into());
    t.send_window(64 * 1024 * 1024);
    Ok(Arc::new(t))
}

fn quic_server_config(tls: rustls::ServerConfig) -> Result<quinn::ServerConfig> {
    let crypto = QuicServerConfig::with_initial(Arc::new(tls), tls::quic_initial_suite()?)?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(quic_transport()?);
    Ok(config)
}

/// Authenticates the resets that a restarted server sends for connections it no
/// longer knows. Clients then reconnect at once instead of waiting for a timeout.
struct ResetKey([u8; 32]);

impl quinn::crypto::HmacKey for ResetKey {
    fn sign(&self, data: &[u8], signature_out: &mut [u8]) {
        signature_out.copy_from_slice(blake3::keyed_hash(&self.0, data).as_bytes());
    }

    fn signature_len(&self) -> usize {
        32
    }

    fn verify(&self, data: &[u8], signature: &[u8]) -> Result<(), quinn::crypto::CryptoError> {
        // Comparing BLAKE3 hashes takes constant time.
        let signature: [u8; 32] = signature.try_into().map_err(|_| quinn::crypto::CryptoError)?;
        if blake3::keyed_hash(&self.0, data) == signature {
            Ok(())
        } else {
            Err(quinn::crypto::CryptoError)
        }
    }
}

/// Listens for QUIC. `secret` must stay the same over restarts.
pub fn quic_listen(
    addr: SocketAddr,
    tls: rustls::ServerConfig,
    secret: &[u8],
) -> Result<quinn::Endpoint> {
    let reset = blake3::derive_key("dyskova 2026 quic stateless reset", secret);
    let id = blake3::derive_key("dyskova 2026 quic connection ids", secret);
    let mut id_key = [0; 8];
    id_key.copy_from_slice(&id[..8]);
    let mut config = quinn::EndpointConfig::new(Arc::new(ResetKey(reset)));
    config.cid_generator(move || {
        let id_key = u64::from_le_bytes(id_key);
        Box::new(quinn_proto::HashedConnectionIdGenerator::from_key(id_key))
    });
    let socket = std::net::UdpSocket::bind(addr)?;
    let runtime = Arc::new(quinn::TokioRuntime);
    Ok(quinn::Endpoint::new(config, Some(quic_server_config(tls)?), socket, runtime)?)
}

pub struct QuicConnector {
    addr: SocketAddr,
    config: quinn::ClientConfig,
    conn: tokio::sync::Mutex<Option<(quinn::Endpoint, quinn::Connection)>>,
}

impl QuicConnector {
    pub fn new(addr: SocketAddr, tls: rustls::ClientConfig) -> Result<Self> {
        let crypto = QuicClientConfig::with_initial(Arc::new(tls), tls::quic_initial_suite()?)?;
        let mut config = quinn::ClientConfig::new(Arc::new(crypto));
        config.transport_config(quic_transport()?);
        Ok(Self { addr, config, conn: tokio::sync::Mutex::new(None) })
    }
}

#[async_trait]
impl Connector for QuicConnector {
    async fn open(&self) -> Result<BiStream> {
        let conn = {
            let mut slot = self.conn.lock().await;
            match &*slot {
                Some((_, c)) if c.close_reason().is_none() => c.clone(),
                _ => {
                    let bind: SocketAddr = if self.addr.is_ipv4() {
                        ([0, 0, 0, 0], 0).into()
                    } else {
                        ([0u16; 8], 0).into()
                    };
                    let endpoint = quinn::Endpoint::client(bind)?;
                    let connecting =
                        endpoint.connect_with(self.config.clone(), self.addr, "dyskova")?;
                    let conn = tokio::time::timeout(CONNECT_TIMEOUT, connecting)
                        .await
                        .context("the server did not answer over QUIC")??;
                    *slot = Some((endpoint, conn.clone()));
                    conn
                }
            }
        };
        let (send, recv) = conn.open_bi().await?;
        Ok(BiStream::Quic { send, recv })
    }
}

pub struct TcpConnector {
    addr: SocketAddr,
    tls: tokio_rustls::TlsConnector,
}

impl TcpConnector {
    pub fn new(addr: SocketAddr, tls: rustls::ClientConfig) -> Self {
        Self { addr, tls: Arc::new(tls).into() }
    }
}

#[async_trait]
impl Connector for TcpConnector {
    async fn open(&self) -> Result<BiStream> {
        let connect = async {
            let tcp = TcpStream::connect(self.addr).await?;
            tcp.set_nodelay(true)?;
            let name = ServerName::try_from("dyskova").expect("static name is valid");
            anyhow::Ok(self.tls.connect(name, tcp).await?)
        };
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, connect)
            .await
            .context("the server did not answer over TCP")??;
        Ok(BiStream::Tls(Box::new(stream)))
    }
}

/// Like [`TcpConnector`], but through a WebSocket.
pub struct WebConnector {
    target: tunnel::Target,
    pin: Vec<u8>,
    tls: tokio_rustls::TlsConnector,
}

impl WebConnector {
    pub fn new(target: tunnel::Target, pin: &[u8], tls: rustls::ClientConfig) -> Self {
        Self { target, pin: pin.to_vec(), tls: Arc::new(tls).into() }
    }
}

#[async_trait]
impl Connector for WebConnector {
    async fn open(&self) -> Result<BiStream> {
        let outer = self.target.open(tunnel::TRANSFER, Some(&self.pin)).await?;
        let name = ServerName::try_from("dyskova").expect("static name is valid");
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, self.tls.connect(name, outer))
            .await
            .context("the server did not answer through the web port")??;
        Ok(BiStream::Tls(Box::new(stream)))
    }
}

pub fn connector(
    kind: TransportKind,
    addr: SocketAddr,
    tls: rustls::ClientConfig,
) -> Result<Arc<dyn Connector>> {
    Ok(match kind {
        TransportKind::Quic => Arc::new(QuicConnector::new(addr, tls)?),
        TransportKind::Tcp => Arc::new(TcpConnector::new(addr, tls)),
        TransportKind::Web => bail!("the web port needs an address that starts with https://"),
    })
}
