//! Speaks the protocol of Proxmox Backup Server, so that Proxmox can keep its backups on
//! the virtual disks. Every disk is a datastore.
//!
//! The chunks of the backups are objects next to those of the files. They take the same
//! way: into the upload cache, through the layers and to the provider.

mod api;
pub mod db;
pub mod format;
mod prune;
mod session;
pub use api::describe;
#[cfg(test)]
mod tests;

use crate::app::App;
use crate::storage::outage::Paused;
use crate::web;
use crate::web::limit::LoginLimiter;
use anyhow::{Context, Result, bail};
use axum::extract::ConnectInfo;
use bytes::Bytes;
use db::{Chunk, Group, Snapshot};
use dyskova_common::ids::{ChunkHash, Id};
use dyskova_common::now_secs;
use format::{Digest, Index};
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::io::DuplexStream;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const RETRY: Duration = Duration::from_secs(5);
/// How long an upload waits for a provider that does not answer.
const PATIENCE: Duration = Duration::from_secs(600);

/// Chunks that a running backup may refer to.
pub struct Known {
    disk: Id,
    chunks: Mutex<HashMap<Digest, Chunk>>,
}

#[derive(Default)]
struct Busy {
    /// Groups with a running backup.
    groups: HashSet<Group>,
    /// Snapshots that are read or used as a base, with the number of users.
    snapshots: HashMap<i64, usize>,
    known: Vec<Weak<Known>>,
}

/// What the service does at the moment.
#[derive(Default)]
pub struct State {
    /// Ends when the service is turned off or changes; for connections through the web port.
    round: Mutex<CancellationToken>,
    busy: Mutex<Busy>,
    limiter: LoginLimiter,
    /// Something was deleted, so chunks may be unused now.
    deleted: Notify,
    /// Why the service cannot listen on its port.
    pub problem: Mutex<Option<String>>,
}

/// Keeps a group for one backup.
struct GroupLock {
    app: Arc<App>,
    group: Group,
}

impl Drop for GroupLock {
    fn drop(&mut self) {
        self.app.pbs.busy.lock().groups.remove(&self.group);
    }
}

/// Protects a snapshot from being deleted.
struct SnapshotLock {
    app: Arc<App>,
    id: i64,
}

impl Drop for SnapshotLock {
    fn drop(&mut self) {
        let mut busy = self.app.pbs.busy.lock();
        if let Some(users) = busy.snapshots.get_mut(&self.id) {
            *users -= 1;
            if *users == 0 {
                busy.snapshots.remove(&self.id);
            }
        }
    }
}

fn lock_group(app: &Arc<App>, group: &Group) -> Result<GroupLock> {
    if !app.pbs.busy.lock().groups.insert(group.clone()) {
        bail!("another backup of {}/{} is running", group.kind, group.name);
    }
    Ok(GroupLock { app: app.clone(), group: group.clone() })
}

/// Must be called inside a transaction, so nobody deletes the snapshot before.
fn lock_snapshot(app: &Arc<App>, id: i64) -> SnapshotLock {
    *app.pbs.busy.lock().snapshots.entry(id).or_default() += 1;
    SnapshotLock { app: app.clone(), id }
}

/// Deletes snapshots that are neither protected nor in use, and says how many remain.
pub async fn delete_snapshots(app: &Arc<App>, list: Vec<Snapshot>) -> Result<usize> {
    let shared = app.clone();
    let left = app
        .db
        .run(move |c| {
            let mut left = 0;
            for snapshot in &list {
                // Somebody may have protected it in the meantime.
                let Some(now) = db::snapshot_by_id(c, snapshot.id)? else { continue };
                if now.protected || shared.pbs.busy.lock().snapshots.contains_key(&now.id) {
                    left += 1;
                } else {
                    db::delete(c, &now)?;
                }
            }
            Ok(left)
        })
        .await?;
    app.pbs.deleted.notify_one();
    Ok(left)
}

pub async fn delete_snapshot(app: &Arc<App>, snapshot: Snapshot) -> Result<()> {
    if snapshot.protected {
        bail!("the backup is protected");
    }
    if delete_snapshots(app, vec![snapshot]).await? > 0 {
        bail!("the backup is in use at the moment");
    }
    Ok(())
}

// ----- chunks -----------------------------------------------------------------

fn object_key(disk: Id, digest: &Digest) -> String {
    let name = hex::encode(digest);
    format!("data/{disk}/pbs/{}/{name}", &name[..2])
}

/// Stores a chunk that the disk does not have yet. Returns whether it was new.
async fn store_chunk(
    app: &App,
    known: &Arc<Known>,
    digest: Digest,
    size: u32,
    raw: Bytes,
) -> Result<bool> {
    let disk = known.disk;
    // Digests of chunks and hashes of files never collide, so they can share the locks.
    let _guard = app.lock_chunk(disk, ChunkHash(digest)).await;
    let (mine, stored) = (known.clone(), raw.len());
    let present = app
        .db
        .run(move |c| {
            let Some(chunk) = db::chunk(c, disk, &digest)?.filter(|c| !c.damaged) else {
                let virtual_size: i64 = c
                    .query_row("SELECT virtual_size FROM disks WHERE id = ?1", [disk.0], |r| {
                        r.get(0)
                    })
                    .context("the disk does not exist")?;
                if crate::meta::used_bytes(c, disk)? + stored as u64 > virtual_size as u64 {
                    bail!("the virtual disk is full");
                }
                return Ok(false);
            };
            if chunk.size != size {
                bail!("the chunk is known with another size");
            }
            db::keep_chunk(c, chunk.id)?;
            mine.chunks.lock().insert(digest, chunk);
            Ok(true)
        })
        .await?;
    if present {
        return Ok(false);
    }
    let key = object_key(disk, &digest);
    let store = app.store_for_disk(disk)?;
    let give_up = tokio::time::Instant::now() + PATIENCE;
    while let Err(e) = store.put(&key, raw.clone()).await {
        // A client would throw away the whole backup, so a short problem is worth waiting.
        if e.downcast_ref::<Paused>().is_none() || tokio::time::Instant::now() > give_up {
            return Err(e.context("the chunk cannot be stored"));
        }
        tokio::time::sleep(RETRY).await;
    }
    let mine = known.clone();
    app.db
        .run(move |c| {
            let id = db::save_chunk(c, disk, &digest, size, stored)?;
            mine.chunks.lock().insert(digest, Chunk { id, size, damaged: false });
            Ok(())
        })
        .await?;
    Ok(true)
}

async fn load_chunk(app: &App, disk: Id, digest: &Digest) -> Result<Bytes> {
    let raw = app
        .store_for_disk(disk)?
        .get(&object_key(disk, digest))
        .await?
        .with_context(|| format!("chunk {} is missing in the storage", hex::encode(digest)))?;
    Ok(raw)
}

/// Reads an index with the numbers and sizes of its chunks. The snapshot must be locked.
async fn load_index(app: &App, file: db::FileRow) -> Result<(Index, Vec<Chunk>)> {
    let ids = format::unpack(&file.content)?;
    let mut chunks = Vec::with_capacity(ids.len());
    let mut known = Vec::with_capacity(ids.len());
    // In pieces, because everybody else has to wait for the database.
    for part in ids.chunks(5000) {
        let part = part.to_vec();
        let found = app
            .db
            .run(move |c| {
                part.into_iter()
                    .map(|id| {
                        let (digest, size) =
                            db::chunk_by_id(c, id)?.context("a chunk of the backup is unknown")?;
                        Ok((Chunk { id, size, damaged: false }, digest))
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .await?;
        for (chunk, digest) in found {
            chunks.push((digest, chunk.size));
            known.push(chunk);
        }
    }
    Ok((db::resolve(&file, chunks)?, known))
}

/// Finds chunks that no backup needs any more, on disks where that is possible.
pub async fn find_unused(app: &Arc<App>) -> Result<()> {
    let disks: Vec<Id> = app.db.read(|c| {
        let mut stmt = c.prepare_cached("SELECT disk FROM pbs_unchecked")?;
        let rows = stmt.query_map([], |r| r.get(0).map(Id))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })?;
    for disk in disks {
        let shared = app.clone();
        let count = app
            .db
            .run(move |c| {
                let mut used = HashSet::new();
                let mut running = false;
                // Backups add their chunks in transactions, so nothing can be missed here.
                let known: Vec<_> = {
                    let mut busy = shared.pbs.busy.lock();
                    busy.known.retain(|k| k.strong_count() > 0);
                    busy.known.iter().filter_map(Weak::upgrade).collect()
                };
                for known in known.iter().filter(|k| k.disk == disk) {
                    running = true;
                    used.extend(known.chunks.lock().values().map(|c| c.id));
                }
                db::chunks_in_use(c, disk, &mut used)?;
                if !running {
                    c.execute("DELETE FROM pbs_unchecked WHERE disk = ?1", [disk.0])?;
                }
                db::mark_unused(c, disk, &used)
            })
            .await?;
        if count > 0 {
            tracing::info!("{count} chunks of deleted backups are not needed any more");
        }
    }
    Ok(())
}

/// Deletes chunks that nothing has needed since `before`.
pub async fn collect_garbage(app: &Arc<App>, before: i64) -> Result<usize> {
    find_unused(app).await?;
    let mut removed = 0;
    for (disk, digest) in app.db.read(|c| db::unused_since(c, before))? {
        let store = app.store_for_disk(disk)?;
        let key = object_key(disk, &digest);
        if store.outage(&key).is_some_and(|p| p.blocked) {
            continue;
        }
        let _guard = app.lock_chunk(disk, ChunkHash(digest)).await;
        let forgotten = app
            .db
            .run(move |c| {
                Ok(c.execute(
                    "DELETE FROM pbs_chunks WHERE disk = ?1 AND digest = ?2
                     AND orphaned_at IS NOT NULL",
                    rusqlite::params![disk.0, digest],
                )?)
            })
            .await?;
        if forgotten > 0 {
            match store.delete(&key).await {
                Ok(()) => removed += 1,
                Err(e) => tracing::warn!("cannot delete a chunk of a backup: {e:#}"),
            }
        }
    }
    Ok(removed)
}

/// Compares the chunks of the backups with the storage and prints the bad ones. With `read`
/// it also checks their contents, and Proxmox shows the result.
pub async fn check(
    app: &App,
    disk: Id,
    objects: &HashSet<String>,
    read: bool,
) -> Result<(usize, usize)> {
    let (chunks, snapshots) = app.db.read(|c| {
        let mut stmt = c.prepare("SELECT id, digest, size FROM pbs_chunks WHERE disk = ?1")?;
        let rows = stmt.query_map([disk.0], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        let chunks: Vec<(i64, Digest, u32)> = rows.collect::<rusqlite::Result<_>>()?;
        Ok((chunks, db::snapshots(c, disk, None)?))
    })?;
    let mut bad = HashSet::new();
    for (id, digest, size) in &chunks {
        let name = hex::encode(digest);
        if !objects.contains(&object_key(disk, digest)) {
            println!("missing: {name}");
            bad.insert(*id);
        } else if read {
            let result = async {
                let raw = load_chunk(app, disk, digest).await?;
                format::check_chunk(&raw, digest, *size as usize)
            };
            if let Err(e) = result.await {
                println!("damaged: {name}: {e:#}");
                bad.insert(*id);
            }
        }
    }
    let count = (chunks.len(), bad.len());
    app.db.tx(|c| {
        for id in &bad {
            // The next backup that has this chunk stores it again.
            c.execute("UPDATE pbs_chunks SET damaged = 1 WHERE id = ?1", [id])?;
        }
        for snapshot in snapshots.iter().filter(|_| read || !bad.is_empty()) {
            let mut good = true;
            for (name, _) in db::file_list(c, snapshot.id)? {
                if let Some(f) = db::file(c, snapshot.id, &name)?.filter(db::FileRow::is_index) {
                    good &= !format::unpack(&f.content)?.iter().any(|id| bad.contains(id));
                }
            }
            if read || !good {
                c.execute(
                    "UPDATE pbs_snapshots SET verified_at = ?2, verified_ok = ?3 WHERE id = ?1",
                    rusqlite::params![snapshot.id, now_secs(), good],
                )?;
            }
            if !good {
                println!("incomplete backup: {}/{}", snapshot.group.kind, snapshot.group.name);
            }
        }
        Ok(())
    })?;
    Ok(count)
}

// ----- service ----------------------------------------------------------------

/// Listens while the settings ask for it. A problem here must not stop the server.
pub async fn run(app: Arc<App>, stop: CancellationToken) {
    let cleaner = app.clone();
    let stopped = stop.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = stopped.cancelled() => return,
                () = cleaner.pbs.deleted.notified() => {}
            }
            // Proxmox often deletes several backups in a row.
            tokio::time::sleep(RETRY).await;
            if let Err(e) = find_unused(&cleaner).await {
                tracing::error!("cannot look for unused chunks: {e:#}");
            }
        }
    });
    let mut settings = app.watch_settings();
    while !stop.is_cancelled() {
        let current = settings.borrow_and_update().clone();
        let addr = SocketAddr::new(app.config.web_listen.ip(), current.pbs_port);
        let round = stop.child_token();
        *app.pbs.round.lock() = round.clone();
        let service = async {
            if !current.pbs {
                *app.pbs.problem.lock() = None;
                return round.cancelled().await;
            }
            while let Err(e) = listen(&app, addr, &round).await {
                let text = format!("{e:#}");
                if app.pbs.problem.lock().as_ref() != Some(&text) {
                    tracing::error!("{text}");
                    *app.pbs.problem.lock() = Some(text);
                }
                tokio::select! {
                    () = round.cancelled() => return,
                    () = tokio::time::sleep(RETRY) => {}
                }
            }
        };
        let change = async {
            loop {
                tokio::select! {
                    () = stop.cancelled() => break,
                    changed = settings.changed() => {
                        let new = settings.borrow_and_update().clone();
                        if changed.is_err() || (new.pbs, new.pbs_port) != (current.pbs, current.pbs_port) {
                            break;
                        }
                    }
                }
            }
            round.cancel();
        };
        tokio::join!(service, change);
    }
}

async fn listen(app: &Arc<App>, addr: SocketAddr, stop: &CancellationToken) -> Result<()> {
    // The clients switch protocols themselves, which HTTP/2 does not allow.
    let tls = web::tls_config(app, &[b"http/1.1"])?.0;
    let socket = if addr.is_ipv4() {
        tokio::net::TcpSocket::new_v4()?
    } else {
        tokio::net::TcpSocket::new_v6()?
    };
    socket.set_reuseaddr(true)?;
    socket.bind(addr).with_context(|| format!("the Proxmox service cannot use {addr}"))?;
    let listener = socket.listen(256)?.into_std()?;
    let handle = axum_server::Handle::new();
    let server = axum_server::from_tcp_rustls(
        listener,
        axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(tls)),
    )?
    .handle(handle.clone())
    .serve(
        api::router(app.clone(), stop.clone()).into_make_service_with_connect_info::<SocketAddr>(),
    );
    *app.pbs.problem.lock() = None;
    tracing::info!("Proxmox can connect to {addr}");
    let stop = stop.clone();
    tokio::spawn(async move {
        stop.cancelled().await;
        handle.graceful_shutdown(Some(Duration::from_secs(1)));
    });
    server.await.context("the Proxmox service stopped")
}

/// Serves a connection that arrived through the port of the web panel. Inside is the same
/// TLS as on the port of the service.
pub async fn serve_tunnel(app: &Arc<App>, io: DuplexStream, peer: SocketAddr) -> Result<()> {
    let tls = Arc::new(web::tls_config(app, &[b"http/1.1"])?.0);
    let accept = tokio_rustls::TlsAcceptor::from(tls).accept(io);
    let stream = tokio::time::timeout(Duration::from_secs(15), accept).await??;
    // Backups go on after the switch to HTTP/2, when this call has already returned.
    let stop = app.pbs.round.lock().child_token();
    let router = api::router(app.clone(), stop).layer(axum::Extension(ConnectInfo(peer)));
    hyper::server::conn::http1::Builder::new()
        .serve_connection(TokioIo::new(stream), TowerToHyperService::new(router))
        .with_upgrades()
        .await
        .context("the connection of Proxmox failed")
}
