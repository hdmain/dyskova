//! Local state of one virtual disk: file tree, upload queue and chunk cache.
//!
//! Chunk data lives in numbered slot files. A slot is in one of three states:
//!
//! * private: being written, belongs to one position in one file
//! * sealed: hashed and immutable, but the server has not confirmed it yet
//! * clean: confirmed by the server, may be evicted
//!
//! Only clean slots are ever evicted. The database and the in-memory index are
//! changed under one lock, so they always agree.

use crate::error::{FsError, FsResult};
use anyhow::{Context, Result, bail};
use dyskova_common::ids::{ChunkHash, Id};
use dyskova_common::proto::{ChunkList, Kind};
use dyskova_common::{CHUNK_SIZE, chunk_count, now_ns};
use parking_lot::{Mutex, MutexGuard};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

pub const ROOT_INO: i64 = 1;
/// Smaller caches could not hold a few chunks per open file.
pub const MIN_CACHE: u64 = 32 * 1024 * 1024;

const SCHEMA: &str = r#"
CREATE TABLE state (key TEXT PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;
CREATE TABLE nodes (
    ino INTEGER PRIMARY KEY AUTOINCREMENT, id BLOB NOT NULL UNIQUE, parent BLOB NOT NULL,
    name TEXT NOT NULL, kind INTEGER NOT NULL, mode INTEGER NOT NULL, mtime INTEGER NOT NULL,
    size INTEGER NOT NULL DEFAULT 0, content_rev INTEGER NOT NULL DEFAULT 0,
    seq INTEGER NOT NULL DEFAULT 0, target TEXT, pin INTEGER NOT NULL DEFAULT 0,
    unlinked INTEGER NOT NULL DEFAULT 0, queued INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX nodes_name ON nodes (parent, name) WHERE unlinked = 0;
CREATE INDEX nodes_pin ON nodes (pin) WHERE pin = 1;
CREATE TABLE node_chunks (
    ino INTEGER NOT NULL, idx INTEGER NOT NULL, hash BLOB, slot INTEGER,
    PRIMARY KEY (ino, idx)
) WITHOUT ROWID;
CREATE INDEX node_chunks_hash ON node_chunks (hash) WHERE hash IS NOT NULL;
CREATE INDEX node_chunks_slot ON node_chunks (slot) WHERE slot IS NOT NULL;
CREATE TABLE slots (
    slot INTEGER PRIMARY KEY, hash BLOB UNIQUE, len INTEGER NOT NULL,
    confirmed INTEGER NOT NULL DEFAULT 0, prio REAL NOT NULL DEFAULT 0
);
CREATE TABLE ops (
    op_id INTEGER PRIMARY KEY AUTOINCREMENT, ino INTEGER NOT NULL, kind INTEGER NOT NULL,
    parent INTEGER, other INTEGER, name TEXT, mode INTEGER, mtime INTEGER, target TEXT
);
CREATE INDEX ops_ino ON ops (ino);
CREATE INDEX ops_other ON ops (other) WHERE other IS NOT NULL;
CREATE TABLE problems (at INTEGER NOT NULL, message TEXT NOT NULL);
"#;

#[derive(Clone, Debug)]
pub struct Node {
    pub ino: i64,
    pub id: Id,
    pub parent: Id,
    pub name: String,
    pub kind: Kind,
    pub mode: u32,
    pub mtime_ns: i64,
    pub size: u64,
    pub content_rev: u64,
    pub seq: u64,
    pub target: Option<String>,
    pub pin: bool,
    pub unlinked: bool,
    /// A content operation that has not started yet is in the queue.
    pub queued: bool,
}

const NODE: &str = "ino, id, parent, name, kind, mode, mtime, size, content_rev, seq, target, \
                    pin, unlinked, queued";

fn read_node(r: &Row<'_>) -> rusqlite::Result<Node> {
    Ok(Node {
        ino: r.get(0)?,
        id: Id(r.get(1)?),
        parent: Id(r.get(2)?),
        name: r.get(3)?,
        kind: Kind::from_i64(r.get(4)?),
        mode: r.get(5)?,
        mtime_ns: r.get(6)?,
        size: r.get::<_, i64>(7)? as u64,
        content_rev: r.get::<_, i64>(8)? as u64,
        seq: r.get::<_, i64>(9)? as u64,
        target: r.get(10)?,
        pin: r.get(11)?,
        unlinked: r.get(12)?,
        queued: r.get(13)?,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpKind {
    Create,
    Content,
    SetMeta,
    Rename,
    Delete,
}

impl OpKind {
    fn from_i64(v: i64) -> Self {
        [Self::Create, Self::Content, Self::SetMeta, Self::Rename, Self::Delete]
            .into_iter()
            .find(|k| *k as i64 == v)
            .unwrap_or(Self::Delete)
    }
}

/// A queued change. Folders and files are referenced by inode number because
/// their server id can change when folders are merged.
#[derive(Clone, Debug)]
pub struct QueuedOp {
    pub op_id: i64,
    pub ino: i64,
    pub kind: OpKind,
    pub parent: Option<i64>,
    /// For a rename: the file that is replaced.
    pub other: Option<i64>,
    pub name: Option<String>,
    pub mode: Option<u32>,
    pub mtime_ns: Option<i64>,
    pub target: Option<String>,
}

impl QueuedOp {
    pub fn new(ino: i64, kind: OpKind) -> Self {
        Self {
            op_id: 0,
            ino,
            kind,
            parent: None,
            other: None,
            name: None,
            mode: None,
            mtime_ns: None,
            target: None,
        }
    }
}

/// Where the data of one chunk of a file is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Loc {
    Hole,
    Private(i64),
    Cached(i64, ChunkHash),
    Remote(ChunkHash),
}

#[derive(Clone, Copy, PartialEq)]
struct Prio(f64);
impl Eq for Prio {}
impl PartialOrd for Prio {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Prio {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}

/// Combines recency and frequency (LRFU). Every access adds a weight that
/// halves every six hours. Kept as a logarithm, the relative order of two
/// slots never changes with time, so an ordered set can hold it.
fn bump(old: Option<f64>, now_ns: i64) -> f64 {
    const HALF_LIFE_NS: f64 = 6.0 * 3600.0 * 1e9;
    let now = now_ns as f64 / HALF_LIFE_NS;
    match old {
        None => now,
        Some(old) => {
            let (hi, lo) = if old > now { (old, now) } else { (now, old) };
            hi + (1.0 + (lo - hi).exp2()).log2()
        }
    }
}

struct Slot {
    len: u64,
    prio: f64,
    hash: Option<ChunkHash>,
    confirmed: bool,
    pinned: bool,
    /// The checksum was verified since the program started.
    verified: bool,
}

impl Slot {
    fn evictable(&self) -> bool {
        self.confirmed && !self.pinned
    }
}

pub struct Inner {
    conn: Connection,
    dir: PathBuf,
    slots: HashMap<i64, Slot>,
    by_hash: HashMap<ChunkHash, i64>,
    order: BTreeSet<(Prio, i64)>,
    next_slot: i64,
    pub used: u64,
    pub limit: u64,
    pub evictions: u64,
    /// Sum of all file sizes, compared with the virtual size.
    pub total: u64,
    /// Chunks that belong to a commit in progress; must not be dropped.
    pub held: HashSet<ChunkHash>,
    /// Operations up to this number may have reached the server already.
    pub started_op: i64,
}

pub struct Store {
    inner: Mutex<Inner>,
    dir: PathBuf,
}

impl Store {
    pub fn open(dir: &Path, limit: u64) -> Result<Self> {
        fs::create_dir_all(dir.join("slots"))?;
        fs::create_dir_all(dir.join("partial"))?;
        let conn = Connection::open(dir.join("disk.db"))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        // NORMAL survives a killed process. Before a power failure only data
        // covered by fsync is guaranteed, as on any other file system.
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
        conn.set_prepared_statement_cache_capacity(128);
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        match version {
            0 => {
                conn.execute_batch(&format!("BEGIN; {SCHEMA} PRAGMA user_version = 1; COMMIT;"))?;
                conn.execute(
                    "INSERT INTO nodes (ino, id, parent, name, kind, mode, mtime)
                     VALUES (?1, ?2, ?2, '', 1, 493, ?3)",
                    params![ROOT_INO, Id::ROOT.0, now_ns()],
                )?;
            }
            1 => {}
            _ => bail!("the cache was created by a newer version of Dyskova"),
        }
        let mut inner = Inner {
            conn,
            dir: dir.to_owned(),
            slots: HashMap::new(),
            by_hash: HashMap::new(),
            order: BTreeSet::new(),
            next_slot: 1,
            used: 0,
            limit: limit.max(MIN_CACHE),
            evictions: 0,
            total: 0,
            held: HashSet::new(),
            started_op: 0,
        };
        inner.load().context("cannot read the cache index")?;
        Ok(Self { inner: Mutex::new(inner), dir: dir.to_owned() })
    }

    pub fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock()
    }

    pub fn slot_path(&self, slot: i64) -> PathBuf {
        slot_path(&self.dir, slot)
    }

    pub fn partial_path(&self, hash: ChunkHash) -> PathBuf {
        self.dir.join("partial").join(hash.to_string())
    }
}

fn slot_path(dir: &Path, slot: i64) -> PathBuf {
    dir.join("slots").join(slot.to_string())
}

impl Inner {
    fn load(&mut self) -> Result<()> {
        {
            let mut stmt =
                self.conn.prepare("SELECT slot, hash, len, confirmed, prio FROM slots")?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let slot: i64 = r.get(0)?;
                let hash = r.get::<_, Option<[u8; 32]>>(1)?.map(ChunkHash);
                let entry = Slot {
                    len: r.get::<_, i64>(2)? as u64,
                    prio: r.get(4)?,
                    hash,
                    confirmed: r.get(3)?,
                    pinned: false,
                    verified: false,
                };
                self.used += entry.len;
                self.next_slot = self.next_slot.max(slot + 1);
                if let Some(h) = hash {
                    self.by_hash.insert(h, slot);
                }
                self.slots.insert(slot, entry);
            }
        }
        // Files without a database entry are leftovers of a crash.
        for entry in fs::read_dir(self.dir.join("slots"))?.flatten() {
            let known = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<i64>().ok())
                .is_some_and(|n| self.slots.contains_key(&n));
            if !known {
                fs::remove_file(entry.path())?;
            }
        }
        let lost: Vec<i64> =
            self.slots.keys().copied().filter(|s| !slot_path(&self.dir, *s).exists()).collect();
        for slot in lost {
            if !self.slots[&slot].confirmed {
                self.problem("a cache file with data that was not uploaded yet has disappeared")?;
            }
            self.remove_slot(slot)?;
        }
        self.refresh_pins()?;
        self.recount()?;
        Ok(())
    }

    pub fn problem(&self, message: &str) -> rusqlite::Result<()> {
        tracing::error!("{message}");
        self.conn.execute(
            "INSERT INTO problems (at, message) VALUES (?1, ?2)",
            params![now_ns() / 1_000_000_000, message],
        )?;
        self.conn.execute(
            "DELETE FROM problems WHERE rowid <= (SELECT MAX(rowid) FROM problems) - 200",
            [],
        )?;
        Ok(())
    }

    pub fn problems(&self) -> rusqlite::Result<Vec<(i64, String)>> {
        let mut stmt = self.conn.prepare("SELECT at, message FROM problems ORDER BY rowid")?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
    }

    pub fn recount(&mut self) -> rusqlite::Result<()> {
        let sum: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(size), 0) FROM nodes WHERE unlinked = 0",
            [],
            |r| r.get(0),
        )?;
        self.total = sum as u64;
        Ok(())
    }

    // ----- transactions and state ------------------------------------------

    pub fn begin(&self) -> rusqlite::Result<()> {
        self.conn.execute_batch("BEGIN IMMEDIATE")
    }

    /// Runs `f` in a transaction. Nested calls join the outer transaction.
    pub fn tx<T>(&mut self, f: impl FnOnce(&mut Self) -> FsResult<T>) -> FsResult<T> {
        if !self.conn.is_autocommit() {
            return f(self);
        }
        self.begin()?;
        match f(self) {
            Ok(out) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(out)
            }
            Err(e) => {
                self.conn.execute_batch("ROLLBACK")?;
                Err(e)
            }
        }
    }

    /// Makes everything committed so far survive a power failure.
    pub fn sync(&mut self) -> FsResult<()> {
        self.conn.execute_batch("PRAGMA synchronous = FULL")?;
        let result = self.set_state("synced", &now_ns().to_le_bytes());
        self.conn.execute_batch("PRAGMA synchronous = NORMAL")?;
        Ok(result?)
    }

    pub fn state(&self, key: &str) -> rusqlite::Result<Option<Vec<u8>>> {
        self.conn
            .prepare_cached("SELECT value FROM state WHERE key = ?1")?
            .query_row([key], |r| r.get(0))
            .optional()
    }

    pub fn set_state(&self, key: &str, value: &[u8]) -> rusqlite::Result<()> {
        self.conn
            .prepare_cached("INSERT OR REPLACE INTO state (key, value) VALUES (?1, ?2)")?
            .execute(params![key, value])?;
        Ok(())
    }

    pub fn state_u64(&self, key: &str) -> rusqlite::Result<u64> {
        Ok(self.state(key)?.and_then(|v| v.try_into().ok().map(u64::from_le_bytes)).unwrap_or(0))
    }

    pub fn set_state_u64(&self, key: &str, value: u64) -> rusqlite::Result<()> {
        self.set_state(key, &value.to_le_bytes())
    }

    // ----- nodes -----------------------------------------------------------

    fn one(&self, filter: &str, p: impl rusqlite::Params) -> rusqlite::Result<Option<Node>> {
        self.conn
            .prepare_cached(&format!("SELECT {NODE} FROM nodes WHERE {filter}"))?
            .query_row(p, read_node)
            .optional()
    }

    pub fn node(&self, ino: i64) -> FsResult<Node> {
        self.one("ino = ?1", [ino])?.ok_or(FsError::NotFound)
    }

    pub fn by_id(&self, id: Id) -> rusqlite::Result<Option<Node>> {
        self.one("id = ?1", [id.0])
    }

    pub fn child(&self, parent: Id, name: &str) -> rusqlite::Result<Option<Node>> {
        self.one(
            "parent = ?1 AND name = ?2 AND unlinked = 0 AND ino != 1 ORDER BY seq DESC LIMIT 1",
            params![parent.0, name],
        )
    }

    pub fn child_ignore_case(&self, parent: Id, name: &str) -> rusqlite::Result<Option<Node>> {
        if let Some(exact) = self.child(parent, name)? {
            return Ok(Some(exact));
        }
        let wanted = name.to_lowercase();
        Ok(self.children(parent)?.into_iter().find(|n| n.name.to_lowercase() == wanted))
    }

    pub fn children(&self, parent: Id) -> rusqlite::Result<Vec<Node>> {
        self.conn
            .prepare_cached(&format!(
                "SELECT {NODE} FROM nodes WHERE parent = ?1 AND unlinked = 0 AND ino != 1 ORDER BY name"
            ))?
            .query_map([parent.0], read_node)?
            .collect()
    }

    pub fn has_children(&self, parent: Id) -> rusqlite::Result<bool> {
        self.conn
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM nodes WHERE parent = ?1 AND unlinked = 0 AND ino != 1)",
            )?
            .query_row([parent.0], |r| r.get(0))
    }

    /// Deleted nodes that still wait for the server or an open handle.
    pub fn unlinked(&self) -> rusqlite::Result<Vec<i64>> {
        self.conn
            .prepare_cached("SELECT ino FROM nodes WHERE unlinked = 1")?
            .query_map([], |r| r.get(0))?
            .collect()
    }

    /// All nodes, parents before their children.
    pub fn all_nodes(&self) -> rusqlite::Result<Vec<Node>> {
        self.conn
            .prepare(&format!(
                "WITH RECURSIVE tree (tid, depth) AS (
                     SELECT id, 0 FROM nodes WHERE ino = 1
                     UNION SELECT n.id, depth + 1 FROM nodes n JOIN tree ON n.parent = tid
                         WHERE n.ino != 1 AND depth < 4096)
                 SELECT {NODE} FROM nodes JOIN tree ON id = tid WHERE unlinked = 0 ORDER BY depth"
            ))?
            .query_map([], read_node)?
            .collect()
    }

    pub fn path(&self, node: &Node) -> rusqlite::Result<String> {
        let (mut parts, mut at) = (Vec::new(), node.clone());
        while at.ino != ROOT_INO && parts.len() < 4096 {
            parts.push(at.name.clone());
            match self.by_id(at.parent)? {
                Some(p) => at = p,
                None => break,
            }
        }
        parts.reverse();
        Ok(format!("/{}", parts.join("/")))
    }

    /// Inserts a node and returns its inode number. `ino` is ignored.
    pub fn insert_node(&mut self, n: &Node) -> rusqlite::Result<i64> {
        self.conn
            .prepare_cached(
                "INSERT INTO nodes (id, parent, name, kind, mode, mtime, size, content_rev, seq,
                                    target, pin, unlinked, queued)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            )?
            .execute(params![
                n.id.0,
                n.parent.0,
                n.name,
                n.kind.as_i64(),
                n.mode,
                n.mtime_ns,
                n.size as i64,
                n.content_rev as i64,
                n.seq as i64,
                n.target,
                n.pin,
                n.unlinked,
                n.queued
            ])?;
        self.total += n.size;
        Ok(self.conn.last_insert_rowid())
    }

    /// Writes all fields of a node back.
    pub fn update_node(&mut self, n: &Node) -> rusqlite::Result<()> {
        let (old, gone): (i64, bool) = self
            .conn
            .prepare_cached("SELECT size, unlinked FROM nodes WHERE ino = ?1")?
            .query_row([n.ino], |r| Ok((r.get(0)?, r.get(1)?)))?;
        self.conn
            .prepare_cached(
                "UPDATE nodes SET id = ?2, parent = ?3, name = ?4, mode = ?5, mtime = ?6, size = ?7,
                    content_rev = ?8, seq = ?9, target = ?10, pin = ?11, unlinked = ?12, queued = ?13
                 WHERE ino = ?1",
            )?
            .execute(params![
                n.ino,
                n.id.0,
                n.parent.0,
                n.name,
                n.mode,
                n.mtime_ns,
                n.size as i64,
                n.content_rev as i64,
                n.seq as i64,
                n.target,
                n.pin,
                n.unlinked,
                n.queued
            ])?;
        let before = if gone { 0 } else { old as u64 };
        let after = if n.unlinked { 0 } else { n.size };
        self.total = (self.total + after).saturating_sub(before);
        Ok(())
    }

    /// Gives a folder the id the server uses for it.
    pub fn change_id(&mut self, ino: i64, new: Id) -> FsResult<()> {
        let node = self.node(ino)?;
        self.conn.execute("UPDATE nodes SET id = ?2 WHERE ino = ?1", params![ino, new.0])?;
        self.conn.execute(
            "UPDATE nodes SET parent = ?2 WHERE parent = ?1 AND ino != 1",
            params![node.id.0, new.0],
        )?;
        Ok(())
    }

    /// Moves everything that refers to `from` over to `to` and removes `from`.
    pub fn absorb(&mut self, from: i64, to: i64) -> FsResult<()> {
        let (a, b) = (self.node(from)?, self.node(to)?);
        self.conn.execute(
            "UPDATE nodes SET parent = ?2 WHERE parent = ?1 AND ino != 1",
            params![a.id.0, b.id.0],
        )?;
        for column in ["ino", "parent", "other"] {
            self.conn.execute(
                &format!("UPDATE ops SET {column} = ?2 WHERE {column} = ?1"),
                params![from, to],
            )?;
        }
        self.conn.execute("DELETE FROM nodes WHERE ino = ?1", [from])?;
        Ok(())
    }

    // ----- queue -----------------------------------------------------------

    pub fn push_op(&mut self, op: &QueuedOp) -> rusqlite::Result<i64> {
        self.conn
            .prepare_cached(
                "INSERT INTO ops (ino, kind, parent, other, name, mode, mtime, target)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?
            .execute(params![
                op.ino,
                op.kind as i64,
                op.parent,
                op.other,
                op.name,
                op.mode,
                op.mtime_ns,
                op.target
            ])?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Queues the current content of a file for upload, once.
    pub fn queue_content(&mut self, ino: i64) -> FsResult<()> {
        let queued: bool = self
            .conn
            .prepare_cached("SELECT queued FROM nodes WHERE ino = ?1")?
            .query_row([ino], |r| r.get(0))?;
        if !queued {
            self.push_op(&QueuedOp::new(ino, OpKind::Content))?;
            self.set_queued(ino, true)?;
        }
        Ok(())
    }

    pub fn set_queued(&self, ino: i64, queued: bool) -> rusqlite::Result<()> {
        self.conn
            .prepare_cached("UPDATE nodes SET queued = ?2 WHERE ino = ?1")?
            .execute(params![ino, queued])?;
        Ok(())
    }

    fn select_ops(&self, tail: &str, p: impl rusqlite::Params) -> rusqlite::Result<Vec<QueuedOp>> {
        self.conn
            .prepare_cached(&format!(
                "SELECT op_id, ino, kind, parent, other, name, mode, mtime, target FROM ops {tail}"
            ))?
            .query_map(p, |r| {
                Ok(QueuedOp {
                    op_id: r.get(0)?,
                    ino: r.get(1)?,
                    kind: OpKind::from_i64(r.get(2)?),
                    parent: r.get(3)?,
                    other: r.get(4)?,
                    name: r.get(5)?,
                    mode: r.get(6)?,
                    mtime_ns: r.get(7)?,
                    target: r.get(8)?,
                })
            })?
            .collect()
    }

    pub fn first_ops(&self, limit: usize) -> rusqlite::Result<Vec<QueuedOp>> {
        self.select_ops("ORDER BY op_id LIMIT ?1", [limit as i64])
    }

    pub fn ops_of(&self, ino: i64) -> rusqlite::Result<Vec<QueuedOp>> {
        self.select_ops("WHERE ino = ?1 ORDER BY op_id", [ino])
    }

    pub fn op_count(&self) -> rusqlite::Result<u64> {
        self.conn
            .prepare_cached("SELECT COUNT(*) FROM ops")?
            .query_row([], |r| r.get::<_, i64>(0))
            .map(|n| n as u64)
    }

    /// Marks an operation as sent. Returns false if it was cancelled meanwhile.
    pub fn start_op(&mut self, op_id: i64) -> rusqlite::Result<bool> {
        let exists: bool = self
            .conn
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM ops WHERE op_id = ?1)")?
            .query_row([op_id], |r| r.get(0))?;
        if exists {
            self.started_op = self.started_op.max(op_id);
        }
        Ok(exists)
    }

    pub fn remove_op(&self, op_id: i64) -> rusqlite::Result<()> {
        self.conn.prepare_cached("DELETE FROM ops WHERE op_id = ?1")?.execute([op_id])?;
        Ok(())
    }

    pub fn rename_queued_create(&self, op_id: i64, name: &str) -> rusqlite::Result<()> {
        self.conn.execute("UPDATE ops SET name = ?2 WHERE op_id = ?1", params![op_id, name])?;
        Ok(())
    }

    /// Drops all queued changes of a node the server never heard of. Returns
    /// false when the server may already know the node.
    pub fn cancel_unborn(&mut self, ino: i64) -> FsResult<bool> {
        let ops = self.ops_of(ino)?;
        let unborn =
            ops.first().is_some_and(|op| op.kind == OpKind::Create && op.op_id > self.started_op);
        if unborn {
            // A queued rename may have replaced another file; that file still
            // has to be deleted on the server.
            for op in &ops {
                if let Some(other) = op.other {
                    self.push_op(&QueuedOp::new(other, OpKind::Delete))?;
                }
            }
            self.conn.execute("DELETE FROM ops WHERE ino = ?1", [ino])?;
            self.set_queued(ino, false)?;
        }
        Ok(unborn)
    }

    /// Removes a node and its data without telling the server.
    pub fn erase(&mut self, ino: i64) -> FsResult<()> {
        self.cut_chunks(ino, 0)?;
        self.conn.execute("DELETE FROM ops WHERE ino = ?1", [ino])?;
        self.conn.execute("DELETE FROM nodes WHERE ino = ?1", [ino])?;
        Ok(())
    }

    /// Removes the row and data of a deleted node once nothing needs it.
    pub fn forget_if_done(&mut self, ino: i64, open: bool) -> FsResult<()> {
        let Some(node) = self.one("ino = ?1", [ino])? else { return Ok(()) };
        let busy: bool = self
            .conn
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM ops WHERE ino = ?1 OR other = ?1)")?
            .query_row([ino], |r| r.get(0))?;
        if node.unlinked && !open && !busy {
            self.cut_chunks(ino, 0)?;
            self.conn.execute("DELETE FROM nodes WHERE ino = ?1", [ino])?;
        }
        Ok(())
    }

    // ----- chunks of a file ------------------------------------------------

    pub fn locate(&self, ino: i64, idx: u64) -> rusqlite::Result<Loc> {
        let row: Option<(Option<[u8; 32]>, Option<i64>)> = self
            .conn
            .prepare_cached("SELECT hash, slot FROM node_chunks WHERE ino = ?1 AND idx = ?2")?
            .query_row(params![ino, idx as i64], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        Ok(match row {
            Some((_, Some(slot))) => Loc::Private(slot),
            Some((Some(hash), None)) => {
                let hash = ChunkHash(hash);
                match self.by_hash.get(&hash) {
                    Some(slot) => Loc::Cached(*slot, hash),
                    None => Loc::Remote(hash),
                }
            }
            _ => Loc::Hole,
        })
    }

    /// Manifest of a file without private slots; `None` if it has any.
    pub fn manifest(&self, ino: i64, size: u64) -> FsResult<Option<ChunkList>> {
        let mut list: ChunkList = vec![None; chunk_count(size) as usize];
        let mut stmt = self.conn.prepare_cached(
            "SELECT idx, hash, slot FROM node_chunks WHERE ino = ?1 ORDER BY idx",
        )?;
        let mut rows = stmt.query([ino])?;
        while let Some(r) = rows.next()? {
            if r.get::<_, Option<i64>>(2)?.is_some() {
                return Ok(None);
            }
            if let Some(entry) = list.get_mut(r.get::<_, i64>(0)? as usize) {
                *entry = r.get::<_, Option<[u8; 32]>>(1)?.map(ChunkHash);
            }
        }
        Ok(Some(list))
    }

    /// Replaces the content of a file with chunks known to the server.
    pub fn set_manifest(&mut self, ino: i64, list: &ChunkList) -> FsResult<()> {
        self.cut_chunks(ino, 0)?;
        let mut stmt = self
            .conn
            .prepare_cached("INSERT INTO node_chunks (ino, idx, hash) VALUES (?1, ?2, ?3)")?;
        for (i, hash) in list.iter().enumerate() {
            if let Some(hash) = hash {
                stmt.execute(params![ino, i as i64, hash.0])?;
            }
        }
        Ok(())
    }

    /// Removes the chunks of a file starting at `from`.
    pub fn cut_chunks(&mut self, ino: i64, from: u64) -> FsResult<()> {
        let rows: Vec<(Option<[u8; 32]>, Option<i64>)> = self
            .conn
            .prepare_cached(
                "DELETE FROM node_chunks WHERE ino = ?1 AND idx >= ?2 RETURNING hash, slot",
            )?
            .query_map(params![ino, from as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (hash, slot) in rows {
            if let Some(slot) = slot {
                self.remove_slot(slot)?;
            }
            if let Some(hash) = hash {
                self.drop_if_unused(ChunkHash(hash))?;
            }
        }
        Ok(())
    }

    fn is_referenced(&self, hash: ChunkHash) -> rusqlite::Result<bool> {
        self.conn
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM node_chunks WHERE hash = ?1)")?
            .query_row([hash.0], |r| r.get(0))
    }

    /// Deletes a sealed slot that was replaced before it was uploaded.
    pub fn drop_if_unused(&mut self, hash: ChunkHash) -> FsResult<()> {
        if let Some(&slot) = self.by_hash.get(&hash)
            && !self.slots[&slot].confirmed
            && !self.held.contains(&hash)
            && !self.is_referenced(hash)?
        {
            self.remove_slot(slot)?;
        }
        Ok(())
    }

    /// Private slots as (ino, chunk index, slot).
    pub fn private_slots(&self) -> rusqlite::Result<Vec<(i64, u64, i64)>> {
        self.conn
            .prepare_cached("SELECT ino, idx, slot FROM node_chunks WHERE slot IS NOT NULL")?
            .query_map([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64, r.get(2)?)))?
            .collect()
    }

    pub fn private_slots_of(&self, ino: i64) -> rusqlite::Result<Vec<(u64, i64)>> {
        self.conn
            .prepare_cached(
                "SELECT idx, slot FROM node_chunks WHERE ino = ?1 AND slot IS NOT NULL",
            )?
            .query_map([ino], |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?)))?
            .collect()
    }

    // ----- slots -----------------------------------------------------------

    pub fn slot_len(&self, slot: i64) -> Option<u64> {
        self.slots.get(&slot).map(|s| s.len)
    }

    pub fn is_confirmed(&self, hash: ChunkHash) -> bool {
        // A chunk that is not in the cache was evicted, so it was confirmed.
        self.by_hash.get(&hash).is_none_or(|s| self.slots[s].confirmed)
    }

    pub fn slot_of(&self, hash: ChunkHash) -> Option<i64> {
        self.by_hash.get(&hash).copied()
    }

    pub fn is_cached(&self, hash: ChunkHash) -> bool {
        self.by_hash.contains_key(&hash)
    }

    /// Sealed slots waiting for upload.
    pub fn unconfirmed(&self) -> Vec<(i64, ChunkHash)> {
        let mut list: Vec<_> = self
            .slots
            .iter()
            .filter(|(_, s)| !s.confirmed)
            .filter_map(|(slot, s)| Some((*slot, s.hash?)))
            .collect();
        list.sort_unstable();
        list
    }

    /// Bytes the server has not confirmed yet.
    pub fn pending_bytes(&self) -> u64 {
        self.slots.values().filter(|s| !s.confirmed).map(|s| s.len).sum()
    }

    pub fn pinned_bytes(&self) -> u64 {
        self.slots.values().filter(|s| s.pinned).map(|s| s.len).sum()
    }

    /// Claims `n` bytes of the cache, evicting clean slots if necessary.
    pub fn reserve(&mut self, n: u64) -> FsResult<bool> {
        while self.used + n > self.limit {
            let Some(&(_, slot)) = self.order.first() else { return Ok(false) };
            self.remove_slot(slot)?;
            self.evictions += 1;
        }
        self.used += n;
        Ok(true)
    }

    pub fn release(&mut self, n: u64) {
        self.used = self.used.saturating_sub(n);
    }

    /// Changes the size of the cache and evicts what no longer fits.
    pub fn set_limit(&mut self, limit: u64) -> FsResult<()> {
        self.limit = limit.max(MIN_CACHE);
        self.reserve(0).map(drop)
    }

    /// Evicts everything that is safe to evict.
    pub fn drop_clean(&mut self) -> FsResult<u64> {
        let before = self.used;
        while let Some(&(_, slot)) = self.order.first() {
            self.remove_slot(slot)?;
            self.evictions += 1;
        }
        Ok(before - self.used)
    }

    fn remove_slot(&mut self, slot: i64) -> FsResult<()> {
        self.conn.prepare_cached("DELETE FROM slots WHERE slot = ?1")?.execute([slot])?;
        if let Some(s) = self.slots.remove(&slot) {
            self.order.remove(&(Prio(s.prio), slot));
            if let Some(h) = s.hash {
                self.by_hash.remove(&h);
            }
            self.used = self.used.saturating_sub(s.len);
        }
        match fs::remove_file(slot_path(&self.dir, slot)) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Reserves a slot number for a new file.
    pub fn new_slot_id(&mut self) -> i64 {
        self.next_slot += 1;
        self.next_slot - 1
    }

    /// Registers a slot file of `len` bytes. The space is already reserved.
    pub fn add_slot(&mut self, slot: i64, len: u64, clean: Option<ChunkHash>) -> FsResult<()> {
        let prio = bump(None, now_ns());
        self.conn
            .prepare_cached(
                "INSERT INTO slots (slot, hash, len, confirmed, prio) VALUES (?1, ?2, ?3, ?4, ?5)",
            )?
            .execute(params![slot, clean.map(|h| h.0), len as i64, clean.is_some(), prio])?;
        if let Some(h) = clean {
            self.by_hash.insert(h, slot);
            self.order.insert((Prio(prio), slot));
        }
        let entry = Slot {
            len,
            prio,
            hash: clean,
            confirmed: clean.is_some(),
            pinned: false,
            verified: true,
        };
        self.slots.insert(slot, entry);
        Ok(())
    }

    /// Makes `slot` the private data of one chunk of a file.
    pub fn attach_private(&mut self, ino: i64, idx: u64, slot: i64) -> FsResult<()> {
        let old: Option<Option<[u8; 32]>> = self
            .conn
            .prepare_cached("SELECT hash FROM node_chunks WHERE ino = ?1 AND idx = ?2")?
            .query_row(params![ino, idx as i64], |r| r.get(0))
            .optional()?;
        self.conn
            .prepare_cached(
                "INSERT OR REPLACE INTO node_chunks (ino, idx, hash, slot) VALUES (?1, ?2, NULL, ?3)",
            )?
            .execute(params![ino, idx as i64, slot])?;
        if let Some(Some(hash)) = old {
            self.drop_if_unused(ChunkHash(hash))?;
        }
        Ok(())
    }

    /// Records the new length of a private slot. Growth must be reserved.
    pub fn resize_slot(&mut self, slot: i64, len: u64) -> FsResult<()> {
        self.conn
            .prepare_cached("UPDATE slots SET len = ?2 WHERE slot = ?1")?
            .execute(params![slot, len as i64])?;
        if let Some(s) = self.slots.get_mut(&slot) {
            s.len = len;
        }
        Ok(())
    }

    /// Turns a private slot into an immutable one that can be uploaded.
    pub fn seal(&mut self, ino: i64, idx: u64, slot: i64, hash: ChunkHash) -> FsResult<()> {
        self.tx(|s| {
            s.conn
                .prepare_cached(
                    "UPDATE node_chunks SET hash = ?3, slot = NULL WHERE ino = ?1 AND idx = ?2",
                )?
                .execute(params![ino, idx as i64, hash.0])?;
            if s.by_hash.contains_key(&hash) {
                return s.remove_slot(slot);
            }
            s.conn
                .prepare_cached("UPDATE slots SET hash = ?2 WHERE slot = ?1")?
                .execute(params![slot, hash.0])?;
            s.by_hash.insert(hash, slot);
            if let Some(entry) = s.slots.get_mut(&slot) {
                entry.hash = Some(hash);
            }
            Ok(())
        })
    }

    /// Marks a chunk as stored (or no longer stored) on the server.
    pub fn set_confirmed(&mut self, hash: ChunkHash, confirmed: bool) -> FsResult<()> {
        let Some(&slot) = self.by_hash.get(&hash) else { return Ok(()) };
        self.conn
            .prepare_cached("UPDATE slots SET confirmed = ?2 WHERE slot = ?1")?
            .execute(params![slot, confirmed])?;
        if let Some(s) = self.slots.get_mut(&slot) {
            s.confirmed = confirmed;
            if s.evictable() {
                self.order.insert((Prio(s.prio), slot));
            } else {
                self.order.remove(&(Prio(s.prio), slot));
            }
        }
        Ok(())
    }

    /// Notes an access, which protects a slot from eviction for a while.
    pub fn touch(&mut self, slot: i64) -> FsResult<()> {
        let Some(s) = self.slots.get_mut(&slot) else { return Ok(()) };
        let new = bump(Some(s.prio), now_ns());
        if self.order.remove(&(Prio(s.prio), slot)) {
            self.order.insert((Prio(new), slot));
        }
        s.prio = new;
        self.conn
            .prepare_cached("UPDATE slots SET prio = ?2 WHERE slot = ?1")?
            .execute(params![slot, new])?;
        Ok(())
    }

    pub fn needs_verify(&self, slot: i64) -> bool {
        self.slots.get(&slot).is_some_and(|s| !s.verified)
    }

    pub fn set_verified(&mut self, slot: i64) {
        if let Some(s) = self.slots.get_mut(&slot) {
            s.verified = true;
        }
    }

    /// Handles a slot whose content does not match its checksum.
    pub fn damaged(&mut self, slot: i64, actual: ChunkHash) -> FsResult<()> {
        let Some(s) = self.slots.get(&slot) else { return Ok(()) };
        let Some(expected) = s.hash else { return Ok(()) };
        if s.confirmed {
            tracing::warn!("dropping a damaged cache file; it will be downloaded again");
            return self.remove_slot(slot);
        }
        // The only copy is damaged, for example by a power failure. Keep what
        // is there and tell the user instead of hiding it.
        self.problem("data waiting for upload was damaged on the local disk; check recent files")?;
        self.tx(|s| {
            s.conn.execute(
                "UPDATE node_chunks SET hash = ?2 WHERE hash = ?1",
                params![expected.0, actual.0],
            )?;
            s.by_hash.remove(&expected);
            if s.by_hash.contains_key(&actual) {
                return s.remove_slot(slot);
            }
            s.conn
                .execute("UPDATE slots SET hash = ?2 WHERE slot = ?1", params![slot, actual.0])?;
            s.by_hash.insert(actual, slot);
            if let Some(entry) = s.slots.get_mut(&slot) {
                entry.hash = Some(actual);
                entry.verified = true;
            }
            Ok(())
        })
    }

    // ----- pinning ---------------------------------------------------------

    const PINNED: &str = "WITH RECURSIVE pinned (id, ino) AS (
            SELECT id, ino FROM nodes WHERE pin = 1 AND unlinked = 0
            UNION SELECT n.id, n.ino FROM nodes n JOIN pinned p ON n.parent = p.id
                WHERE n.unlinked = 0)";

    /// Recalculates which slots belong to pinned files.
    pub fn refresh_pins(&mut self) -> FsResult<()> {
        let hashes: HashSet<ChunkHash> = self.pinned_hashes()?.into_iter().collect();
        for (slot, s) in &mut self.slots {
            let pinned = s.hash.is_some_and(|h| hashes.contains(&h));
            s.pinned = pinned;
            if s.evictable() {
                self.order.insert((Prio(s.prio), *slot));
            } else {
                self.order.remove(&(Prio(s.prio), *slot));
            }
        }
        Ok(())
    }

    pub fn pinned_hashes(&self) -> rusqlite::Result<Vec<ChunkHash>> {
        self.conn
            .prepare_cached(&format!(
                "{} SELECT DISTINCT hash FROM node_chunks WHERE hash IS NOT NULL
                 AND ino IN (SELECT ino FROM pinned)",
                Self::PINNED
            ))?
            .query_map([], |r| Ok(ChunkHash(r.get(0)?)))?
            .collect()
    }

    pub fn is_pinned_hash(&self, hash: ChunkHash) -> rusqlite::Result<bool> {
        self.conn
            .prepare_cached(&format!(
                "{} SELECT EXISTS (SELECT 1 FROM node_chunks WHERE hash = ?1
                 AND ino IN (SELECT ino FROM pinned))",
                Self::PINNED
            ))?
            .query_row([hash.0], |r| r.get(0))
    }

    /// Total size of all files below pinned nodes.
    pub fn pinned_size(&self) -> rusqlite::Result<u64> {
        self.conn
            .query_row(
                &format!(
                    "{} SELECT COALESCE(SUM(size), 0) FROM nodes WHERE ino IN (SELECT ino FROM pinned)",
                    Self::PINNED
                ),
                [],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n as u64)
    }

    pub fn pins(&self) -> rusqlite::Result<Vec<Node>> {
        self.conn
            .prepare(&format!("SELECT {NODE} FROM nodes WHERE pin = 1 AND unlinked = 0"))?
            .query_map([], read_node)?
            .collect()
    }
}

/// Reads up to `buf.len()` bytes at `offset`; missing bytes are zeros.
pub fn read_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(file, &mut buf[done..], offset + done as u64)?;
        #[cfg(windows)]
        let n =
            std::os::windows::fs::FileExt::seek_read(file, &mut buf[done..], offset + done as u64)?;
        if n == 0 {
            buf[done..].fill(0);
            break;
        }
        done += n;
    }
    Ok(())
}

pub fn write_at(file: &File, mut data: &[u8], mut offset: u64) -> std::io::Result<()> {
    while !data.is_empty() {
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::write_at(file, data, offset)?;
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_write(file, data, offset)?;
        if n == 0 {
            return Err(ErrorKind::WriteZero.into());
        }
        data = &data[n..];
        offset += n as u64;
    }
    Ok(())
}

/// Creates a slot file. A partly written file is removed again.
pub fn write_new(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut file = File::create(path)?;
    file.write_all(data).inspect_err(|_| {
        let _ = fs::remove_file(path);
    })
}

pub fn read_whole(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(CHUNK_SIZE);
    File::open(path)?.read_to_end(&mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean(s: &Store, data: &[u8]) -> (i64, ChunkHash) {
        let mut i = s.lock();
        assert!(i.reserve(data.len() as u64).unwrap());
        let (slot, hash) = (i.new_slot_id(), ChunkHash::of(data));
        write_new(&s.slot_path(slot), data).unwrap();
        i.add_slot(slot, data.len() as u64, Some(hash)).unwrap();
        (slot, hash)
    }

    #[test]
    fn frequency_and_recency_both_count() {
        let hour = 3_600_000_000_000i64;
        let mut often = bump(None, 0);
        for i in 1..20 {
            often = bump(Some(often), i);
        }
        assert!(often > bump(None, 6 * hour), "twenty uses beat one slightly newer use");
        assert!(often < bump(None, 48 * hour), "old habits fade");
    }

    #[test]
    fn eviction_spares_unconfirmed_pinned_and_popular_slots() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path(), 0).unwrap();
        let part = vec![0u8; 8 << 20];
        let mk = |n: u8| {
            let mut d = part.clone();
            d[0] = n;
            clean(&s, &d)
        };
        let (popular, _) = mk(1);
        let (_, waiting) = mk(2);
        let (_, boring) = mk(3);
        let (_, other) = mk(4);
        let mut i = s.lock();
        for _ in 0..5 {
            i.touch(popular).unwrap();
        }
        i.set_confirmed(waiting, false).unwrap();
        assert!(i.reserve(8 << 20).unwrap());
        assert!(!i.is_cached(boring) && i.is_cached(waiting) && i.is_cached(other));
        assert!(i.reserve(16 << 20).unwrap());
        assert!(i.is_cached(waiting));
        assert!(!i.reserve(8 << 20).unwrap(), "unconfirmed data must stay");
        assert!(i.used <= i.limit);
    }

    #[test]
    fn leftovers_of_a_crash_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let (slot, _) = clean(&Store::open(dir.path(), 0).unwrap(), b"abc");
        fs::write(dir.path().join("slots/999"), b"junk").unwrap();
        let s = Store::open(dir.path(), 0).unwrap();
        assert!(!s.slot_path(999).exists() && s.slot_path(slot).exists());
        assert_eq!(s.lock().used, 3);
        drop(s);
        fs::remove_file(dir.path().join("slots").join(slot.to_string())).unwrap();
        assert_eq!(Store::open(dir.path(), 0).unwrap().lock().used, 0);
    }
}
