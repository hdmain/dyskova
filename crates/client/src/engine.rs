//! File operations of one virtual disk, independent of FUSE and Windows.

use crate::backoff::Backoff;
use crate::error::{FsError, FsResult};
use crate::remote::{Remote, ServerError};
use crate::store::{
    self, Inner, Loc, Node, OpKind, QueuedOp, ROOT_INO, Store, read_at, read_whole, write_at,
};
use anyhow::Result;
use bytes::Bytes;
use dyskova_common::ids::{ChunkHash, Id};
use dyskova_common::proto::{ErrorCode, Kind};
use dyskova_common::{CHUNK_SIZE, names, now_ns};
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;

const CHUNK: u64 = CHUNK_SIZE as u64;
const MAX_READAHEAD: u64 = 8;
const DOWNLOAD_ATTEMPTS: u32 = 3;
pub const DEFAULT_WRITE_STALL: Duration = Duration::from_secs(30);

/// Tells the kernel that something changed behind its back.
#[derive(Clone, Debug)]
pub enum Invalidate {
    Data(i64),
    Name(i64, String),
    /// The server lost chunks of this file, so its content has to be sent again.
    #[cfg(windows)]
    Lost(i64),
}

/// What a front end that keeps the content of files itself adds to the statistics.
#[derive(Clone, Copy, Default)]
pub struct Outside {
    pub used: u64,
    pub limit: u64,
    pub pinned: u64,
    pub pending_bytes: u64,
    pub pending_files: u64,
    /// Bytes that running downloads still need.
    pub receiving: u64,
}

type Invalidator = Arc<dyn Fn(Vec<Invalidate>) + Send + Sync>;
type Fetch = Shared<BoxFuture<'static, FsResult<Bytes>>>;

/// Runtime state of a file that is open or being written.
pub struct FileState {
    /// Held while the content changes or is sealed.
    pub lock: tokio::sync::Mutex<()>,
    pub opens: AtomicU32,
    activity: Mutex<Activity>,
}

#[derive(Default)]
struct Activity {
    first_dirty: Option<Instant>,
    last_write: Option<Instant>,
    /// Chunk written last; the others are probably complete.
    last_idx: u64,
    mtime_saved: Option<Instant>,
}

impl FileState {
    /// Whether the writer is likely done, or has been busy for so long that a
    /// consistent snapshot should be taken anyway.
    pub fn settled(&self) -> bool {
        let a = self.activity.lock();
        self.opens.load(Relaxed) == 0
            || a.last_write.is_none_or(|t| t.elapsed() > Duration::from_secs(1))
            || a.first_dirty.is_some_and(|t| t.elapsed() > Duration::from_secs(10))
    }

    pub fn writer_left(&self, idx: u64) -> bool {
        self.settled() || self.activity.lock().last_idx != idx
    }

    pub fn captured(&self) {
        self.activity.lock().first_dirty = None;
    }
}

struct Handle {
    ino: i64,
    file: Arc<FileState>,
    /// Chunk of the last access, used for statistics and read-ahead.
    last_chunk: Option<u64>,
    /// Number of chunks read in order.
    run: u64,
}

#[derive(Default)]
pub struct Counters {
    pub hits: AtomicU64,
    pub misses: AtomicU64,
    pub uploaded: AtomicU64,
    pub downloaded: AtomicU64,
}

pub struct Engine {
    pub disk: Id,
    pub store: Store,
    pub remote: Arc<Remote>,
    pub counters: Counters,
    pub virtual_size: AtomicU64,
    pub write_stall: Duration,
    pub stop: CancellationToken,
    /// Wakes the loop that sends queued operations.
    pub push: Notify,
    /// Wakes the loop that seals and uploads chunks.
    pub upload: Notify,
    /// Signalled when a chunk was confirmed or cache space became free.
    pub freed: Notify,
    /// A writer waits for space, so seal chunks as early as possible.
    pub pressure: AtomicBool,
    pub sync_error: Mutex<Option<String>>,
    /// Problems of the storage behind the server.
    pub uploads: Backoff,
    pub reads: Backoff,
    files: Mutex<HashMap<i64, Arc<FileState>>>,
    handles: Mutex<HashMap<u64, Handle>>,
    next_handle: AtomicU64,
    fetches: Mutex<HashMap<ChunkHash, Fetch>>,
    downloads: Arc<Semaphore>,
    invalidator: OnceLock<Invalidator>,
    /// Set when file content is kept outside of the chunk cache.
    pub outside: Mutex<Option<Outside>>,
}

#[derive(Clone, Copy, Debug)]
pub struct Space {
    pub total: u64,
    pub used: u64,
}

/// The message of the server when its storage does not work.
fn unavailable(e: &anyhow::Error) -> Option<String> {
    let e = e.downcast_ref::<ServerError>()?;
    (e.code == ErrorCode::Unavailable).then(|| e.message.clone())
}

/// Cache space claimed for a write; what is left over is given back.
struct Budget<'a> {
    store: &'a Store,
    left: u64,
}

impl Budget<'_> {
    fn take(&mut self, n: u64) -> FsResult<()> {
        self.left = self.left.checked_sub(n).ok_or(FsError::NoSpace)?;
        Ok(())
    }
}

impl Drop for Budget<'_> {
    fn drop(&mut self) {
        self.store.lock().release(self.left);
    }
}

fn check_name(name: &str) -> FsResult<()> {
    if name.len() > names::MAX_NAME {
        return Err(FsError::NameTooLong);
    }
    if names::is_valid(name) { Ok(()) } else { Err(FsError::Invalid) }
}

/// Runs disk or CPU heavy work without stalling other tasks.
pub fn heavy<T>(f: impl FnOnce() -> T) -> T {
    tokio::task::block_in_place(f)
}

impl Engine {
    pub fn open(
        disk: Id,
        dir: &Path,
        cache_limit: u64,
        write_stall: Duration,
        remote: Arc<Remote>,
        stop: CancellationToken,
    ) -> Result<Arc<Self>> {
        let store = Store::open(dir, cache_limit)?;
        let (virtual_size, counters) = {
            let mut i = store.lock();
            // Files that were deleted while open when the program stopped.
            let gone: Vec<i64> = i.unlinked()?;
            for ino in gone {
                i.tx(|i| i.forget_if_done(ino, false))?;
            }
            let c = Counters::default();
            c.hits.store(i.state_u64("hits")?, Relaxed);
            c.misses.store(i.state_u64("misses")?, Relaxed);
            c.uploaded.store(i.state_u64("uploaded")?, Relaxed);
            c.downloaded.store(i.state_u64("downloaded")?, Relaxed);
            (i.state_u64("virtual_size")?, c)
        };
        Ok(Arc::new(Self {
            disk,
            store,
            remote,
            counters,
            virtual_size: AtomicU64::new(virtual_size),
            write_stall,
            stop,
            push: Notify::new(),
            upload: Notify::new(),
            freed: Notify::new(),
            pressure: AtomicBool::new(false),
            sync_error: Mutex::default(),
            uploads: Backoff::default(),
            reads: Backoff::default(),
            files: Mutex::default(),
            handles: Mutex::default(),
            next_handle: AtomicU64::new(1),
            fetches: Mutex::default(),
            downloads: Arc::new(Semaphore::new(MAX_READAHEAD as usize)),
            invalidator: OnceLock::new(),
            outside: Mutex::default(),
        }))
    }

    pub fn set_invalidator(&self, f: Invalidator) {
        let _ = self.invalidator.set(f);
    }

    /// Must not be called while the store is locked.
    ///
    /// The kernel first waits for reads of the file that are under way, and those need
    /// this program to answer. A thread of the runtime must therefore never wait here:
    /// the task that answers could be queued on the same thread. The time limit covers
    /// reads that wait for the caller; the kernel finishes the job later then.
    pub async fn invalidate(&self, list: Vec<Invalidate>) {
        if let Some(f) = self.invalidator.get()
            && !list.is_empty()
        {
            let f = f.clone();
            let done = tokio::task::spawn_blocking(move || f(list));
            let _ = tokio::time::timeout(Duration::from_secs(1), done).await;
        }
    }

    pub fn save_counters(&self) -> FsResult<()> {
        let c = &self.counters;
        self.store.lock().tx(|i| {
            i.set_state_u64("hits", c.hits.load(Relaxed))?;
            i.set_state_u64("misses", c.misses.load(Relaxed))?;
            i.set_state_u64("uploaded", c.uploaded.load(Relaxed))?;
            i.set_state_u64("downloaded", c.downloaded.load(Relaxed))?;
            Ok(())
        })
    }

    /// State shared by everyone who works with this file.
    pub fn file(&self, ino: i64) -> Arc<FileState> {
        let mut files = self.files.lock();
        if files.len() > 1024 {
            files.retain(|_, f| Arc::strong_count(f) > 1 || !f.settled());
        }
        files
            .entry(ino)
            .or_insert_with(|| {
                Arc::new(FileState {
                    lock: tokio::sync::Mutex::new(()),
                    opens: AtomicU32::new(0),
                    activity: Mutex::default(),
                })
            })
            .clone()
    }

    pub fn is_open(&self, ino: i64) -> bool {
        self.files.lock().get(&ino).is_some_and(|f| f.opens.load(Relaxed) > 0)
    }

    // ----- names -----------------------------------------------------------

    pub fn getattr(&self, ino: i64) -> FsResult<Node> {
        self.store.lock().node(ino)
    }

    pub fn lookup(&self, parent: i64, name: &str) -> FsResult<Node> {
        let i = self.store.lock();
        let dir = i.node(parent)?;
        i.child(dir.id, name)?.ok_or(FsError::NotFound)
    }

    pub fn readdir(&self, ino: i64) -> FsResult<(Node, Vec<Node>)> {
        let i = self.store.lock();
        let dir = i.node(ino)?;
        if dir.kind != Kind::Dir {
            return Err(FsError::NotDir);
        }
        let list = i.children(dir.id)?;
        Ok((dir, list))
    }

    /// Finds a node by its path inside the disk.
    pub fn resolve(&self, path: &str) -> FsResult<Node> {
        let i = self.store.lock();
        let mut at = i.node(ROOT_INO)?;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            at = i.child(at.id, part)?.ok_or(FsError::NotFound)?;
        }
        Ok(at)
    }

    pub fn parent_ino(&self, node: &Node) -> FsResult<i64> {
        Ok(self.store.lock().by_id(node.parent)?.map_or(ROOT_INO, |p| p.ino))
    }

    pub fn space(&self) -> Space {
        Space { total: self.virtual_size.load(Relaxed), used: self.store.lock().total }
    }

    pub fn create(
        &self,
        parent: i64,
        name: &str,
        kind: Kind,
        mode: u32,
        target: Option<String>,
    ) -> FsResult<Node> {
        check_name(name)?;
        let node = self
            .store
            .lock()
            .tx(|i| Self::insert(i, parent, name, kind, mode, target, now_ns()))?;
        self.push.notify_one();
        Ok(node)
    }

    fn insert(
        i: &mut Inner,
        parent: i64,
        name: &str,
        kind: Kind,
        mode: u32,
        target: Option<String>,
        mtime_ns: i64,
    ) -> FsResult<Node> {
        let dir = i.node(parent)?;
        if dir.kind != Kind::Dir {
            return Err(FsError::NotDir);
        }
        if dir.unlinked {
            return Err(FsError::NotFound);
        }
        if i.child(dir.id, name)?.is_some() {
            return Err(FsError::Exists);
        }
        let mut node = Node {
            ino: 0,
            id: Id::random(),
            parent: dir.id,
            name: name.to_owned(),
            kind,
            mode: mode & 0o7777,
            mtime_ns,
            size: target.as_ref().map_or(0, |t| t.len() as u64),
            content_rev: 0,
            seq: 0,
            target,
            pin: false,
            unlinked: false,
            queued: false,
        };
        node.ino = i.insert_node(&node)?;
        i.push_op(&QueuedOp {
            parent: Some(parent),
            name: Some(node.name.clone()),
            mode: Some(node.mode),
            mtime_ns: Some(node.mtime_ns),
            target: node.target.clone(),
            ..QueuedOp::new(node.ino, OpKind::Create)
        })?;
        Ok(node)
    }

    pub fn remove(&self, parent: i64, name: &str, want_dir: bool) -> FsResult<()> {
        let ino = self.store.lock().tx(|i| {
            let dir = i.node(parent)?;
            let node = i.child(dir.id, name)?.ok_or(FsError::NotFound)?;
            match (node.kind == Kind::Dir, want_dir) {
                (true, false) => return Err(FsError::IsDir),
                (false, true) => return Err(FsError::NotDir),
                (true, true) if i.has_children(node.id)? => return Err(FsError::NotEmpty),
                _ => {}
            }
            Self::unlink(i, node)
        })?;
        self.forget_if_closed(ino)?;
        self.push.notify_one();
        Ok(())
    }

    /// Marks a node as deleted and queues the deletion if the server knows it.
    fn unlink(i: &mut Inner, mut node: Node) -> FsResult<i64> {
        let ino = node.ino;
        if !i.cancel_unborn(ino)? {
            i.push_op(&QueuedOp::new(ino, OpKind::Delete))?;
            node = i.node(ino)?;
        }
        node.unlinked = true;
        node.pin = false;
        node.queued = i.node(ino)?.queued;
        i.update_node(&node)?;
        Ok(ino)
    }

    fn forget_if_closed(&self, ino: i64) -> FsResult<()> {
        let open = self.is_open(ino);
        self.store.lock().tx(|i| i.forget_if_done(ino, open))
    }

    pub fn rename(
        &self,
        parent: i64,
        name: &str,
        new_parent: i64,
        new_name: &str,
        no_replace: bool,
    ) -> FsResult<()> {
        check_name(new_name)?;
        let replaced = self.store.lock().tx(|i| {
            let (from, to) = (i.node(parent)?, i.node(new_parent)?);
            let mut node = i.child(from.id, name)?.ok_or(FsError::NotFound)?;
            if to.kind != Kind::Dir {
                return Err(FsError::NotDir);
            }
            // A folder cannot be moved into itself.
            let mut at = to.clone();
            while at.ino != ROOT_INO {
                if at.ino == node.ino {
                    return Err(FsError::Invalid);
                }
                at = i.by_id(at.parent)?.ok_or(FsError::NotFound)?;
            }
            let (mut other, mut replaced) = (None, None);
            if let Some(mut target) = i.child(to.id, new_name)? {
                if target.ino == node.ino {
                    return Ok(None);
                }
                if no_replace {
                    return Err(FsError::Exists);
                }
                match (node.kind == Kind::Dir, target.kind == Kind::Dir) {
                    (true, false) => return Err(FsError::NotDir),
                    (false, true) => return Err(FsError::IsDir),
                    (true, true) if i.has_children(target.id)? => return Err(FsError::NotEmpty),
                    _ => {}
                }
                replaced = Some(target.ino);
                if !i.cancel_unborn(target.ino)? {
                    // The server moves the old file to the trash as a part of
                    // the rename, so no moment exists without either file.
                    other = replaced;
                }
                target = i.node(target.ino)?;
                target.unlinked = true;
                target.pin = false;
                i.update_node(&target)?;
            }
            node.parent = to.id;
            node.name = new_name.to_owned();
            i.update_node(&node)?;
            i.push_op(&QueuedOp {
                parent: Some(new_parent),
                name: Some(new_name.to_owned()),
                other,
                ..QueuedOp::new(node.ino, OpKind::Rename)
            })?;
            Ok(replaced)
        })?;
        if let Some(ino) = replaced {
            self.forget_if_closed(ino)?;
        }
        self.pins_changed()?;
        self.push.notify_one();
        Ok(())
    }

    pub fn set_meta(&self, ino: i64, mode: Option<u32>, mtime_ns: Option<i64>) -> FsResult<Node> {
        let mode = mode.map(|m| m & 0o7777);
        let node = self.store.lock().tx(|i| {
            let mut node = i.node(ino)?;
            let same =
                mode.is_none_or(|m| m == node.mode) && mtime_ns.is_none_or(|t| t == node.mtime_ns);
            if !same && ino != ROOT_INO {
                node.mode = mode.unwrap_or(node.mode);
                node.mtime_ns = mtime_ns.unwrap_or(node.mtime_ns);
                i.update_node(&node)?;
                if !node.unlinked {
                    i.push_op(&QueuedOp { mode, mtime_ns, ..QueuedOp::new(ino, OpKind::SetMeta) })?;
                }
            }
            Ok(node)
        })?;
        self.push.notify_one();
        Ok(node)
    }

    // ----- whole files ------------------------------------------------------

    /// Queues new content whose chunks the server already has. Everything changes at once,
    /// so an interrupted upload never leaves a mix of two versions. `base_rev` is the
    /// revision the change is based on; if the server has a newer one, it keeps both.
    #[cfg(windows)]
    pub fn commit(
        &self,
        ino: i64,
        base_rev: u64,
        size: u64,
        mtime_ns: i64,
        chunks: &dyskova_common::proto::ChunkList,
    ) -> FsResult<()> {
        self.store.lock().tx(|i| {
            let mut node = i.node(ino)?;
            if node.unlinked || node.kind != Kind::File {
                return Err(FsError::NotFound);
            }
            let waiting = i.ops_of(ino)?.iter().any(|o| o.kind == OpKind::Content);
            if node.size == size && i.manifest(ino, size)?.as_ref() == Some(chunks) {
                return Ok(());
            }
            if !waiting {
                node.content_rev = base_rev;
            }
            i.set_manifest(ino, chunks)?;
            node.size = size;
            node.mtime_ns = mtime_ns;
            i.update_node(&node)?;
            i.queue_content(ino)
        })?;
        self.push.notify_one();
        Ok(())
    }

    /// Creates a file together with its content, see [`Engine::commit`].
    #[cfg(windows)]
    pub fn create_whole(
        &self,
        parent: i64,
        name: &str,
        size: u64,
        mtime_ns: i64,
        chunks: &dyskova_common::proto::ChunkList,
    ) -> FsResult<i64> {
        check_name(name)?;
        let ino = self.store.lock().tx(|i| {
            let mut node = Self::insert(i, parent, name, Kind::File, 0o644, None, mtime_ns)?;
            if size > 0 {
                i.set_manifest(node.ino, chunks)?;
                node.size = size;
                i.update_node(&node)?;
                i.queue_content(node.ino)?;
            }
            Ok(node.ino)
        })?;
        self.push.notify_one();
        Ok(ino)
    }

    /// Downloads a chunk without keeping a copy in the cache.
    #[cfg(windows)]
    pub async fn get(&self, hash: ChunkHash) -> FsResult<Bytes> {
        let data = self.receive(hash).await?;
        self.counters.downloaded.fetch_add(data.len() as u64, Relaxed);
        Ok(data.into())
    }

    // ----- handles ---------------------------------------------------------

    pub fn open_file(&self, ino: i64) -> FsResult<u64> {
        let node = self.getattr(ino)?;
        if node.kind == Kind::Dir {
            return Err(FsError::IsDir);
        }
        let file = self.file(ino);
        file.opens.fetch_add(1, Relaxed);
        let fh = self.next_handle.fetch_add(1, Relaxed);
        self.handles.lock().insert(fh, Handle { ino, file, last_chunk: None, run: 0 });
        Ok(fh)
    }

    pub fn release(&self, fh: u64) -> FsResult<()> {
        let handle = self.handles.lock().remove(&fh).ok_or(FsError::BadHandle)?;
        if handle.file.opens.fetch_sub(1, Relaxed) == 1 {
            self.forget_if_closed(handle.ino)?;
            self.upload.notify_one();
            self.push.notify_one();
        }
        Ok(())
    }

    // ----- reading ---------------------------------------------------------

    pub async fn read(self: &Arc<Self>, fh: u64, offset: u64, len: usize) -> FsResult<Vec<u8>> {
        let ino = self.handles.lock().get(&fh).ok_or(FsError::BadHandle)?.ino;
        let size = self.getattr(ino)?.size;
        if offset >= size {
            return Ok(Vec::new());
        }
        let len = (len as u64).min(size - offset) as usize;
        let mut out = vec![0u8; len];
        let mut done = 0usize;
        while done < len {
            let at = offset + done as u64;
            let (idx, start) = (at / CHUNK, (at % CHUNK) as usize);
            let n = (CHUNK_SIZE - start).min(len - done);
            let first_visit = self.visit(fh, ino, idx, size);
            self.read_chunk(ino, idx, start, &mut out[done..done + n], first_visit).await?;
            done += n;
        }
        Ok(out)
    }

    /// Tracks the access pattern and starts read-ahead. Returns whether the
    /// handle moved to a different chunk.
    fn visit(self: &Arc<Self>, fh: u64, ino: i64, idx: u64, size: u64) -> bool {
        let run = {
            let mut handles = self.handles.lock();
            let Some(h) = handles.get_mut(&fh) else { return false };
            if h.last_chunk == Some(idx) {
                return false;
            }
            let sequential = match h.last_chunk {
                Some(last) => last.checked_add(1) == Some(idx),
                None => idx == 0,
            };
            h.run = if sequential { h.run + 1 } else { 0 };
            h.last_chunk = Some(idx);
            h.run
        };
        if run > 0 {
            let cache = self.store.lock().limit / CHUNK / 4;
            let ahead = (1u64 << run.min(4)).min(MAX_READAHEAD).min(cache);
            let last = (size - 1) / CHUNK;
            for next in idx + 1..=(idx + ahead).min(last) {
                let Ok(Loc::Remote(hash)) = self.store.lock().locate(ino, next) else { continue };
                // Dropping the future does not stop the download.
                drop(self.fetch(hash));
            }
        }
        true
    }

    async fn read_chunk(
        self: &Arc<Self>,
        ino: i64,
        idx: u64,
        start: usize,
        out: &mut [u8],
        first_visit: bool,
    ) -> FsResult<()> {
        for _ in 0..100 {
            let loc = self.store.lock().locate(ino, idx)?;
            match loc {
                Loc::Hole => {
                    out.fill(0);
                    return Ok(());
                }
                Loc::Private(slot) | Loc::Cached(slot, _) => {
                    if let Loc::Cached(slot, hash) = loc
                        && !self.verified(slot, hash)?
                    {
                        continue;
                    }
                    let file = match File::open(self.store.slot_path(slot)) {
                        Ok(f) => f,
                        // Evicted or sealed in the meantime; look again.
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            tokio::task::yield_now().await;
                            continue;
                        }
                        Err(e) => return Err(e.into()),
                    };
                    read_at(&file, out, start as u64)?;
                    if first_visit {
                        self.counters.hits.fetch_add(1, Relaxed);
                        self.store.lock().touch(slot)?;
                    }
                    return Ok(());
                }
                Loc::Remote(hash) => {
                    if first_visit {
                        self.counters.misses.fetch_add(1, Relaxed);
                    }
                    let data = self.fetch(hash).await?;
                    let have = data.len().saturating_sub(start).min(out.len());
                    if have > 0 {
                        out[..have].copy_from_slice(&data[start..start + have]);
                    }
                    out[have..].fill(0);
                    return Ok(());
                }
            }
        }
        Err(FsError::Io("a cache file keeps disappearing".into()))
    }

    /// Checks a cached chunk once per program start, because a power failure
    /// can leave damaged files behind. Returns false when it was unusable.
    fn verified(&self, slot: i64, hash: ChunkHash) -> FsResult<bool> {
        if !self.store.lock().needs_verify(slot) {
            return Ok(true);
        }
        let actual = heavy(|| read_whole(&self.store.slot_path(slot)).map(|d| ChunkHash::of(&d)));
        match actual {
            Ok(h) if h == hash => {
                self.store.lock().set_verified(slot);
                Ok(true)
            }
            Ok(h) => {
                self.store.lock().damaged(slot, h)?;
                Ok(false)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Downloads a chunk; concurrent requests for the same chunk are joined.
    pub fn fetch(self: &Arc<Self>, hash: ChunkHash) -> Fetch {
        let mut fetches = self.fetches.lock();
        if let Some(f) = fetches.get(&hash) {
            return f.clone();
        }
        let engine = self.clone();
        let task = tokio::spawn(async move {
            let result = engine.download(hash).await;
            engine.fetches.lock().remove(&hash);
            result
        });
        let shared = async move {
            task.await.unwrap_or_else(|e| Err(FsError::Io(format!("download failed: {e}"))))
        }
        .boxed()
        .shared();
        fetches.insert(hash, shared.clone());
        shared
    }

    /// Uploads a chunk and remembers whether the storage of the server works.
    pub async fn put_chunk(&self, hash: ChunkHash, data: &[u8]) -> anyhow::Result<()> {
        let result = self.remote.put_chunk(self.disk, hash, data).await;
        match &result {
            Ok(()) => self.uploads.works(),
            Err(e) => {
                if let Some(reason) = unavailable(e) {
                    self.uploads.failed(reason);
                }
            }
        }
        result
    }

    /// Why data does not get to or from the storage of the server.
    pub fn storage_problem(&self) -> Option<String> {
        self.uploads.problem().or_else(|| self.reads.recent(Duration::from_secs(60)))
    }

    async fn download(&self, hash: ChunkHash) -> FsResult<Bytes> {
        let _permit = self.downloads.acquire().await.map_err(|e| FsError::Io(e.to_string()))?;
        // An earlier download may have finished while this one was queued.
        let cached = self.store.lock().slot_of(hash);
        if let Some(slot) = cached
            && let Ok(data) = heavy(|| read_whole(&self.store.slot_path(slot)))
            && ChunkHash::of(&data) == hash
        {
            return Ok(data.into());
        }
        let data = self.receive(hash).await?;
        self.counters.downloaded.fetch_add(data.len() as u64, Relaxed);
        let data = Bytes::from(data);
        heavy(|| self.keep(hash, &data))?;
        Ok(data)
    }

    /// Downloads a chunk and checks it. Continues where an earlier attempt stopped.
    async fn receive(&self, hash: ChunkHash) -> FsResult<Vec<u8>> {
        let partial = self.store.partial_path(hash);
        let mut data = std::fs::read(&partial).unwrap_or_default();
        let mut attempt = 0;
        loop {
            attempt += 1;
            let error = match self.remote.get_chunk(self.disk, hash, &mut data).await {
                Ok(()) if heavy(|| ChunkHash::of(&data)) == hash => {
                    self.reads.works();
                    break;
                }
                Ok(()) => {
                    data.clear();
                    anyhow::anyhow!("a downloaded chunk had a wrong checksum")
                }
                Err(e) => e,
            };
            let fatal = error
                .downcast_ref::<ServerError>()
                .is_some_and(|e| !matches!(e.code, ErrorCode::Unavailable | ErrorCode::Internal));
            if fatal {
                let _ = std::fs::remove_file(&partial);
                return Err(FsError::Io(format!("{error:#}")));
            }
            let reason = unavailable(&error);
            // The server tried it several times already.
            let last = reason.is_some() || attempt >= DOWNLOAD_ATTEMPTS;
            if let Some(reason) = reason {
                self.reads.failed(reason);
            }
            if last || self.stop.is_cancelled() {
                // Continue here next time, even after a restart.
                if !data.is_empty() {
                    let _ = std::fs::write(&partial, &data);
                }
                return Err(FsError::Offline(format!("{error:#}")));
            }
            tokio::time::sleep(Duration::from_millis(300 * u64::from(attempt))).await;
        }
        let _ = std::fs::remove_file(&partial);
        Ok(data)
    }

    /// Puts a downloaded chunk into the cache if there is room for it.
    fn keep(&self, hash: ChunkHash, data: &Bytes) -> FsResult<()> {
        let len = data.len() as u64;
        let slot = {
            let mut i = self.store.lock();
            if i.is_cached(hash) || !i.reserve(len)? {
                return Ok(());
            }
            i.new_slot_id()
        };
        let written = store::write_new(&self.store.slot_path(slot), data);
        let mut i = self.store.lock();
        if let Err(e) = written {
            // A full local disk must not make reading fail.
            i.release(len);
            tracing::warn!("cannot write to the cache: {e}");
            return Ok(());
        }
        if i.is_cached(hash) {
            i.release(len);
            let _ = std::fs::remove_file(self.store.slot_path(slot));
            return Ok(());
        }
        i.add_slot(slot, len, Some(hash))?;
        if i.is_pinned_hash(hash)? {
            i.refresh_pins()?;
        }
        Ok(())
    }

    // ----- writing ---------------------------------------------------------

    /// Claims cache space for a write. While unconfirmed data fills the cache
    /// this waits, which slows the writer down to the speed of the upload. When
    /// uploads make no progress it gives up with `NoSpace`.
    async fn budget(&self, n: u64) -> FsResult<Budget<'_>> {
        let mut pending = u64::MAX;
        let mut deadline = Instant::now() + self.write_stall;
        let mut confirmed = self.counters.uploaded.load(Relaxed);
        loop {
            let freed = self.freed.notified();
            {
                let mut i = self.store.lock();
                if i.reserve(n)? {
                    drop(i);
                    self.pressure.store(false, Relaxed);
                    return Ok(Budget { store: &self.store, left: n });
                }
                pending = pending.min(i.pending_bytes());
            }
            let now = self.counters.uploaded.load(Relaxed);
            if now != confirmed {
                confirmed = now;
                deadline = Instant::now() + self.write_stall;
            }
            if Instant::now() >= deadline || self.stop.is_cancelled() {
                tracing::warn!(pending, "the cache is full of data that is not uploaded yet");
                return Err(FsError::NoSpace);
            }
            self.pressure.store(true, Relaxed);
            self.upload.notify_one();
            let _ = tokio::time::timeout(Duration::from_millis(500), freed).await;
        }
    }

    pub async fn write(self: &Arc<Self>, fh: u64, offset: u64, data: &[u8]) -> FsResult<()> {
        let (ino, file) = {
            let handles = self.handles.lock();
            let h = handles.get(&fh).ok_or(FsError::BadHandle)?;
            (h.ino, h.file.clone())
        };
        self.write_ino(ino, &file, offset, data).await
    }

    async fn write_ino(
        self: &Arc<Self>,
        ino: i64,
        file: &FileState,
        offset: u64,
        data: &[u8],
    ) -> FsResult<()> {
        if data.is_empty() {
            return Ok(());
        }
        let end = offset
            .checked_add(data.len() as u64)
            .filter(|e| *e <= i64::MAX as u64)
            .ok_or(FsError::Invalid)?;
        self.check_virtual_size(ino, end)?;
        let (first, last) = (offset / CHUNK, (end - 1) / CHUNK);
        // Copying a chunk before it is changed needs room for a full chunk.
        let mut budget = self.budget((last - first + 1) * CHUNK).await?;
        let _guard = file.lock.lock().await;
        for idx in first..=last {
            let base = idx * CHUNK;
            let from = offset.max(base);
            let to = end.min(base + CHUNK);
            let piece = &data[(from - offset) as usize..(to - offset) as usize];
            self.write_chunk(ino, idx, (from - base) as usize, piece, &mut budget).await?;
        }
        let now = Instant::now();
        let save_mtime = {
            let mut a = file.activity.lock();
            a.first_dirty.get_or_insert(now);
            a.last_write = Some(now);
            a.last_idx = last;
            let due = a.mtime_saved.is_none_or(|t| t.elapsed() > Duration::from_secs(1));
            if due {
                a.mtime_saved = Some(now);
            }
            due
        };
        let mut i = self.store.lock();
        let mut node = i.node(ino)?;
        if end > node.size || save_mtime || !node.queued {
            i.tx(|i| {
                node.size = node.size.max(end);
                node.mtime_ns = now_ns();
                i.update_node(&node)?;
                if node.unlinked { Ok(()) } else { i.queue_content(ino) }
            })?;
        }
        Ok(())
    }

    fn check_virtual_size(&self, ino: i64, end: u64) -> FsResult<()> {
        let limit = self.virtual_size.load(Relaxed);
        let i = self.store.lock();
        let size = i.node(ino)?.size;
        if limit > 0 && end > size && i.total + (end - size) > limit {
            return Err(FsError::NoSpace);
        }
        Ok(())
    }

    /// Current content of a chunk; needed before a part of it is replaced.
    async fn chunk_base(self: &Arc<Self>, loc: Loc) -> FsResult<Option<Vec<u8>>> {
        Ok(Some(match loc {
            Loc::Hole | Loc::Private(_) => Vec::new(),
            Loc::Remote(hash) => self.fetch(hash).await?.to_vec(),
            Loc::Cached(slot, hash) => {
                if !self.verified(slot, hash)? {
                    return Ok(None);
                }
                match heavy(|| read_whole(&self.store.slot_path(slot))) {
                    Ok(d) => d,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                    Err(e) => return Err(e.into()),
                }
            }
        }))
    }

    async fn write_chunk(
        self: &Arc<Self>,
        ino: i64,
        idx: u64,
        start: usize,
        piece: &[u8],
        budget: &mut Budget<'_>,
    ) -> FsResult<()> {
        let end = start + piece.len();
        loop {
            let loc = self.store.lock().locate(ino, idx)?;
            if let Loc::Private(slot) = loc {
                let len = self.store.lock().slot_len(slot).ok_or(FsError::NotFound)?;
                let growth = (end as u64).saturating_sub(len);
                budget.take(growth)?;
                let file = OpenOptions::new().write(true).open(self.store.slot_path(slot))?;
                if let Err(e) = write_at(&file, piece, start as u64) {
                    // Nothing was accounted yet; undo a partial extension.
                    let _ = file.set_len(len);
                    budget.left += growth;
                    return Err(e.into());
                }
                if growth > 0 {
                    self.store.lock().resize_slot(slot, end as u64)?;
                }
                return Ok(());
            }
            let base = if start == 0 && end == CHUNK_SIZE {
                Vec::new()
            } else {
                match self.chunk_base(loc).await? {
                    Some(b) => b,
                    None => continue,
                }
            };
            let mut buf = base;
            if buf.len() < end {
                buf.resize(end, 0);
            }
            buf[start..end].copy_from_slice(piece);
            return self.new_private(ino, idx, &buf, budget);
        }
    }

    /// Stores new content for a chunk. The queue entry is written in the same
    /// transaction, so changed data can never exist without a pending upload.
    fn new_private(&self, ino: i64, idx: u64, buf: &[u8], budget: &mut Budget<'_>) -> FsResult<()> {
        let len = buf.len() as u64;
        budget.take(len)?;
        let slot = self.store.lock().new_slot_id();
        let path = self.store.slot_path(slot);
        if let Err(e) = heavy(|| store::write_new(&path, buf)) {
            budget.left += len;
            return Err(e.into());
        }
        self.store.lock().tx(|i| {
            i.add_slot(slot, len, None)?;
            i.attach_private(ino, idx, slot)?;
            if i.node(ino)?.unlinked { Ok(()) } else { i.queue_content(ino) }
        })
    }

    pub async fn truncate(self: &Arc<Self>, ino: i64, size: u64) -> FsResult<Node> {
        if size > i64::MAX as u64 {
            return Err(FsError::Invalid);
        }
        let file = self.file(ino);
        self.check_virtual_size(ino, size)?;
        let mut budget = self.budget(CHUNK).await?;
        let _guard = file.lock.lock().await;
        let old = self.getattr(ino)?;
        if old.kind != Kind::File {
            return Err(FsError::Invalid);
        }
        if old.size == size {
            return Ok(old);
        }
        let (idx, keep) = (size / CHUNK, size % CHUNK);
        if size < old.size && keep > 0 {
            // Bytes after the new end must read as zeros if the file grows again.
            loop {
                let loc = self.store.lock().locate(ino, idx)?;
                match loc {
                    Loc::Hole => {}
                    Loc::Private(slot) => {
                        let len = self.store.lock().slot_len(slot).unwrap_or(0);
                        if len > keep {
                            let path = self.store.slot_path(slot);
                            OpenOptions::new().write(true).open(path)?.set_len(keep)?;
                            let mut i = self.store.lock();
                            i.resize_slot(slot, keep)?;
                            i.release(len - keep);
                        }
                    }
                    _ => {
                        let Some(mut base) = self.chunk_base(loc).await? else { continue };
                        if base.len() as u64 > keep {
                            base.truncate(keep as usize);
                            self.new_private(ino, idx, &base, &mut budget)?;
                        }
                    }
                }
                break;
            }
        }
        let node = self.store.lock().tx(|i| {
            if size < old.size {
                i.cut_chunks(ino, size.div_ceil(CHUNK))?;
            }
            let mut node = i.node(ino)?;
            node.size = size;
            node.mtime_ns = now_ns();
            i.update_node(&node)?;
            if !node.unlinked {
                i.queue_content(ino)?;
            }
            i.node(ino)
        })?;
        file.activity.lock().last_write = Some(Instant::now());
        self.push.notify_one();
        Ok(node)
    }

    /// Makes the content of a file survive a power failure.
    pub async fn fsync(&self, ino: i64) -> FsResult<()> {
        let file = self.file(ino);
        let _guard = file.lock.lock().await;
        let slots = self.store.lock().private_slots_of(ino)?;
        heavy(|| {
            for (_, slot) in slots {
                OpenOptions::new().write(true).open(self.store.slot_path(slot))?.sync_all()?;
            }
            sync_dir(&self.store.slot_path(0))?;
            self.store.lock().sync()
        })
    }

    // ----- pinning ---------------------------------------------------------

    pub fn set_pin(&self, ino: i64, pin: bool) -> FsResult<()> {
        self.store.lock().tx(|i| {
            let mut node = i.node(ino)?;
            node.pin = pin;
            i.update_node(&node)?;
            let (wanted, room) = (i.pinned_size()?, i.limit / 10 * 9);
            if pin && wanted > room {
                return Err(FsError::NoSpace);
            }
            Ok(())
        })?;
        self.pins_changed()?;
        self.upload.notify_one();
        Ok(())
    }

    pub fn pins_changed(&self) -> FsResult<()> {
        self.store.lock().refresh_pins()
    }
}

/// Flushes the folder that contains `path`, so new files in it are durable.
pub fn sync_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
