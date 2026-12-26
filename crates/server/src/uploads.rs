//! Upload links: files from computers that have no Dyskova client.
//!
//! Whoever has the link can add files to one folder of a disk until it expires, but can
//! neither see nor change anything there. Data is cut into the same chunks that devices send.

use crate::app::App;
use crate::{chunks, meta};
use anyhow::{Context, Result, anyhow};
use axum::body::{Body, BodyDataStream};
use bytes::{Buf, Bytes};
use dyskova_common::ids::{ChunkHash, Id};
use dyskova_common::proto::ChunkList;
use dyskova_common::{CHUNK_SIZE, chunk_count, names, now_ns, now_secs, random_bytes};
use futures::StreamExt;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::OwnedMutexGuard;

pub const MAX_VALID_SECS: i64 = 30 * 86_400;
/// How long the panel still lists links that are over.
const HISTORY_SECS: i64 = 30 * 86_400;
/// Files a link may have started without finishing them.
const MAX_UNFINISHED: i64 = 1000;
const UNFINISHED_SECS: i64 = 2 * 86_400;
/// A sender who is silent for longer is gone.
const SILENCE: Duration = Duration::from_secs(60);
/// Used in the names of files whose name was taken.
const LABEL: &str = "upload";
/// Names in the answer about things that were left out.
const MAX_LISTED: usize = 20;

/// Reasons that the sender should know.
#[derive(Debug, thiserror::Error)]
pub enum Problem {
    #[error("this link was used, has expired or was deleted")]
    Gone,
    #[error("there is not enough room on the virtual disk")]
    Full,
    #[error("the storage of the server is not available, try again later")]
    Unavailable,
    #[error("{0}")]
    Bad(String),
}

#[derive(Clone, Debug)]
pub struct Link {
    pub id: Id,
    pub name: String,
    pub disk: Id,
    pub folder: String,
    pub once: bool,
    pub expires_at: i64,
}

fn digest(secret: &str) -> [u8; 32] {
    *blake3::hash(secret.as_bytes()).as_bytes()
}

/// Splits a path into valid names. Returns nothing if it leads out of the folder.
pub fn parts(path: &str) -> Option<Vec<&str>> {
    let parts: Vec<_> = path.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    parts.iter().all(|p| names::is_valid(p)).then_some(parts)
}

/// Creates a link and returns its secret part, which is not stored.
pub fn create(
    c: &Connection,
    user: Id,
    disk: Id,
    name: &str,
    folder: &str,
    valid_secs: i64,
    once: bool,
) -> Result<String> {
    anyhow::ensure!(name.len() <= 100, "the note is too long");
    anyhow::ensure!((60..=MAX_VALID_SECS).contains(&valid_secs), "the time is out of range");
    let folder = parts(folder).context("the folder is not valid")?.join("/");
    anyhow::ensure!(folder.len() <= 4096, "the folder is not valid");
    let secret = data_encoding::BASE32_NOPAD.encode(&random_bytes::<20>()).to_lowercase();
    c.execute(
        "INSERT INTO upload_links (id, secret_hash, name, disk, user_id, folder, once, created_at,
             expires_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            Id::random().0,
            digest(&secret),
            name.trim(),
            disk.0,
            user.0,
            folder,
            once,
            now_secs(),
            now_secs() + valid_secs
        ],
    )?;
    Ok(secret)
}

/// A link that works. The person who made it must still have access to the disk.
const OPEN: &str = "SELECT l.id, l.name, l.disk, l.folder, l.once, l.expires_at
     FROM upload_links l JOIN disks d ON d.id = l.disk JOIN users u ON u.id = l.user_id
     WHERE l.closed_at IS NULL AND l.expires_at > ?2 AND u.disabled = 0
         AND (u.role = 'admin' OR d.owner = u.id
              OR EXISTS (SELECT 1 FROM disk_access WHERE disk = d.id AND user_id = u.id))";

fn find(c: &Connection, condition: &str, key: &[u8]) -> Result<Link> {
    let link = c
        .prepare_cached(&format!("{OPEN} AND {condition}"))?
        .query_row(params![key, now_secs()], |r| {
            Ok(Link {
                id: Id(r.get(0)?),
                name: r.get(1)?,
                disk: Id(r.get(2)?),
                folder: r.get(3)?,
                once: r.get(4)?,
                expires_at: r.get(5)?,
            })
        })
        .optional()?;
    Ok(link.ok_or(Problem::Gone)?)
}

pub fn open(c: &Connection, secret: &str) -> Result<Link> {
    find(c, "l.secret_hash = ?1", &digest(secret))
}

/// Fails if the link was closed in the meantime.
fn still_open(c: &Connection, link: Id) -> Result<()> {
    find(c, "l.id = ?1", &link.0).map(drop)
}

pub fn close(c: &Connection, link: Id) -> Result<()> {
    c.execute(
        "UPDATE upload_links SET closed_at = ?2 WHERE id = ?1 AND closed_at IS NULL",
        params![link.0, now_secs()],
    )?;
    c.execute("DELETE FROM upload_files WHERE link = ?1", [link.0])?;
    Ok(())
}

/// Forgets data of transfers that will not continue, and very old links.
pub fn clean(c: &Connection) -> Result<()> {
    let now = now_secs();
    c.execute(
        "DELETE FROM upload_files WHERE changed_at < ?1 OR link IN
             (SELECT id FROM upload_links WHERE closed_at IS NOT NULL OR expires_at <= ?2)",
        params![now - UNFINISHED_SECS, now],
    )?;
    c.execute("DELETE FROM upload_links WHERE expires_at < ?1", [now - HISTORY_SECS])?;
    Ok(())
}

/// Bytes that still fit, counting what other transfers have already stored.
fn room(c: &Connection, disk: Id) -> Result<u64> {
    let (limit, pending): (i64, i64) = c.query_row(
        "SELECT virtual_size, (SELECT COALESCE(SUM(size), 0) FROM upload_chunks WHERE disk = ?1)
         FROM disks WHERE id = ?1",
        [disk.0],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok((limit as u64).saturating_sub(meta::used_bytes(c, disk)?).saturating_sub(pending as u64))
}

/// A chunk that is in the storage. It cannot be deleted before `_lock` is dropped.
struct Kept {
    hash: ChunkHash,
    size: usize,
    _lock: OwnedMutexGuard<()>,
}

async fn keep(app: &App, disk: Id, data: Bytes) -> Result<Kept> {
    let (hash, size) = (ChunkHash::of(&data), data.len());
    let lock = app.lock_chunk(disk, hash).await;
    if app.db.run(move |c| meta::chunk_size(c, disk, hash)).await?.is_none() {
        let key = chunks::object_key(disk, hash);
        if let Err(e) = app.store_for_disk(disk)?.put(&key, data).await {
            tracing::warn!("cannot store a chunk of an upload: {e:#}");
            return Err(Problem::Unavailable.into());
        }
    }
    Ok(Kept { hash, size, _lock: lock })
}

/// Records a chunk of a file that is not complete yet.
fn record(c: &Connection, link: &Link, file: Id, index: u64, kept: &Kept) -> Result<()> {
    meta::record_chunk(c, link.disk, kept.hash, kept.size, None)?;
    c.prepare_cached(
        "INSERT INTO upload_chunks (file, idx, disk, hash, size) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (file, idx) DO UPDATE SET hash = excluded.hash, size = excluded.size",
    )?
    .execute(params![file.0, index as i64, link.disk.0, kept.hash.0, kept.size as i64])?;
    c.prepare_cached("UPDATE upload_files SET changed_at = ?2 WHERE id = ?1")?
        .execute(params![file.0, now_secs()])?;
    Ok(())
}

fn begin(
    c: &Connection,
    link: Id,
    file: Id,
    path: &str,
    size: Option<u64>,
    mtime: i64,
) -> Result<()> {
    let open: i64 =
        c.query_row("SELECT COUNT(*) FROM upload_files WHERE link = ?1", [link.0], |r| r.get(0))?;
    if open >= MAX_UNFINISHED {
        return Err(Problem::Bad("too many files were started and not finished".into()).into());
    }
    c.execute(
        "INSERT INTO upload_files (id, link, path, size, mtime, changed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![file.0, link.0, path, size.map(|s| s as i64), mtime, now_secs()],
    )?;
    Ok(())
}

struct Attributes {
    mode: u32,
    mtime_ns: i64,
}

/// Puts a complete file where the link points to and returns its name.
fn place(
    c: &Connection,
    link: &Link,
    path: &[&str],
    size: u64,
    list: &ChunkList,
    with: &Attributes,
) -> Result<(Id, String)> {
    still_open(c, link.id)?;
    let (name, folders) = path.split_last().context("the file has no name")?;
    let base = parts(&link.folder).context("the folder is not valid")?;
    let mut parent = Id::ROOT;
    for folder in base.iter().chain(folders) {
        parent = meta::folder(c, link.disk, parent, folder, 0o755, LABEL)?;
    }
    let node =
        meta::add_file(c, link.disk, parent, name, size, list, with.mode, with.mtime_ns, LABEL)?
            .ok_or(Problem::Full)?;
    c.execute(
        "UPDATE upload_links SET files = files + 1, bytes = bytes + ?2, used_at = ?3 WHERE id = ?1",
        params![link.id.0, size as i64, now_secs()],
    )?;
    Ok((node.id, node.name))
}

async fn announce(app: &App, disk: Id) -> Result<()> {
    let seq = app.db.run(move |c| meta::disk_seq(c, disk)).await?;
    app.announce(disk, seq);
    Ok(())
}

/// What a finished request brought.
#[derive(Debug, Default)]
pub struct Received {
    pub name: String,
    pub files: u64,
    pub bytes: u64,
    /// Things that a disk does not take over, such as symbolic links.
    pub skipped: Vec<String>,
    pub skipped_more: usize,
}

impl Received {
    fn skip(&mut self, what: &[u8]) {
        if self.skipped.len() < MAX_LISTED {
            self.skipped.push(String::from_utf8_lossy(what).into_owned());
        } else {
            self.skipped_more += 1;
        }
    }
}

/// A file that arrives in one piece, of unknown length.
struct Incoming {
    app: Arc<App>,
    link: Link,
    file: Id,
    path: String,
    /// The first chunks are recorded, so that they are not deleted as unused.
    recorded: bool,
    list: ChunkList,
    buffer: Vec<u8>,
    size: u64,
    room: u64,
}

impl Incoming {
    fn new(app: &Arc<App>, link: &Link, path: String, room: u64) -> Self {
        Self {
            app: app.clone(),
            link: link.clone(),
            file: Id::random(),
            path,
            recorded: false,
            list: Vec::new(),
            buffer: Vec::new(),
            size: 0,
            room,
        }
    }

    async fn write(&mut self, mut data: &[u8]) -> Result<()> {
        if self.size + data.len() as u64 > self.room {
            return Err(Problem::Full.into());
        }
        self.size += data.len() as u64;
        while !data.is_empty() {
            // The last chunk stays in the buffer until the end of the file is known.
            if self.buffer.len() == CHUNK_SIZE {
                self.store_buffer().await?;
            }
            let (now, later) = data.split_at(data.len().min(CHUNK_SIZE - self.buffer.len()));
            self.buffer.extend_from_slice(now);
            data = later;
        }
        Ok(())
    }

    async fn store_buffer(&mut self) -> Result<()> {
        let kept = keep(&self.app, self.link.disk, std::mem::take(&mut self.buffer).into()).await?;
        let index = self.list.len() as u64;
        self.list.push(Some(kept.hash));
        let (link, file) = (self.link.clone(), self.file);
        let path = (!self.recorded).then(|| self.path.clone());
        self.recorded = true;
        self.app
            .db
            .run(move |c| {
                still_open(c, link.id)?;
                if let Some(path) = path {
                    begin(c, link.id, file, &path, None, 0)?;
                }
                record(c, &link, file, index, &kept)
            })
            .await
    }

    /// Completes the file. With `last` the link is closed in the same step, if it is only for one
    /// transfer.
    async fn finish(mut self, with: Attributes, last: bool) -> Result<(Id, String, u64)> {
        let (link, file, size) = (self.link.clone(), self.file, self.size);
        let mut kept = None;
        if !self.buffer.is_empty() {
            let data = std::mem::take(&mut self.buffer).into();
            let chunk = keep(&self.app, link.disk, data).await?;
            self.list.push(Some(chunk.hash));
            kept = Some(chunk);
        }
        let (list, path) = (std::mem::take(&mut self.list), self.path.clone());
        let disk = link.disk;
        let (id, name) = self
            .app
            .db
            .run(move |c| {
                if let Some(kept) = &kept {
                    meta::record_chunk(c, link.disk, kept.hash, kept.size, None)?;
                }
                let path = parts(&path).context("the path is not valid")?;
                let made = place(c, &link, &path, size, &list, &with)?;
                c.execute("DELETE FROM upload_files WHERE id = ?1", [file.0])?;
                if last && link.once {
                    close(c, link.id)?;
                }
                Ok(made)
            })
            .await?;
        announce(&self.app, disk).await?;
        Ok((id, name, size))
    }

    /// Frees the space of a file that did not arrive completely.
    async fn give_up(&self) {
        let file = self.file;
        let forget = move |c: &Connection| {
            Ok(c.execute("DELETE FROM upload_files WHERE id = ?1", [file.0])?)
        };
        if self.recorded
            && let Err(e) = self.app.db.run(forget).await
        {
            tracing::warn!("cannot forget an incomplete upload: {e:#}");
        }
    }
}

fn file_path(path: &str) -> Result<String> {
    match parts(path) {
        Some(p) if !p.is_empty() && path.len() <= 4096 && !path.ends_with('/') => Ok(p.join("/")),
        _ => Err(Problem::Bad("the name of the file is not valid".into()).into()),
    }
}

/// Data on its way to the server, slowed down to the limit in the settings.
pub struct Source {
    app: Arc<App>,
    body: BodyDataStream,
}

impl Source {
    pub fn new(app: &Arc<App>, body: Body) -> Self {
        Self { app: app.clone(), body: body.into_data_stream() }
    }

    async fn next(&mut self) -> Result<Option<Bytes>> {
        let next = tokio::time::timeout(SILENCE, self.body.next()).await;
        let broken = || Problem::Bad("the transfer was interrupted".into());
        let Some(data) = next.map_err(|_| broken())?.transpose().map_err(|_| broken())? else {
            return Ok(None);
        };
        self.app.upload.acquire(data.len()).await;
        self.app.received.fetch_add(data.len() as u64, Relaxed);
        Ok(Some(data))
    }
}

/// The same data for a blocking thread.
struct Blocking {
    source: Source,
    current: Bytes,
    wait: Handle,
}

impl Read for Blocking {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.current.is_empty() {
            match self.wait.block_on(self.source.next()).map_err(io::Error::other)? {
                Some(data) => self.current = data,
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.current.len());
        self.current.copy_to_slice(&mut buf[..n]);
        Ok(n)
    }
}

/// Stores a file under a path inside the folder of the link.
pub async fn receive_file(
    app: &Arc<App>,
    link: &Link,
    path: &str,
    announced: Option<u64>,
    source: &mut Source,
) -> Result<Received> {
    let path = file_path(path)?;
    let disk = link.disk;
    let room = app.db.run(move |c| room(c, disk)).await?;
    if announced.is_some_and(|size| size > room) {
        return Err(Problem::Full.into());
    }
    let mut file = Incoming::new(app, link, path, room);
    let result = async {
        while let Some(data) = source.next().await? {
            file.write(&data).await?;
        }
        anyhow::Ok(())
    };
    if let Err(e) = result.await {
        file.give_up().await;
        return Err(e);
    }
    let with = Attributes { mode: 0o644, mtime_ns: now_ns() };
    let (_, name, bytes) = file.finish(with, true).await?;
    Ok(Received { name, files: 1, bytes, ..Default::default() })
}

/// Counts the zeros at the end, because an archive without them was cut off.
struct Tail<R> {
    inner: R,
    zeros: u64,
}

impl<R: Read> Read for Tail<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        let zeros = buf[..n].iter().rev().take_while(|b| **b == 0).count();
        self.zeros = if zeros == n { self.zeros + n as u64 } else { zeros as u64 };
        Ok(n)
    }
}

/// A file with holes, as the tar of macOS and Windows and newer formats of GNU tar write it: the
/// data begins with a list of the parts that follow, and the rest of the file is zeros.
struct Sparse {
    name: Option<Vec<u8>>,
    size: u64,
    /// There are older variants, which are rare.
    supported: bool,
}

impl Sparse {
    fn of<R: Read>(entry: &mut tar::Entry<'_, R>) -> Result<Option<Self>> {
        let Some(extensions) = entry.pax_extensions()? else { return Ok(None) };
        let (mut found, mut major) = (false, false);
        let mut sparse = Self { name: None, size: 0, supported: false };
        let mut size = None;
        for extension in extensions {
            let extension = extension?;
            let Some(key) = extension.key_bytes().strip_prefix(b"GNU.sparse.") else { continue };
            let value = extension.value_bytes();
            found = true;
            match key {
                b"major" => major = value == b"1",
                b"name" => sparse.name = Some(value.to_vec()),
                b"realsize" => size = std::str::from_utf8(value).ok().and_then(|v| v.parse().ok()),
                _ => {}
            }
        }
        sparse.supported = major && size.is_some();
        sparse.size = size.unwrap_or(0);
        Ok(found.then_some(sparse))
    }

    fn expand<R: Read>(self, mut data: R) -> Result<Expanded<R>> {
        let wrong = || Problem::Bad("the archive has a damaged file with holes".into());
        let (mut text, mut numbers) = (Vec::new(), Vec::new());
        let mut wanted = 1;
        while numbers.len() < wanted {
            let mut block = [0; 512];
            data.read_exact(&mut block).map_err(|_| wrong())?;
            // The rest of the last block is filled up.
            for byte in block {
                if numbers.len() == wanted {
                    break;
                }
                if byte != b'\n' {
                    text.push(byte);
                    continue;
                }
                let number = std::str::from_utf8(&text).ok().and_then(|t| t.parse::<u64>().ok());
                numbers.push(number.ok_or_else(wrong)?);
                text.clear();
                if numbers.len() == 1 {
                    if numbers[0] > 1 << 22 {
                        return Err(wrong().into());
                    }
                    wanted = 1 + 2 * usize::try_from(numbers[0])?;
                }
            }
            if text.len() > 20 {
                return Err(wrong().into());
            }
        }
        let parts: Vec<_> = numbers[1..].as_chunks::<2>().0.iter().map(|p| (p[0], p[1])).collect();
        let mut end = 0;
        for (start, size) in &parts {
            if *start < end || start.checked_add(*size).is_none_or(|e| e > self.size) {
                return Err(wrong().into());
            }
            end = start + size;
        }
        Ok(Expanded { data, parts: parts.into(), at: 0, size: self.size })
    }
}

/// The content of a file with its holes filled in.
struct Expanded<R> {
    data: R,
    parts: VecDeque<(u64, u64)>,
    at: u64,
    size: u64,
}

impl<R: Read> Read for Expanded<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.parts.front().is_some_and(|(start, size)| start + size <= self.at) {
            self.parts.pop_front();
        }
        let next = self.parts.front().copied().unwrap_or((self.size, 0));
        let n = if self.at < next.0 {
            let n = buf.len().min(usize::try_from(next.0 - self.at).unwrap_or(usize::MAX));
            buf[..n].fill(0);
            n
        } else {
            let left = next.0 + next.1 - self.at;
            let n = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
            self.data.read(&mut buf[..n])?
        };
        self.at += n as u64;
        Ok(n)
    }
}

/// Unpacks a tar archive into the folder of the link.
///
/// Every file appears when it is complete. If the archive breaks off, sending it again skips
/// the files that are already there.
pub async fn receive_archive(app: &Arc<App>, link: &Link, source: Source) -> Result<Received> {
    let (app, link, wait) = (app.clone(), link.clone(), Handle::current());
    let input = Blocking { source, current: Bytes::new(), wait: wait.clone() };
    tokio::task::spawn_blocking(move || unpack(&app, &link, input, &wait)).await?
}

fn unpack(app: &Arc<App>, link: &Link, input: Blocking, wait: &Handle) -> Result<Received> {
    let mut room = app.db.read(|c| room(c, link.disk))?;
    let mut done = Received::default();
    let mut known: HashMap<String, Id> = HashMap::new();
    let mut archive = tar::Archive::new(Tail { inner: input, zeros: 0 });
    let mut started = false;
    for entry in archive.entries()? {
        let mut entry = entry.map_err(|e| if started { e.into() } else { not_an_archive(&e) })?;
        started = true;
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            continue;
        }
        let mut raw = entry.path_bytes().into_owned();
        let sparse = Sparse::of(&mut entry)?;
        if let Some(Sparse { name: Some(name), .. }) = &sparse {
            raw.clone_from(name);
        }
        let path = std::str::from_utf8(&raw).ok().and_then(parts).map(|p| p.join("/"));
        let Some(path) = path else {
            done.skip(&raw);
            continue;
        };
        let mode = entry.header().mode().unwrap_or(0o644) & 0o777;
        if kind.is_dir() {
            let made = app.db.tx(|c| {
                still_open(c, link.id)?;
                let base = parts(&link.folder).context("the folder is not valid")?;
                let own = parts(&path).context("the path is not valid")?;
                let mut parent = Id::ROOT;
                for (i, name) in base.iter().chain(&own).enumerate() {
                    let last = i + 1 == base.len() + own.len() && !own.is_empty();
                    // The owner of the disk must be able to use the folder.
                    let mode = if last { mode | 0o700 } else { 0o755 };
                    parent = meta::folder(c, link.disk, parent, name, mode, LABEL)?;
                }
                Ok(())
            });
            made?;
            continue;
        }
        let mtime_ns = entry.header().mtime().map_or_else(
            |_| now_ns(),
            |secs| i64::try_from(secs).unwrap_or(0).saturating_mul(1_000_000_000),
        );
        if kind.is_hard_link() {
            // Its content is that of a file earlier in the archive.
            let target = entry.link_name_bytes().map(|n| n.into_owned());
            let target = target
                .and_then(|n| String::from_utf8(n).ok())
                .and_then(|n| parts(&n).and_then(|p| known.get(&p.join("/")).copied()));
            let Some(target) = target else {
                done.skip(&raw);
                continue;
            };
            let (id, size) = app.db.tx(|c| {
                let node = meta::node_full(c, link.disk, target)?.context("the file vanished")?;
                let own = parts(&path).context("the path is not valid")?;
                let list = node.chunks.unwrap_or_default();
                let with = Attributes { mode, mtime_ns };
                let (id, _) = place(c, link, &own, node.size, &list, &with)?;
                Ok((id, node.size))
            })?;
            known.insert(path, id);
            done.files += 1;
            done.bytes += size;
            room = room.saturating_sub(size);
            continue;
        }
        if !(kind.is_file() || kind.is_contiguous() || kind.is_gnu_sparse()) || path.is_empty() {
            done.skip(&raw);
            continue;
        }
        let size = sparse.as_ref().map_or(entry.size(), |s| s.size);
        let mut content: Box<dyn Read> = match sparse {
            Some(Sparse { supported: false, .. }) => {
                done.skip(&raw);
                continue;
            }
            Some(sparse) => Box::new(sparse.expand(entry)?),
            None => Box::new(entry),
        };
        let mut file = Incoming::new(app, link, path.clone(), room);
        let mut buffer = vec![0; 256 * 1024];
        let result = loop {
            match content.read(&mut buffer) {
                // The reader does not mind if the data ends before the file does.
                Ok(0) if file.size != size => break Err(cut_off(done.files)),
                Ok(0) => break Ok(()),
                Ok(n) => {
                    if let Err(e) = wait.block_on(file.write(&buffer[..n])) {
                        break Err(e);
                    }
                }
                Err(e) => break Err(e.into()),
            }
        };
        if let Err(e) = result {
            wait.block_on(file.give_up());
            return Err(e);
        }
        let (id, _, size) = wait.block_on(file.finish(Attributes { mode, mtime_ns }, false))?;
        known.insert(path, id);
        done.files += 1;
        done.bytes += size;
        room = room.saturating_sub(size);
    }
    let mut rest = archive.into_inner();
    io::copy(&mut rest, &mut io::sink())?;
    if rest.zeros < 1024 {
        if !started {
            return Err(not_an_archive(&"it is empty"));
        }
        return Err(cut_off(done.files));
    }
    app.db.tx(|c| if link.once { close(c, link.id) } else { Ok(()) })?;
    wait.block_on(announce(app, link.disk))?;
    Ok(done)
}

fn cut_off(files: u64) -> anyhow::Error {
    let text = format!(
        "the archive ends too early; complete files that arrived: {files}. Send it again to add the rest"
    );
    Problem::Bad(text).into()
}

fn not_an_archive(why: &dyn std::fmt::Display) -> anyhow::Error {
    tracing::debug!("an upload is not an archive: {why}");
    let text = "this is not an uncompressed tar archive; to send a file, end the address with / \
                or with the name of the file";
    Problem::Bad(text.into()).into()
}

// ----- files in several requests, from the page in the browser ---------------

/// A file that the page started, and the chunk with which it continues.
#[derive(Debug)]
pub struct Started {
    pub file: Id,
    pub next: u64,
}

pub fn start(c: &Connection, link: &Link, path: &str, size: u64, mtime: i64) -> Result<Started> {
    let path = file_path(path)?;
    let known = c
        .query_row(
            "SELECT id FROM upload_files WHERE link = ?1 AND path = ?2 AND size = ?3 AND mtime = ?4",
            params![link.id.0, path, i64::try_from(size)?, mtime],
            |r| Ok(Id(r.get(0)?)),
        )
        .optional()?;
    if let Some(file) = known {
        // Pieces arrive in order, so there are no gaps.
        let next: i64 =
            c.query_row("SELECT COUNT(*) FROM upload_chunks WHERE file = ?1", [file.0], |r| {
                r.get(0)
            })?;
        return Ok(Started { file, next: next as u64 });
    }
    if size > room(c, link.disk)? {
        return Err(Problem::Full.into());
    }
    let file = Id::random();
    begin(c, link.id, file, &path, Some(size), mtime)?;
    Ok(Started { file, next: 0 })
}

struct Part {
    path: String,
    size: u64,
    mtime_ns: i64,
}

fn part(c: &Connection, link: Id, file: Id) -> Result<Part> {
    let found = c
        .query_row(
            "SELECT path, size, mtime FROM upload_files
             WHERE id = ?1 AND link = ?2 AND size IS NOT NULL",
            params![file.0, link.0],
            |r| Ok(Part { path: r.get(0)?, size: r.get::<_, i64>(1)? as u64, mtime_ns: r.get(2)? }),
        )
        .optional()?;
    Ok(found.ok_or_else(|| Problem::Bad("this file was not started".into()))?)
}

/// Stores the chunks of a file from number `index` on. Sending them again does no harm.
pub async fn receive_part(
    app: &Arc<App>,
    link: &Link,
    file: Id,
    mut index: u64,
    source: &mut Source,
) -> Result<()> {
    let wrong = || anyhow!(Problem::Bad("this piece does not belong to the file".into()));
    let id = link.id;
    let size = app.db.run(move |c| part(c, id, file)).await?.size;
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        let piece = source.next().await?;
        let end = piece.is_none();
        let mut data = piece.as_deref().unwrap_or_default();
        loop {
            let (now, later) = data.split_at(data.len().min(CHUNK_SIZE - buffer.len()));
            buffer.extend_from_slice(now);
            data = later;
            if buffer.len() < CHUNK_SIZE && !(end && !buffer.is_empty()) {
                break;
            }
            let expected = size.saturating_sub(index.saturating_mul(CHUNK_SIZE as u64));
            if buffer.len() as u64 != expected.min(CHUNK_SIZE as u64) {
                return Err(wrong());
            }
            let kept = keep(app, link.disk, std::mem::take(&mut buffer).into()).await?;
            let link = link.clone();
            app.db
                .run(move |c| {
                    still_open(c, link.id)?;
                    let have: i64 = c.query_row(
                        "SELECT COUNT(*) FROM upload_chunks WHERE file = ?1",
                        [file.0],
                        |r| r.get(0),
                    )?;
                    if index > have as u64 {
                        return Err(
                            Problem::Bad("a piece before this one is missing".into()).into()
                        );
                    }
                    record(c, &link, file, index, &kept)
                })
                .await?;
            index += 1;
        }
        if end {
            return Ok(());
        }
    }
}

/// Completes a file of which all pieces arrived.
pub async fn finish(app: &Arc<App>, link: &Link, file: Id) -> Result<Received> {
    let (own, disk) = (link.clone(), link.disk);
    let (name, bytes) = app
        .db
        .run(move |c| {
            let part = part(c, own.id, file)?;
            let list = c
                .prepare_cached("SELECT hash FROM upload_chunks WHERE file = ?1 ORDER BY idx")?
                .query_map([file.0], |r| Ok(Some(ChunkHash(r.get(0)?))))?
                .collect::<rusqlite::Result<ChunkList>>()?;
            if list.len() as u64 != chunk_count(part.size) {
                return Err(Problem::Bad("a part of the file is missing".into()).into());
            }
            let path = parts(&part.path).context("the path is not valid")?;
            let with = Attributes { mode: 0o644, mtime_ns: part.mtime_ns };
            let (_, name) = place(c, &own, &path, part.size, &list, &with)?;
            c.execute("DELETE FROM upload_files WHERE id = ?1", [file.0])?;
            Ok((name, part.size))
        })
        .await?;
    announce(app, disk).await?;
    Ok(Received { name, files: 1, bytes, ..Default::default() })
}
