//! SQLite access. All metadata lives in one database file.

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use std::sync::Arc;

/// Each entry upgrades the schema by one version. Entries must never change
/// after a release; append new ones instead.
const MIGRATIONS: &[&str] = &[
    r#"
CREATE TABLE meta (key TEXT PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;
CREATE TABLE users (
    id BLOB PRIMARY KEY, name TEXT NOT NULL UNIQUE COLLATE NOCASE, pw_hash TEXT NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('admin', 'user')), disabled INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE devices (
    id BLOB PRIMARY KEY, user_id BLOB NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL, platform TEXT NOT NULL, token_hash BLOB NOT NULL,
    created_at INTEGER NOT NULL, last_seen INTEGER, last_addr TEXT,
    revoked INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
CREATE TABLE pair_codes (
    secret_hash BLOB PRIMARY KEY, user_id BLOB NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    expires_at INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE storages (
    name TEXT PRIMARY KEY, kind TEXT NOT NULL, config BLOB NOT NULL, created_at INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE disks (
    id BLOB PRIMARY KEY, name TEXT NOT NULL UNIQUE COLLATE NOCASE,
    owner BLOB NOT NULL REFERENCES users(id), storage TEXT NOT NULL REFERENCES storages(name),
    virtual_size INTEGER NOT NULL, seq INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE disk_access (
    disk BLOB NOT NULL REFERENCES disks(id) ON DELETE CASCADE,
    user_id BLOB NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    PRIMARY KEY (disk, user_id)
) WITHOUT ROWID;
CREATE TABLE nodes (
    disk BLOB NOT NULL REFERENCES disks(id) ON DELETE CASCADE, id BLOB NOT NULL,
    parent BLOB NOT NULL, name TEXT NOT NULL, kind INTEGER NOT NULL, mode INTEGER NOT NULL,
    mtime INTEGER NOT NULL, size INTEGER NOT NULL DEFAULT 0,
    content_rev INTEGER NOT NULL DEFAULT 0, seq INTEGER NOT NULL, target TEXT,
    deleted_at INTEGER, trash_path TEXT, purged INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (disk, id)
) WITHOUT ROWID;
CREATE UNIQUE INDEX nodes_name ON nodes (disk, parent, name) WHERE deleted_at IS NULL;
CREATE UNIQUE INDEX nodes_seq ON nodes (disk, seq);
CREATE INDEX nodes_trash ON nodes (deleted_at) WHERE deleted_at IS NOT NULL AND purged = 0;
CREATE TABLE node_chunks (
    disk BLOB NOT NULL, node BLOB NOT NULL, idx INTEGER NOT NULL, hash BLOB,
    PRIMARY KEY (disk, node, idx),
    FOREIGN KEY (disk, node) REFERENCES nodes(disk, id) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX node_chunks_hash ON node_chunks (disk, hash);
CREATE TABLE chunks (
    disk BLOB NOT NULL REFERENCES disks(id) ON DELETE CASCADE, hash BLOB NOT NULL,
    size INTEGER NOT NULL, created_at INTEGER NOT NULL, orphaned_at INTEGER,
    PRIMARY KEY (disk, hash)
) WITHOUT ROWID;
CREATE TABLE leases (
    disk BLOB NOT NULL REFERENCES disks(id) ON DELETE CASCADE, hash BLOB NOT NULL,
    device BLOB NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
    PRIMARY KEY (disk, hash, device)
) WITHOUT ROWID;
CREATE TABLE applied_ops (
    device BLOB NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
    disk BLOB NOT NULL REFERENCES disks(id) ON DELETE CASCADE,
    op_id INTEGER NOT NULL, result BLOB NOT NULL, PRIMARY KEY (device, disk, op_id)
) WITHOUT ROWID;
CREATE TABLE device_stats (
    device BLOB NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
    disk BLOB NOT NULL REFERENCES disks(id) ON DELETE CASCADE,
    stats TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (device, disk)
) WITHOUT ROWID;
"#,
    r#"
ALTER TABLE users ADD COLUMN totp_secret BLOB;
ALTER TABLE users ADD COLUMN totp_step INTEGER NOT NULL DEFAULT 0;
CREATE TABLE deleted_disks (
    id BLOB PRIMARY KEY, name TEXT NOT NULL, storage TEXT NOT NULL REFERENCES storages(name),
    at INTEGER NOT NULL
) WITHOUT ROWID;
"#,
];

pub struct Db {
    conn: Mutex<Connection>,
}

impl Db {
    pub fn open(path: &Path) -> Result<Arc<Self>> {
        let conn = Connection::open(path)
            .with_context(|| format!("cannot open database {}", path.display()))?;
        Self::prepare(conn)
    }

    #[cfg(test)]
    pub fn in_memory() -> Arc<Self> {
        Self::prepare(Connection::open_in_memory().unwrap()).unwrap()
    }

    fn prepare(mut conn: Connection) -> Result<Arc<Self>> {
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        // A confirmed upload must survive a power failure, hence FULL.
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON;",
        )?;
        conn.set_prepared_statement_cache_capacity(128);
        migrate(&mut conn)?;
        Ok(Arc::new(Self { conn: Mutex::new(conn) }))
    }

    /// Runs `f` inside a transaction that is rolled back when it fails.
    pub fn tx<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// Runs a read-only query.
    pub fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        f(&self.conn.lock())
    }

    /// Like [`Db::tx`] without blocking the async runtime.
    pub async fn run<T: Send + 'static>(
        self: &Arc<Self>,
        f: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let db = self.clone();
        tokio::task::spawn_blocking(move || db.tx(f)).await?
    }
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let version = usize::try_from(version)?;
    if version > MIGRATIONS.len() {
        bail!("the database was created by a newer version of Dyskova");
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(version) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql).with_context(|| format!("database upgrade {} failed", i + 1))?;
        tx.pragma_update(None, "user_version", i as i64 + 1)?;
        tx.commit()?;
    }
    Ok(())
}

pub fn get_meta(conn: &Connection, key: &str) -> Result<Option<Vec<u8>>> {
    Ok(conn
        .prepare_cached("SELECT value FROM meta WHERE key = ?1")?
        .query_row([key], |r| r.get(0))
        .optional()?)
}

pub fn set_meta(conn: &Connection, key: &str, value: &[u8]) -> Result<()> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Increases a counter that tells running services to reload something.
pub fn bump(conn: &Connection, key: &str) -> Result<()> {
    let next = get_meta(conn, key)?.map_or(0, |v| counter(&v)).wrapping_add(1);
    set_meta(conn, key, &next.to_le_bytes())
}

pub fn counter(raw: &[u8]) -> u64 {
    raw.try_into().map_or(0, u64::from_le_bytes)
}
