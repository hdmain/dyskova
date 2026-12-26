//! The file tree of every disk: operations, conflicts, trash and change feed.
//!
//! All functions work on an open transaction, so an operation is either
//! applied completely or not at all.

use anyhow::{Context, Result, bail};
use dyskova_common::ids::{ChunkHash, Id};
use dyskova_common::names;
use dyskova_common::proto::{
    ChunkList, DiskInfo, Kind, NodeInfo, NumberedOp, Op, OpResult, TrashEntry,
};
use dyskova_common::{CHUNK_SIZE, chunk_count, now_ns, now_secs};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::collections::HashSet;
use time::OffsetDateTime;

const COLUMNS: &str =
    "id, parent, name, kind, mode, mtime, size, content_rev, seq, target, deleted_at, purged";
/// Upper bound for manifest entries in one page of the change feed.
const PAGE_CHUNKS: usize = 200_000;
const PAGE_NODES: usize = 1000;

struct Node {
    info: NodeInfo,
    purged: bool,
}

fn blob_id(row: &Row<'_>, idx: usize) -> rusqlite::Result<Id> {
    row.get::<_, [u8; 16]>(idx).map(Id)
}

fn read_node(row: &Row<'_>) -> rusqlite::Result<Node> {
    Ok(Node {
        info: NodeInfo {
            id: blob_id(row, 0)?,
            parent: blob_id(row, 1)?,
            name: row.get(2)?,
            kind: Kind::from_i64(row.get(3)?),
            mode: row.get(4)?,
            mtime_ns: row.get(5)?,
            size: row.get::<_, i64>(6)? as u64,
            content_rev: row.get::<_, i64>(7)? as u64,
            seq: row.get::<_, i64>(8)? as u64,
            target: row.get(9)?,
            deleted: row.get::<_, Option<i64>>(10)?.is_some(),
            chunks: None,
        },
        purged: row.get(11)?,
    })
}

fn find(c: &Connection, disk: Id, id: Id) -> Result<Option<Node>> {
    Ok(c.prepare_cached(&format!("SELECT {COLUMNS} FROM nodes WHERE disk = ?1 AND id = ?2"))?
        .query_row(params![disk.0, id.0], read_node)
        .optional()?)
}

fn child(c: &Connection, disk: Id, parent: Id, name: &str) -> Result<Option<NodeInfo>> {
    Ok(c.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM nodes
         WHERE disk = ?1 AND parent = ?2 AND name = ?3 AND deleted_at IS NULL"
    ))?
    .query_row(params![disk.0, parent.0, name], read_node)
    .optional()?
    .map(|n| n.info))
}

fn has_children(c: &Connection, disk: Id, id: Id) -> Result<bool> {
    Ok(c.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM nodes WHERE disk = ?1 AND parent = ?2 AND deleted_at IS NULL)",
    )?
    .query_row(params![disk.0, id.0], |r| r.get(0))?)
}

pub fn chunk_list(c: &Connection, disk: Id, id: Id) -> Result<ChunkList> {
    let mut stmt = c.prepare_cached(
        "SELECT hash FROM node_chunks WHERE disk = ?1 AND node = ?2 ORDER BY idx",
    )?;
    let rows = stmt.query_map(params![disk.0, id.0], |r| {
        Ok(r.get::<_, Option<[u8; 32]>>(0)?.map(ChunkHash))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Full state of a node including its manifest.
pub fn node_full(c: &Connection, disk: Id, id: Id) -> Result<Option<NodeInfo>> {
    let Some(node) = find(c, disk, id)? else { return Ok(None) };
    let mut info = node.info;
    if info.kind == Kind::File {
        info.chunks = Some(chunk_list(c, disk, id)?);
    }
    Ok(Some(info))
}

fn next_seq(c: &Connection, disk: Id) -> Result<i64> {
    c.prepare_cached("UPDATE disks SET seq = seq + 1 WHERE id = ?1 RETURNING seq")?
        .query_row([disk.0], |r| r.get(0))
        .optional()?
        .context("the disk does not exist")
}

fn touch(c: &Connection, disk: Id, id: Id) -> Result<()> {
    let seq = next_seq(c, disk)?;
    c.prepare_cached("UPDATE nodes SET seq = ?3 WHERE disk = ?1 AND id = ?2")?
        .execute(params![disk.0, id.0, seq])?;
    Ok(())
}

fn free_name(c: &Connection, disk: Id, parent: Id, name: &str, device: &str) -> Result<String> {
    if child(c, disk, parent, name)?.is_none() {
        return Ok(name.to_owned());
    }
    let now = OffsetDateTime::now_utc();
    for attempt in 0..10_000 {
        let candidate = names::conflict_name(name, device, now, attempt);
        if child(c, disk, parent, &candidate)?.is_none() {
            return Ok(candidate);
        }
    }
    bail!("no free name for a conflict copy")
}

fn path_of(c: &Connection, disk: Id, id: Id) -> Result<String> {
    let mut parts = Vec::new();
    let mut at = id;
    while at != Id::ROOT && parts.len() < 1024 {
        let Some(node) = find(c, disk, at)? else { break };
        parts.push(node.info.name);
        at = node.info.parent;
    }
    parts.reverse();
    Ok(format!("/{}", parts.join("/")))
}

/// Brings a deleted node back, together with its parent folders.
fn undelete(c: &Connection, disk: Id, node: &NodeInfo, device: &str) -> Result<()> {
    let parent = live_parent(c, disk, node.parent, device)?;
    let name = free_name(c, disk, parent, &node.name, device)?;
    let seq = next_seq(c, disk)?;
    c.execute(
        "UPDATE nodes SET parent = ?3, name = ?4, deleted_at = NULL, trash_path = NULL, seq = ?5
         WHERE disk = ?1 AND id = ?2",
        params![disk.0, node.id.0, parent.0, name, seq],
    )?;
    Ok(())
}

/// Finds a usable parent. Deleted folders are restored, because something in
/// them is still being used; if a folder is gone for good the root is used.
fn live_parent(c: &Connection, disk: Id, parent: Id, device: &str) -> Result<Id> {
    if parent == Id::ROOT {
        return Ok(parent);
    }
    match find(c, disk, parent)? {
        Some(n) if !n.purged && n.info.kind == Kind::Dir => {
            if n.info.deleted {
                undelete(c, disk, &n.info, device)?;
            }
            Ok(parent)
        }
        _ => Ok(Id::ROOT),
    }
}

fn trash(c: &Connection, disk: Id, id: Id) -> Result<()> {
    let path = path_of(c, disk, id)?;
    let seq = next_seq(c, disk)?;
    c.execute(
        "UPDATE nodes SET deleted_at = ?3, trash_path = ?4, seq = ?5 WHERE disk = ?1 AND id = ?2",
        params![disk.0, id.0, now_secs(), path, seq],
    )?;
    Ok(())
}

fn file_bytes(c: &Connection, disk: Id) -> Result<u64> {
    let bytes: i64 = c
        .prepare_cached(
            "SELECT COALESCE(SUM(size), 0) FROM nodes WHERE disk = ?1 AND deleted_at IS NULL",
        )?
        .query_row([disk.0], |r| r.get(0))?;
    Ok(bytes as u64)
}

/// Size of the files on a disk and of the Proxmox backups in it.
pub fn used_bytes(c: &Connection, disk: Id) -> Result<u64> {
    Ok(file_bytes(c, disk)? + crate::pbs::db::usage(c, disk)? as u64)
}

fn store_chunks(c: &Connection, disk: Id, id: Id, new: &ChunkList) -> Result<()> {
    let old = chunk_list(c, disk, id)?;
    let mut put = c.prepare_cached(
        "INSERT INTO node_chunks (disk, node, idx, hash) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (disk, node, idx) DO UPDATE SET hash = excluded.hash",
    )?;
    for (i, hash) in new.iter().enumerate() {
        if old.get(i) != Some(hash) {
            put.execute(params![disk.0, id.0, i as i64, hash.map(|h| h.0)])?;
        }
    }
    if old.len() > new.len() {
        c.execute(
            "DELETE FROM node_chunks WHERE disk = ?1 AND node = ?2 AND idx >= ?3",
            params![disk.0, id.0, new.len() as i64],
        )?;
    }
    Ok(())
}

fn applied(c: &Connection, disk: Id, id: Id) -> Result<OpResult> {
    let node = find(c, disk, id)?.context("the node vanished")?;
    Ok(OpResult::Applied(node.info))
}

fn insert(c: &Connection, disk: Id, node: &NodeInfo) -> Result<()> {
    let seq = next_seq(c, disk)?;
    c.prepare_cached(
        "INSERT INTO nodes (disk, id, parent, name, kind, mode, mtime, target, seq)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?
    .execute(params![
        disk.0,
        node.id.0,
        node.parent.0,
        node.name,
        node.kind.as_i64(),
        node.mode,
        node.mtime_ns,
        node.target,
        seq
    ])?;
    Ok(())
}

fn set_content(
    c: &Connection,
    disk: Id,
    id: Id,
    size: u64,
    mtime_ns: i64,
    chunks: &ChunkList,
) -> Result<()> {
    store_chunks(c, disk, id, chunks)?;
    let seq = next_seq(c, disk)?;
    c.execute(
        "UPDATE nodes SET size = ?3, mtime = ?4, content_rev = ?5, seq = ?5
         WHERE disk = ?1 AND id = ?2",
        params![disk.0, id.0, size as i64, mtime_ns, seq],
    )?;
    Ok(())
}

fn rejected(reason: &str, current: Option<NodeInfo>) -> OpResult {
    OpResult::Rejected { reason: reason.to_owned(), current }
}

/// Hashes of `chunks` that the disk does not store.
pub fn missing_chunks(c: &Connection, disk: Id, chunks: &ChunkList) -> Result<Vec<ChunkHash>> {
    let mut stmt =
        c.prepare_cached("SELECT EXISTS (SELECT 1 FROM chunks WHERE disk = ?1 AND hash = ?2)")?;
    let mut seen = HashSet::new();
    let mut missing = Vec::new();
    for hash in chunks.iter().flatten() {
        if seen.insert(*hash) && !stmt.query_row(params![disk.0, hash.0], |r| r.get(0))? {
            missing.push(*hash);
        }
    }
    Ok(missing)
}

fn apply(c: &Connection, disk: Id, device: &str, op: &Op) -> Result<OpResult> {
    match op {
        Op::Create { id, parent, name, kind, mode, mtime_ns, target } => {
            if *id == Id::ROOT || !names::is_valid(name) {
                return Ok(rejected("invalid name or id", None));
            }
            if find(c, disk, *id)?.is_some() {
                return applied(c, disk, *id);
            }
            let parent = live_parent(c, disk, *parent, device)?;
            if *kind == Kind::Dir
                && let Some(existing) = child(c, disk, parent, name)?
                && existing.kind == Kind::Dir
            {
                return Ok(OpResult::Merged(existing));
            }
            let node = NodeInfo {
                id: *id,
                parent,
                name: free_name(c, disk, parent, name, device)?,
                kind: *kind,
                mode: *mode,
                mtime_ns: *mtime_ns,
                size: 0,
                content_rev: 0,
                seq: 0,
                deleted: false,
                target: target.clone(),
                chunks: None,
            };
            insert(c, disk, &node)?;
            applied(c, disk, *id)
        }

        Op::Commit { id, base_rev, size, mtime_ns, chunks } => {
            if chunks.len() as u64 != chunk_count(*size) || *size > i64::MAX as u64 {
                return Ok(rejected("the manifest does not match the size", None));
            }
            let node = match find(c, disk, *id)? {
                Some(n) if !n.purged && n.info.kind == Kind::File => n.info,
                _ => return Ok(rejected("the file no longer exists", None)),
            };
            let missing = missing_chunks(c, disk, chunks)?;
            if !missing.is_empty() {
                return Ok(OpResult::MissingChunks(missing));
            }
            let limit: i64 =
                c.query_row("SELECT virtual_size FROM disks WHERE id = ?1", [disk.0], |r| {
                    r.get(0)
                })?;
            let same_base = node.content_rev == *base_rev;
            let replaced = if same_base && !node.deleted { node.size } else { 0 };
            let used = used_bytes(c, disk)? - replaced;
            if *size > replaced && used.saturating_add(*size) > limit as u64 {
                return Ok(OpResult::Retry("the virtual disk is full".into()));
            }
            if same_base {
                if node.deleted {
                    undelete(c, disk, &node, device)?;
                }
                set_content(c, disk, *id, *size, *mtime_ns, chunks)?;
                return applied(c, disk, *id);
            }
            if node.size == *size && chunk_list(c, disk, *id)? == *chunks {
                return applied(c, disk, *id);
            }
            let parent = live_parent(c, disk, node.parent, device)?;
            let copy = Id::random();
            // The original may be in the trash, so force a conflict name.
            let now = OffsetDateTime::now_utc();
            let wanted = names::conflict_name(&node.name, device, now, 0);
            let name = free_name(c, disk, parent, &wanted, device)?;
            insert(c, disk, &NodeInfo { id: copy, parent, name, ..node })?;
            set_content(c, disk, copy, *size, *mtime_ns, chunks)?;
            let copy = find(c, disk, copy)?.context("the conflict copy vanished")?.info;
            let current = node_full(c, disk, *id)?.context("the original vanished")?;
            Ok(OpResult::Conflict { copy, current })
        }

        Op::SetMeta { id, mode, mtime_ns } => {
            let changed = c.execute(
                "UPDATE nodes SET mode = COALESCE(?3, mode), mtime = COALESCE(?4, mtime)
                 WHERE disk = ?1 AND id = ?2 AND purged = 0",
                params![disk.0, id.0, mode, mtime_ns],
            )?;
            if changed == 0 {
                return Ok(rejected("the node no longer exists", None));
            }
            touch(c, disk, *id)?;
            applied(c, disk, *id)
        }

        Op::Rename { id, parent, name, replace } => {
            if *id == Id::ROOT || !names::is_valid(name) {
                return Ok(rejected("invalid name or id", None));
            }
            let node = match find(c, disk, *id)? {
                Some(n) if !n.purged => n.info,
                _ => return Ok(rejected("the node no longer exists", None)),
            };
            if node.deleted {
                return Ok(rejected("the node was deleted on another device", Some(node)));
            }
            let parent = live_parent(c, disk, *parent, device)?;
            let mut at = parent;
            while at != Id::ROOT {
                if at == *id {
                    let current = node_full(c, disk, *id)?;
                    return Ok(rejected("a folder cannot be moved into itself", current));
                }
                at = find(c, disk, at)?.map_or(Id::ROOT, |n| n.info.parent);
            }
            if node.parent == parent && node.name == *name {
                return Ok(OpResult::Applied(node));
            }
            if let Some(occupant) = child(c, disk, parent, name)?
                && Some(occupant.id) == *replace
                && occupant.id != *id
                && !(occupant.kind == Kind::Dir && has_children(c, disk, occupant.id)?)
            {
                trash(c, disk, occupant.id)?;
            }
            let name = free_name(c, disk, parent, name, device)?;
            let seq = next_seq(c, disk)?;
            c.execute(
                "UPDATE nodes SET parent = ?3, name = ?4, seq = ?5 WHERE disk = ?1 AND id = ?2",
                params![disk.0, id.0, parent.0, name, seq],
            )?;
            applied(c, disk, *id)
        }

        Op::Delete { id, base_rev } => {
            let node = match find(c, disk, *id)? {
                Some(n) if *id != Id::ROOT && !n.purged => n.info,
                _ => return Ok(rejected("the node no longer exists", None)),
            };
            if node.deleted {
                return Ok(OpResult::Applied(node));
            }
            if node.kind == Kind::File && node.content_rev != *base_rev {
                let current = node_full(c, disk, *id)?;
                return Ok(rejected("the file was changed on another device", current));
            }
            if node.kind == Kind::Dir && has_children(c, disk, *id)? {
                return Ok(rejected("another device added files to the folder", Some(node)));
            }
            trash(c, disk, *id)?;
            applied(c, disk, *id)
        }
    }
}

/// Finds a folder or creates it.
pub fn folder(
    c: &Connection,
    disk: Id,
    parent: Id,
    name: &str,
    mode: u32,
    device: &str,
) -> Result<Id> {
    if let Some(found) = child(c, disk, parent, name)? {
        if found.kind != Kind::Dir {
            bail!("{name:?} is a file on the disk, not a folder");
        }
        return Ok(found.id);
    }
    let op = Op::Create {
        id: Id::random(),
        parent,
        name: name.to_owned(),
        kind: Kind::Dir,
        mode,
        mtime_ns: now_ns(),
        target: None,
    };
    match apply(c, disk, device, &op)? {
        OpResult::Applied(node) | OpResult::Merged(node) => Ok(node.id),
        other => bail!("the folder {name:?} was not created: {other:?}"),
    }
}

/// Adds a file whose chunks are stored. An equal file is left alone, and a different one with
/// the same name stays as well. Returns nothing if the disk is full.
#[expect(clippy::too_many_arguments)]
pub fn add_file(
    c: &Connection,
    disk: Id,
    parent: Id,
    name: &str,
    size: u64,
    chunks: &ChunkList,
    mode: u32,
    mtime_ns: i64,
    device: &str,
) -> Result<Option<NodeInfo>> {
    if let Some(found) = child(c, disk, parent, name)?
        && found.kind == Kind::File
        && found.size == size
        && chunk_list(c, disk, found.id)? == *chunks
    {
        return Ok(Some(found));
    }
    let (id, name) = (Id::random(), name.to_owned());
    let kind = Kind::File;
    let create = Op::Create { id, parent, name, kind, mode, mtime_ns, target: None };
    let created = apply(c, disk, device, &create)?;
    if !matches!(created, OpResult::Applied(_)) {
        bail!("the file was not created: {created:?}");
    }
    let commit = Op::Commit { id, base_rev: 0, size, mtime_ns, chunks: chunks.clone() };
    match apply(c, disk, device, &commit)? {
        OpResult::Applied(node) => Ok(Some(node)),
        OpResult::Retry(_) => Ok(None),
        other => bail!("the file was not stored: {other:?}"),
    }
}

/// Applies one operation exactly once, even when the client sends it again
/// because the answer got lost.
pub fn apply_once(
    c: &Connection,
    disk: Id,
    device: Id,
    device_name: &str,
    op: &NumberedOp,
) -> Result<OpResult> {
    let key = params![device.0, disk.0, op.op_id as i64];
    let known: Option<Vec<u8>> = c
        .prepare_cached(
            "SELECT result FROM applied_ops WHERE device = ?1 AND disk = ?2 AND op_id = ?3",
        )?
        .query_row(key, |r| r.get(0))
        .optional()?;
    if let Some(raw) = known {
        return Ok(postcard::from_bytes(&raw)?);
    }
    let result = apply(c, disk, device_name, &op.op)?;
    if matches!(result, OpResult::MissingChunks(_) | OpResult::Retry(_)) {
        return Ok(result);
    }
    if let Op::Commit { chunks, .. } = &op.op {
        let mut drop_lease =
            c.prepare_cached("DELETE FROM leases WHERE disk = ?1 AND hash = ?2 AND device = ?3")?;
        for hash in chunks.iter().flatten() {
            drop_lease.execute(params![disk.0, hash.0, device.0])?;
        }
    }
    // The client sends operations in order, so older answers are not needed.
    c.prepare_cached(
        "DELETE FROM applied_ops WHERE device = ?1 AND disk = ?2 AND op_id < ?3 - 1000",
    )?
    .execute(key)?;
    c.prepare_cached(
        "INSERT INTO applied_ops (device, disk, op_id, result) VALUES (?1, ?2, ?3, ?4)",
    )?
    .execute(params![device.0, disk.0, op.op_id as i64, postcard::to_stdvec(&result)?])?;
    Ok(result)
}

/// One page of nodes changed after `since`.
pub fn changes(c: &Connection, disk: Id, since: u64) -> Result<(Vec<NodeInfo>, u64, bool)> {
    let mut stmt = c.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM nodes WHERE disk = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3"
    ))?;
    let rows = stmt.query_map(params![disk.0, since as i64, PAGE_NODES as i64 + 1], read_node)?;
    let (mut out, mut budget, mut next) = (Vec::new(), PAGE_CHUNKS, since);
    for row in rows {
        if out.len() == PAGE_NODES || budget == 0 {
            return Ok((out, next, true));
        }
        let mut info = row?.info;
        if info.kind == Kind::File && !info.deleted && info.content_rev > since {
            let list = chunk_list(c, disk, info.id)?;
            budget = budget.saturating_sub(list.len());
            info.chunks = Some(list);
        }
        next = info.seq;
        out.push(info);
    }
    Ok((out, next, false))
}

pub fn disk_seq(c: &Connection, disk: Id) -> Result<u64> {
    let seq: i64 = c.query_row("SELECT seq FROM disks WHERE id = ?1", [disk.0], |r| r.get(0))?;
    Ok(seq as u64)
}

/// Disks a user may open.
pub fn disks_for_user(c: &Connection, user: Id) -> Result<Vec<DiskInfo>> {
    let mut stmt = c.prepare_cached(
        "SELECT id, name, virtual_size, COALESCE((SELECT bytes FROM pbs_usage WHERE disk = id), 0)
         FROM disks WHERE owner = ?1 OR id IN (SELECT disk FROM disk_access WHERE user_id = ?1) ORDER BY name",
    )?;
    let mut disks = stmt
        .query_map([user.0], |r| {
            // Devices do not know the Proxmox backups, only that they leave less room.
            let (size, backups): (i64, i64) = (r.get(2)?, r.get(3)?);
            Ok(DiskInfo {
                id: blob_id(r, 0)?,
                name: r.get(1)?,
                virtual_size: (size - backups).max(0) as u64,
                used: 0,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for disk in &mut disks {
        disk.used = file_bytes(c, disk.id)?;
    }
    Ok(disks)
}

pub fn disk_by_name(c: &Connection, name: &str) -> Result<Id> {
    c.query_row("SELECT id FROM disks WHERE name = ?1", [name], |r| blob_id(r, 0))
        .optional()?
        .with_context(|| format!("disk {name:?} does not exist"))
}

pub fn disk_chunks(c: &Connection, disk: Id) -> Result<Vec<ChunkHash>> {
    let mut stmt = c.prepare("SELECT hash FROM chunks WHERE disk = ?1")?;
    let rows = stmt.query_map([disk.0], |r| Ok(ChunkHash(r.get(0)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn may_access(c: &Connection, disk: Id, user: Id) -> Result<bool> {
    Ok(c.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM disks WHERE id = ?1 AND (owner = ?2
         OR EXISTS (SELECT 1 FROM disk_access WHERE disk = ?1 AND user_id = ?2)))",
    )?
    .query_row(params![disk.0, user.0], |r| r.get(0))?)
}

pub fn trash_list(c: &Connection, disk: Id, trash_days: u32) -> Result<Vec<TrashEntry>> {
    let mut stmt = c.prepare_cached(
        "SELECT id, COALESCE(trash_path, name), size, deleted_at FROM nodes
         WHERE disk = ?1 AND deleted_at IS NOT NULL AND purged = 0 AND kind != 1
         ORDER BY deleted_at DESC, trash_path",
    )?;
    let rows = stmt.query_map([disk.0], |r| {
        let deleted_at: i64 = r.get(3)?;
        Ok(TrashEntry {
            id: blob_id(r, 0)?,
            path: r.get(1)?,
            size: r.get::<_, i64>(2)? as u64,
            deleted_at,
            expires_at: deleted_at + i64::from(trash_days) * 86_400,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Restores a file from the trash. Returns false when it is not there.
pub fn trash_restore(c: &Connection, disk: Id, id: Id) -> Result<bool> {
    match find(c, disk, id)? {
        Some(n) if n.info.deleted && !n.purged => {
            undelete(c, disk, &n.info, "restored")?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn purge(c: &Connection, disk: Id, id: Id) -> Result<()> {
    c.execute("DELETE FROM node_chunks WHERE disk = ?1 AND node = ?2", params![disk.0, id.0])?;
    // The row stays as a tombstone, so devices that were offline learn about
    // the deletion. It keeps no name.
    c.execute(
        "UPDATE nodes SET purged = 1, name = '', trash_path = NULL, size = 0, target = NULL
         WHERE disk = ?1 AND id = ?2",
        params![disk.0, id.0],
    )?;
    Ok(())
}

/// Permanently removes trash older than the limit. Returns the number of nodes.
pub fn purge_expired(c: &Connection, trash_days: u32) -> Result<usize> {
    let limit = now_secs() - i64::from(trash_days) * 86_400;
    let mut stmt = c.prepare_cached(
        "SELECT disk, id FROM nodes WHERE deleted_at IS NOT NULL AND purged = 0 AND deleted_at <= ?1",
    )?;
    let old = stmt
        .query_map([limit], |r| Ok((blob_id(r, 0)?, blob_id(r, 1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (disk, id) in &old {
        purge(c, *disk, *id)?;
    }
    Ok(old.len())
}

/// Removes one entry, or everything, from the trash of a disk right now.
pub fn trash_empty(c: &Connection, disk: Id, only: Option<Id>) -> Result<usize> {
    let mut stmt = c.prepare_cached(
        "SELECT id FROM nodes WHERE disk = ?1 AND deleted_at IS NOT NULL AND purged = 0
         AND (?2 IS NULL OR id = ?2)",
    )?;
    let ids = stmt
        .query_map(params![disk.0, only.map(|i| i.0)], |r| blob_id(r, 0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in &ids {
        purge(c, disk, *id)?;
    }
    Ok(ids.len())
}

/// Marks unused chunks and returns those that were already unused at `before`.
pub fn collect_garbage(c: &Connection, before: i64) -> Result<Vec<(Id, ChunkHash)>> {
    const UNUSED: &str = "NOT EXISTS (SELECT 1 FROM node_chunks n
             WHERE n.disk = chunks.disk AND n.hash = chunks.hash)
         AND NOT EXISTS (SELECT 1 FROM leases l JOIN devices d ON d.id = l.device
             WHERE l.disk = chunks.disk AND l.hash = chunks.hash AND d.revoked = 0)
         AND NOT EXISTS (SELECT 1 FROM upload_chunks p
             WHERE p.disk = chunks.disk AND p.hash = chunks.hash)";
    c.execute(
        &format!(
            "UPDATE chunks SET orphaned_at = NULL WHERE orphaned_at IS NOT NULL AND NOT ({UNUSED})"
        ),
        [],
    )?;
    c.execute(
        &format!("UPDATE chunks SET orphaned_at = ?1 WHERE orphaned_at IS NULL AND {UNUSED}"),
        [now_secs()],
    )?;
    let mut stmt = c.prepare_cached("SELECT disk, hash FROM chunks WHERE orphaned_at <= ?1")?;
    let rows = stmt.query_map([before], |r| Ok((blob_id(r, 0)?, ChunkHash(r.get(1)?))))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Forgets a chunk if it is still unused. Must be called with its lock held.
pub fn forget_orphan(c: &Connection, disk: Id, hash: ChunkHash) -> Result<bool> {
    Ok(c.execute(
        "DELETE FROM chunks WHERE disk = ?1 AND hash = ?2 AND orphaned_at IS NOT NULL
         AND NOT EXISTS (SELECT 1 FROM node_chunks WHERE disk = ?1 AND hash = ?2)
         AND NOT EXISTS (SELECT 1 FROM upload_chunks WHERE disk = ?1 AND hash = ?2)",
        params![disk.0, hash.0],
    )? > 0)
}

pub fn chunk_size(c: &Connection, disk: Id, hash: ChunkHash) -> Result<Option<usize>> {
    Ok(c.prepare_cached("SELECT size FROM chunks WHERE disk = ?1 AND hash = ?2")?
        .query_row(params![disk.0, hash.0], |r| r.get::<_, i64>(0))
        .optional()?
        .map(|s| s as usize))
}

/// Records a stored chunk and protects it from garbage collection until the
/// device committed the file it belongs to.
pub fn record_chunk(
    c: &Connection,
    disk: Id,
    hash: ChunkHash,
    size: usize,
    device: Option<Id>,
) -> Result<()> {
    if size == 0 || size > CHUNK_SIZE {
        bail!("invalid chunk size");
    }
    c.prepare_cached(
        "INSERT INTO chunks (disk, hash, size, created_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (disk, hash) DO UPDATE SET orphaned_at = NULL",
    )?
    .execute(params![disk.0, hash.0, size as i64, now_secs()])?;
    if let Some(device) = device {
        c.prepare_cached("INSERT OR IGNORE INTO leases (disk, hash, device) VALUES (?1, ?2, ?3)")?
            .execute(params![disk.0, hash.0, device.0])?;
    }
    Ok(())
}

pub fn check_disk_values(name: &str, virtual_size: u64) -> Result<()> {
    if name.trim().is_empty() || name.len() > 64 {
        bail!("the disk name must have 1 to 64 characters");
    }
    if virtual_size < CHUNK_SIZE as u64 || virtual_size > i64::MAX as u64 {
        bail!("the virtual size is out of range");
    }
    Ok(())
}

pub fn create_disk(
    c: &Connection,
    name: &str,
    owner: Id,
    storage: &str,
    virtual_size: u64,
) -> Result<Id> {
    check_disk_values(name, virtual_size)?;
    let id = Id::random();
    c.execute(
        "INSERT INTO disks (id, name, owner, storage, virtual_size, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![id.0, name.trim(), owner.0, storage, virtual_size as i64, now_secs()],
    )
    .context("the disk could not be created; is the name taken or the storage missing?")?;
    let root = NodeInfo {
        id: Id::ROOT,
        parent: Id::ROOT,
        name: String::new(),
        kind: Kind::Dir,
        mode: 0o755,
        mtime_ns: now_ns(),
        size: 0,
        content_rev: 0,
        seq: 0,
        deleted: false,
        target: None,
        chunks: None,
    };
    insert(c, id, &root)?;
    Ok(id)
}

/// Removes a disk with all its files. Its objects are deleted later.
pub fn delete_disk(c: &Connection, disk: Id) -> Result<()> {
    let changed = c.execute(
        "INSERT INTO deleted_disks (id, name, storage, at)
         SELECT id, name, storage, ?2 FROM disks WHERE id = ?1",
        params![disk.0, now_secs()],
    )?;
    if changed == 0 {
        bail!("the disk does not exist");
    }
    c.execute("DELETE FROM disks WHERE id = ?1", [disk.0])?;
    Ok(())
}

/// Disks deleted before `before`, with the storage that still has their objects.
pub fn deleted_disks(c: &Connection, before: i64) -> Result<Vec<(Id, String)>> {
    let mut stmt = c.prepare_cached("SELECT id, storage FROM deleted_disks WHERE at <= ?1")?;
    let rows = stmt.query_map([before], |r| Ok((blob_id(r, 0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
