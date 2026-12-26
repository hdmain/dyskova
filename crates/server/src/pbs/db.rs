//! Tables of the backups. Everything runs in the transaction of the caller.

use super::format::{self, Digest, Index};
use anyhow::{Context, Result, bail};
use dyskova_common::ids::Id;
use dyskova_common::{now_secs, random_bytes};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::Value;
use std::collections::HashSet;

pub const MANIFEST: &str = "index.json.blob";

/// All backups of one machine.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Group {
    pub disk: Id,
    /// Namespace, empty for the main one.
    pub ns: String,
    /// `vm`, `ct` or `host`.
    pub kind: String,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub id: i64,
    pub group: Group,
    pub time: i64,
    pub owner: String,
    pub protected: bool,
    pub verified: Option<(i64, bool)>,
}

const COLUMNS: &str = "id, disk, ns, kind, name, time, owner, protected, verified_at, verified_ok";

fn read_snapshot(r: &Row<'_>) -> rusqlite::Result<Snapshot> {
    let checked: Option<i64> = r.get(8)?;
    Ok(Snapshot {
        id: r.get(0)?,
        group: Group { disk: Id(r.get(1)?), ns: r.get(2)?, kind: r.get(3)?, name: r.get(4)? },
        time: r.get(5)?,
        owner: r.get(6)?,
        protected: r.get(7)?,
        verified: checked.zip(r.get(9)?),
    })
}

/// Snapshots of a disk, the newest first.
pub fn snapshots(c: &Connection, disk: Id, ns: Option<&str>) -> Result<Vec<Snapshot>> {
    let mut stmt = c.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM pbs_snapshots WHERE disk = ?1 AND (?2 IS NULL OR ns = ?2)
         ORDER BY time DESC, id DESC"
    ))?;
    let rows = stmt.query_map(params![disk.0, ns], read_snapshot)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Snapshots of a group, the newest first.
pub fn group_snapshots(c: &Connection, g: &Group) -> Result<Vec<Snapshot>> {
    let mut stmt = c.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM pbs_snapshots WHERE disk = ?1 AND ns = ?2 AND kind = ?3
         AND name = ?4 ORDER BY time DESC"
    ))?;
    let rows = stmt.query_map(params![g.disk.0, g.ns, g.kind, g.name], read_snapshot)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn snapshot_by_id(c: &Connection, id: i64) -> Result<Option<Snapshot>> {
    let sql = format!("SELECT {COLUMNS} FROM pbs_snapshots WHERE id = ?1");
    Ok(c.prepare_cached(&sql)?.query_row([id], read_snapshot).optional()?)
}

pub fn protect(c: &Connection, id: i64, protected: bool) -> Result<()> {
    c.execute("UPDATE pbs_snapshots SET protected = ?2 WHERE id = ?1", params![id, protected])?;
    Ok(())
}

/// Marks a disk whose chunks may contain some that no backup needs.
pub fn needs_check(c: &Connection, disk: Id) -> Result<()> {
    c.execute("INSERT OR IGNORE INTO pbs_unchecked VALUES (?1)", [disk.0])?;
    Ok(())
}

pub fn delete(c: &Connection, snapshot: &Snapshot) -> Result<()> {
    c.execute("DELETE FROM pbs_snapshots WHERE id = ?1", [snapshot.id])?;
    needs_check(c, snapshot.group.disk)
}

// ----- namespaces -------------------------------------------------------------

pub fn namespaces(c: &Connection, disk: Id) -> Result<Vec<String>> {
    let mut stmt =
        c.prepare_cached("SELECT name FROM pbs_namespaces WHERE disk = ?1 ORDER BY name")?;
    let rows = stmt.query_map([disk.0], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn has_namespace(c: &Connection, disk: Id, ns: &str) -> Result<bool> {
    Ok(ns.is_empty() || namespaces(c, disk)?.iter().any(|n| n == ns))
}

pub fn add_namespace(c: &Connection, disk: Id, ns: &str) -> Result<()> {
    if let Some((parent, _)) = ns.rsplit_once('/')
        && !has_namespace(c, disk, parent)?
    {
        bail!("the namespace {parent:?} does not exist");
    }
    c.execute("INSERT INTO pbs_namespaces VALUES (?1, ?2)", params![disk.0, ns])
        .context("this namespace exists already")?;
    Ok(())
}

/// Whether `ns` is `parent` or somewhere below it.
pub fn is_below(ns: &str, parent: &str) -> bool {
    parent.is_empty() || ns.strip_prefix(parent).is_some_and(|r| r.is_empty() || r.starts_with('/'))
}

// ----- files ------------------------------------------------------------------

/// A file of a snapshot. Indexes are kept as numbers of chunks.
pub struct FileRow {
    pub name: String,
    pub size: u64,
    pub uuid: [u8; 16],
    pub created_at: i64,
    pub content: Vec<u8>,
    /// Ends of the chunks of a dynamic index.
    pub ends: Option<Vec<u8>>,
}

impl FileRow {
    pub fn blob(name: &str, raw: Vec<u8>) -> Self {
        Self {
            name: name.to_owned(),
            size: raw.len() as u64,
            uuid: random_bytes(),
            created_at: now_secs(),
            content: raw,
            ends: None,
        }
    }

    pub fn is_index(&self) -> bool {
        is_index(&self.name)
    }
}

pub fn is_index(name: &str) -> bool {
    name.ends_with(".fidx") || name.ends_with(".didx")
}

pub fn file(c: &Connection, snapshot: i64, name: &str) -> Result<Option<FileRow>> {
    Ok(c.prepare_cached(
        "SELECT size, uuid, created_at, content, sizes FROM pbs_files
         WHERE snapshot = ?1 AND name = ?2",
    )?
    .query_row(params![snapshot, name], |r| {
        Ok(FileRow {
            name: name.to_owned(),
            size: r.get::<_, i64>(0)? as u64,
            uuid: r.get(1)?,
            created_at: r.get(2)?,
            content: r.get(3)?,
            ends: r.get(4)?,
        })
    })
    .optional()?)
}

pub fn file_list(c: &Connection, snapshot: i64) -> Result<Vec<(String, u64)>> {
    let mut stmt =
        c.prepare_cached("SELECT name, size FROM pbs_files WHERE snapshot = ?1 ORDER BY name")?;
    let rows = stmt.query_map([snapshot], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn save_file(c: &Connection, snapshot: i64, f: &FileRow) -> Result<()> {
    c.prepare_cached("INSERT OR REPLACE INTO pbs_files VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")?
        .execute(params![
            snapshot,
            f.name,
            f.size as i64,
            f.uuid,
            f.created_at,
            f.content,
            f.ends
        ])?;
    Ok(())
}

/// The description of a snapshot that its client wrote.
pub fn manifest(c: &Connection, snapshot: i64) -> Result<Value> {
    let file = file(c, snapshot, MANIFEST)?.context("the backup has no manifest")?;
    parse_manifest(&file.content)
}

pub fn parse_manifest(raw: &[u8]) -> Result<Value> {
    let text = format::open_blob(raw)?.context("the manifest is encrypted")?;
    let value: Value = serde_json::from_slice(&text).context("the manifest is not valid")?;
    if !value["files"].is_array() {
        bail!("the manifest is not valid");
    }
    Ok(value)
}

/// Changes the part of the manifest that is not signed by the client.
pub fn change_manifest(c: &Connection, snapshot: i64, key: &str, value: Value) -> Result<()> {
    let mut all = manifest(c, snapshot)?;
    if !all["unprotected"].is_object() {
        all["unprotected"] = serde_json::json!({});
    }
    all["unprotected"][key] = value;
    let blob = format::make_blob(serde_json::to_string_pretty(&all)?.as_bytes());
    save_file(c, snapshot, &FileRow::blob(MANIFEST, blob))
}

// ----- chunks -----------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct Chunk {
    pub id: i64,
    pub size: u32,
    pub damaged: bool,
}

pub fn chunk(c: &Connection, disk: Id, digest: &Digest) -> Result<Option<Chunk>> {
    Ok(c.prepare_cached(
        "SELECT id, size, damaged FROM pbs_chunks WHERE disk = ?1 AND digest = ?2",
    )?
    .query_row(params![disk.0, digest], |r| {
        Ok(Chunk { id: r.get(0)?, size: r.get(1)?, damaged: r.get(2)? })
    })
    .optional()?)
}

pub fn chunk_by_id(c: &Connection, id: i64) -> Result<Option<(Digest, u32)>> {
    Ok(c.prepare_cached("SELECT digest, size FROM pbs_chunks WHERE id = ?1")?
        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?)
}

/// Records a chunk that is in the storage now.
pub fn save_chunk(
    c: &Connection,
    disk: Id,
    digest: &Digest,
    size: u32,
    stored: usize,
) -> Result<i64> {
    Ok(c.prepare_cached(
        "INSERT INTO pbs_chunks (disk, digest, size, stored) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (disk, digest) DO UPDATE SET size = excluded.size, stored = excluded.stored,
             orphaned_at = NULL, damaged = 0
         RETURNING id",
    )?
    .query_row(params![disk.0, digest, size, stored as i64], |r| r.get(0))?)
}

/// Takes a chunk back into use.
pub fn keep_chunk(c: &Connection, id: i64) -> Result<bool> {
    let known = c
        .prepare_cached("SELECT orphaned_at IS NOT NULL FROM pbs_chunks WHERE id = ?1")?
        .query_row([id], |r| r.get::<_, bool>(0))
        .optional()?;
    if known == Some(true) {
        c.prepare_cached("UPDATE pbs_chunks SET orphaned_at = NULL WHERE id = ?1")?
            .execute([id])?;
    }
    Ok(known.is_some())
}

/// Adds the numbers of all chunks that the backups of a disk need.
pub fn chunks_in_use(c: &Connection, disk: Id, into: &mut HashSet<i64>) -> Result<()> {
    let mut stmt = c.prepare_cached(
        "SELECT f.content FROM pbs_files f JOIN pbs_snapshots s ON s.id = f.snapshot
         WHERE s.disk = ?1 AND (f.name LIKE '%.fidx' OR f.name LIKE '%.didx')",
    )?;
    let mut rows = stmt.query([disk.0])?;
    while let Some(row) = rows.next()? {
        into.extend(format::unpack(row.get_ref(0)?.as_blob()?)?);
    }
    Ok(())
}

/// Finds chunks that nothing needs any more. They are deleted later.
pub fn mark_unused(c: &Connection, disk: Id, used: &HashSet<i64>) -> Result<usize> {
    let mut stmt =
        c.prepare_cached("SELECT id FROM pbs_chunks WHERE disk = ?1 AND orphaned_at IS NULL")?;
    let ids = stmt.query_map([disk.0], |r| r.get(0))?.collect::<rusqlite::Result<Vec<i64>>>()?;
    let mut mark = c.prepare_cached("UPDATE pbs_chunks SET orphaned_at = ?2 WHERE id = ?1")?;
    let (mut count, now) = (0, now_secs());
    for id in ids.into_iter().filter(|id| !used.contains(id)) {
        count += mark.execute(params![id, now])?;
    }
    Ok(count)
}

pub fn unused_since(c: &Connection, before: i64) -> Result<Vec<(Id, Digest)>> {
    let mut stmt =
        c.prepare_cached("SELECT disk, digest FROM pbs_chunks WHERE orphaned_at <= ?1")?;
    let rows = stmt.query_map([before], |r| Ok((Id(r.get(0)?), r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Turns the numbers of an index back into digests.
pub fn resolve(f: &FileRow, chunks: Vec<(Digest, u32)>) -> Result<Index> {
    match &f.ends {
        None => {
            Ok(Index::Fixed { size: f.size, chunks: chunks.into_iter().map(|c| c.0).collect() })
        }
        Some(ends) => {
            let ends = format::unpack(ends)?;
            if ends.len() != chunks.len() {
                bail!("a stored index is damaged");
            }
            let chunks = ends.into_iter().zip(chunks).map(|(end, c)| (end as u64, c.0)).collect();
            Ok(Index::Dynamic { chunks })
        }
    }
}

// ----- access -----------------------------------------------------------------

/// Bytes that the backups on a disk take.
pub fn usage(c: &Connection, disk: Id) -> Result<i64> {
    let sql = "SELECT bytes FROM pbs_usage WHERE disk = ?1";
    let bytes = c.prepare_cached(sql)?.query_row([disk.0], |r| r.get(0)).optional()?;
    Ok(bytes.unwrap_or(0))
}

/// Characters that Proxmox allows in most names.
pub fn is_safe_name(name: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    name.starts_with(word)
        && name.len() <= 64
        && name.chars().all(|c| word(c) || c == '.' || c == '-')
}

/// Name under which Proxmox sees a disk.
pub fn datastore_name(disk: Id, name: &str) -> String {
    if is_safe_name(name) {
        return name.to_owned();
    }
    let clean = |c: char| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' };
    let clean: String = name.chars().map(clean).collect();
    let clean = clean.trim_start_matches(['.', '-']);
    format!("{}-{}", if clean.is_empty() { "disk" } else { clean }, &disk.to_string()[..6])
}

/// Disks that a person may use, with their names as datastores.
pub fn datastores(c: &Connection, user: Id) -> Result<Vec<(Id, String)>> {
    let mut stmt = c.prepare_cached(
        "SELECT id, name FROM disks WHERE owner = ?1
             OR id IN (SELECT disk FROM disk_access WHERE user_id = ?1) ORDER BY name",
    )?;
    let rows = stmt.query_map([user.0], |r| Ok((Id(r.get(0)?), r.get::<_, String>(1)?)))?;
    rows.map(|r| r.map(|(id, name)| (id, datastore_name(id, &name))).map_err(Into::into)).collect()
}

pub fn create_token(c: &Connection, user: Id, name: &str) -> Result<String> {
    if !is_safe_name(name) {
        bail!(
            "a token name has up to 64 letters without accents, digits or . _ - and starts with a letter or digit"
        );
    }
    let secret = hex::encode(random_bytes::<32>());
    c.execute(
        "INSERT INTO pbs_tokens (name, user_id, token_hash, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![name, user.0, blake3::hash(secret.as_bytes()).as_bytes(), now_secs()],
    )
    .context("a token with this name exists already")?;
    Ok(secret)
}

/// Checks a token and returns its owner. `login` is `user@pbs!token`.
pub fn check_token(c: &Connection, login: &str, secret: &str, from: &str) -> Result<Option<Id>> {
    use subtle::ConstantTimeEq;
    let Some((user, token)) = login.rsplit_once('!') else { return Ok(None) };
    let Some((user, _realm)) = user.rsplit_once('@') else { return Ok(None) };
    let found = c
        .prepare_cached(
            "SELECT u.id, t.token_hash, COALESCE(t.last_used, 0) FROM pbs_tokens t
             JOIN users u ON u.id = t.user_id
             WHERE t.name = ?1 AND u.name = ?2 AND u.disabled = 0",
        )?
        .query_row([token, user], |r| {
            Ok((Id(r.get(0)?), r.get::<_, [u8; 32]>(1)?, r.get::<_, i64>(2)?))
        })
        .optional()?;
    let Some((user, hash, used)) = found else { return Ok(None) };
    if !bool::from(hash.ct_eq(blake3::hash(secret.as_bytes()).as_bytes())) {
        return Ok(None);
    }
    // Proxmox asks for the state every few seconds, which is not worth a write each time.
    if now_secs() - used >= 60 {
        c.execute(
            "UPDATE pbs_tokens SET last_used = ?2, last_addr = ?3 WHERE name = ?1",
            params![token, now_secs(), from],
        )?;
    }
    Ok(Some(user))
}
