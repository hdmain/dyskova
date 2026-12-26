//! Running backups and restores. After the upgrade a connection speaks HTTP/2, and all its
//! requests belong to one snapshot.

use super::api::{Params, Reply, fail, parse_digest, reply_data, reply_raw, reply_text};
use super::db::{self, Chunk, FileRow, Group, MANIFEST, Snapshot};
use super::format::{self, Digest, FIXED_CHUNK, Index, MAX_BLOB, MAX_DATA};
use super::{GroupLock, Known, SnapshotLock};
use crate::app::App;
use anyhow::{Context, Result, bail, ensure};
use axum::body::Body;
use axum::http::{Request, Response, StatusCode};
use bytes::Bytes;
use dyskova_common::{now_secs, random_bytes};
use hyper_util::rt::{TokioExecutor, TokioTimer};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Requests at the same time, which also limits how many chunks are in memory.
const STREAMS: u32 = 16;
const WINDOW: u32 = 4 << 20;

/// Serves the requests of one connection until the client or the server ends it.
async fn serve<F, A>(upgrade: hyper::upgrade::OnUpgrade, stop: CancellationToken, answer: F)
where
    F: Fn(Request<Body>) -> A + Clone + Send + Sync + 'static,
    A: Future<Output = Result<Reply>> + Send + 'static,
{
    let connection = match upgrade.await {
        Ok(c) => c,
        Err(e) => return tracing::debug!("the protocol upgrade failed: {e}"),
    };
    let service = hyper::service::service_fn(move |r: Request<hyper::body::Incoming>| {
        let answer = answer(r.map(Body::new));
        async move { Ok::<Response<Body>, Infallible>(answer.await.unwrap_or_else(fail)) }
    });
    let mut http = hyper::server::conn::http2::Builder::new(TokioExecutor::new());
    http.timer(TokioTimer::new())
        .max_concurrent_streams(STREAMS)
        .initial_stream_window_size(WINDOW)
        // Enough for all streams, so those that wait cannot stop the others.
        .initial_connection_window_size(WINDOW * STREAMS)
        .max_frame_size(1 << 20)
        // Notices when the other side is gone. A backup may pause for a long time.
        .keep_alive_interval(Duration::from_secs(30))
        .keep_alive_timeout(Duration::from_secs(60));
    tokio::select! {
        () = stop.cancelled() => {}
        end = http.serve_connection(connection, service) => if let Err(e) = end {
            tracing::debug!("a Proxmox connection ended: {e}");
        }
    }
}

// ----- backup -----------------------------------------------------------------

enum Writer {
    Fixed { name: String, size: u64, chunks: Vec<Option<Digest>>, added: u64, reused: bool },
    Dynamic { name: String, end: u64, chunks: Vec<(u64, Digest)> },
}

impl Writer {
    fn name(&self) -> &str {
        match self {
            Self::Fixed { name, .. } | Self::Dynamic { name, .. } => name,
        }
    }

    fn add(&mut self, offset: u64, digest: Digest, size: u64) -> Result<()> {
        match self {
            Self::Dynamic { end, chunks, .. } => {
                ensure!(*end == offset, "the chunk starts at {offset} instead of {end}");
                *end += size;
                chunks.push((*end, digest));
            }
            Self::Fixed { size: total, chunks, added, .. } => {
                let expected = total.saturating_sub(offset).min(FIXED_CHUNK);
                ensure!(
                    offset.is_multiple_of(FIXED_CHUNK) && size == expected,
                    "a chunk of {size} bytes does not fit at {offset}"
                );
                chunks[usize::try_from(offset / FIXED_CHUNK)?] = Some(digest);
                *added += 1;
            }
        }
        Ok(())
    }

    /// Checks what the client expects and returns the finished index.
    fn close(self, count: u64, size: u64, sum: Digest) -> Result<Index> {
        let index = match self {
            Self::Dynamic { end, chunks, .. } => {
                ensure!(chunks.len() as u64 == count, "{} of {count} chunks arrived", chunks.len());
                ensure!(end == size, "the archive has {end} bytes instead of {size}");
                Index::Dynamic { chunks }
            }
            Self::Fixed { size: total, chunks, added, reused, .. } => {
                ensure!(added == count, "{added} of {count} chunks arrived");
                ensure!(reused || total == size, "the image has {total} bytes instead of {size}");
                let chunks = chunks.into_iter().collect::<Option<_>>();
                Index::Fixed { size: total, chunks: chunks.context("a chunk is missing")? }
            }
        };
        ensure!(index.checksum() == sum, "the checksum of the index is wrong");
        Ok(index)
    }
}

#[derive(Default)]
struct Progress {
    writers: HashMap<u64, Writer>,
    last_writer: u64,
    files: BTreeMap<String, FileRow>,
    chunks: u64,
    bytes: u64,
    stored: u64,
    duplicates: u64,
    finished: bool,
}

impl Progress {
    fn check_new(&self, name: &str) -> Result<()> {
        ensure!(!self.finished, "the backup is finished already");
        let known =
            self.files.contains_key(name) || self.writers.values().any(|w| w.name() == name);
        ensure!(!known, "{name} exists already");
        Ok(())
    }

    fn add_writer(&mut self, writer: Writer) -> Result<Reply> {
        self.check_new(writer.name())?;
        ensure!(self.writers.len() < 64, "too many open archives");
        self.last_writer += 1;
        self.writers.insert(self.last_writer, writer);
        Ok(reply_data(json!(self.last_writer)))
    }
}

pub struct Backup {
    app: Arc<App>,
    group: Group,
    time: i64,
    owner: String,
    base: Option<(Snapshot, SnapshotLock)>,
    known: Arc<Known>,
    progress: Mutex<Progress>,
    _lock: GroupLock,
}

impl Backup {
    pub async fn new(app: &Arc<App>, group: Group, time: i64, owner: String) -> Result<Self> {
        let lock = super::lock_group(app, &group)?;
        let known = Arc::new(Known { disk: group.disk, chunks: Mutex::default() });
        app.pbs.busy.lock().known.push(Arc::downgrade(&known));
        let (shared, of) = (app.clone(), group.clone());
        let base = app
            .db
            .run(move |c| {
                ensure!(
                    db::has_namespace(c, of.disk, &of.ns)?,
                    "the namespace {:?} does not exist",
                    of.ns
                );
                let last = db::group_snapshots(c, &of)?.into_iter().next();
                if last.as_ref().is_some_and(|l| l.time >= time) {
                    bail!("there is a backup with the same or a later time");
                }
                // Chunks stay behind when the backup does not end well.
                db::needs_check(c, of.disk)?;
                Ok(last
                    .filter(|l| l.verified.is_none_or(|(_, good)| good))
                    .map(|l| (l.clone(), super::lock_snapshot(&shared, l.id))))
            })
            .await?;
        Ok(Self {
            app: app.clone(),
            group,
            time,
            owner,
            base,
            known,
            progress: Mutex::default(),
            _lock: lock,
        })
    }

    pub async fn run(self, upgrade: hyper::upgrade::OnUpgrade, stop: CancellationToken) {
        let backup = Arc::new(self);
        let what = format!("{}/{}", backup.group.kind, backup.group.name);
        tracing::info!("a Proxmox backup of {what} started");
        let started = std::time::Instant::now();
        let shared = backup.clone();
        serve(upgrade, stop, move |r| {
            let backup = shared.clone();
            async move {
                let result = backup.answer(r).await;
                if let Err(e) = &result {
                    tracing::warn!(
                        "Proxmox backup of {}/{}: {e:#}",
                        backup.group.kind,
                        backup.group.name
                    );
                }
                result
            }
        })
        .await;
        let p = backup.progress.lock();
        if p.finished {
            tracing::info!(
                "the Proxmox backup of {what} is complete: {} MiB, {} MiB of them new, {} s",
                p.bytes >> 20,
                p.stored >> 20,
                started.elapsed().as_secs()
            );
        } else {
            tracing::warn!("the Proxmox backup of {what} was not finished and is discarded");
        }
        drop(p);
        // The chunks of a failed backup are not needed any more.
        let app = backup.app.clone();
        drop(backup);
        app.pbs.deleted.notify_one();
    }

    pub(super) async fn answer(&self, r: Request<Body>) -> Result<Reply> {
        let (method, path) = (r.method().as_str().to_owned(), r.uri().path().to_owned());
        let path = path.trim_matches('/');
        if matches!(
            (&*method, path),
            ("POST", "blob" | "fixed_chunk" | "dynamic_chunk" | "speedtest")
        ) {
            let p = Params::of_query(r.uri().query());
            let raw = axum::body::to_bytes(r.into_body(), MAX_BLOB).await;
            let raw = raw.context("the upload was interrupted or is too large")?;
            return match path {
                "speedtest" => Ok(reply_data(Value::Null)),
                "blob" => self.add_blob(p.name("file-name")?, p.number("encoded-size")?, &raw),
                _ => self.add_chunk(&p, raw).await,
            };
        }
        let p = Params::read(r).await?;
        match (&*method, path) {
            ("POST", "fixed_index") => self.open_fixed(&p).await,
            ("POST", "dynamic_index") => {
                let name = p.name("archive-name")?;
                ensure!(name.ends_with(".didx"), "the archive needs the extension .didx");
                self.progress.lock().add_writer(Writer::Dynamic { name, end: 0, chunks: vec![] })
            }
            ("PUT", "fixed_index" | "dynamic_index") => self.append(&p),
            ("POST", "fixed_close" | "dynamic_close") => self.close(&p),
            ("GET", "previous") => self.previous(&p.name("archive-name")?).await,
            ("GET", "previous_backup_time") => {
                Ok(reply_data(json!(self.base.as_ref().map(|(b, _)| b.time))))
            }
            ("POST", "finish") => self.finish().await,
            _ => Ok(reply_text(StatusCode::NOT_FOUND, "this request is not known")),
        }
    }

    fn add_blob(&self, name: String, size: u64, raw: &Bytes) -> Result<Reply> {
        ensure!(name.ends_with(".blob"), "the file needs the extension .blob");
        ensure!(size == raw.len() as u64, "{} of {size} bytes arrived", raw.len());
        format::open_blob(raw)?;
        let mut p = self.progress.lock();
        p.check_new(&name)?;
        p.files.insert(name.clone(), FileRow::blob(&name, raw.to_vec()));
        Ok(reply_data(Value::Null))
    }

    async fn add_chunk(&self, p: &Params, raw: Bytes) -> Result<Reply> {
        let (digest, size) = (p.digest("digest")?, p.number("size")?);
        ensure!(p.number("encoded-size")? == raw.len() as u64, "only a part of the chunk arrived");
        ensure!((1..=MAX_DATA as u64).contains(&size), "the size of the chunk is out of range");
        ensure!(
            self.progress.lock().writers.contains_key(&p.number("wid")?),
            "the archive is not open"
        );
        self.app.received.fetch_add(raw.len() as u64, Relaxed);
        self.app.upload.acquire(raw.len()).await;
        let copy = raw.clone();
        tokio::task::spawn_blocking(move || format::check_chunk(&copy, &digest, size as usize))
            .await??;
        let stored = raw.len() as u64;
        let new = super::store_chunk(&self.app, &self.known, digest, size as u32, raw).await?;
        let mut p = self.progress.lock();
        p.chunks += 1;
        p.bytes += size;
        if new {
            p.stored += stored
        } else {
            p.duplicates += 1
        }
        Ok(reply_data(json!(hex::encode(digest))))
    }

    async fn open_fixed(&self, p: &Params) -> Result<Reply> {
        let (name, size) = (p.name("archive-name")?, p.number("size")?);
        ensure!(name.ends_with(".fidx"), "the archive needs the extension .fidx");
        // An index of this size takes 256 MiB of memory.
        ensure!((1..=32 << 40).contains(&size), "the size of the image is out of range");
        let count = usize::try_from(size.div_ceil(FIXED_CHUNK))?;
        let mut chunks = vec![None; count];
        let reused = p.text("reuse-csum").is_some();
        if reused {
            let index = self.base_index(&name).await?;
            ensure!(
                index.checksum() == p.digest("reuse-csum")?,
                "the last backup has another checksum"
            );
            match index {
                Index::Fixed { size: old, chunks: old_chunks } if old == size => {
                    chunks = old_chunks.into_iter().map(Some).collect();
                }
                _ => bail!("the last backup of {name} has another size"),
            }
        }
        self.progress.lock().add_writer(Writer::Fixed { name, size, chunks, added: 0, reused })
    }

    fn append(&self, p: &Params) -> Result<Reply> {
        let (digests, offsets) = (p.list("digest-list")?, p.list("offset-list")?);
        ensure!(digests.len() == offsets.len(), "the lists have different lengths");
        let mut progress = self.progress.lock();
        let writer = progress.writers.get_mut(&p.number("wid")?);
        let writer = writer.context("the archive is not open")?;
        let known = self.known.chunks.lock();
        for (digest, offset) in digests.iter().zip(offsets) {
            let digest = parse_digest(digest.as_str().context("a digest is not text")?)?;
            let offset = offset.as_u64().or_else(|| offset.as_str()?.parse().ok());
            let chunk = known
                .get(&digest)
                .with_context(|| format!("chunk {} was not uploaded", hex::encode(digest)))?;
            writer.add(offset.context("an offset is not a number")?, digest, chunk.size.into())?;
        }
        Ok(reply_data(Value::Null))
    }

    fn close(&self, p: &Params) -> Result<Reply> {
        let mut progress = self.progress.lock();
        let writer = progress.writers.remove(&p.number("wid")?);
        let writer = writer.context("the archive is not open")?;
        let name = writer.name().to_owned();
        let index = writer.close(p.number("chunk-count")?, p.number("size")?, p.digest("csum")?)?;
        let known = self.known.chunks.lock();
        let id = |d: &Digest| known.get(d).map(|c| c.id).context("a chunk is unknown");
        let (ids, ends) = match &index {
            Index::Fixed { chunks, .. } => {
                (chunks.iter().map(id).collect::<Result<Vec<_>>>()?, None)
            }
            Index::Dynamic { chunks } => (
                chunks.iter().map(|(_, d)| id(d)).collect::<Result<_>>()?,
                Some(format::pack(chunks.iter().map(|(end, _)| *end as i64))?),
            ),
        };
        let file = FileRow {
            name: name.clone(),
            size: index.size(),
            uuid: random_bytes(),
            created_at: now_secs(),
            content: format::pack(ids.into_iter())?,
            ends,
        };
        progress.files.insert(name, file);
        Ok(reply_data(Value::Null))
    }

    /// The same archive in the last backup. Its chunks can be used from now on.
    async fn base_index(&self, name: &str) -> Result<Index> {
        let (base, _) = self.base.as_ref().context("there is no usable last backup")?;
        let file = self.app.db.read(|c| db::file(c, base.id, name))?;
        let file = file.with_context(|| format!("the last backup has no {name}"))?;
        let (index, chunks) = super::load_index(&self.app, file).await?;
        self.learn(&index, chunks);
        Ok(index)
    }

    fn learn(&self, index: &Index, chunks: Vec<Chunk>) {
        let mut known = self.known.chunks.lock();
        match index {
            Index::Fixed { chunks: d, .. } => known.extend(d.iter().copied().zip(chunks)),
            Index::Dynamic { chunks: d } => known.extend(d.iter().map(|d| d.1).zip(chunks)),
        }
    }

    async fn previous(&self, name: &str) -> Result<Reply> {
        let Some((base, _)) = &self.base else {
            return Ok(reply_text(StatusCode::BAD_REQUEST, "no valid previous backup"));
        };
        let file = self.app.db.read(|c| db::file(c, base.id, name))?;
        let Some(file) = file else {
            return Ok(reply_text(StatusCode::NOT_FOUND, "the last backup has no such file"));
        };
        if !file.is_index() {
            return Ok(reply_raw(file.content));
        }
        let (uuid, created) = (file.uuid, file.created_at);
        Ok(reply_raw(self.base_index(name).await?.to_file(uuid, created)))
    }

    /// Records the backup. Until then nobody can see it.
    async fn finish(&self) -> Result<Reply> {
        let (files, stats) = {
            let mut p = self.progress.lock();
            ensure!(!p.finished, "the backup is finished already");
            ensure!(p.writers.is_empty(), "an archive is still open");
            let manifest = p.files.get(MANIFEST).context("the backup has no manifest")?;
            for file in
                db::parse_manifest(&manifest.content)?["files"].as_array().unwrap_or(&vec![])
            {
                let name = file["filename"].as_str().unwrap_or_default();
                ensure!(p.files.contains_key(name), "{name:?} was not uploaded");
            }
            let stats = json!({
                "count": p.chunks, "size": p.bytes, "compressed_size": p.stored,
                "duplicates": p.duplicates,
            });
            (std::mem::take(&mut p.files), stats)
        };
        let (group, time, owner) = (self.group.clone(), self.time, self.owner.clone());
        let saved = self.app.db.run(move |c| {
            c.execute(
                "INSERT INTO pbs_snapshots (disk, ns, kind, name, time, owner)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![group.disk.0, group.ns, group.kind, group.name, time, owner],
            )
            .context("the disk was deleted or the backup exists already")?;
            let id = c.last_insert_rowid();
            let mut seen = HashSet::new();
            for file in files.values() {
                if file.is_index() {
                    for chunk in format::unpack(&file.content)? {
                        if seen.insert(chunk) {
                            ensure!(db::keep_chunk(c, chunk)?, "a chunk disappeared");
                        }
                    }
                }
                db::save_file(c, id, file)?;
            }
            db::change_manifest(c, id, "chunk_upload_stats", stats)
        });
        saved.await?;
        self.progress.lock().finished = true;
        Ok(reply_data(Value::Null))
    }
}

// ----- restore ----------------------------------------------------------------

pub struct Reader {
    app: Arc<App>,
    snapshot: Snapshot,
    /// Chunks of the archives that the client opened.
    allowed: Mutex<HashSet<Digest>>,
    _lock: SnapshotLock,
}

impl Reader {
    pub fn new(app: &Arc<App>, snapshot: Snapshot, lock: SnapshotLock) -> Self {
        Self { app: app.clone(), snapshot, allowed: Mutex::default(), _lock: lock }
    }

    pub async fn run(self, upgrade: hyper::upgrade::OnUpgrade, stop: CancellationToken) {
        let reader = Arc::new(self);
        let g = &reader.snapshot.group;
        tracing::info!("Proxmox reads a backup of {}/{}", g.kind, g.name);
        let shared = reader.clone();
        serve(upgrade, stop, move |r| {
            let reader = shared.clone();
            async move {
                let result = reader.answer(r).await;
                if let Err(e) = &result {
                    tracing::warn!("Proxmox cannot read a backup: {e:#}");
                }
                result
            }
        })
        .await;
    }

    pub(super) async fn answer(&self, r: Request<Body>) -> Result<Reply> {
        let p = Params::of_query(r.uri().query());
        match (r.method().as_str(), r.uri().path().trim_matches('/')) {
            ("GET", "download") => {
                let (reply, index) =
                    read_file(&self.app, &self.snapshot, &p.name("file-name")?).await?;
                match index {
                    Some(Index::Fixed { chunks, .. }) => self.allowed.lock().extend(chunks),
                    Some(Index::Dynamic { chunks }) => {
                        self.allowed.lock().extend(chunks.into_iter().map(|c| c.1));
                    }
                    None => {}
                }
                Ok(reply)
            }
            ("GET", "chunk") => {
                let digest = p.digest("digest")?;
                if !self.allowed.lock().contains(&digest) {
                    let text = "the chunk does not belong to an open archive";
                    return Ok(reply_text(StatusCode::UNAUTHORIZED, text));
                }
                let raw = super::load_chunk(&self.app, self.snapshot.group.disk, &digest).await?;
                self.app.download.acquire(raw.len()).await;
                self.app.sent.fetch_add(raw.len() as u64, Relaxed);
                Ok(reply_raw(raw))
            }
            ("GET", "speedtest") => Ok(reply_raw(vec![65; 1 << 20])),
            _ => Ok(reply_text(StatusCode::NOT_FOUND, "this request is not known")),
        }
    }
}

/// A file of a snapshot as clients expect it.
pub async fn read_file(
    app: &App,
    snapshot: &Snapshot,
    name: &str,
) -> Result<(Reply, Option<Index>)> {
    let Some(file) = app.db.read(|c| db::file(c, snapshot.id, name))? else {
        return Ok((reply_text(StatusCode::NOT_FOUND, "the backup has no such file"), None));
    };
    if !file.is_index() {
        return Ok((reply_raw(file.content), None));
    }
    let (uuid, created) = (file.uuid, file.created_at);
    let (index, _) = super::load_index(app, file).await?;
    Ok((reply_raw(index.to_file(uuid, created)), Some(index)))
}
