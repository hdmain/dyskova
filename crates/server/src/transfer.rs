//! Transfer service for clients over QUIC and TCP + TLS.

use crate::app::App;
use crate::auth::{self, Device};
use crate::config::Settings;
use crate::storage::outage::Paused;
use crate::{chunks, meta};
use anyhow::{Context, Result};
use dyskova_common::frame::{MAX_FRAME, read_data, read_msg_opt, write_data, write_msg};
use dyskova_common::ids::{ChunkHash, Id};
use dyskova_common::proto::{ErrorCode, Op, OpResult, Request, Response};
use dyskova_common::transport::{BiStream, TransportKind, quic_listen};
use dyskova_common::{CHUNK_SIZE, DATA_PIECE, PROTO_VERSION, now_secs, tls};
use rusqlite::params;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;
use tokio::io::{AsyncWriteExt, DuplexStream};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// Frames are tiny until a peer has authenticated.
const MAX_LOGIN_FRAME: usize = 4096;
const MAX_CONNECTIONS: usize = 1024;
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const DATA_TIMEOUT: Duration = Duration::from_secs(60);

const REBIND_RETRIES: u32 = 100;
const REBIND_DELAY: Duration = Duration::from_millis(100);

/// Runs the listeners and restarts them when the settings change.
pub async fn run(app: Arc<App>, stop: CancellationToken) -> Result<()> {
    let mut settings = app.watch_settings();
    let mut retries = 0;
    loop {
        let current = settings.borrow_and_update().clone();
        let round = stop.child_token();
        let mut tasks = tokio::task::JoinSet::new();
        if let Err(e) = listen(&app, &current, &round, &mut tasks).await {
            round.cancel();
            while tasks.join_next().await.is_some() {}
            if retries == 0 || stop.is_cancelled() {
                return Err(e);
            }
            // After a change of settings, old connections can hold the port a little.
            retries -= 1;
            tokio::time::sleep(REBIND_DELAY).await;
            continue;
        }
        retries = REBIND_RETRIES;
        loop {
            tokio::select! {
                () = stop.cancelled() => {
                    round.cancel();
                    while tasks.join_next().await.is_some() {}
                    return Ok(());
                }
                changed = settings.changed() => {
                    changed?;
                    let new = settings.borrow_and_update().clone();
                    if (new.quic, new.tcp, &new.cipher_suites)
                        != (current.quic, current.tcp, &current.cipher_suites)
                    {
                        break;
                    }
                }
            }
        }
        tracing::info!("transfer settings changed, restarting the listeners");
        round.cancel();
        while tasks.join_next().await.is_some() {}
    }
}

async fn listen(
    app: &Arc<App>,
    settings: &Settings,
    stop: &CancellationToken,
    tasks: &mut tokio::task::JoinSet<()>,
) -> Result<()> {
    let addr = app.config.transfer_listen;
    let tls = |transport| {
        tls::server_config(app.cert.clone(), app.tls_key(), &settings.cipher_suites, transport)
    };
    if settings.quic {
        let endpoint = quic_listen(addr, tls(TransportKind::Quic)?, app.tls_key().secret_der())
            .with_context(|| format!("cannot listen on UDP {addr}"))?;
        tracing::info!("listening for QUIC on {addr}");
        tasks.spawn(serve_quic(app.clone(), endpoint, stop.clone()));
    }
    if settings.tcp {
        let socket = if addr.is_ipv4() {
            tokio::net::TcpSocket::new_v4()?
        } else {
            tokio::net::TcpSocket::new_v6()?
        };
        socket.set_reuseaddr(true)?;
        socket.bind(addr).with_context(|| format!("cannot listen on TCP {addr}"))?;
        let listener = socket.listen(256)?;
        let tls = Arc::new(tls(TransportKind::Tcp)?);
        tracing::info!("listening for TCP + TLS on {addr}");
        tasks.spawn(serve_tcp(app.clone(), listener, tls.into(), stop.clone()));
    }
    Ok(())
}

async fn serve_quic(app: Arc<App>, endpoint: quinn::Endpoint, stop: CancellationToken) {
    let limit = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let incoming = tokio::select! {
            () = stop.cancelled() => break,
            incoming = endpoint.accept() => match incoming {
                Some(i) => i,
                None => break,
            },
        };
        let Ok(permit) = limit.clone().try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        let (app, stop) = (app.clone(), stop.clone());
        tokio::spawn(async move {
            let _permit = permit;
            let peer = incoming.remote_address();
            let conn = match incoming.await {
                Ok(c) => c,
                Err(e) => return tracing::debug!(%peer, "QUIC handshake failed: {e}"),
            };
            while let Ok((send, recv)) = tokio::select! {
                () = stop.cancelled() => return,
                s = conn.accept_bi() => s,
            } {
                let stream = BiStream::Quic { send, recv };
                tokio::spawn(serve_stream(app.clone(), stream, peer, stop.clone()));
            }
        });
    }
    endpoint.close(0u32.into(), b"shutting down");
    let _ = tokio::time::timeout(Duration::from_secs(2), endpoint.wait_idle()).await;
}

async fn serve_tcp(
    app: Arc<App>,
    listener: tokio::net::TcpListener,
    tls: tokio_rustls::TlsAcceptor,
    stop: CancellationToken,
) {
    let limit = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let (tcp, peer) = tokio::select! {
            () = stop.cancelled() => return,
            accepted = listener.accept() => match accepted {
                Ok(a) => a,
                Err(e) => {
                    tracing::warn!("cannot accept a connection: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            },
        };
        let Ok(permit) = limit.clone().try_acquire_owned() else { continue };
        let (app, tls, stop) = (app.clone(), tls.clone(), stop.clone());
        tokio::spawn(async move {
            let _permit = permit;
            let _ = tcp.set_nodelay(true);
            match tokio::time::timeout(Duration::from_secs(10), tls.accept(tcp)).await {
                Ok(Ok(stream)) => {
                    serve_stream(app, BiStream::Tls(Box::new(stream)), peer, stop).await;
                }
                Ok(Err(e)) => tracing::debug!(%peer, "TLS handshake failed: {e}"),
                Err(_) => tracing::debug!(%peer, "TLS handshake timed out"),
            }
        });
    }
}

/// Serves a connection that arrived through the port of the web panel.
pub async fn serve_tunnel(
    app: &Arc<App>,
    io: DuplexStream,
    peer: SocketAddr,
    stop: CancellationToken,
) -> Result<()> {
    let suites = app.settings().cipher_suites.clone();
    let tls = tls::server_config(app.cert.clone(), app.tls_key(), &suites, TransportKind::Web)?;
    let accept = tokio_rustls::TlsAcceptor::from(Arc::new(tls)).accept(io);
    let stream = tokio::time::timeout(Duration::from_secs(15), accept).await??;
    serve_stream(app.clone(), BiStream::Tls(Box::new(stream)), peer, stop).await;
    Ok(())
}

fn error(code: ErrorCode, message: impl Into<String>) -> Response {
    Response::Error { code, message: message.into() }
}

async fn serve_stream(
    app: Arc<App>,
    mut stream: BiStream,
    peer: SocketAddr,
    stop: CancellationToken,
) {
    tokio::select! {
        () = stop.cancelled() => {}
        result = session(&app, &mut stream, peer) => {
            if let Err(e) = result {
                tracing::debug!(%peer, "stream ended: {e:#}");
            }
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(1), stream.shutdown()).await;
}

async fn session(app: &Arc<App>, stream: &mut BiStream, peer: SocketAddr) -> Result<()> {
    let first = tokio::time::timeout(IDLE_TIMEOUT, read_msg_opt(stream, MAX_LOGIN_FRAME)).await??;
    let device = match first {
        None => return Ok(()),
        Some(Request::Hello { version, .. } | Request::Pair { version, .. })
            if version != PROTO_VERSION =>
        {
            let text = format!("the server speaks protocol {PROTO_VERSION}, the client {version}");
            return Ok(write_msg(stream, &error(ErrorCode::Version, text)).await?);
        }
        Some(Request::Pair { secret, name, platform, .. }) => {
            let label = name.clone();
            let paired =
                app.db.run(move |c| auth::pair_device(c, &secret, &name, &platform)).await?;
            let response = match paired {
                Some((device, token)) => {
                    tracing::info!(%peer, "paired device {label:?}");
                    Response::Paired { device, token }
                }
                None => {
                    tracing::warn!(%peer, "pairing with an invalid or expired code");
                    // Slows down guessing; the codes have 80 random bits anyway.
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    error(ErrorCode::Unauthorized, "the pairing code is invalid or expired")
                }
            };
            return Ok(write_msg(stream, &response).await?);
        }
        Some(Request::Hello { device, token, .. }) => {
            let addr = peer.ip().to_canonical().to_string();
            let found = app
                .db
                .run(move |c| {
                    let found = auth::authenticate_device(c, device, &token)?;
                    if found.is_some() {
                        c.execute(
                            "UPDATE devices SET last_seen = ?2, last_addr = ?3 WHERE id = ?1",
                            params![device.0, now_secs(), addr],
                        )?;
                    }
                    Ok(found)
                })
                .await?;
            match found {
                Some(d) => d,
                None => {
                    let text = "this device is not paired or was revoked";
                    return Ok(write_msg(stream, &error(ErrorCode::Unauthorized, text)).await?);
                }
            }
        }
        Some(_) => {
            let text = "the first request must be a login";
            return Ok(write_msg(stream, &error(ErrorCode::Unauthorized, text)).await?);
        }
    };
    let server_name = app.config.server_name.clone();
    write_msg(stream, &Response::Welcome { epoch: app.epoch()?, server_name }).await?;

    while let Some(request) =
        tokio::time::timeout(IDLE_TIMEOUT, read_msg_opt(stream, MAX_FRAME)).await??
    {
        // Revoking a device or access to a disk takes effect immediately.
        if app.db.read(|c| auth::active_device(c, device.id))?.is_none() {
            let text = "this device was revoked";
            return Ok(write_msg(stream, &error(ErrorCode::Unauthorized, text)).await?);
        }
        let disk = match &request {
            Request::GetChanges { disk, .. }
            | Request::GetNode { disk, .. }
            | Request::GetChunk { disk, .. }
            | Request::PutChunk { disk, .. }
            | Request::PushOps { disk, .. }
            | Request::TrashList { disk }
            | Request::TrashRestore { disk, .. }
            | Request::ReportStats { disk, .. } => Some(*disk),
            _ => None,
        };
        if let Some(disk) = disk
            && !app.db.read(|c| meta::may_access(c, disk, device.user))?
        {
            let text = "the disk does not exist or you have no access to it";
            write_msg(stream, &error(ErrorCode::Forbidden, text)).await?;
            continue;
        }
        match request {
            Request::GetChunk { disk, hash, offset } => {
                send_chunk(app, stream, disk, hash, offset as usize).await?;
            }
            Request::PutChunk { disk, hash, len } => {
                receive_chunk(app, stream, &device, disk, hash, len as usize).await?;
            }
            other => {
                let response = answer(app, &device, other).await.unwrap_or_else(|e| {
                    tracing::error!("request failed: {e:#}");
                    error(ErrorCode::Internal, "internal error, see the server log")
                });
                write_msg(stream, &response).await?;
            }
        }
    }
    Ok(())
}

async fn answer(app: &Arc<App>, device: &Device, request: Request) -> Result<Response> {
    Ok(match request {
        Request::ListDisks => {
            let user = device.user;
            Response::Disks(app.db.run(move |c| meta::disks_for_user(c, user)).await?)
        }
        Request::GetChanges { disk, since, wait_ms } => {
            let mut watch = app.watch_disk(disk);
            let wait = Duration::from_millis(u64::from(wait_ms.min(60_000)));
            let deadline = tokio::time::Instant::now() + wait;
            loop {
                watch.borrow_and_update();
                let (nodes, next, more) =
                    app.db.run(move |c| meta::changes(c, disk, since)).await?;
                if !nodes.is_empty() || tokio::time::Instant::now() >= deadline {
                    break Response::Changes { nodes, next, more };
                }
                let _ = tokio::time::timeout_at(deadline, watch.changed()).await;
            }
        }
        Request::GetNode { disk, id } => {
            Response::Node(app.db.run(move |c| meta::node_full(c, disk, id)).await?)
        }
        Request::PushOps { disk, ops } => push_ops(app, device, disk, ops).await?,
        Request::TrashList { disk } => {
            let days = app.settings().trash_days;
            Response::Trash(app.db.run(move |c| meta::trash_list(c, disk, days)).await?)
        }
        Request::TrashRestore { disk, id } => {
            let (found, seq) = app
                .db
                .run(move |c| Ok((meta::trash_restore(c, disk, id)?, meta::disk_seq(c, disk)?)))
                .await?;
            app.announce(disk, seq);
            if found {
                Response::Ok
            } else {
                error(ErrorCode::NotFound, "this file is not in the trash")
            }
        }
        Request::ReportStats { disk, stats } => {
            let (id, json) = (device.id, serde_json::to_string(&stats_json(&stats))?);
            app.db
                .run(move |c| {
                    c.execute(
                        "INSERT INTO device_stats (device, disk, stats, at) VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT (device, disk)
                         DO UPDATE SET stats = excluded.stats, at = excluded.at",
                        params![id.0, disk.0, json, now_secs()],
                    )?;
                    Ok(())
                })
                .await?;
            Response::Ok
        }
        Request::Hello { .. }
        | Request::Pair { .. }
        | Request::GetChunk { .. }
        | Request::PutChunk { .. } => error(ErrorCode::BadRequest, "unexpected request"),
    })
}

fn stats_json(s: &dyskova_common::proto::ClientStats) -> serde_json::Value {
    serde_json::to_value(s).unwrap_or_default()
}

async fn push_ops(
    app: &Arc<App>,
    device: &Device,
    disk: Id,
    ops: Vec<dyskova_common::proto::NumberedOp>,
) -> Result<Response> {
    let mut results = Vec::with_capacity(ops.len());
    for op in ops {
        let (id, name) = (device.id, device.name.clone());
        let shared = Arc::new(op);
        let attempt = |op: Arc<dyskova_common::proto::NumberedOp>, name: String| {
            app.db.run(move |c| meta::apply_once(c, disk, id, &name, &op))
        };
        let mut result = attempt(shared.clone(), name.clone()).await?;
        if let (OpResult::MissingChunks(missing), Op::Commit { .. }) = (&result, &shared.op) {
            if let Err(e) = chunks::adopt(app, disk, missing, id).await {
                let why = missing.first().and_then(|h| paused(app, disk, *h));
                let why = why.map_or_else(|| format!("{e:#}"), |p| p.short());
                result = OpResult::Retry(format!("the storage is unavailable: {why}"));
            } else {
                result = attempt(shared, name).await?;
            }
        }
        let stop = matches!(result, OpResult::MissingChunks(_) | OpResult::Retry(_));
        results.push(result);
        if stop {
            break;
        }
    }
    let seq = app.db.run(move |c| meta::disk_seq(c, disk)).await?;
    app.announce(disk, seq);
    Ok(Response::OpResults(results))
}

/// Whether the storage of a disk is known not to work.
fn paused(app: &App, disk: Id, hash: ChunkHash) -> Option<Paused> {
    app.store_for_disk(disk).ok()?.outage(&chunks::object_key(disk, hash))
}

async fn send_chunk(
    app: &App,
    stream: &mut BiStream,
    disk: Id,
    hash: ChunkHash,
    offset: usize,
) -> Result<()> {
    if app.db.read(|c| meta::chunk_size(c, disk, hash))?.is_none() {
        let e = error(ErrorCode::NotFound, "the server does not have this chunk");
        return Ok(write_msg(stream, &e).await?);
    }
    let data = match chunks::load(app, disk, hash).await {
        Ok(d) => d,
        Err(e) => {
            let e = match paused(app, disk, hash) {
                Some(paused) => error(ErrorCode::Unavailable, paused.short()),
                None => {
                    tracing::error!("cannot read chunk {hash}: {e:#}");
                    error(ErrorCode::Unavailable, "the storage cannot deliver this chunk")
                }
            };
            return Ok(write_msg(stream, &e).await?);
        }
    };
    let offset = offset.min(data.len());
    let head = Response::ChunkData { len: data.len() as u32, offset: offset as u32 };
    write_msg(stream, &head).await?;
    for piece in data[offset..].chunks(DATA_PIECE) {
        app.download.acquire(piece.len()).await;
        tokio::time::timeout(DATA_TIMEOUT, write_data(stream, piece)).await??;
        app.sent.fetch_add(piece.len() as u64, Relaxed);
    }
    stream.flush().await?;
    Ok(())
}

async fn receive_chunk(
    app: &App,
    stream: &mut BiStream,
    device: &Device,
    disk: Id,
    hash: ChunkHash,
    len: usize,
) -> Result<()> {
    if len == 0 || len > CHUNK_SIZE {
        let e = error(ErrorCode::BadRequest, "invalid chunk size");
        return Ok(write_msg(stream, &e).await?);
    }
    let _guard = app.lock_chunk(disk, hash).await;
    let id = device.id;
    let known = app
        .db
        .run(move |c| {
            let size = meta::chunk_size(c, disk, hash)?;
            if let Some(size) = size {
                meta::record_chunk(c, disk, hash, size, Some(id))?;
            }
            Ok(size.is_some())
        })
        .await?;
    if known {
        return Ok(write_msg(stream, &Response::ChunkStored).await?);
    }

    // Nobody should send data that cannot be stored now.
    if !app.store_for_disk(disk)?.accepts(&chunks::object_key(disk, hash))
        && let Some(paused) = paused(app, disk, hash)
    {
        let e = error(ErrorCode::Unavailable, paused.short());
        return Ok(write_msg(stream, &e).await?);
    }

    // The partial file outlives a broken connection and a server restart.
    let path = chunks::staging_path(app, disk, hash);
    let mut data = tokio::fs::read(&path).await.unwrap_or_default();
    if data.len() > len {
        data.clear();
        tokio::fs::write(&path, b"").await?;
    }
    write_msg(stream, &Response::SendFrom { offset: data.len() as u32 }).await?;
    let mut file = tokio::fs::OpenOptions::new().create(true).append(true).open(&path).await?;
    while data.len() < len {
        let start = data.len();
        app.upload.acquire(DATA_PIECE.min(len - start)).await;
        let max = DATA_PIECE.min(len - start);
        tokio::time::timeout(DATA_TIMEOUT, read_data(stream, &mut data, max)).await??;
        app.received.fetch_add((data.len() - start) as u64, Relaxed);
        file.write_all(&data[start..]).await?;
        file.flush().await?;
    }
    drop(file);
    if ChunkHash::of(&data) != hash {
        tokio::fs::remove_file(&path).await?;
        let e = error(ErrorCode::Corrupt, "the chunk was damaged in transit");
        return Ok(write_msg(stream, &e).await?);
    }
    let response = match chunks::store(app, disk, hash, data.into(), device.id).await {
        Ok(()) => {
            let _ = tokio::fs::remove_file(&path).await;
            Response::ChunkStored
        }
        Err(e) => {
            // The staged copy stays, so the client does not have to send it again.
            match paused(app, disk, hash) {
                // It was already logged once for all requests.
                Some(paused) => error(ErrorCode::Unavailable, paused.short()),
                None => {
                    tracing::error!("cannot store chunk {hash}: {e:#}");
                    error(ErrorCode::Unavailable, "the storage did not accept the chunk")
                }
            }
        }
    };
    Ok(write_msg(stream, &response).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    /// The port of a listener can stay in use for a moment after it was closed.
    #[tokio::test]
    async fn waits_for_a_busy_port_after_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let busy = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = busy.local_addr().unwrap();
        let config =
            Config { data_dir: dir.path().to_owned(), transfer_listen: addr, ..Default::default() };
        let app = App::open(config).unwrap();
        app.save_settings(&Settings { quic: false, tcp: true, ..Default::default() }).unwrap();
        let stop = CancellationToken::new();
        let server = tokio::spawn(run(app.clone(), stop.clone()));
        while tokio::net::TcpStream::connect(addr).await.is_err() {
            assert!(!server.is_finished());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        app.save_settings(&Settings { quic: true, tcp: true, ..Default::default() }).unwrap();
        tokio::time::sleep(REBIND_DELAY * 3).await;
        assert!(!server.is_finished(), "the server gave up");
        drop(busy);
        tokio::time::sleep(REBIND_DELAY * 5).await;
        assert!(std::net::UdpSocket::bind(addr).is_err(), "nothing listens for QUIC");
        tokio::net::TcpStream::connect(addr).await.unwrap();

        stop.cancel();
        server.await.unwrap().unwrap();
    }
}
