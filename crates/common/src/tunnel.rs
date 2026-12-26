//! Connections through the port of the web panel, for servers that can only be reached over
//! HTTPS: behind a Cloudflare Tunnel or another reverse proxy.
//!
//! WebSocket messages carry the bytes of the usual connection, which has its own TLS and
//! certificate inside. The proxy ends the outer HTTPS, but can neither read nor change
//! what it passes on.

use crate::tls::fingerprint;
use anyhow::{Context, Result, anyhow, bail};
use bytes::BytesMut;
use futures::{SinkExt, StreamExt};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use rustls_platform_verifier::Verifier;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::net::TcpStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderValue, StatusCode, Uri};
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Bytes, Error, Message, handshake};

/// Names of the services, the last part of the path.
pub const TRANSFER: &str = "transfer";
pub const PROXMOX: &str = "proxmox";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Cloudflare ends connections after 100 seconds without a message.
const PING: Duration = Duration::from_secs(25);
const SILENCE: Duration = Duration::from_secs(80);
const PIECE: usize = 64 * 1024;
const BUFFER: usize = 256 * 1024;

/// A service token of Cloudflare Access.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AccessToken {
    pub id: String,
    pub secret: String,
}

/// Where a server can be reached over HTTPS.
#[derive(Clone)]
pub struct Target {
    host: String,
    port: u16,
    access: Option<AccessToken>,
}

/// Whether an address means HTTPS and not HOST:PORT.
pub fn is_web(address: &str) -> bool {
    address.contains("://")
}

impl Target {
    /// Understands `https://HOST` and `https://HOST:PORT`.
    pub fn new(address: &str, access: Option<AccessToken>) -> Result<Self> {
        let uri: Uri = address.trim().parse().with_context(|| format!("{address:?} is invalid"))?;
        if uri.scheme_str() != Some("https") {
            bail!("{address:?} must start with https://");
        }
        if uri.path().len() > 1 || uri.query().is_some() {
            bail!("{address:?} must not have a path");
        }
        if uri.authority().is_some_and(|a| a.as_str().contains('@')) {
            bail!("the address must not contain a password");
        }
        let host = uri.host().filter(|h| !h.is_empty()).context("the address has no host")?;
        Ok(Self { host: host.to_owned(), port: uri.port_u16().unwrap_or(443), access })
    }

    /// Opens a connection to a service. `pin` is the fingerprint of the server, if known.
    pub async fn open(&self, service: &str, pin: Option<&[u8]>) -> Result<DuplexStream> {
        tokio::time::timeout(CONNECT_TIMEOUT, self.connect(service, pin))
            .await
            .with_context(|| format!("{} did not answer", self.host))?
    }

    async fn connect(&self, service: &str, pin: Option<&[u8]>) -> Result<DuplexStream> {
        let bare = self.host.trim_start_matches('[').trim_end_matches(']');
        let tcp = TcpStream::connect((bare, self.port))
            .await
            .with_context(|| format!("cannot reach {}", self.host))?;
        tcp.set_nodelay(true)?;
        let name = ServerName::try_from(bare.to_owned()).context("the host name is invalid")?;
        let tls = tokio_rustls::TlsConnector::from(Arc::new(outer_tls(pin)?))
            .connect(name, tcp)
            .await
            .with_context(|| format!("no secure connection to {}", self.host))?;
        let port = if self.port == 443 { String::new() } else { format!(":{}", self.port) };
        let mut request =
            format!("wss://{}{port}/tunnel/{service}", self.host).into_client_request()?;
        let headers = request.headers_mut();
        let agent = concat!("dyskova/", env!("CARGO_PKG_VERSION"));
        headers.insert("user-agent", HeaderValue::from_static(agent));
        if let Some(token) = &self.access {
            let mut secret = HeaderValue::from_str(&token.secret)?;
            secret.set_sensitive(true);
            headers.insert("cf-access-client-id", HeaderValue::from_str(&token.id)?);
            headers.insert("cf-access-client-secret", secret);
        }
        match tokio_tungstenite::client_async_with_config(request, tls, Some(limits())).await {
            Ok((socket, _)) => Ok(carry(socket)),
            Err(Error::Http(answer)) => Err(self.explain(answer.status())),
            Err(e) => Err(anyhow::Error::from(e).context("the connection was refused")),
        }
    }

    fn explain(&self, status: StatusCode) -> anyhow::Error {
        let host = &self.host;
        let code = status.as_u16();
        match code {
            300..=399 | 401 | 403 => anyhow!(
                "{host} asks for a sign-in (HTTP {code}); with Cloudflare Access, give this \
                 device a service token"
            ),
            404 => anyhow!(
                "{host} does not offer this (HTTP 404); is it a Dyskova server, and is the \
                 connection through the web port turned on in its settings?"
            ),
            502..=504 | 520..=530 => anyhow!(
                "{host} answers, but the Dyskova server behind it does not (HTTP {code}); \
                 check the tunnel on the server"
            ),
            _ => anyhow!("{host} refused the connection (HTTP {code})"),
        }
    }
}

/// Accepts what the operating system trusts, and also the certificate of the paired
/// server itself, so that `https://` works without a proxy in between.
#[derive(Debug)]
struct PublicOrPinned {
    public: Verifier,
    pin: Option<Vec<u8>>,
}

impl ServerCertVerifier for PublicOrPinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let pinned = self.pin.as_ref().is_some_and(|pin| {
            pin.len() >= crate::pairing::PIN_LEN && fingerprint(end_entity).starts_with(pin)
        });
        if pinned {
            return Ok(ServerCertVerified::assertion());
        }
        self.public.verify_server_cert(end_entity, intermediates, server_name, ocsp, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.public.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.public.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.public.supported_verify_schemes()
    }
}

fn outer_tls(pin: Option<&[u8]>) -> Result<rustls::ClientConfig> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let verifier =
        PublicOrPinned { public: Verifier::new(provider.clone())?, pin: pin.map(<[u8]>::to_vec) };
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

fn limits() -> WebSocketConfig {
    let max = Some(1024 * 1024);
    WebSocketConfig::default().max_message_size(max).max_frame_size(max)
}

/// The answer to the `Sec-WebSocket-Key` of a client.
pub fn accept_key(key: &[u8]) -> String {
    handshake::derive_accept_key(key)
}

/// The side of the server, after it has answered the request.
pub async fn accept<S>(io: S) -> DuplexStream
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    carry(WebSocketStream::from_raw_socket(io, Role::Server, Some(limits())).await)
}

/// Moves bytes between messages and the returned stream until one side ends.
fn carry<S>(socket: WebSocketStream<S>) -> DuplexStream
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (inner, stream) = tokio::io::duplex(BUFFER);
    tokio::spawn(async move {
        let (mut from_inner, mut to_inner) = tokio::io::split(inner);
        let (mut sink, mut source) = socket.split();
        // Both directions run on their own, so that neither can hold up the other.
        let receive = async {
            while let Ok(Some(Ok(message))) = tokio::time::timeout(SILENCE, source.next()).await {
                match message {
                    Message::Binary(data) => {
                        if to_inner.write_all(&data).await.is_err() {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            let _ = to_inner.shutdown().await;
        };
        let send = async {
            let mut buffer = BytesMut::new();
            let mut ping = tokio::time::interval(PING);
            loop {
                buffer.reserve(PIECE);
                let message = tokio::select! {
                    read = from_inner.read_buf(&mut buffer) => match read {
                        Ok(n) if n > 0 => Message::Binary(buffer.split().freeze()),
                        _ => break,
                    },
                    _ = ping.tick() => Message::Ping(Bytes::new()),
                };
                if sink.send(message).await.is_err() {
                    return;
                }
            }
            let _ = sink.close().await;
        };
        tokio::pin!(receive);
        tokio::select! {
            () = &mut receive => {}
            () = send => {
                let _ = tokio::time::timeout(Duration::from_secs(5), receive).await;
            }
        }
    });
    stream
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        let target = |a: &str| Target::new(a, None).map(|t| (t.host, t.port));
        assert_eq!(target("https://disk.example.com").unwrap(), ("disk.example.com".into(), 443));
        assert_eq!(target(" https://[::1]:8443/ ").unwrap(), ("[::1]".into(), 8443));
        for bad in ["http://a", "https://", "https://a/b", "https://a?b", "https://x:y@a", "a:1"] {
            assert!(target(bad).is_err(), "{bad}");
        }
        assert!(is_web("https://a") && !is_web("a:7443") && !is_web("[::1]:7443"));
    }

    async fn pair() -> (DuplexStream, DuplexStream) {
        let (a, b) = tokio::io::duplex(1000);
        let client = WebSocketStream::from_raw_socket(a, Role::Client, Some(limits())).await;
        (carry(client), accept(b).await)
    }

    #[tokio::test]
    async fn both_directions_at_once() {
        let (a, b) = pair().await;
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i * 7 / 3) as u8).collect();
        let run = |s: DuplexStream, data: Vec<u8>| async move {
            let (mut read, mut write) = tokio::io::split(s);
            let expected = data.clone();
            // Nobody reads before everything is written, unless the other task runs.
            let writer = tokio::spawn(async move {
                write.write_all(&data).await.unwrap();
                write.flush().await.unwrap();
                write
            });
            let mut got = vec![0; expected.len()];
            read.read_exact(&mut got).await.unwrap();
            assert!(got == expected);
            drop(writer.await.unwrap());
        };
        tokio::join!(run(a, data.clone()), run(b, data));
    }

    #[tokio::test]
    async fn the_end_of_one_side_reaches_the_other() {
        let (mut a, mut b) = pair().await;
        a.write_all(b"last words").await.unwrap();
        drop(a);
        let mut got = Vec::new();
        b.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"last words");
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_connections_stay_and_dead_ones_end() {
        let (mut a, mut b) = pair().await;
        tokio::time::sleep(Duration::from_secs(3600)).await;
        a.write_all(b"x").await.unwrap();
        assert_eq!(b.read_u8().await.unwrap(), b'x');
        // The other side of this one never answers.
        let (socket, _silent) = tokio::io::duplex(100_000);
        let mut stream = accept(socket).await;
        assert_eq!(stream.read(&mut [0; 1]).await.unwrap(), 0);
    }
}
