//! Connection to the server.

use crate::config::ServerConfig;
use anyhow::{Context, Result, anyhow, bail};
use dyskova_common::frame::{read_data, read_msg, write_data, write_msg};
use dyskova_common::ids::{ChunkHash, Id};
use dyskova_common::pairing::PairingCode;
use dyskova_common::proto::{
    ClientStats, DiskInfo, ErrorCode, NodeInfo, NumberedOp, OpResult, Request, Response, TrashEntry,
};
use dyskova_common::ratelimit::Limiter;
use dyskova_common::tls::{self, CipherSuite, PinVerifier};
use dyskova_common::transport::{BiStream, Connector, TransportKind, WebConnector, connector};
use dyskova_common::tunnel::{self, AccessToken, Target};
use dyskova_common::{CHUNK_SIZE, DATA_PIECE, PROTO_VERSION};
use parking_lot::Mutex;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const DATA_TIMEOUT: Duration = Duration::from_secs(30);
/// After a failed connection attempt further requests fail immediately.
const FAIL_FAST: Duration = Duration::from_secs(2);
const MAX_IDLE_STREAMS: usize = 16;

/// The server answered, but with an error.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ServerError {
    pub code: ErrorCode,
    pub message: String,
}

pub struct Remote {
    config: Mutex<ServerConfig>,
    connector: Mutex<Option<Arc<dyn Connector>>>,
    idle: Mutex<Vec<(BiStream, Instant)>>,
    failed: Mutex<Option<(Instant, String)>>,
    epoch: Mutex<Option<Id>>,
    pub upload: Limiter,
    pub download: Limiter,
}

async fn resolve(address: &str) -> Result<SocketAddr> {
    let found = tokio::net::lookup_host(address)
        .await
        .with_context(|| format!("cannot resolve {address:?}; use HOST:PORT"))?
        .next();
    found.with_context(|| format!("{address:?} has no address"))
}

/// Prepares connections to the server whose fingerprint starts with `pin`.
async fn connect_to(
    address: &str,
    transport: TransportKind,
    access: Option<&AccessToken>,
    pin: &[u8],
    suites: &[CipherSuite],
) -> Result<(Arc<dyn Connector>, Arc<PinVerifier>)> {
    let (tls, verifier) = tls::client_config(pin, suites, transport)?;
    let connector = if transport == TransportKind::Web {
        Arc::new(WebConnector::new(Target::new(address, access.cloned())?, pin, tls))
    } else {
        connector(transport, resolve(address).await?, tls)?
    };
    Ok((connector, verifier))
}

fn unwrap(response: Response) -> Result<Response> {
    match response {
        Response::Error { code, message } => Err(ServerError { code, message }.into()),
        other => Ok(other),
    }
}

/// Redeems a pairing code. The secret is only sent to the server whose
/// certificate matches the fingerprint inside the code.
pub async fn pair(
    address: &str,
    code: &str,
    device_name: &str,
    transport: TransportKind,
    suites: &[CipherSuite],
    access: Option<&AccessToken>,
) -> Result<ServerConfig> {
    let code = PairingCode::decode(code).map_err(|e| anyhow!("invalid pairing code: {e}"))?;
    let transport = if tunnel::is_web(address) { TransportKind::Web } else { transport };
    let (connector, verifier) = connect_to(address, transport, access, &code.pin, suites).await?;
    let mut stream = connector
        .open()
        .await
        .context("cannot connect, or this is not the server that created the code")?;
    let request = Request::Pair {
        version: PROTO_VERSION,
        secret: code.secret.to_vec(),
        name: device_name.to_owned(),
        platform: format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
    };
    write_msg(&mut stream, &request).await?;
    match unwrap(read_msg(&mut stream).await?)? {
        Response::Paired { device, token } => Ok(ServerConfig {
            address: address.to_owned(),
            fingerprint: verifier.seen().context("the server certificate is unknown")?,
            device,
            token,
            device_name: device_name.to_owned(),
            transport,
            cipher_suites: suites.to_vec(),
            access: access.cloned(),
        }),
        other => bail!("unexpected answer: {other:?}"),
    }
}

impl Remote {
    pub fn new(config: ServerConfig, upload_limit: u64, download_limit: u64) -> Self {
        Self {
            config: Mutex::new(config),
            connector: Mutex::default(),
            idle: Mutex::default(),
            failed: Mutex::default(),
            epoch: Mutex::default(),
            upload: Limiter::new(upload_limit),
            download: Limiter::new(download_limit),
        }
    }

    pub fn device_name(&self) -> String {
        self.config.lock().device_name.clone()
    }

    /// Uses another way to the same server from now on.
    pub fn move_to(&self, config: ServerConfig) {
        *self.config.lock() = config;
        self.connector.lock().take();
        self.idle.lock().clear();
        self.failed.lock().take();
    }

    /// `None` while connected, otherwise the reason of the last failure.
    pub fn offline_reason(&self) -> Option<String> {
        self.failed.lock().as_ref().map(|(_, m)| m.clone())
    }

    /// Changes when the server was restored from a backup.
    pub fn epoch(&self) -> Option<Id> {
        *self.epoch.lock()
    }

    async fn connect(&self) -> Result<BiStream> {
        let config = self.config.lock().clone();
        let known = self.connector.lock().clone();
        let connector = match known {
            Some(c) => c,
            None => {
                let c = &config;
                let access = c.access.as_ref();
                let (pin, suites) = (&c.fingerprint, &c.cipher_suites);
                let (new, _) = connect_to(&c.address, c.transport, access, pin, suites).await?;
                let mut slot = self.connector.lock();
                // The address may have changed in the meantime.
                if *self.config.lock() != config {
                    bail!("the address of the server changed");
                }
                slot.get_or_insert(new).clone()
            }
        };
        let mut stream = connector.open().await?;
        let hello =
            Request::Hello { version: PROTO_VERSION, device: config.device, token: config.token };
        write_msg(&mut stream, &hello).await?;
        let answer = tokio::time::timeout(Duration::from_secs(10), read_msg(&mut stream)).await??;
        match unwrap(answer)? {
            Response::Welcome { epoch, .. } => {
                let old = self.epoch.lock().replace(epoch);
                // The request that is waiting for this connection was made for
                // the old state of the server, so it must not be sent.
                if old.is_some_and(|old| old != epoch) {
                    bail!("the server was restored from a backup");
                }
            }
            other => bail!("unexpected answer: {other:?}"),
        }
        Ok(stream)
    }

    /// Returns a stream and whether it was used before.
    async fn stream(&self, fresh: bool) -> Result<(BiStream, bool)> {
        if !fresh {
            let mut idle = self.idle.lock();
            // The server closes streams after two idle minutes.
            idle.retain(|(_, since)| since.elapsed() < Duration::from_secs(90));
            if let Some((stream, _)) = idle.pop() {
                return Ok((stream, true));
            }
        }
        if let Some((when, reason)) = &*self.failed.lock()
            && when.elapsed() < FAIL_FAST
        {
            bail!("{reason}");
        }
        match self.connect().await {
            Ok(stream) => {
                if self.failed.lock().take().is_some() {
                    tracing::info!("connected to the server");
                }
                Ok((stream, false))
            }
            Err(e) => {
                self.lost(&e);
                Err(e)
            }
        }
    }

    fn lost(&self, e: &anyhow::Error) {
        self.connector.lock().take();
        self.idle.lock().clear();
        if self.failed.lock().replace((Instant::now(), format!("{e:#}"))).is_none() {
            tracing::warn!("connection to the server lost: {e:#}");
        }
    }

    fn give_back(&self, stream: BiStream) {
        let mut idle = self.idle.lock();
        if idle.len() < MAX_IDLE_STREAMS {
            idle.push((stream, Instant::now()));
        }
    }

    /// Sends a request. All requests are safe to repeat, so a stream that died
    /// while idle is replaced once.
    async fn call(&self, request: &Request, timeout: Duration) -> Result<Response> {
        self.call_in(None, request, timeout).await
    }

    /// Like [`Self::call`], but only while the server has the given epoch.
    async fn call_in(
        &self,
        epoch: Option<Id>,
        request: &Request,
        timeout: Duration,
    ) -> Result<Response> {
        let mut fresh = false;
        loop {
            let (mut stream, reused) = self.stream(fresh).await?;
            // Another request may have noticed the new epoch while this one was
            // connecting, so the check in `connect` alone is not enough.
            if epoch.is_some() && epoch != self.epoch() {
                self.give_back(stream);
                bail!("the server was restored from a backup");
            }
            let exchange = async {
                write_msg(&mut stream, request).await?;
                read_msg::<_, Response>(&mut stream).await
            };
            let error = match tokio::time::timeout(timeout, exchange).await {
                Ok(Ok(response)) => {
                    self.give_back(stream);
                    return unwrap(response);
                }
                Ok(Err(e)) => anyhow::Error::from(e),
                Err(_) => anyhow!("the server does not answer"),
            };
            if !reused {
                self.lost(&error);
                return Err(error);
            }
            fresh = true;
        }
    }

    pub async fn disks(&self) -> Result<Vec<DiskInfo>> {
        match self.call(&Request::ListDisks, REQUEST_TIMEOUT).await? {
            Response::Disks(d) => Ok(d),
            other => bail!("unexpected answer: {other:?}"),
        }
    }

    /// Asks for changes after `since`, a number that only means something while
    /// the server has the given epoch.
    pub async fn changes(
        &self,
        disk: Id,
        epoch: Id,
        since: u64,
        wait: Duration,
    ) -> Result<(Vec<NodeInfo>, u64, bool)> {
        let request = Request::GetChanges { disk, since, wait_ms: wait.as_millis() as u32 };
        match self.call_in(Some(epoch), &request, REQUEST_TIMEOUT + wait).await? {
            Response::Changes { nodes, next, more } => Ok((nodes, next, more)),
            other => bail!("unexpected answer: {other:?}"),
        }
    }

    pub async fn node(&self, disk: Id, epoch: Id, id: Id) -> Result<Option<NodeInfo>> {
        match self.call_in(Some(epoch), &Request::GetNode { disk, id }, REQUEST_TIMEOUT).await? {
            Response::Node(n) => Ok(n),
            other => bail!("unexpected answer: {other:?}"),
        }
    }

    /// Sends changes that were prepared for the server state `epoch`.
    pub async fn push(&self, disk: Id, epoch: Id, ops: Vec<NumberedOp>) -> Result<Vec<OpResult>> {
        let timeout = REQUEST_TIMEOUT * 5;
        match self.call_in(Some(epoch), &Request::PushOps { disk, ops }, timeout).await? {
            Response::OpResults(r) => Ok(r),
            other => bail!("unexpected answer: {other:?}"),
        }
    }

    pub async fn trash(&self, disk: Id) -> Result<Vec<TrashEntry>> {
        match self.call(&Request::TrashList { disk }, REQUEST_TIMEOUT).await? {
            Response::Trash(t) => Ok(t),
            other => bail!("unexpected answer: {other:?}"),
        }
    }

    pub async fn trash_restore(&self, disk: Id, id: Id) -> Result<()> {
        self.call(&Request::TrashRestore { disk, id }, REQUEST_TIMEOUT).await.map(drop)
    }

    pub async fn report(&self, disk: Id, stats: ClientStats) -> Result<()> {
        self.call(&Request::ReportStats { disk, stats }, REQUEST_TIMEOUT).await.map(drop)
    }

    /// Downloads the rest of a chunk. `data` holds the bytes received so far
    /// and keeps its progress when the connection breaks.
    pub async fn get_chunk(&self, disk: Id, hash: ChunkHash, data: &mut Vec<u8>) -> Result<()> {
        let mut fresh = false;
        loop {
            let (mut stream, reused) = self.stream(fresh).await?;
            match self.get_on(&mut stream, disk, hash, data).await {
                Ok(()) => {
                    self.give_back(stream);
                    return Ok(());
                }
                Err(e) if e.is::<ServerError>() => {
                    self.give_back(stream);
                    return Err(e);
                }
                Err(_) if reused => fresh = true,
                Err(e) => {
                    self.lost(&e);
                    return Err(e);
                }
            }
        }
    }

    async fn get_on(
        &self,
        stream: &mut BiStream,
        disk: Id,
        hash: ChunkHash,
        data: &mut Vec<u8>,
    ) -> Result<()> {
        write_msg(stream, &Request::GetChunk { disk, hash, offset: data.len() as u32 }).await?;
        let answer = tokio::time::timeout(REQUEST_TIMEOUT, read_msg(stream)).await??;
        let Response::ChunkData { len, offset } = unwrap(answer)? else {
            bail!("unexpected answer to a download");
        };
        let len = len as usize;
        if len > CHUNK_SIZE || offset as usize > data.len() {
            bail!("invalid chunk header");
        }
        data.truncate(offset as usize);
        while data.len() < len {
            let max = DATA_PIECE.min(len - data.len());
            let n = tokio::time::timeout(DATA_TIMEOUT, read_data(stream, data, max)).await??;
            self.download.acquire(n).await;
        }
        Ok(())
    }

    /// Uploads a chunk, continuing where an earlier attempt stopped. Returns
    /// only after the server confirmed that the chunk is stored.
    pub async fn put_chunk(&self, disk: Id, hash: ChunkHash, data: &[u8]) -> Result<()> {
        let mut fresh = false;
        loop {
            let (mut stream, reused) = self.stream(fresh).await?;
            match self.put_on(&mut stream, disk, hash, data).await {
                Ok(()) => {
                    self.give_back(stream);
                    return Ok(());
                }
                Err(e) if e.is::<ServerError>() => {
                    self.give_back(stream);
                    return Err(e);
                }
                Err(_) if reused => fresh = true,
                Err(e) => {
                    self.lost(&e);
                    return Err(e);
                }
            }
        }
    }

    async fn put_on(
        &self,
        stream: &mut BiStream,
        disk: Id,
        hash: ChunkHash,
        data: &[u8],
    ) -> Result<()> {
        write_msg(stream, &Request::PutChunk { disk, hash, len: data.len() as u32 }).await?;
        let answer = tokio::time::timeout(REQUEST_TIMEOUT, read_msg(stream)).await??;
        let offset = match unwrap(answer)? {
            Response::ChunkStored => return Ok(()),
            Response::SendFrom { offset } => offset as usize,
            other => bail!("unexpected answer: {other:?}"),
        };
        let rest = data.get(offset..).context("invalid upload offset")?;
        for piece in rest.chunks(DATA_PIECE) {
            self.upload.acquire(piece.len()).await;
            tokio::time::timeout(DATA_TIMEOUT, write_data(stream, piece)).await??;
        }
        stream.flush().await?;
        // Slow storage providers may need a while.
        let answer = tokio::time::timeout(REQUEST_TIMEOUT * 5, read_msg(stream)).await??;
        match unwrap(answer)? {
            Response::ChunkStored => Ok(()),
            other => bail!("unexpected answer: {other:?}"),
        }
    }
}
