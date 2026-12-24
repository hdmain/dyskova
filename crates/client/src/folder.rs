//! Windows front end: shows an [`Engine`] as a folder in Explorer.
//!
//! All files are visible. Their content lives in the files themselves and is downloaded when
//! a program opens them; there is no second copy in a cache. Three states are compared:
//!
//! * the folder on this computer, which the user changes
//! * the file tree of the engine, which other devices change
//! * [`Placed`], the state in which both agreed last
//!
//! One pass at a time brings them together again. A difference between the folder and the
//! last state came from the user, a difference between the tree and the last state from
//! another device. Nothing is removed or replaced here before a check, with the file held
//! open, that the user did not change it since.

use crate::cfapi::{self, CHANGE, Connection, Fetch, Identity, LOOK, Meta, Pin, pin_of};
use crate::config::MountConfig;
use crate::engine::{Engine, Invalidate, Outside};
use crate::error::FsError;
use crate::placed::{NO_VERSION, Placed, Row, Sent, Version, fold, version_of};
use crate::store::{Node, ROOT_INO};
use crate::{explorer, windows};
use anyhow::{Context, Result, bail};
use dyskova_common::ids::ChunkHash;
use dyskova_common::names::{conflict_name, is_valid};
use dyskova_common::proto::{ChunkList, Kind};
use dyskova_common::{CHUNK_SIZE, now_secs};
use futures::{StreamExt, TryStreamExt, stream};
use parking_lot::Mutex;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use time::OffsetDateTime;
use tokio::runtime::Handle;
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;

const CHUNK: u64 = CHUNK_SIZE as u64;
/// Programs often change a file in several steps, so changes are looked at a moment later.
const SETTLE: Duration = Duration::from_millis(700);
/// Changes are looked at after this time even if they never stop.
const AT_LAST: Duration = Duration::from_secs(4);
/// Something that a program is using is tried again after this time.
const LATER: Duration = Duration::from_secs(2);
const FILES_AT_ONCE: usize = 8;
/// Of one file.
const CHUNKS_AT_ONCE: usize = 4;
/// Chunks of all uploads that are in memory.
const CHUNKS_IN_MEMORY: usize = 12;
/// 1970 in the time format of Windows.
const EPOCH: i64 = 116_444_736_000_000_000;
const SHARING_VIOLATION: i32 = 32;

// ----- names -----------------------------------------------------------------

/// Characters that names on Linux may contain, but names on Windows may not. They are shown
/// as characters of a private Unicode range, the same way WSL and Cygwin do it.
fn is_forbidden(c: char) -> bool {
    matches!(c, '\u{1}'..='\u{1f}' | '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\\')
}

const PRIVATE: u32 = 0xf000;

fn hide(c: char) -> char {
    char::from_u32(PRIVATE + c as u32).unwrap_or(c)
}

/// Names of devices, which no file on Windows can have, with any extension.
fn is_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.ends_with(|c: char| ('1'..='9').contains(&c)))
}

/// Name as shown on Windows.
fn to_windows(name: &str) -> String {
    let mut out: String = name.chars().map(|c| if is_forbidden(c) { hide(c) } else { c }).collect();
    // Windows removes these at the end of a name.
    if let Some(last) = out.pop() {
        out.push(if matches!(last, '.' | ' ') { hide(last) } else { last });
    }
    if is_device(&out) { format!("_{out}") } else { out }
}

/// Name as stored on the disk.
fn from_windows(name: &str) -> String {
    name.chars()
        .map(|c| match (c as u32).checked_sub(PRIVATE).and_then(char::from_u32) {
            Some(plain) if is_forbidden(plain) || matches!(plain, '.' | ' ') => plain,
            _ => c,
        })
        .collect()
}

/// Files that programs keep next to others for their own use.
fn is_ignored(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(name.as_str(), "desktop.ini" | "thumbs.db")
        || name.starts_with("~$")
        || name.starts_with(".~lock.")
        || name.starts_with(".dyskova-")
}

fn to_filetime(ns: i64) -> i64 {
    (ns / 100 + EPOCH).max(1)
}

fn from_filetime(t: i64) -> i64 {
    t.saturating_sub(EPOCH).saturating_mul(100)
}

/// Whether a file could not be used only because a program has it open right now.
fn in_use(e: &io::Error) -> bool {
    // Also: access denied, locked, about to be deleted.
    matches!(e.raw_os_error(), Some(SHARING_VIOLATION | 5 | 33 | 303))
}

fn is_busy(e: &anyhow::Error) -> bool {
    e.downcast_ref::<io::Error>().is_some_and(|e| in_use(e) || e.kind() == ErrorKind::NotFound)
}

/// Size and time of a file. Folders have neither.
fn look(meta: &fs::Metadata) -> (u64, i64) {
    if meta.is_dir() { (0, 0) } else { (meta.file_size(), meta.last_write_time() as i64) }
}

// ----- state -----------------------------------------------------------------

/// What the next pass has to look at.
#[derive(Default)]
struct Todo {
    /// Folders on this computer, relative to the root.
    folders: BTreeSet<PathBuf>,
    /// Files that something happened to, relative to the root.
    files: HashSet<PathBuf>,
    nodes: BTreeSet<i64>,
    /// Folders of the tree with all their entries.
    whole: BTreeSet<i64>,
    /// Entries of the tree that got or lost their name.
    names: BTreeSet<(i64, String)>,
    /// Compare everything.
    all: bool,
    /// Files whose content should be removed from this computer.
    free: BTreeSet<i64>,
}

impl Todo {
    fn is_empty(&self) -> bool {
        self.folders.is_empty()
            && self.nodes.is_empty()
            && self.whole.is_empty()
            && self.names.is_empty()
            && !self.all
            && self.free.is_empty()
    }

    fn merge(&mut self, other: Self) {
        self.folders.extend(other.folders);
        self.files.extend(other.files);
        self.nodes.extend(other.nodes);
        self.whole.extend(other.whole);
        self.names.extend(other.names);
        self.free.extend(other.free);
        self.all |= other.all;
    }
}

/// A changed file that has to be sent. Known by its number, so it may be moved meanwhile.
#[derive(Clone, Copy)]
struct Upload {
    size: u64,
    /// Send every chunk, also those the server should have.
    force: bool,
    running: bool,
    /// Changed again while it was being sent.
    again: bool,
    not_before: Instant,
}

/// State of the file (its change number) and the chunks of it that the server has.
#[derive(Clone, Default)]
struct Parts {
    usn: i64,
    chunks: HashMap<u64, ChunkHash>,
}

struct Folder {
    engine: Arc<Engine>,
    root: PathBuf,
    root_file: File,
    db: Mutex<Placed>,
    rt: Handle,
    device: String,
    limit: AtomicU64,
    todo: Mutex<Todo>,
    /// Things a program was using; they are moved to `todo` after a while.
    later: Mutex<(Todo, Option<Instant>)>,
    /// First and last change that was not looked at yet.
    events: Mutex<Option<(Instant, Instant)>>,
    wake: Notify,
    uploads: Mutex<HashMap<u64, Upload>>,
    /// What unfinished uploads sent, so a large file is not read again and again.
    parts: Mutex<HashMap<u64, Parts>>,
    sending: Semaphore,
    /// Bytes of the running uploads that the server has already.
    sent: AtomicU64,
    /// Held while folder, last state and tree are changed together.
    turn: tokio::sync::Mutex<()>,
    downloads: Mutex<HashMap<i64, CancellationToken>>,
    /// Bytes that they still need.
    receiving: AtomicU64,
    keeping: Mutex<HashSet<i64>>,
    used: Mutex<HashMap<i64, i64>>,
    /// Number of finished passes, and whether the last one left nothing to do.
    passes: AtomicU64,
    quiet: AtomicBool,
    stop: CancellationToken,
}

/// Removes the folder from Explorer's view of running programs when dropped. The files stay.
pub struct Mounted {
    folder: Arc<Folder>,
    connection: Option<Connection>,
    watcher: Option<cfapi::Watcher>,
}

impl Drop for Mounted {
    fn drop(&mut self) {
        self.folder.stop.cancel();
        self.watcher.take();
        // Waits for running requests, which must not wait for this thread.
        self.connection.take();
        // Wait for a pass that is under way, so the files are not touched any more.
        let folder = self.folder.clone();
        self.folder.rt.block_on(async move { drop(folder.turn.lock().await) });
        self.folder.save_used();
    }
}

/// `Dyskova\DISK` in the folder of the account.
pub fn default_place(disk: &str) -> Result<PathBuf> {
    let home = std::env::var_os("USERPROFILE").context("the account has no folder")?;
    Ok(Path::new(&home).join("Dyskova").join(to_windows(disk)))
}

/// Refuses places that cannot work.
pub fn check_place(root: &Path, data: &Path) -> Result<()> {
    if root.parent().is_none() {
        bail!("a drive letter is not possible any more; choose a folder, or none for the default");
    }
    if data.starts_with(root) || root.starts_with(data) {
        bail!("the folder must not be the data folder of Dyskova");
    }
    if root.is_file() {
        bail!("{} is a file", root.display());
    }
    Ok(())
}

pub fn mount(engine: &Arc<Engine>, config: &MountConfig) -> Result<Mounted> {
    let root = config.mountpoint.clone();
    fs::create_dir_all(&root).with_context(|| format!("cannot create {}", root.display()))?;
    let user = windows::current_user()?;
    let root_file = cfapi::open(&root, LOOK)?;
    let db = Placed::open(&engine.store.dir().join("folder.db"))?;
    // The last state is about this very folder. A new one at the same place, or one that was
    // removed from Dyskova meanwhile, says nothing about files the user deleted.
    let before = cfapi::sync_root(&root);
    let fresh = before.as_deref() != Some(&engine.disk.0)
        || db.state("root")? != Some(cfapi::file_id(&root_file)? as i64);
    if fresh && before.is_some() {
        // Turns files without content, which nobody could fill any more, into nothing. If it
        // belongs to another program, the next step says that it cannot be used.
        let _ = explorer::unregister(&user, &root);
    }
    explorer::register(&user, engine.disk, &format!("Dyskova - {}", config.name), &root)?;
    let (root, limit) = (root.as_path(), config.cache_limit);
    if fresh {
        db.clear()?;
    }
    db.set_state("root", cfapi::file_id(&root_file)? as i64)?;
    let folder = Arc::new(Folder {
        engine: engine.clone(),
        root: root.to_owned(),
        root_file,
        db: Mutex::new(db),
        rt: Handle::current(),
        device: engine.remote.device_name().to_owned(),
        limit: AtomicU64::new(limit),
        todo: Mutex::new(Todo { all: true, ..Default::default() }),
        later: Mutex::default(),
        events: Mutex::default(),
        wake: Notify::new(),
        uploads: Mutex::default(),
        parts: Mutex::default(),
        sending: Semaphore::new(CHUNKS_IN_MEMORY),
        sent: AtomicU64::new(0),
        turn: tokio::sync::Mutex::new(()),
        downloads: Mutex::default(),
        receiving: AtomicU64::new(0),
        keeping: Mutex::default(),
        used: Mutex::default(),
        passes: AtomicU64::new(0),
        quiet: AtomicBool::new(false),
        stop: engine.stop.child_token(),
    });
    folder.report()?;
    let connection = cfapi::connect(root, Arc::new(Requests(Arc::downgrade(&folder))))?;
    let watcher = {
        let folder = Arc::downgrade(&folder);
        cfapi::watch(root, move |paths| {
            if let Some(f) = folder.upgrade() {
                f.noticed(paths);
            }
        })?
    };
    engine.set_invalidator(Arc::new({
        let folder = Arc::downgrade(&folder);
        move |list| {
            if let Some(f) = folder.upgrade() {
                f.invalidated(list);
            }
        }
    }));
    tokio::spawn(folder.clone().work());
    Ok(Mounted { folder, connection: Some(connection), watcher: Some(watcher) })
}

impl Mounted {
    pub fn alive(&self) -> bool {
        !self.folder.stop.is_cancelled()
    }

    pub fn set_limit(&self, limit: u64) {
        self.folder.limit.store(limit, Relaxed);
        let _ = self.folder.report();
        self.folder.wake.notify_one();
    }

    /// Removes the folder from Explorer after its disk was removed. Files with content stay.
    pub fn forget(root: &Path) -> Result<()> {
        explorer::unregister(&windows::current_user()?, root)
    }

    pub fn waiter(&self) -> Waiter {
        Waiter(self.folder.clone())
    }
}

/// Lets a command wait for the folder without holding the list of disks.
pub struct Waiter(Arc<Folder>);

impl Waiter {
    /// Waits until all changes of the user are handed to the queue of the engine, or
    /// `confirmed` by the server.
    pub async fn collected(&self, confirmed: bool, deadline: Instant) -> Result<()> {
        let f = &self.0;
        let start = f.passes.load(Relaxed);
        f.todo.lock().all = true;
        f.wake.notify_one();
        loop {
            let files = f.uploads.lock().len();
            // The pass that runs now may have started before the last change.
            let quiet = files == 0 && f.quiet.load(Relaxed);
            if f.passes.load(Relaxed) >= start + 2
                && quiet
                && !(confirmed && f.db(|d| d.is_waiting())?)
            {
                return Ok(());
            }
            if Instant::now() > deadline {
                let why = f.engine.remote.offline_reason();
                let why = why.or_else(|| f.engine.storage_problem()).unwrap_or_default();
                bail!("{files} files are still waiting or in use {why}");
            }
            f.wake.notify_one();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub fn has(&self, path: &Path) -> bool {
        path.starts_with(&self.0.root)
    }

    /// Removes all content from this computer that the server has and nobody uses.
    pub async fn free_all(&self) -> Result<u64> {
        let f = &self.0;
        let _turn = f.turn.lock().await;
        let mut freed = 0;
        for row in f.db(|d| d.removable())? {
            if f.free(row.ino).unwrap_or(false) {
                freed += row.on_disk;
            }
        }
        f.report()?;
        Ok(freed)
    }

    pub fn pin(&self, path: &Path, pin: bool) -> Result<()> {
        fn all(path: &Path, pin: Pin) -> Result<()> {
            cfapi::set_pin(&cfapi::open(path, CHANGE)?, pin)?;
            if path.is_dir() {
                for entry in fs::read_dir(path)? {
                    all(&entry?.path(), pin)?;
                }
            }
            Ok(())
        }
        all(path, if pin { Pin::Pinned } else { Pin::Unspecified })?;
        self.0.wake.notify_one();
        Ok(())
    }

    pub fn pins(&self) -> Result<Vec<PathBuf>> {
        let rows = self.0.db(|d| d.all())?;
        rows.iter().filter(|r| r.pin == Pin::Pinned).map(|r| self.0.path(r)).collect()
    }
}

// ----- requests of Windows -----------------------------------------------------

struct Requests(Weak<Folder>);

impl cfapi::Provider for Requests {
    fn fetch(&self, fetch: Fetch) {
        let Some(folder) = self.0.upgrade() else {
            let _ = fetch.transfer.fail(fetch.offset, fetch.len);
            return;
        };
        let cancel = folder.stop.child_token();
        folder.downloads.lock().insert(fetch.transfer.key, cancel.clone());
        folder.rt.clone().spawn(async move {
            let key = fetch.transfer.key;
            let left = AtomicU64::new(fetch.len);
            folder.receiving.fetch_add(fetch.len, Relaxed);
            let _ = folder.report();
            let result = cancel.run_until_cancelled(folder.download(&fetch, &left)).await;
            folder.receiving.fetch_sub(left.load(Relaxed), Relaxed);
            let _ = folder.report();
            match result {
                Some(Err(e)) => tracing::warn!("cannot download a file: {e:#}"),
                None => {
                    let _ = fetch.transfer.fail(fetch.offset, fetch.len);
                }
                Some(Ok(())) => {}
            }
            folder.downloads.lock().remove(&key);
        });
    }

    fn cancel(&self, key: i64, _offset: u64, _len: u64) {
        if let Some(cancel) = self.0.upgrade().and_then(|f| f.downloads.lock().remove(&key)) {
            cancel.cancel();
        }
    }

    fn used(&self, identity: Identity) {
        if let Some(f) = self.0.upgrade() {
            f.used.lock().insert(identity.ino, now_secs());
        }
    }
}

impl Folder {
    /// Runs one query. The lock is free again afterwards, also in a loop over the result.
    fn db<T>(&self, f: impl FnOnce(&Placed) -> rusqlite::Result<T>) -> rusqlite::Result<T> {
        f(&self.db.lock())
    }

    async fn download(&self, f: &Fetch, left: &AtomicU64) -> Result<()> {
        let end = (f.offset + f.len).min(f.size);
        let mut at = f.offset / CHUNK * CHUNK;
        let result = async {
            let identity = f.identity.context("Windows did not say which file it needs")?;
            let mut chunks = self.db(|d| d.version(identity.version))?;
            if chunks.is_none()
                && let Ok(node) = self.engine.getattr(identity.ino)
                && self.tree_version(&node)? == Some(identity.version)
            {
                chunks = self.engine.store.lock().manifest(node.ino, node.size)?;
            }
            let chunks = chunks.context("the version of the file is not known any more")?;
            // Anything else would silently be a damaged file.
            if version_of(f.size, &chunks) != identity.version {
                bail!("Windows asks for {} bytes, which is not the size of this version", f.size);
            }
            let first = (at / CHUNK) as usize;
            let last = end.div_ceil(CHUNK) as usize;
            let wanted: Vec<_> = chunks.get(first..last).context("the size is wrong")?.to_vec();
            let mut parts = stream::iter(wanted.into_iter().map(|hash| async move {
                match hash {
                    Some(hash) => self.engine.get(hash).await.map(Some),
                    None => Ok(None),
                }
            }))
            .buffered(CHUNKS_AT_ONCE);
            let mut alive = tokio::time::interval(Duration::from_secs(2));
            loop {
                tokio::select! {
                    // Without a sign of life Windows gives up after a minute.
                    _ = alive.tick() => f.transfer.progress(f.size, at),
                    part = parts.next() => {
                        let Some(part) = part else { break };
                        let len = (f.size - at).min(CHUNK) as usize;
                        let mut data = part?.map_or_else(Vec::new, |d| d.to_vec());
                        // Zeros at the end of a chunk are not stored.
                        data.resize(len, 0);
                        tokio::task::block_in_place(|| f.transfer.send(at, &data))?;
                        at += len as u64;
                        let done = (len as u64).min(left.load(Relaxed));
                        left.fetch_sub(done, Relaxed);
                        self.receiving.fetch_sub(done, Relaxed);
                        self.report()?;
                        f.transfer.progress(f.size, at);
                    }
                }
            }
            if f.offset == 0 && end == f.size {
                self.db(|d| d.downloaded(identity.ino, identity.version, now_secs()))?;
                self.report()?;
                self.wake.notify_one();
            }
            Ok(())
        }
        .await;
        if result.is_err() && at < end {
            let _ = f.transfer.fail(at, end - at);
        }
        result
    }

    // ----- noticing changes --------------------------------------------------

    /// Changes in the folder; `None` when there were too many to list.
    fn noticed(&self, paths: Option<Vec<PathBuf>>) {
        {
            let mut todo = self.todo.lock();
            match paths {
                None => todo.all = true,
                Some(paths) => {
                    let up = |p: &PathBuf| p.parent().map(Path::to_owned).unwrap_or_default();
                    todo.folders.extend(paths.iter().map(up));
                    todo.files.extend(paths);
                }
            }
        }
        let now = Instant::now();
        self.events.lock().get_or_insert((now, now)).1 = now;
        self.quiet.store(false, Relaxed);
        self.wake.notify_one();
    }

    /// Changes of other devices, and results of our own.
    fn invalidated(&self, list: Vec<Invalidate>) {
        for item in list {
            match item {
                Invalidate::Data(ino) => {
                    self.todo.lock().nodes.insert(ino);
                }
                Invalidate::Name(parent, name) => {
                    self.todo.lock().names.insert((parent, name));
                }
                Invalidate::Lost(ino) => {
                    let row = self.db(|d| d.row(ino));
                    if let Ok(Some(mut row)) = row {
                        row.sent = None;
                        let _ = self.db(|d| d.put(&row));
                        self.want_upload(row.file_id, row.on_disk, true);
                    }
                }
            }
        }
        self.quiet.store(false, Relaxed);
        self.wake.notify_one();
    }

    fn later(&self, f: impl FnOnce(&mut Todo)) {
        let mut later = self.later.lock();
        f(&mut later.0);
        later.1.get_or_insert_with(|| Instant::now() + LATER);
    }

    fn want_upload(&self, file: u64, size: u64, force: bool) {
        let mut uploads = self.uploads.lock();
        let u = uploads.entry(file).or_insert(Upload {
            size,
            force,
            running: false,
            again: false,
            not_before: Instant::now(),
        });
        u.again = u.running;
        u.size = size;
        u.force |= force;
    }

    // ----- the loop ------------------------------------------------------------

    async fn work(self: Arc<Self>) {
        let mut check = Instant::now();
        let mut looked = Instant::now();
        let mut clean = false;
        while !self.stop.is_cancelled() {
            let wait = Duration::from_millis(500);
            let woken = tokio::time::timeout(wait, self.wake.notified()).await.is_ok();
            let busy = |(first, last): (Instant, Instant)| {
                last.elapsed() < SETTLE && first.elapsed() < AT_LAST
            };
            if self.events.lock().is_some_and(busy) {
                tokio::time::sleep(SETTLE / 4).await;
                self.wake.notify_one();
                continue;
            }
            *self.events.lock() = None;
            {
                let mut later = self.later.lock();
                if later.1.is_some_and(|t| t <= Instant::now()) {
                    later.1 = None;
                    let due = std::mem::take(&mut later.0);
                    drop(later);
                    self.todo.lock().merge(due);
                }
            }
            // Events can get lost, so everything is compared from time to time.
            if check.elapsed() > Duration::from_secs(1800) {
                check = Instant::now();
                self.todo.lock().all = true;
                clean = false;
            }
            if !self.root.is_dir() {
                tracing::warn!("{} is gone, so it is not synced any more", self.root.display());
                self.stop.cancel();
                return;
            }
            if !woken && self.todo.lock().is_empty() && looked.elapsed() < Duration::from_secs(5) {
                self.start_uploads();
                self.passes.fetch_add(1, Relaxed);
                continue;
            }
            looked = Instant::now();
            let turn = self.turn.lock().await;
            if self.stop.is_cancelled() {
                return;
            }
            let todo = std::mem::take(&mut *self.todo.lock());
            tokio::task::block_in_place(|| {
                if let Err(e) = self.pass(todo) {
                    tracing::warn!("cannot compare the folder with the server: {e:#}");
                    self.later(|t| t.all = true);
                }
            });
            let quiet = self.todo.lock().is_empty() && self.later.lock().1.is_none();
            // Before everything was compared, a file may show a version that was not
            // remembered because the program was stopped.
            if quiet && !clean && self.uploads.lock().is_empty() {
                clean = self.db(|d| d.clean_versions()).is_ok();
            }
            drop(turn);
            self.start_uploads();
            self.quiet.store(quiet, Relaxed);
            self.passes.fetch_add(1, Relaxed);
        }
    }

    fn pass(self: &Arc<Self>, todo: Todo) -> Result<()> {
        self.save_used();
        // First the user's changes. Afterwards every difference to the tree is remote.
        let mut folders = todo.folders;
        if todo.all {
            folders.insert(PathBuf::new());
        }
        while let Some(path) = folders.pop_first() {
            if let Err(e) = self.scan(&path, todo.all, &todo.files, &mut folders) {
                if !is_busy(&e) {
                    tracing::warn!("cannot look at {}: {e:#}", path.display());
                }
                self.later(|t| {
                    t.folders.insert(path);
                });
            }
        }
        let mut nodes: Vec<i64> = if todo.all {
            let mut list: Vec<i64> =
                self.engine.store.lock().all_nodes()?.iter().map(|n| n.ino).collect();
            let known: HashSet<i64> = list.iter().copied().collect();
            list.extend(self.db(|d| d.all())?.iter().map(|r| r.ino).filter(|i| !known.contains(i)));
            list
        } else {
            let mut list = todo.nodes;
            for ino in &todo.whole {
                list.extend(self.entries(*ino)?);
            }
            for (parent, name) in &todo.names {
                list.extend(self.child(*parent, name)?.map(|n| n.ino));
                list.extend(self.db(|d| d.at_node(*parent, name))?.map(|r| r.ino));
            }
            list.into_iter().collect()
        };
        nodes.retain(|i| *i != ROOT_INO);
        for ino in nodes {
            if let Err(e) = self.place(ino, 0) {
                if !is_busy(&e) {
                    tracing::warn!("cannot update a file in the folder: {e:#}");
                }
                self.later(|t| {
                    t.nodes.insert(ino);
                });
            }
        }
        for ino in todo.free {
            match self.free(ino) {
                Ok(true) => {}
                // Not uploaded yet, or in use.
                Ok(false) => self.later(|t| {
                    t.free.insert(ino);
                }),
                Err(e) => tracing::warn!("cannot free space: {e:#}"),
            }
        }
        if todo.all {
            // Windows does not count the main folder as synced by itself.
            let root = cfapi::open(&self.root, CHANGE)?;
            if let Err(e) = cfapi::mark_folder(&root) {
                tracing::debug!("cannot mark the main folder as synced: {e}");
            }
        }
        self.make_room()?;
        self.keep()?;
        self.report()
    }

    /// Entries of a folder in the tree and on this computer.
    fn entries(&self, ino: i64) -> Result<Vec<i64>> {
        let mut list: Vec<i64> = {
            let i = self.engine.store.lock();
            match i.node(ino) {
                Ok(n) if n.kind == Kind::Dir => i.children(n.id)?.iter().map(|n| n.ino).collect(),
                _ => Vec::new(),
            }
        };
        list.extend(self.db(|d| d.children(ino))?.iter().map(|r| r.ino));
        Ok(list)
    }

    // ----- paths -------------------------------------------------------------------

    fn dir_path(&self, ino: i64) -> Result<PathBuf> {
        let mut parts = Vec::new();
        let mut at = ino;
        while at != ROOT_INO {
            let row = self.db(|d| d.row(at))?.context("a folder is not placed")?;
            at = row.parent;
            parts.push(row.name);
            if parts.len() > 4096 {
                bail!("folders contain each other");
            }
        }
        let mut path = self.root.clone();
        path.extend(parts.iter().rev());
        Ok(path)
    }

    fn path(&self, row: &Row) -> Result<PathBuf> {
        Ok(self.dir_path(row.parent)?.join(&row.name))
    }

    /// Number of a placed folder with this relative path.
    fn dir_at(&self, inside: &Path) -> Result<Option<i64>> {
        let mut at = ROOT_INO;
        for part in inside {
            let Some(name) = part.to_str() else { return Ok(None) };
            match self.db(|d| d.at(at, name))? {
                Some(r) if r.dir => at = r.ino,
                _ => return Ok(None),
            }
        }
        Ok(Some(at))
    }

    /// Where a file is now, relative to the root. `None` if it was deleted or moved away.
    fn find(&self, file: u64) -> Result<Option<PathBuf>> {
        let Some(path) = cfapi::path_of(&self.root_file, file)? else { return Ok(None) };
        let root = cfapi::final_path(&self.root_file)?;
        Ok(path.strip_prefix(&root).ok().map(Path::to_owned))
    }

    fn identity(&self, ino: i64, version: Version) -> Identity {
        Identity { disk: self.engine.disk, ino, version }
    }

    // ----- changes of the user ---------------------------------------------------------

    /// Compares one folder with its last state.
    fn scan(
        &self,
        inside: &Path,
        deep: bool,
        touched: &HashSet<PathBuf>,
        more: &mut BTreeSet<PathBuf>,
    ) -> Result<()> {
        let Some(parent) = self.dir_at(inside)? else {
            // Unknown itself, so its parent has to be looked at.
            if let Some(up) = inside.parent() {
                more.insert(up.to_owned());
            }
            return Ok(());
        };
        let path = self.root.join(inside);
        let entries = match fs::read_dir(&path) {
            Ok(e) => e,
            Err(e) if e.kind() == ErrorKind::NotFound && parent != ROOT_INO => {
                more.extend(inside.parent().map(Path::to_owned));
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        };
        let mut rows: HashMap<String, Row> =
            self.db(|d| d.children(parent))?.into_iter().map(|r| (fold(&r.name), r)).collect();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                tracing::warn!("{} has a name that is not valid Unicode", entry.path().display());
                continue;
            };
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            let placed = rows.contains_key(&fold(name));
            if is_ignored(name) && !placed || meta.file_type().is_symlink() {
                continue;
            }
            let row = rows.remove(&fold(name));
            let (size, mtime) = look(&meta);
            let at = inside.join(name);
            let same = row.as_ref().is_some_and(|r| {
                r.name == name && r.dir == meta.is_dir() && (r.dir || r.knows(size, mtime))
            });
            if let (Some(row), true) = (&row, same) {
                let mut row = row.clone();
                // Size and time do not show everything, for example another folder with the
                // same name, or a program that sets the time back after a change.
                let kept = row.on_disk > 0 || row.sent.is_some();
                let look_closer = row.dir || touched.contains(&at) || deep && kept;
                if !look_closer || self.is_same(&row, &path.join(name))? {
                    self.pin_changed(&mut row, pin_of(meta.file_attributes()))?;
                    if deep && row.dir {
                        more.insert(at);
                    }
                    continue;
                }
            }
            if let Err(e) = self.changed(parent, name, &at, &meta, row, more) {
                if !is_busy(&e) {
                    tracing::warn!("cannot take over a change of {}: {e:#}", at.display());
                }
                self.later(|t| {
                    t.folders.insert(inside.to_owned());
                });
            }
        }
        for row in rows.into_values() {
            if let Err(e) = self.vanished(row, more) {
                if !is_busy(&e) {
                    tracing::warn!("cannot take over a deletion: {e:#}");
                }
                self.later(|t| {
                    t.folders.insert(inside.to_owned());
                });
            }
        }
        Ok(())
    }

    /// Whether this is still the placed file. Sends its content again if it was changed.
    fn is_same(&self, row: &Row, path: &Path) -> Result<bool> {
        let file = match cfapi::open(path, LOOK) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
            Err(e) => return Err(e.into()),
        };
        if cfapi::file_id(&file)? != row.file_id {
            return Ok(false);
        }
        if row.dir {
            if !cfapi::info(&file)?.is_some_and(|i| i.in_sync) {
                self.todo.lock().nodes.insert(row.ino);
            }
        } else {
            let changed = match row.sent {
                Some(sent) => cfapi::usn(&file)? != sent.usn,
                None => !cfapi::info(&file)?.is_some_and(|i| i.in_sync),
            };
            if changed {
                self.want_upload(row.file_id, file.metadata()?.file_size(), false);
            }
        }
        Ok(true)
    }

    fn pin_changed(&self, row: &mut Row, pin: Pin) -> Result<()> {
        if row.pin != pin {
            row.pin = pin;
            self.db(|d| d.put(row))?;
            if pin == Pin::Unpinned && !row.dir {
                self.todo.lock().free.insert(row.ino);
            }
            self.wake.notify_one();
        }
        Ok(())
    }

    /// Handles an entry that is not what the last state says about its name.
    fn changed(
        &self,
        parent: i64,
        name: &str,
        at: &Path,
        meta: &fs::Metadata,
        row: Option<Row>,
        more: &mut BTreeSet<PathBuf>,
    ) -> Result<()> {
        let full = self.root.join(at);
        let file = cfapi::open(&full, LOOK)?;
        let id = cfapi::file_id(&file)?;
        let here = at.parent().unwrap_or(Path::new("")).to_owned();
        if let Some(moved) = self.db(|d| d.by_file(id))?
            && (moved.parent != parent || moved.name != name)
        {
            self.moved(moved, parent, name, at)?;
            // Its content may be different as well.
            more.insert(here);
            return Ok(());
        }
        if let Some(mut row) = row {
            if row.file_id != id
                && let Some(new) = self.find(row.file_id)?
                && new != at
            {
                // The old file was moved away before another one took its name.
                let up = new.parent().unwrap_or(Path::new("")).to_owned();
                match (self.dir_at(&up)?, new.file_name().and_then(|n| n.to_str())) {
                    (Some(p), Some(n)) if !is_ignored(n) => {
                        self.moved(row, p, n, &new)?;
                        more.insert(here);
                        return Ok(());
                    }
                    // Moved to a folder that is not known yet.
                    (None, _) => {
                        more.insert(up);
                        self.later(|t| {
                            t.folders.insert(here);
                        });
                        return Ok(());
                    }
                    // Kept as a backup the user does not see; the new file replaces it.
                    _ => {}
                }
            }
            if row.dir != meta.is_dir() {
                self.removed(&row)?;
                return self.added(parent, name, at, meta, &file, more);
            }
            row.file_id = id;
            self.db(|d| d.put(&row))?;
            if row.dir {
                self.convert(&full, self.identity(row.ino, NO_VERSION), true)?;
                more.insert(at.to_owned());
            } else {
                self.want_upload(id, meta.file_size(), false);
            }
            return Ok(());
        }
        self.added(parent, name, at, meta, &file, more)
    }

    /// Makes a normal file or folder part of the cloud folder, so Explorer shows its state.
    fn convert(&self, path: &Path, identity: Identity, in_sync: bool) -> Result<()> {
        let file = cfapi::open(path, CHANGE)?;
        if cfapi::info(&file)?.is_none() {
            cfapi::convert(&file, identity, in_sync)?;
        }
        Ok(())
    }

    fn added(
        &self,
        parent: i64,
        name: &str,
        at: &Path,
        meta: &fs::Metadata,
        file: &File,
        more: &mut BTreeSet<PathBuf>,
    ) -> Result<()> {
        let full = self.root.join(at);
        if !meta.is_dir() {
            if let Some(info) = cfapi::info(file)?
                && info.in_sync
                && info.on_disk == 0
            {
                // Placed by us, but the program was stopped before it could remember that.
                // There is nothing in it that only this computer has.
                drop(cfapi::guard(&full, true)?);
                fs::remove_file(&full)?;
                self.later(|t| t.all = true);
                return Ok(());
            }
            // Shown as "waiting"; the tree learns about it together with its content.
            if let Err(e) = self.convert(&full, self.identity(0, NO_VERSION), false) {
                tracing::debug!("cannot mark {} as waiting: {e:#}", full.display());
            }
            self.want_upload(cfapi::file_id(file)?, meta.file_size(), false);
            return Ok(());
        }
        let node_name = from_windows(name);
        if !is_valid(&node_name) {
            return self.problem(&format!("{}: the name is too long, not uploaded", at.display()));
        }
        let existing = self.child(parent, &node_name)?;
        let ino = match existing {
            Some(n) if self.db(|d| d.row(n.ino))?.is_some() => {
                // The folder that had this name before is handled first.
                return Err(io::Error::from_raw_os_error(SHARING_VIOLATION).into());
            }
            Some(n) if n.kind == Kind::Dir => n.ino,
            Some(_) => {
                self.set_aside(at, &node_name)?;
                more.insert(at.parent().unwrap_or(Path::new("")).to_owned());
                return Ok(());
            }
            None => self.engine.create(parent, &node_name, Kind::Dir, 0o755, None)?.ino,
        };
        self.convert(&full, self.identity(ino, NO_VERSION), true)?;
        let row = Row {
            ino,
            parent,
            name: name.to_owned(),
            node_name,
            dir: true,
            file_id: cfapi::file_id(file)?,
            size: 0,
            mtime: 0,
            version: NO_VERSION,
            rev: 0,
            sent: None,
            on_disk: 0,
            pin: pin_of(meta.file_attributes()),
            used: now_secs(),
        };
        self.db(|d| d.put(&row))?;
        more.insert(at.to_owned());
        self.todo.lock().whole.insert(ino);
        Ok(())
    }

    fn child(&self, parent: i64, name: &str) -> Result<Option<Node>> {
        let i = self.engine.store.lock();
        match i.node(parent) {
            Ok(dir) => Ok(i.child(dir.id, name)?),
            Err(FsError::NotFound) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn problem(&self, text: &str) -> Result<()> {
        self.engine.store.lock().problem(text)?;
        Ok(())
    }

    /// Gives a local file another name, because another device used its name first.
    fn set_aside(&self, at: &Path, node_name: &str) -> Result<PathBuf> {
        let (now, mut attempt) = (OffsetDateTime::now_utc(), 0);
        loop {
            let name = conflict_name(node_name, &self.device, now, attempt);
            let new = at.with_file_name(to_windows(&name));
            attempt += 1;
            if self.root.join(&new).symlink_metadata().is_ok() {
                continue;
            }
            fs::rename(self.root.join(at), self.root.join(&new))?;
            self.problem(&format!("{node_name}: created on two devices, kept both as {name}"))?;
            return Ok(new);
        }
    }

    fn moved(&self, mut row: Row, parent: i64, name: &str, at: &Path) -> Result<()> {
        let node = match self.engine.getattr(row.ino) {
            Ok(n) if !n.unlinked => n,
            Ok(_) | Err(FsError::NotFound) => {
                // Deleted by another device. The next look finds a new file.
                self.db(|d| d.delete(row.ino))?;
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        };
        let node_name = if parent == row.parent && name == row.name {
            row.node_name.clone()
        } else if name == row.name {
            // Moved without a new name.
            row.node_name.clone()
        } else {
            from_windows(name)
        };
        if !is_valid(&node_name) {
            return self.problem(&format!("{}: the name is too long, not renamed", at.display()));
        }
        if let Some(other) = self.child(parent, &node_name)?
            && other.ino != row.ino
        {
            let known = self.db(|d| d.row(other.ino))?;
            match known {
                None => {
                    self.set_aside(at, &node_name)?;
                    return Ok(());
                }
                Some(old) => {
                    if self.find(old.file_id)?.is_some_and(|p| p != at) {
                        // It was moved as well and must go first. Two files that swapped
                        // their names need a third name for a moment.
                        let aside = format!(".dyskova-{}", old.ino);
                        let up = self.engine.parent_ino(&other)?;
                        self.engine.rename(up, &other.name, up, &aside, true)?;
                    } else {
                        self.db(|d| d.delete(old.ino))?;
                    }
                }
            }
        }
        let from = self.engine.parent_ino(&node)?;
        self.engine.rename(from, &node.name, parent, &node_name, false)?;
        row.parent = parent;
        row.name = name.to_owned();
        row.node_name = node_name;
        self.db(|d| d.put(&row))?;
        Ok(())
    }

    /// Handles an entry that is not in its folder any more.
    fn vanished(&self, row: Row, more: &mut BTreeSet<PathBuf>) -> Result<()> {
        // It may have been handled while the folder was read.
        let current = self.db(|d| d.row(row.ino))?;
        if current.is_none_or(|c| c.parent != row.parent || c.name != row.name) {
            return Ok(());
        }
        match self.find(row.file_id)? {
            // Still there, whatever the list of the folder said.
            Some(new) if self.path(&row)? == self.root.join(&new) => Ok(()),
            Some(new) => {
                let up = new.parent().unwrap_or(Path::new("")).to_owned();
                match (self.dir_at(&up)?, new.file_name().and_then(|n| n.to_str())) {
                    (Some(p), Some(n)) if !is_ignored(n) => self.moved(row, p, n, &new),
                    (None, _) => {
                        // The folder it was moved to finds it there.
                        more.insert(up);
                        Ok(())
                    }
                    _ => self.removed(&row),
                }
            }
            None => self.removed(&row),
        }
    }

    /// The user deleted a file or a whole folder.
    fn removed(&self, row: &Row) -> Result<()> {
        for child in self.db(|d| d.children(row.ino))? {
            // Something may have been moved out before the folder was deleted.
            if self.find(child.file_id)?.is_none() {
                self.removed(&child)?;
            } else {
                self.later(|t| t.all = true);
            }
        }
        match self.engine.getattr(row.ino) {
            Ok(node) if !node.unlinked => {
                let changed = !row.dir && row.sent.is_none() && node.content_rev != row.rev;
                let parent = self.engine.parent_ino(&node)?;
                if changed {
                    // Another device has a newer version, which the user did not see.
                    self.todo.lock().nodes.insert(row.ino);
                } else {
                    match self.engine.remove(parent, &node.name, row.dir) {
                        Ok(()) | Err(FsError::NotFound) => {}
                        // It has files this computer does not show yet, so it comes back.
                        Err(FsError::NotEmpty) => {
                            self.todo.lock().nodes.insert(row.ino);
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            Ok(_) | Err(FsError::NotFound) => {}
            Err(e) => return Err(e.into()),
        }
        self.db(|d| d.delete(row.ino))?;
        Ok(())
    }

    // ----- sending content -----------------------------------------------------------------

    fn start_uploads(self: &Arc<Self>) {
        if self.engine.uploads.wait().is_some() {
            return;
        }
        // One file finds out whether the storage works again.
        let files = if self.engine.uploads.problem().is_some() { 1 } else { FILES_AT_ONCE };
        let now = Instant::now();
        let mut start = Vec::new();
        {
            let mut uploads = self.uploads.lock();
            let mut free = files.saturating_sub(uploads.values().filter(|u| u.running).count());
            for (id, u) in uploads.iter_mut() {
                if free > 0 && !u.running && u.not_before <= now {
                    u.running = true;
                    free -= 1;
                    start.push((*id, *u));
                }
            }
        }
        for (id, upload) in start {
            let folder = self.clone();
            self.rt.spawn(async move {
                let stop = folder.stop.clone();
                let counted = AtomicU64::new(0);
                let result =
                    stop.run_until_cancelled(folder.upload(id, upload.force, &counted)).await;
                folder.sent.fetch_sub(counted.load(Relaxed), Relaxed);
                let mut uploads = folder.uploads.lock();
                match result {
                    Some(Ok(true)) => {
                        if let Some(u) = uploads.get_mut(&id).filter(|u| u.again) {
                            (u.running, u.again) = (false, false);
                        } else {
                            uploads.remove(&id);
                        }
                    }
                    Some(done) => {
                        if let Err(e) = &done
                            && !is_busy(e)
                        {
                            tracing::debug!("cannot send a file yet: {e:#}");
                        }
                        if let Some(u) = uploads.get_mut(&id) {
                            (u.running, u.again) = (false, false);
                            u.not_before = Instant::now() + LATER;
                        }
                    }
                    None => {}
                }
                drop(uploads);
                let _ = folder.report();
                // The next file does not wait until the folder is quiet.
                folder.start_uploads();
                folder.wake.notify_one();
            });
        }
    }

    /// Sends the content of one file. Returns false when it has to be tried again.
    async fn upload(&self, id: u64, force: bool, counted: &AtomicU64) -> Result<bool> {
        let Some(at) = self.find(id)? else { return Ok(true) };
        let full = self.root.join(&at);
        // While a program writes, the content is not complete.
        let (before, size) = {
            let file = cfapi::guard(&full, false)?;
            (cfapi::usn(&file)?, file.metadata()?.file_size())
        };
        let known: HashSet<ChunkHash> = match self.db(|d| d.by_file(id))? {
            Some(row) if !force => {
                let chunks = self.db(|d| d.version(row.version))?.unwrap_or_default();
                chunks.into_iter().flatten().collect()
            }
            _ => HashSet::new(),
        };
        let mut parts = self.parts.lock().remove(&id).unwrap_or_default();
        if force || parts.usn != before {
            parts = Parts { usn: before, chunks: HashMap::new() };
        }
        let parts = &Mutex::new(parts);
        let source = Arc::new(Mutex::new(File::open(&full)?));
        let known = &known;
        let chunks: ChunkList = stream::iter(0..size.div_ceil(CHUNK))
            .map(|idx| {
                let source = source.clone();
                async move {
                    let _permit = self.sending.acquire().await?;
                    let len = (size - idx * CHUNK).min(CHUNK);
                    let done = parts.lock().chunks.get(&idx).copied();
                    if let Some(hash) = done {
                        counted.fetch_add(len, Relaxed);
                        self.sent.fetch_add(len, Relaxed);
                        return Ok(Some(hash));
                    }
                    let (hash, data) = tokio::task::block_in_place(|| -> Result<_> {
                        use std::os::windows::fs::FileExt;
                        let mut data = vec![0; len as usize];
                        let file = source.lock();
                        let mut done = 0;
                        while done < data.len() {
                            match file.seek_read(&mut data[done..], idx * CHUNK + done as u64)? {
                                0 => bail!("the file became shorter"),
                                n => done += n,
                            }
                        }
                        Ok((ChunkHash::of(&data), data))
                    })?;
                    if !known.contains(&hash) {
                        self.engine.put_chunk(hash, &data).await?;
                        self.engine.counters.uploaded.fetch_add(len, Relaxed);
                    }
                    parts.lock().chunks.insert(idx, hash);
                    counted.fetch_add(len, Relaxed);
                    self.sent.fetch_add(len, Relaxed);
                    self.report()?;
                    anyhow::Ok(Some(hash))
                }
            })
            .buffered(CHUNKS_AT_ONCE)
            .try_collect()
            .await
            .inspect_err(|_| {
                self.parts.lock().insert(id, parts.lock().clone());
            })?;
        drop(source);
        let _turn = self.turn.lock().await;
        tokio::task::block_in_place(|| self.commit(id, before, &chunks))
    }

    /// Hands a file whose chunks are on the server to the queue.
    fn commit(&self, id: u64, usn: i64, chunks: &ChunkList) -> Result<bool> {
        let Some(at) = self.find(id)? else { return Ok(true) };
        let full = self.root.join(&at);
        // The upload before this one may just have been confirmed.
        if let Some(row) = self.db(|d| d.by_file(id))? {
            self.settle(row)?;
        }
        let guard = cfapi::guard(&full, false)?;
        if cfapi::usn(&guard)? != usn {
            return Ok(false);
        }
        let meta = guard.metadata()?;
        let (size, mtime) = look(&meta);
        let version = version_of(size, chunks);
        let sent = Sent { version, size, mtime, usn };
        self.db(|d| d.save_version(version, chunks))?;
        let known = self.db(|d| d.by_file(id))?;
        // A program may have created the file anew.
        if cfapi::info(&guard)?.is_none() {
            cfapi::convert(&guard, self.identity(0, NO_VERSION), false)?;
        }
        let sent = Sent { usn: cfapi::usn(&guard)?, ..sent };
        if let Some(mut row) = known {
            match self.engine.commit(row.ino, row.rev, size, from_filetime(mtime), chunks) {
                Ok(()) => {
                    row.sent = Some(sent);
                    row.on_disk = size;
                    self.db(|d| d.put(&row))?;
                    self.todo.lock().nodes.insert(row.ino);
                    return Ok(true);
                }
                // Deleted by another device: the changed file becomes a new one.
                Err(FsError::NotFound) => self.db(|d| d.delete(row.ino))?,
                Err(e) => return Err(e.into()),
            }
        }
        let up = at.parent().unwrap_or(Path::new(""));
        let Some(parent) = self.dir_at(up)? else {
            self.todo.lock().folders.insert(up.to_owned());
            return Ok(false);
        };
        let name = at.file_name().and_then(|n| n.to_str()).context("the name is not valid")?;
        if is_ignored(name) {
            return Ok(true);
        }
        let node_name = from_windows(name);
        if !is_valid(&node_name) {
            self.problem(&format!("{}: the name is too long, not uploaded", at.display()))?;
            return Ok(true);
        }
        let (ino, rev) = match self.child(parent, &node_name)? {
            Some(n) if self.db(|d| d.row(n.ino))?.is_some() => {
                self.todo.lock().folders.insert(up.to_owned());
                return Ok(false);
            }
            Some(n) if n.kind == Kind::File && self.tree_version(&n)? == Some(version) => {
                (n.ino, n.content_rev)
            }
            Some(_) => {
                drop(guard);
                self.set_aside(&at, &node_name)?;
                return Ok(false);
            }
            None => {
                let ns = from_filetime(mtime);
                (self.engine.create_whole(parent, &node_name, size, ns, chunks)?, 0)
            }
        };
        let row = Row {
            ino,
            parent,
            name: name.to_owned(),
            node_name,
            dir: false,
            file_id: id,
            size,
            mtime,
            version: NO_VERSION,
            rev,
            sent: Some(sent),
            on_disk: size,
            pin: pin_of(meta.file_attributes()),
            used: now_secs(),
        };
        self.db(|d| d.put(&row))?;
        self.todo.lock().nodes.insert(ino);
        Ok(true)
    }

    /// Version of a file in the tree.
    fn tree_version(&self, node: &Node) -> Result<Option<Version>> {
        let chunks = self.engine.store.lock().manifest(node.ino, node.size)?;
        Ok(chunks.map(|c| version_of(node.size, &c)))
    }

    /// Whether the server still has to confirm something about the content of a file.
    fn is_queued(&self, ino: i64) -> Result<bool> {
        use crate::store::OpKind::{Content, Create};
        let ops = self.engine.store.lock().ops_of(ino)?;
        Ok(ops.iter().any(|o| matches!(o.kind, Content | Create)))
    }

    /// Finishes an upload the server confirmed. Returns the current state of the row.
    fn settle(&self, mut row: Row) -> Result<Row> {
        let Some(sent) = row.sent else { return Ok(row) };
        let node = match self.engine.getattr(row.ino) {
            Err(FsError::NotFound) => return Ok(row),
            other => other?,
        };
        if self.is_queued(row.ino)? {
            return Ok(row);
        }
        // Anything else is newer than what was sent and replaces it below.
        if self.tree_version(&node)? == Some(sent.version) {
            row.rev = node.content_rev;
        }
        let path = self.path(&row)?;
        let guard = cfapi::guard(&path, false)?;
        let (size, mtime) = look(&guard.metadata()?);
        if cfapi::usn(&guard)? == sent.usn && (size, mtime) == (sent.size, sent.mtime) {
            cfapi::confirm(&guard, self.identity(row.ino, sent.version))?;
        } else if (size, mtime) == (sent.size, sent.mtime) {
            // Something small changed, for example an attribute; make sure it is only that.
            self.want_upload(row.file_id, size, false);
        }
        (row.version, row.size, row.mtime) = (sent.version, sent.size, sent.mtime);
        row.sent = None;
        self.db(|d| d.put(&row))?;
        Ok(row)
    }

    // ----- changes of other devices ---------------------------------------------------------

    /// Brings one node of the tree to this computer.
    fn place(&self, ino: i64, depth: u32) -> Result<()> {
        if depth > 200 || ino == ROOT_INO {
            return Ok(());
        }
        let node = match self.engine.getattr(ino) {
            Ok(n) if !n.unlinked => Some(n),
            Ok(_) | Err(FsError::NotFound) => None,
            Err(e) => return Err(e.into()),
        };
        let row = self.db(|d| d.row(ino))?;
        match (node, row) {
            (None, None) => Ok(()),
            (None, Some(row)) => {
                // A folder that two devices created is one folder on the server.
                if row.dir
                    && self.dir_path(row.parent).is_ok()
                    && let Some(twin) = self.child(row.parent, &row.node_name)?
                    && twin.kind == Kind::Dir
                    && self.db(|d| d.row(twin.ino))?.is_none()
                {
                    self.db(|d| d.rename_ino(row.ino, twin.ino))?;
                    self.todo.lock().whole.insert(twin.ino);
                    return Ok(());
                }
                self.take_away(&row)
            }
            // Windows allows links only to administrators.
            (Some(node), _) if node.kind == Kind::Symlink => Ok(()),
            (Some(node), row) => {
                let parent = self.engine.parent_ino(&node)?;
                if parent != ROOT_INO && self.db(|d| d.row(parent))?.is_none() {
                    self.place(parent, depth + 1)?;
                    if self.db(|d| d.row(parent))?.is_none() {
                        return Ok(());
                    }
                }
                match row {
                    None => self.bring(&node, parent, depth),
                    Some(row) => self.update(&node, parent, row, depth),
                }
            }
        }
    }

    /// Finds a free name in a folder. `None` while an unknown local file has it.
    fn free_name(&self, parent: i64, node: &Node, depth: u32) -> Result<Option<String>> {
        let shown = to_windows(&node.name);
        let dir = self.dir_path(parent)?;
        for n in 1..1000 {
            let name = match (n, shown.rfind('.')) {
                (1, _) => shown.clone(),
                (_, Some(dot)) if dot > 0 => format!("{} ({n}){}", &shown[..dot], &shown[dot..]),
                _ => format!("{shown} ({n})"),
            };
            let taken = self.db(|d| d.at(parent, &name))?;
            if let Some(other) = taken.filter(|o| o.ino != node.ino) {
                // Perhaps it does not belong there any more.
                let stays = self.engine.getattr(other.ino).is_ok_and(|o| {
                    !o.unlinked
                        && o.name == other.node_name
                        && self.engine.parent_ino(&o).is_ok_and(|p| p == other.parent)
                });
                if stays {
                    continue;
                }
                if depth < 20 {
                    self.place(other.ino, depth + 1)?;
                }
                if self.db(|d| d.at(parent, &name))?.is_some_and(|o| o.ino == other.ino) {
                    // Both want the name of the other one.
                    let mut other = other;
                    let aside = format!(".dyskova-{}", other.ino);
                    fs::rename(dir.join(&other.name), dir.join(&aside))?;
                    other.name = aside;
                    other.node_name.clear();
                    self.db(|d| d.put(&other))?;
                    self.todo.lock().nodes.insert(other.ino);
                }
            }
            match dir.join(&name).symlink_metadata() {
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Some(name)),
                Err(e) => return Err(e.into()),
                Ok(_) => {
                    let inside = dir.strip_prefix(&self.root).unwrap_or(Path::new("")).to_owned();
                    self.later(|t| {
                        t.folders.insert(inside);
                        t.nodes.insert(node.ino);
                    });
                    return Ok(None);
                }
            }
        }
        bail!("too many files have the same name")
    }

    /// Shows a file or folder that is new on this computer.
    fn bring(&self, node: &Node, parent: i64, depth: u32) -> Result<()> {
        let is_dir = node.kind == Kind::Dir;
        let mut version = NO_VERSION;
        if !is_dir {
            let Some(chunks) = self.engine.store.lock().manifest(node.ino, node.size)? else {
                return Ok(());
            };
            version = version_of(node.size, &chunks);
            self.db(|d| d.save_version(version, &chunks))?;
        }
        let Some(name) = self.free_name(parent, node, depth)? else { return Ok(()) };
        let dir = self.dir_path(parent)?;
        let meta = Meta { size: node.size, mtime: to_filetime(node.mtime_ns) };
        cfapi::create(&dir, &name, self.identity(node.ino, version), meta, is_dir)?;
        let file = cfapi::open(&dir.join(&name), CHANGE)?;
        let above = self.db(|d| d.row(parent))?;
        let pin = if above.is_some_and(|r| r.pin == Pin::Pinned) {
            cfapi::set_pin(&file, Pin::Pinned)?;
            Pin::Pinned
        } else {
            Pin::Unspecified
        };
        let (size, mtime) = look(&file.metadata()?);
        let row = Row {
            ino: node.ino,
            parent,
            name,
            node_name: node.name.clone(),
            dir: is_dir,
            file_id: cfapi::file_id(&file)?,
            size,
            mtime,
            version,
            rev: node.content_rev,
            sent: None,
            on_disk: 0,
            pin,
            used: now_secs(),
        };
        self.db(|d| d.put(&row))?;
        if is_dir {
            // Its entries may have been skipped while it was missing.
            for child in self.entries(node.ino)? {
                self.place(child, depth + 1)?;
            }
        }
        Ok(())
    }

    fn update(&self, node: &Node, parent: i64, mut row: Row, depth: u32) -> Result<()> {
        if row.parent != parent || row.node_name != node.name {
            let from = self.path(&row)?;
            if self.find(row.file_id)?.is_none_or(|p| self.root.join(p) != from) {
                // The user moved or deleted it at the same moment; that is handled first.
                let inside = from.parent().and_then(|p| p.strip_prefix(&self.root).ok());
                self.later(|t| {
                    t.folders.extend(inside.map(Path::to_owned));
                    t.nodes.insert(node.ino);
                });
                return Ok(());
            }
            let same_name =
                row.parent == parent && fold(&to_windows(&node.name)) == fold(&row.name);
            let name = if same_name {
                Some(to_windows(&node.name))
            } else {
                self.free_name(parent, node, depth)?
            };
            let Some(name) = name else { return Ok(()) };
            // Moving other files out of the way may have moved this one, too.
            let from = self.path(&row)?;
            fs::rename(&from, self.dir_path(parent)?.join(&name))?;
            row.parent = parent;
            row.name = name;
            row.node_name = node.name.clone();
            self.db(|d| d.put(&row))?;
        }
        if row.dir {
            return self.mark(&row);
        }
        if row.sent.is_some() {
            row = self.settle(row)?;
        }
        if row.sent.is_some() || self.is_queued(row.ino)? {
            return Ok(());
        }
        let Some(chunks) = self.engine.store.lock().manifest(node.ino, node.size)? else {
            return Ok(());
        };
        let version = version_of(node.size, &chunks);
        if version == row.version {
            if row.rev != node.content_rev {
                row.rev = node.content_rev;
                self.db(|d| d.put(&row))?;
            }
            return Ok(());
        }
        if self.uploads.lock().contains_key(&row.file_id) {
            // Changed here as well: the server keeps both versions.
            return Ok(());
        }
        let path = self.path(&row)?;
        let guard = cfapi::guard(&path, false)?;
        if cfapi::file_id(&guard)? != row.file_id
            || look(&guard.metadata()?) != (row.size, row.mtime)
        {
            let inside = path.parent().and_then(|p| p.strip_prefix(&self.root).ok());
            self.later(|t| {
                t.folders.extend(inside.map(Path::to_owned));
                t.nodes.insert(node.ino);
            });
            return Ok(());
        }
        self.db(|d| d.save_version(version, &chunks))?;
        let meta = Meta { size: node.size, mtime: to_filetime(node.mtime_ns) };
        if cfapi::info(&guard)?.is_none() {
            cfapi::convert(&guard, self.identity(row.ino, row.version), true)?;
        }
        cfapi::replace(&guard, self.identity(row.ino, version), meta, false)?;
        (row.size, row.mtime) = look(&guard.metadata()?);
        row.version = version;
        row.rev = node.content_rev;
        row.on_disk = 0;
        self.db(|d| d.put(&row))?;
        Ok(())
    }

    /// Shows a folder as synced once the server knows its name and place.
    fn mark(&self, row: &Row) -> Result<()> {
        let folder = match cfapi::open(&self.path(row)?, CHANGE) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        if cfapi::file_id(&folder)? != row.file_id {
            return Ok(());
        }
        match cfapi::info(&folder)? {
            Some(info) if info.in_sync => {}
            _ if !self.engine.store.lock().ops_of(row.ino)?.is_empty() => {
                self.later(|t| {
                    t.nodes.insert(row.ino);
                });
            }
            Some(_) => cfapi::mark_folder(&folder)?,
            None => cfapi::convert(&folder, self.identity(row.ino, NO_VERSION), true)?,
        }
        Ok(())
    }

    /// Removes a file or folder that another device deleted.
    fn take_away(&self, row: &Row) -> Result<()> {
        for child in self.db(|d| d.children(row.ino))? {
            self.place(child.ino, 1)?;
        }
        let path = self.path(row)?;
        if row.dir {
            match fs::remove_dir(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => {
                    // It has local files that are not sent yet, so it is created again.
                    let inside = path.parent().and_then(|p| p.strip_prefix(&self.root).ok());
                    self.todo.lock().folders.extend(inside.map(Path::to_owned));
                }
                Err(e) => return Err(e.into()),
            }
            self.db(|d| d.delete(row.ino))?;
            return Ok(());
        }
        let guard = match cfapi::guard(&path, false) {
            Ok(g) => Some(g),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        if let Some(guard) = guard {
            let (size, mtime) = look(&guard.metadata()?);
            let ours = cfapi::file_id(&guard)? == row.file_id && row.knows(size, mtime);
            if ours && !self.uploads.lock().contains_key(&row.file_id) {
                fs::remove_file(&path)?;
            } else {
                // A change wins over a deletion: it becomes a new file.
                self.want_upload(cfapi::file_id(&guard)?, size, true);
            }
        }
        self.db(|d| d.delete(row.ino))?;
        Ok(())
    }

    // ----- space -------------------------------------------------------------------------

    /// Removes the content of a file from this computer. Returns false when the server does
    /// not have it yet or a program uses the file.
    fn free(&self, ino: i64) -> Result<bool> {
        let Some(mut row) = self.db(|d| d.row(ino))? else { return Ok(true) };
        if row.dir || row.pin == Pin::Pinned {
            return Ok(true);
        }
        if row.sent.is_some()
            || row.version == NO_VERSION
            || self.uploads.lock().contains_key(&row.file_id)
        {
            return Ok(false);
        }
        let path = self.path(&row)?;
        let guard = match cfapi::guard(&path, true) {
            Ok(g) => g,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
            Err(e) if in_use(&e) => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let ours = cfapi::file_id(&guard)? == row.file_id
            && look(&guard.metadata()?) == (row.size, row.mtime);
        let shown = cfapi::info(&guard)?;
        if !ours || !shown.is_some_and(|i| i.in_sync) {
            let inside = path.parent().and_then(|p| p.strip_prefix(&self.root).ok());
            self.todo.lock().folders.extend(inside.map(Path::to_owned));
            return Ok(false);
        }
        if shown.is_some_and(|i| i.on_disk > 0) {
            // The version that Windows would ask for must be the one the file has.
            if shown.and_then(|i| i.identity).map(|i| i.version) != Some(row.version) {
                bail!("{} shows an unknown version", path.display());
            }
            cfapi::dehydrate(&guard)?;
        }
        if row.pin == Pin::Unpinned {
            // Otherwise a file that is opened again would have to go at once.
            cfapi::set_pin(&guard, Pin::Unspecified)?;
            row.pin = Pin::Unspecified;
        }
        row.on_disk = 0;
        self.db(|d| d.put(&row))?;
        Ok(true)
    }

    /// Frees the longest unused files until the limit is kept.
    fn make_room(&self) -> Result<()> {
        let limit = self.limit.load(Relaxed);
        let (mut used, _) = self.db(|d| d.space())?;
        if used <= limit {
            return Ok(());
        }
        for row in self.db(|d| d.removable())? {
            if used <= limit {
                break;
            }
            match self.free(row.ino) {
                Ok(true) => {
                    used = used.saturating_sub(row.on_disk);
                    self.engine.store.lock().evictions += 1;
                }
                Ok(false) => {}
                Err(e) => tracing::warn!("cannot free space: {e:#}"),
            }
        }
        Ok(())
    }

    /// Downloads files that should always be here.
    fn keep(self: &Arc<Self>) -> Result<()> {
        if self.engine.remote.offline_reason().is_some() || self.engine.reads.wait().is_some() {
            return Ok(());
        }
        for row in self.db(|d| d.wanted())? {
            {
                let mut keeping = self.keeping.lock();
                if keeping.len() >= 2 || !keeping.insert(row.ino) {
                    continue;
                }
            }
            let (folder, path) = (self.clone(), self.path(&row)?);
            self.rt.spawn_blocking(move || {
                if let Err(e) = cfapi::open(&path, LOOK).and_then(|f| cfapi::hydrate(&f)) {
                    tracing::debug!("cannot download {} yet: {e}", path.display());
                    std::thread::sleep(LATER);
                }
                folder.keeping.lock().remove(&row.ino);
                folder.wake.notify_one();
            });
        }
        Ok(())
    }

    fn save_used(&self) {
        let used = std::mem::take(&mut *self.used.lock());
        let db = self.db.lock();
        for (ino, now) in used {
            let _ = db.touch(ino, now);
        }
    }

    /// Updates the numbers shown by `dyskova status` and the server.
    fn report(&self) -> Result<()> {
        let (used, pinned) = self.db(|d| d.space())?;
        let (bytes, files) = {
            let uploads = self.uploads.lock();
            (uploads.values().map(|u| u.size).sum::<u64>(), uploads.len() as u64)
        };
        *self.engine.outside.lock() = Some(Outside {
            used,
            limit: self.limit.load(Relaxed),
            pinned,
            pending_bytes: bytes.saturating_sub(self.sent.load(Relaxed)),
            pending_files: files,
            receiving: self.receiving.load(Relaxed),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_survive_the_way_through_windows() {
        for name in ["a:b?.txt", "dot.", "space ", "zażółć", "back\\slash", "a.b"] {
            let shown = to_windows(name);
            assert!(!shown.chars().any(is_forbidden) && !shown.ends_with(['.', ' ']), "{shown}");
            assert_eq!(from_windows(&shown), name);
        }
        assert_eq!(to_windows("con.txt"), "_con.txt");
        assert_eq!(to_windows("LPT1"), "_LPT1");
        assert_eq!(to_windows("common"), "common");
        assert!(is_ignored("~$letter.docx") && is_ignored("Desktop.ini"));
        assert!(!is_ignored("~WRD0001.tmp"));
        assert_eq!(
            from_filetime(to_filetime(1_700_000_000_123_456_700)),
            1_700_000_000_123_456_700
        );
    }
}
