//! TLS 1.3 configuration for both transports.
//!
//! There is no way to build an unencrypted transport: every constructor needs a
//! certificate or a pin, and only TLS 1.3 suites can be configured.

use crate::transport::TransportKind;
use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, aws_lc_rs, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{DigitallySignedStruct, SignatureScheme, SupportedCipherSuite};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub const ALPN: &[u8] = b"dyskova/1";
/// Offered instead of [`ALPN`] by QUIC clients that must not use AES-128-GCM.
const ALPN_NO_AES128: &[u8] = b"dyskova/1 no-aes128";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CipherSuite {
    #[serde(rename = "TLS_AES_256_GCM_SHA384")]
    Aes256Gcm,
    #[serde(rename = "TLS_CHACHA20_POLY1305_SHA256")]
    ChaCha20Poly1305,
    #[serde(rename = "TLS_AES_128_GCM_SHA256")]
    Aes128Gcm,
}

impl CipherSuite {
    pub const ALL: [CipherSuite; 3] = [Self::Aes256Gcm, Self::ChaCha20Poly1305, Self::Aes128Gcm];

    fn suite(self) -> SupportedCipherSuite {
        match self {
            Self::Aes256Gcm => aws_lc_rs::cipher_suite::TLS13_AES_256_GCM_SHA384,
            Self::ChaCha20Poly1305 => aws_lc_rs::cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
            Self::Aes128Gcm => aws_lc_rs::cipher_suite::TLS13_AES_128_GCM_SHA256,
        }
    }
}

/// Crypto provider restricted to the given suites, in order of preference.
///
/// QUIC protects its first packets with AES-128-GCM keys derived from public
/// values (RFC 9001), so rustls insists on having that suite. When it is not
/// enabled it is added at the end, and [`SuiteGuard`] keeps it from being used
/// for a connection.
pub fn provider(suites: &[CipherSuite], transport: TransportKind) -> Result<Arc<CryptoProvider>> {
    if suites.is_empty() {
        bail!("at least one cipher suite must be enabled");
    }
    let mut provider = aws_lc_rs::default_provider();
    provider.cipher_suites = suites.iter().map(|s| s.suite()).collect();
    if transport == TransportKind::Quic && !suites.contains(&CipherSuite::Aes128Gcm) {
        provider.cipher_suites.push(CipherSuite::Aes128Gcm.suite());
    }
    Ok(Arc::new(provider))
}

/// Presents the certificate unless the handshake would select AES-128-GCM
/// against the settings of the server or the client.
#[derive(Debug)]
struct SuiteGuard {
    key: Arc<CertifiedKey>,
    /// Suites in the order in which the server selects them.
    order: Vec<rustls::CipherSuite>,
    aes128_allowed: bool,
}

impl ResolvesServerCert for SuiteGuard {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let selected = self.order.iter().find(|s| hello.cipher_suites().contains(s))?;
        if *selected == rustls::CipherSuite::TLS13_AES_128_GCM_SHA256 {
            let refused = hello.alpn().is_some_and(|mut a| a.any(|p| p == ALPN_NO_AES128));
            if refused || !self.aes128_allowed {
                return None;
            }
        }
        Some(self.key.clone())
    }
}

/// SHA-256 fingerprint of a DER certificate.
pub fn fingerprint(cert: &[u8]) -> [u8; 32] {
    Sha256::digest(cert).into()
}

pub fn server_config(
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    suites: &[CipherSuite],
    transport: TransportKind,
) -> Result<rustls::ServerConfig> {
    let provider = provider(suites, transport)?;
    let guard = SuiteGuard {
        key: Arc::new(
            CertifiedKey::from_der(vec![cert], key, &provider)
                .context("the server certificate is not usable")?,
        ),
        order: provider.cipher_suites.iter().map(|s| s.suite()).collect(),
        aes128_allowed: suites.contains(&CipherSuite::Aes128Gcm),
    };
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(guard));
    config.alpn_protocols = vec![ALPN.to_vec(), ALPN_NO_AES128.to_vec()];
    // The server's order of preference decides, so its settings take effect.
    config.ignore_client_order = true;
    Ok(config)
}

/// Accepts exactly one certificate, identified by its fingerprint or, while
/// pairing, by the leading bytes of the fingerprint.
#[derive(Debug)]
pub struct PinVerifier {
    pin: Vec<u8>,
    seen: Mutex<Option<[u8; 32]>>,
    provider: Arc<CryptoProvider>,
}

impl PinVerifier {
    /// Full fingerprint of the certificate accepted in the last handshake.
    pub fn seen(&self) -> Option<[u8; 32]> {
        *self.seen.lock()
    }
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let actual = fingerprint(end_entity);
        if self.pin.len() < crate::pairing::PIN_LEN || !actual.starts_with(&self.pin) {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ));
        }
        *self.seen.lock() = Some(actual);
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

pub fn client_config(
    pin: &[u8],
    suites: &[CipherSuite],
    transport: TransportKind,
) -> Result<(rustls::ClientConfig, Arc<PinVerifier>)> {
    let provider = provider(suites, transport)?;
    let verifier = Arc::new(PinVerifier {
        pin: pin.to_vec(),
        seen: Mutex::new(None),
        provider: provider.clone(),
    });
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier.clone())
        .with_no_client_auth();
    let restricted = transport == TransportKind::Quic && !suites.contains(&CipherSuite::Aes128Gcm);
    let alpn = if restricted { ALPN_NO_AES128 } else { ALPN };
    config.alpn_protocols = vec![alpn.to_vec()];
    Ok((config, verifier))
}

/// Protection of the very first QUIC packets, fixed by RFC 9001.
pub(crate) fn quic_initial_suite() -> Result<rustls::quic::Suite> {
    match aws_lc_rs::cipher_suite::TLS13_AES_128_GCM_SHA256 {
        SupportedCipherSuite::Tls13(suite) => {
            suite.quic_suite().context("the initial QUIC suite is missing")
        }
        _ => bail!("the initial QUIC suite is missing"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{connector, quic_listen};
    use CipherSuite::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn cert() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
        let c = rcgen::generate_simple_self_signed(["dyskova".to_owned()]).unwrap();
        (c.cert.into(), PrivateKeyDer::Pkcs8(c.signing_key.serialize_der().into()))
    }

    /// Connects over QUIC and exchanges a byte.
    async fn quic(server: &[CipherSuite], client: &[CipherSuite], right_pin: bool) -> Result<()> {
        let (cert, key) = cert();
        let pin = if right_pin { fingerprint(&cert) } else { [0; 32] };
        let tls = server_config(cert, key, server, TransportKind::Quic)?;
        let endpoint = quic_listen(([127, 0, 0, 1], 0).into(), tls, b"secret")?;
        let addr = endpoint.local_addr()?;
        tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                if let Ok(conn) = incoming.await
                    && let Ok((mut send, mut recv)) = conn.accept_bi().await
                {
                    let _ = send.write_all(&[recv.read_u8().await.unwrap() + 1]).await;
                    let _ = conn.closed().await;
                }
            }
        });
        let (tls, _) = client_config(&pin, client, TransportKind::Quic)?;
        let mut stream = connector(TransportKind::Quic, addr, tls)?.open().await?;
        stream.write_all(&[41]).await?;
        assert_eq!(stream.read_u8().await?, 42);
        Ok(())
    }

    #[tokio::test]
    async fn quic_uses_only_enabled_suites() {
        for suite in CipherSuite::ALL {
            quic(&[suite], &CipherSuite::ALL, true).await.unwrap();
            quic(&CipherSuite::ALL, &[suite], true).await.unwrap();
        }
        // Without a common suite the forced AES-128-GCM must not be used.
        assert!(quic(&[Aes256Gcm], &[ChaCha20Poly1305], true).await.is_err());
        assert!(quic(&[Aes128Gcm], &[ChaCha20Poly1305], true).await.is_err());
        assert!(quic(&[ChaCha20Poly1305], &[Aes128Gcm], true).await.is_err());
    }

    /// A server that restarted after a crash tells its old clients at once. The
    /// client talks to a relay that switches from one server to the other.
    #[tokio::test]
    async fn clients_notice_a_restarted_server() {
        use tokio::net::UdpSocket;
        let (cert, key) = cert();
        let pin = fingerprint(&cert);
        let tls = server_config(cert, key, &CipherSuite::ALL, TransportKind::Quic).unwrap();
        let listen = || quic_listen(([127, 0, 0, 1], 0).into(), tls.clone(), b"secret").unwrap();
        let (first, second) = (listen(), listen());
        let target = tokio::sync::watch::Sender::new(first.local_addr().unwrap());
        let front = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = front.local_addr().unwrap();
        let current = target.subscribe();
        tokio::spawn(async move {
            let back = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let (mut a, mut b) = ([0; 65536], [0; 65536]);
            let mut client = None;
            loop {
                tokio::select! {
                    Ok((n, from)) = front.recv_from(&mut a) => {
                        client = Some(from);
                        let to = *current.borrow();
                        let _ = back.send_to(&a[..n], to).await;
                    }
                    Ok((n, from)) = back.recv_from(&mut b) => {
                        if from == *current.borrow() && let Some(to) = client {
                            let _ = front.send_to(&b[..n], to).await;
                        }
                    }
                }
            }
        });
        tokio::spawn(async move {
            let conn = first.accept().await.unwrap().await.unwrap();
            let (mut send, mut recv) = conn.accept_bi().await.unwrap();
            send.write_all(&[recv.read_u8().await.unwrap()]).await.unwrap();
            conn.closed().await;
        });
        let (client, _) = client_config(&pin, &CipherSuite::ALL, TransportKind::Quic).unwrap();
        let mut stream =
            connector(TransportKind::Quic, addr, client).unwrap().open().await.unwrap();
        stream.write_all(&[7]).await.unwrap();
        assert_eq!(stream.read_u8().await.unwrap(), 7);

        target.send_replace(second.local_addr().unwrap());
        let start = std::time::Instant::now();
        assert!(stream.read_u8().await.is_err());
        assert!(start.elapsed().as_secs() < 8, "took {:?}", start.elapsed());
    }

    #[tokio::test]
    async fn a_different_certificate_is_refused() {
        assert!(quic(&CipherSuite::ALL, &CipherSuite::ALL, false).await.is_err());
    }
}
