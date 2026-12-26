//! Background work: uploading chunks, sending the queue, receiving changes.

use crate::engine::{Engine, Invalidate, heavy, sync_dir};
use crate::error::{FsError, FsResult};
use crate::remote::ServerError;
use crate::store::{Inner, Node, OpKind, QueuedOp, ROOT_INO, read_whole};
use anyhow::{Context, Result, bail};
use dyskova_common::ids::{ChunkHash, Id};
use dyskova_common::names::conflict_name;
use dyskova_common::proto::{
    ChunkList, ClientStats, ErrorCode, Kind, NodeInfo, NumberedOp, Op, OpResult,
};
use dyskova_common::{chunk_count, now_ns};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;
use time::OffsetDateTime;

const UPLOADS: usize = 6;
const BATCH: usize = 64;
const LONG_POLL: Duration = Duration::from_secs(25);
const RETRY: Duration = Duration::from_secs(2);
const LONGEST_RETRY: Duration = Duration::from_secs(10);

/// Starts all background loops of a disk.
pub fn start(engine: &Arc<Engine>) -> tokio::task::JoinSet<()> {
    let mut tasks = tokio::task::JoinSet::new();
    let e = engine.clone();
    tasks.spawn(async move {
        e.stop.clone().run_until_cancelled(upload_loop(e.clone())).await.unwrap_or(())
    });
    let e = engine.clone();
    tasks.spawn(async move {
        e.stop.clone().run_until_cancelled(push_loop(e.clone())).await.unwrap_or(())
    });
    let e = engine.clone();
    tasks.spawn(async move {
        e.stop.clone().run_until_cancelled(pull_loop(e.clone())).await.unwrap_or(())
    });
    let e = engine.clone();
    tasks.spawn(async move {
        e.stop.clone().run_until_cancelled(report_loop(e.clone())).await.unwrap_or(())
    });
    tasks
}

// ----- chunks ---------------------------------------------------------------

/// Seals finished chunks, uploads them, and downloads pinned files.
async fn upload_loop(engine: Arc<Engine>) {
    let active: Arc<Mutex<HashSet<ChunkHash>>> = Arc::default();
    let limit = Arc::new(tokio::sync::Semaphore::new(UPLOADS));
    let mut quiet_until = tokio::time::Instant::now();
    loop {
        let _ = tokio::time::timeout(Duration::from_millis(300), engine.upload.notified()).await;
        if let Err(e) = seal_finished(&engine).await {
            tracing::error!("cannot prepare data for upload: {e}");
        }
        if tokio::time::Instant::now() < quiet_until {
            continue;
        }
        if engine.uploads.wait().is_some() {
            continue;
        }
        // One chunk finds out whether the storage works again.
        let careful = engine.uploads.problem().is_some();
        let waiting = engine.store.lock().unconfirmed();
        let idle = waiting.is_empty();
        for (slot, hash) in waiting {
            if careful && !active.lock().is_empty() {
                break;
            }
            if !active.lock().insert(hash) {
                continue;
            }
            // More free slots than uploads would only read data too early.
            let Ok(permit) = limit.clone().try_acquire_owned() else {
                active.lock().remove(&hash);
                break;
            };
            let (engine, active) = (engine.clone(), active.clone());
            tokio::spawn(async move {
                let result = upload_chunk(&engine, slot, hash).await;
                active.lock().remove(&hash);
                drop(permit);
                match result {
                    Ok(()) => engine.upload.notify_one(),
                    Err(e) => tracing::debug!("upload of {hash} failed: {e:#}"),
                }
            });
        }
        if engine.remote.offline_reason().is_some() {
            quiet_until = tokio::time::Instant::now() + RETRY;
        } else if idle && engine.reads.wait().is_none() {
            fetch_pinned(&engine);
        }
    }
}

async fn seal_finished(engine: &Engine) -> FsResult<()> {
    let pressure = engine.pressure.load(Relaxed);
    let list = engine.store.lock().private_slots()?;
    for (ino, idx, _) in list {
        let file = engine.file(ino);
        if !file.writer_left(idx) && !pressure {
            continue;
        }
        let Ok(_guard) = file.lock.try_lock() else { continue };
        seal_one(engine, ino, idx)?;
    }
    Ok(())
}

/// Hashes a private chunk and makes it immutable. The file must be locked.
fn seal_one(engine: &Engine, ino: i64, idx: u64) -> FsResult<()> {
    let slots = engine.store.lock().private_slots_of(ino)?;
    let Some((_, slot)) = slots.into_iter().find(|(i, _)| *i == idx) else { return Ok(()) };
    let path = engine.store.slot_path(slot);
    let hash = heavy(|| -> FsResult<ChunkHash> {
        // The queue promises that this data survives, so force it to disk.
        std::fs::OpenOptions::new().write(true).open(&path)?.sync_all()?;
        sync_dir(&path)?;
        Ok(ChunkHash::of(&read_whole(&path)?))
    })?;
    engine.store.lock().seal(ino, idx, slot, hash)
}

async fn upload_chunk(engine: &Engine, slot: i64, hash: ChunkHash) -> Result<()> {
    {
        let mut i = engine.store.lock();
        i.tx(|i| i.drop_if_unused(hash))?;
        if !i.is_cached(hash) || i.is_confirmed(hash) {
            drop(i);
            engine.freed.notify_waiters();
            return Ok(());
        }
    }
    let data = heavy(|| read_whole(&engine.store.slot_path(slot)))?;
    let actual = heavy(|| ChunkHash::of(&data));
    if actual != hash {
        engine.store.lock().damaged(slot, actual)?;
        bail!("the chunk is damaged on the local disk");
    }
    // An empty private slot carries no data; it reads as zeros.
    if data.is_empty() {
        engine.store.lock().set_confirmed(hash, true)?;
    } else {
        engine.put_chunk(hash, &data).await?;
        engine.store.lock().set_confirmed(hash, true)?;
        engine.counters.uploaded.fetch_add(data.len() as u64, Relaxed);
    }
    engine.freed.notify_waiters();
    engine.push.notify_one();
    Ok(())
}

fn fetch_pinned(engine: &Arc<Engine>) {
    let missing: Vec<ChunkHash> = {
        let i = engine.store.lock();
        match i.pinned_hashes() {
            Ok(list) => list.into_iter().filter(|h| !i.is_cached(*h)).take(4).collect(),
            Err(_) => return,
        }
    };
    for hash in missing {
        drop(engine.fetch(hash));
    }
}

// ----- sending the queue ----------------------------------------------------

/// Content of a file at the moment its upload started.
struct Captured {
    op_id: i64,
    size: u64,
    mtime_ns: i64,
    chunks: ChunkList,
}

async fn push_loop(engine: Arc<Engine>) {
    let mut captured: Option<Captured> = None;
    let mut failures = 0u32;
    loop {
        let pause = match push_batch(&engine, &mut captured).await {
            Ok(true) => {
                *engine.sync_error.lock() = None;
                failures = 0;
                continue;
            }
            Ok(false) => Duration::from_millis(500),
            Err(e) => {
                let text = format!("{e:#}");
                // A message can end with the time of the next attempt.
                let same = |old: &String| old.split(',').next() == text.split(',').next();
                if !engine.sync_error.lock().replace(text.clone()).as_ref().is_some_and(same) {
                    tracing::warn!("changes cannot be sent, will retry: {text}");
                }
                failures += 1;
                (RETRY * failures).min(LONGEST_RETRY)
            }
        };
        let _ = tokio::time::timeout(pause, engine.push.notified()).await;
    }
}

/// Seals a file and records its manifest, or returns `None` while it is busy.
async fn capture(engine: &Engine, op: &QueuedOp) -> FsResult<Option<Captured>> {
    let file = engine.file(op.ino);
    if !file.settled() {
        return Ok(None);
    }
    let _guard = file.lock.lock().await;
    let slots = engine.store.lock().private_slots_of(op.ino)?;
    for (idx, _) in slots {
        seal_one(engine, op.ino, idx)?;
    }
    let mut i = engine.store.lock();
    i.tx(|i| {
        let node = i.node(op.ino)?;
        let chunks = i
            .manifest(op.ino, node.size)?
            .ok_or_else(|| FsError::Io("a sealed file has private chunks".into()))?;
        // Changes from now on need another upload.
        i.set_queued(op.ino, false)?;
        i.held = chunks.iter().flatten().copied().collect();
        file.captured();
        Ok(Some(Captured { op_id: op.op_id, size: node.size, mtime_ns: node.mtime_ns, chunks }))
    })
}

/// Sends the next operations in order. Returns false when there is nothing to
/// send right now.
async fn push_batch(engine: &Arc<Engine>, captured: &mut Option<Captured>) -> Result<bool> {
    if engine.store.lock().first_ops(1)?.is_empty() {
        return Ok(false);
    }
    // After a restore the queue must be compared with the server first. The
    // epoch is read before the queue, so a batch never mixes both states.
    if restored(engine).await?.is_some() {
        return Ok(false);
    }
    let epoch = known_epoch(engine)?;
    let queue = engine.store.lock().first_ops(BATCH)?;
    let mut batch = Vec::new();
    for op in queue {
        if op.kind == OpKind::Content {
            // Only one file at a time is held; it must be at the end of a batch
            // unless all its chunks are already stored.
            if captured.as_ref().is_none_or(|c| c.op_id != op.op_id) {
                if captured.is_some() && !batch.is_empty() {
                    break;
                }
                *captured = capture(engine, &op).await?;
                engine.upload.notify_one();
            }
            let Some(c) = captured.as_ref() else { break };
            let ready = {
                let i = engine.store.lock();
                c.chunks.iter().flatten().all(|h| i.is_confirmed(*h))
            };
            if !ready {
                break;
            }
            let node = {
                let mut i = engine.store.lock();
                if !i.start_op(op.op_id)? {
                    break;
                }
                i.node(op.ino)?
            };
            let wire = Op::Commit {
                id: node.id,
                base_rev: node.content_rev,
                size: c.size,
                mtime_ns: c.mtime_ns,
                chunks: c.chunks.clone(),
            };
            batch.push((op, wire));
            // The base revision of later operations depends on this result.
            break;
        }
        let wire = {
            let mut i = engine.store.lock();
            // Checking and marking under one lock: a file that is deleted now
            // is either never sent or gets a delete operation of its own.
            if !i.start_op(op.op_id)? {
                break;
            }
            to_wire(&i, &op)?
        };
        batch.push((op, wire));
    }
    if batch.is_empty() {
        return Ok(false);
    }
    let ops =
        batch.iter().map(|(q, op)| NumberedOp { op_id: q.op_id as u64, op: op.clone() }).collect();
    let results = engine.remote.push(engine.disk, epoch, ops).await?;
    if results.is_empty() || results.len() > batch.len() {
        bail!("the server sent an invalid number of results");
    }
    for ((op, wire), result) in batch.iter().zip(results) {
        match result {
            OpResult::Retry(reason) => bail!("{reason}"),
            OpResult::MissingChunks(missing) => {
                resend_missing(engine, op, &missing).await?;
                *captured = None;
                return Ok(true);
            }
            result => {
                let changed = engine
                    .store
                    .lock()
                    .tx(|i| finish_op(i, op, wire, result, &engine.remote.device_name()))
                    .context("cannot record a finished operation")?;
                if op.kind == OpKind::Content {
                    *captured = None;
                    engine.store.lock().held.clear();
                }
                engine.invalidate(changed).await;
                for ino in [Some(op.ino), op.other].into_iter().flatten() {
                    let open = engine.is_open(ino);
                    engine.store.lock().tx(|i| i.forget_if_done(ino, open))?;
                }
            }
        }
    }
    engine.freed.notify_waiters();
    Ok(true)
}

fn to_wire(i: &Inner, op: &QueuedOp) -> FsResult<Op> {
    let node = i.node(op.ino)?;
    let parent = |ino: Option<i64>| -> FsResult<Id> {
        // A parent that is already gone is handled by the server.
        match i.node(ino.unwrap_or(ROOT_INO)) {
            Ok(n) => Ok(n.id),
            Err(FsError::NotFound) => Ok(Id::ROOT),
            Err(e) => Err(e),
        }
    };
    let name = op.name.clone().unwrap_or_default();
    Ok(match op.kind {
        OpKind::Create => Op::Create {
            id: node.id,
            parent: parent(op.parent)?,
            name,
            kind: node.kind,
            mode: op.mode.unwrap_or(node.mode),
            mtime_ns: op.mtime_ns.unwrap_or(node.mtime_ns),
            target: op.target.clone(),
        },
        OpKind::SetMeta => Op::SetMeta { id: node.id, mode: op.mode, mtime_ns: op.mtime_ns },
        OpKind::Rename => {
            let replace = match op.other {
                Some(ino) => i.node(ino).ok().map(|n| n.id),
                None => None,
            };
            Op::Rename { id: node.id, parent: parent(op.parent)?, name, replace }
        }
        OpKind::Delete => Op::Delete { id: node.id, base_rev: node.content_rev },
        // Content is sent with the captured manifest, never from here.
        OpKind::Content => return Err(FsError::Invalid),
    })
}

/// The server lost chunks it had confirmed. Upload them again if possible.
async fn resend_missing(engine: &Engine, op: &QueuedOp, missing: &[ChunkHash]) -> Result<()> {
    #[cfg(windows)]
    if engine.outside.lock().is_some() {
        engine.store.lock().tx(|i| {
            i.remove_op(op.op_id)?;
            Ok(())
        })?;
        engine.invalidate(vec![Invalidate::Lost(op.ino)]).await;
        return Ok(());
    }
    let mut i = engine.store.lock();
    let lost = missing.iter().filter(|h| !i.is_cached(**h)).count();
    if lost > 0 {
        let node = i.node(op.ino)?;
        let path = i.path(&node)?;
        i.problem(&format!("{path}: the server lost {lost} chunks; this version cannot be saved"))?;
        i.tx(|i| {
            i.remove_op(op.op_id)?;
            Ok(())
        })?;
        i.held.clear();
        return Ok(());
    }
    for hash in missing {
        i.set_confirmed(*hash, false)?;
    }
    drop(i);
    engine.upload.notify_one();
    Ok(())
}

/// Updates the local state after the server processed an operation.
fn finish_op(
    i: &mut Inner,
    op: &QueuedOp,
    wire: &Op,
    result: OpResult,
    device: &str,
) -> FsResult<Vec<Invalidate>> {
    i.remove_op(op.op_id)?;
    let mut changed = Vec::new();
    let mut node = match i.node(op.ino) {
        Ok(n) => n,
        Err(FsError::NotFound) => return Ok(changed),
        Err(e) => return Err(e),
    };
    match result {
        OpResult::Applied(info) => {
            if op.kind == OpKind::Content {
                node.content_rev = info.content_rev;
            }
            // The folder shows which files the server has.
            #[cfg(windows)]
            changed.push(Invalidate::Data(node.ino));
            node.seq = node.seq.max(info.seq);
            let renamed_again =
                i.ops_of(op.ino)?.iter().any(|o| matches!(o.kind, OpKind::Rename | OpKind::Delete));
            if !renamed_again
                && !node.unlinked
                && matches!(op.kind, OpKind::Create | OpKind::Rename)
                && (node.name != info.name || node.parent != info.parent)
            {
                // The name was taken, so the server chose another one.
                changed.extend(name_changes(i, &node)?);
                node.name = info.name;
                node.parent = info.parent;
                changed.extend(name_changes(i, &node)?);
            }
            i.update_node(&node)?;
        }
        OpResult::Merged(info) => {
            if info.id != node.id {
                match i.by_id(info.id)? {
                    Some(existing) => {
                        changed.extend(name_changes(i, &node)?);
                        i.absorb(node.ino, existing.ino)?;
                    }
                    None => i.change_id(node.ino, info.id)?,
                }
            }
        }
        OpResult::Conflict { copy, current } => {
            // Whoever has the file open keeps working on their own version, so
            // the local file becomes the conflict copy and the version of the
            // other device appears under the original name.
            changed.extend(name_changes(i, &node)?);
            changed.push(Invalidate::Data(node.ino));
            i.problem(&format!(
                "{}: changed on two devices, kept both as {}",
                node.name, copy.name
            ))?;
            let original = node.clone();
            // The change feed may have delivered the copy before this answer.
            if let Some(early) = i.by_id(copy.id)? {
                i.erase(early.ino)?;
            }
            i.change_id(node.ino, copy.id)?;
            node = i.node(node.ino)?;
            node.name = copy.name;
            node.parent = copy.parent;
            node.content_rev = copy.content_rev;
            node.seq = copy.seq;
            node.pin = false;
            i.update_node(&node)?;
            if !current.deleted {
                let ino = insert_remote(i, &current)?;
                if original.pin {
                    let mut restored = i.node(ino)?;
                    restored.pin = true;
                    i.update_node(&restored)?;
                }
            }
            changed.extend(name_changes(i, &node)?);
            i.refresh_pins()?;
        }
        OpResult::Rejected { reason, current } => {
            tracing::warn!("the server refused a change of {:?}: {reason}", node.name);
            match current {
                Some(info) if info.deleted => {
                    if !node.unlinked && i.ops_of(op.ino)?.is_empty() {
                        changed.extend(name_changes(i, &node)?);
                        node.unlinked = true;
                        i.update_node(&node)?;
                    }
                }
                Some(info) => {
                    changed.extend(name_changes(i, &node)?);
                    node.unlinked = false;
                    node.name = info.name.clone();
                    node.parent = info.parent;
                    i.update_node(&node)?;
                    apply_node(i, &info, device, &mut changed)?;
                    changed.extend(name_changes(i, &i.node(op.ino)?)?);
                }
                None if matches!(wire, Op::Commit { .. }) => {
                    // Purged on the server while this device was offline. The
                    // new content must not get lost, so store it as a new file.
                    let parent = i.by_id(node.parent)?.map_or(ROOT_INO, |p| p.ino);
                    i.change_id(node.ino, Id::random())?;
                    node = i.node(node.ino)?;
                    node.content_rev = 0;
                    node.unlinked = false;
                    i.update_node(&node)?;
                    i.push_op(&QueuedOp {
                        parent: Some(parent),
                        name: Some(node.name.clone()),
                        mode: Some(node.mode),
                        mtime_ns: Some(node.mtime_ns),
                        ..QueuedOp::new(node.ino, OpKind::Create)
                    })?;
                    i.set_queued(node.ino, false)?;
                    i.queue_content(node.ino)?;
                }
                None => {}
            }
        }
        OpResult::MissingChunks(_) | OpResult::Retry(_) => {}
    }
    Ok(changed)
}

fn name_changes(i: &Inner, node: &Node) -> FsResult<Vec<Invalidate>> {
    let parent = i.by_id(node.parent)?.map(|p| p.ino);
    Ok(parent
        .map(|p| vec![Invalidate::Name(p, node.name.clone()), Invalidate::Data(p)])
        .unwrap_or_default())
}

// ----- receiving changes ----------------------------------------------------

async fn pull_loop(engine: Arc<Engine>) {
    loop {
        if let Err(e) = pull(&engine).await {
            tracing::debug!("cannot receive changes: {e:#}");
            tokio::time::sleep(RETRY).await;
        }
    }
}

/// State of the server that this disk was last compared with.
fn known_epoch(engine: &Engine) -> Result<Id> {
    let epoch = engine.store.lock().state("epoch")?;
    epoch.as_deref().and_then(Id::from_slice).context("the epoch is unknown")
}

/// Returns the new epoch when the server was restored from a backup and this
/// disk was not compared with it yet.
async fn restored(engine: &Engine) -> Result<Option<Id>> {
    if engine.remote.epoch().is_none() {
        // Nothing was asked since the start, so connect first.
        engine.remote.disks().await?;
    }
    let epoch = engine.remote.epoch().context("the server did not send its epoch")?;
    let store = engine.store.lock();
    match store.state("epoch")?.as_deref().and_then(Id::from_slice) {
        Some(known) => Ok((known != epoch).then_some(epoch)),
        None => {
            store.set_state("epoch", &epoch.0)?;
            Ok(None)
        }
    }
}

async fn pull(engine: &Arc<Engine>) -> Result<()> {
    if let Some(epoch) = restored(engine).await? {
        tracing::warn!("the server was restored from a backup, comparing all files");
        return resync(engine, epoch).await;
    }
    let epoch = known_epoch(engine)?;
    let since = engine.store.lock().state_u64("cursor")?;
    let (nodes, next, _) = engine.remote.changes(engine.disk, epoch, since, LONG_POLL).await?;
    if nodes.is_empty() && next == since {
        return Ok(());
    }
    let mut changed = Vec::new();
    let mut unknown = Vec::new();
    engine.store.lock().tx(|i| {
        for info in &nodes {
            if !apply_node(i, info, &engine.remote.device_name(), &mut changed)? {
                unknown.push(info.id);
            }
        }
        i.set_state_u64("cursor", next)?;
        i.recount()?;
        i.refresh_pins()
    })?;
    for id in unknown {
        if let Some(info) = engine.remote.node(engine.disk, epoch, id).await? {
            engine.store.lock().tx(|i| {
                apply_node(i, &info, &engine.remote.device_name(), &mut changed)?;
                Ok(i.recount()?)
            })?;
        }
    }
    let gone: Vec<i64> = engine.store.lock().unlinked()?;
    for ino in gone {
        let open = engine.is_open(ino);
        engine.store.lock().tx(|i| i.forget_if_done(ino, open))?;
    }
    engine.invalidate(changed).await;
    engine.upload.notify_one();
    engine.push.notify_one();
    Ok(())
}

/// Reconciles with a server that lost its latest changes. A restored server
/// continues with much higher change numbers, so a local number above the one of
/// the server always means that the server forgot something.
async fn resync(engine: &Arc<Engine>, epoch: Id) -> Result<()> {
    let (mut server, mut since) = (HashMap::new(), 0);
    loop {
        let (nodes, next, more) =
            engine.remote.changes(engine.disk, epoch, since, Duration::ZERO).await?;
        since = next;
        for mut info in nodes {
            let has_data = info.kind == Kind::File && !info.deleted && info.size > 0;
            if has_data && info.chunks.is_none() {
                match engine.remote.node(engine.disk, epoch, info.id).await? {
                    Some(full) => info = full,
                    None => continue,
                }
            }
            server.insert(info.id, info);
        }
        if !more {
            break;
        }
    }
    let (mut changed, mut sent_again) = (Vec::new(), 0);
    engine.store.lock().tx(|i| {
        for mut node in i.all_nodes()? {
            if node.ino == ROOT_INO {
                continue;
            }
            let ops = i.ops_of(node.ino)?;
            let pending = |kind| ops.iter().any(|o| o.kind == kind);
            match server.get(&node.id) {
                None if pending(OpKind::Create) => {}
                None => {
                    // Describe the current state with one new set of changes.
                    for op in &ops {
                        if let Some(other) = op.other {
                            i.push_op(&QueuedOp::new(other, OpKind::Delete))?;
                        }
                        i.remove_op(op.op_id)?;
                    }
                    node.content_rev = 0;
                    node.queued = false;
                    i.update_node(&node)?;
                    let parent = i.by_id(node.parent)?.map_or(ROOT_INO, |p| p.ino);
                    i.push_op(&QueuedOp {
                        parent: Some(parent),
                        name: Some(node.name.clone()),
                        mode: Some(node.mode),
                        mtime_ns: Some(node.mtime_ns),
                        target: node.target.clone(),
                        ..QueuedOp::new(node.ino, OpKind::Create)
                    })?;
                    if node.kind == Kind::File && node.size > 0 {
                        i.queue_content(node.ino)?;
                    }
                    sent_again += 1;
                }
                Some(info) if info.deleted => {}
                Some(info) => {
                    let renamed = node.name != info.name || node.parent != info.parent;
                    if renamed
                        && node.seq > info.seq
                        && !pending(OpKind::Rename)
                        && !pending(OpKind::Create)
                    {
                        let parent = i.by_id(node.parent)?.map_or(ROOT_INO, |p| p.ino);
                        i.push_op(&QueuedOp {
                            parent: Some(parent),
                            name: Some(node.name.clone()),
                            ..QueuedOp::new(node.ino, OpKind::Rename)
                        })?;
                        sent_again += 1;
                    }
                    if node.content_rev > info.content_rev {
                        node.content_rev = info.content_rev;
                        i.update_node(&node)?;
                        i.queue_content(node.ino)?;
                        sent_again += 1;
                    }
                }
            }
        }
        for ino in i.unlinked()? {
            let mut node = i.node(ino)?;
            if let Some(info) = server.get(&node.id) {
                node.content_rev = node.content_rev.min(info.content_rev);
                i.update_node(&node)?;
            }
        }
        for info in server.values() {
            apply_node(i, info, &engine.remote.device_name(), &mut changed)?;
        }
        i.set_state_u64("cursor", since)?;
        i.set_state("epoch", &epoch.0)?;
        i.recount()?;
        i.refresh_pins()
    })?;
    tracing::info!("comparison finished, {sent_again} changes are sent again");
    engine.invalidate(changed).await;
    engine.push.notify_one();
    Ok(())
}

fn insert_remote(i: &mut Inner, info: &NodeInfo) -> FsResult<i64> {
    let ino = i.insert_node(&Node {
        ino: 0,
        id: info.id,
        parent: info.parent,
        name: info.name.clone(),
        kind: info.kind,
        mode: info.mode,
        mtime_ns: info.mtime_ns,
        size: if info.kind == Kind::Symlink {
            info.target.as_ref().map_or(0, |t| t.len() as u64)
        } else {
            info.size
        },
        content_rev: info.content_rev,
        seq: info.seq,
        target: info.target.clone(),
        pin: false,
        unlinked: false,
        queued: false,
    })?;
    if let Some(chunks) = &info.chunks {
        i.set_manifest(ino, chunks)?;
    }
    Ok(ino)
}

/// Adopts the server state of one node, except for parts that were changed
/// locally and not sent yet. Returns false when the manifest is needed.
fn apply_node(
    i: &mut Inner,
    info: &NodeInfo,
    device: &str,
    changed: &mut Vec<Invalidate>,
) -> FsResult<bool> {
    if info.id == Id::ROOT {
        return Ok(true);
    }
    let Some(mut node) = i.by_id(info.id)? else {
        if info.deleted {
            return Ok(true);
        }
        if info.kind == Kind::File && info.chunks.is_none() && chunk_count(info.size) > 0 {
            return Ok(false);
        }
        if resolve_collision(i, info, None, device, changed)? {
            return Ok(true);
        }
        let ino = insert_remote(i, info)?;
        changed.extend(name_changes(i, &i.node(ino)?)?);
        return Ok(true);
    };
    let ops = i.ops_of(node.ino)?;
    let pending = |kinds: &[OpKind]| ops.iter().any(|o| kinds.contains(&o.kind));
    if info.deleted {
        // Local changes to the content bring the file back when they are sent.
        let keep = pending(&[OpKind::Content, OpKind::Create])
            || (node.kind == Kind::Dir && i.has_children(node.id)?);
        if !keep && !node.unlinked {
            changed.extend(name_changes(i, &node)?);
            for op in ops {
                i.remove_op(op.op_id)?;
            }
            node.unlinked = true;
            node.pin = false;
            i.update_node(&node)?;
        }
        return Ok(true);
    }
    if node.unlinked {
        if ops.is_empty() {
            // Restored from the trash while an old handle is still open.
            node.unlinked = false;
        } else {
            return Ok(true);
        }
    }
    if !pending(&[OpKind::Create, OpKind::Rename])
        && (node.name != info.name || node.parent != info.parent)
    {
        resolve_collision(i, info, Some(node.ino), device, changed)?;
        changed.extend(name_changes(i, &node)?);
        node.name = info.name.clone();
        node.parent = info.parent;
        changed.extend(name_changes(i, &node)?);
    }
    let content = pending(&[OpKind::Content]);
    if !content && !pending(&[OpKind::SetMeta]) {
        node.mode = info.mode;
        node.mtime_ns = info.mtime_ns;
    }
    node.seq = node.seq.max(info.seq);
    let mut complete = true;
    if info.kind == Kind::File && info.content_rev > node.content_rev && !content {
        match &info.chunks {
            Some(chunks) => {
                i.set_manifest(node.ino, chunks)?;
                node.size = info.size;
                node.content_rev = info.content_rev;
                changed.push(Invalidate::Data(node.ino));
            }
            None => complete = false,
        }
    }
    i.update_node(&node)?;
    changed.push(Invalidate::Data(node.ino));
    Ok(complete)
}

/// Handles a local, not yet sent node that has the same name as an incoming
/// one. Folders are merged (returns true); files keep both versions.
fn resolve_collision(
    i: &mut Inner,
    info: &NodeInfo,
    except: Option<i64>,
    device: &str,
    changed: &mut Vec<Invalidate>,
) -> FsResult<bool> {
    let Some(mut local) = i.child(info.parent, &info.name)? else { return Ok(false) };
    let ops = i.ops_of(local.ino)?;
    let mine = ops.iter().rfind(|o| matches!(o.kind, OpKind::Create | OpKind::Rename));
    let Some(mine) = mine else {
        // A leftover that a later entry of the same page will move away.
        return Ok(false);
    };
    if Some(local.ino) == except {
        return Ok(false);
    }
    if except.is_none()
        && mine.kind == OpKind::Create
        && local.kind == Kind::Dir
        && info.kind == Kind::Dir
    {
        i.change_id(local.ino, info.id)?;
        return Ok(true);
    }
    changed.extend(name_changes(i, &local)?);
    let now = OffsetDateTime::now_utc();
    let mut attempt = 0;
    local.name = loop {
        let name = conflict_name(&info.name, device, now, attempt);
        if i.child(info.parent, &name)?.is_none() {
            break name;
        }
        attempt += 1;
    };
    if mine.op_id > i.started_op {
        i.rename_queued_create(mine.op_id, &local.name)?;
    } else {
        i.push_op(&QueuedOp {
            parent: mine.parent,
            name: Some(local.name.clone()),
            ..QueuedOp::new(local.ino, OpKind::Rename)
        })?;
    }
    i.update_node(&local)?;
    changed.extend(name_changes(i, &local)?);
    Ok(false)
}

// ----- statistics -----------------------------------------------------------

pub fn stats(engine: &Engine) -> FsResult<ClientStats> {
    let c = &engine.counters;
    let outside = *engine.outside.lock();
    let i = engine.store.lock();
    let o = outside.unwrap_or_default();
    Ok(ClientStats {
        cache_limit: outside.map_or(i.limit, |o| o.limit),
        cache_used: i.used + o.used,
        pinned_bytes: i.pinned_bytes() + o.pinned,
        pending_bytes: i.pending_bytes() + o.pending_bytes,
        pending_ops: i.op_count()? + o.pending_files,
        hits: c.hits.load(Relaxed),
        misses: c.misses.load(Relaxed),
        evictions: i.evictions,
        uploaded: c.uploaded.load(Relaxed),
        downloaded: c.downloaded.load(Relaxed),
    })
}

async fn report_loop(engine: Arc<Engine>) {
    let mut round = 0u64;
    loop {
        if let Err(e) = report(&engine, round).await {
            tracing::debug!("cannot report statistics: {e:#}");
            if let Some(e) = e.downcast_ref::<ServerError>()
                && matches!(e.code, ErrorCode::Unauthorized | ErrorCode::Forbidden)
            {
                *engine.sync_error.lock() = Some(e.message.clone());
            }
        }
        round += 1;
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

async fn report(engine: &Engine, round: u64) -> Result<()> {
    engine.save_counters()?;
    if round.is_multiple_of(12) || engine.virtual_size.load(Relaxed) == 0 {
        let disks = engine.remote.disks().await?;
        let disk = disks.iter().find(|d| d.id == engine.disk).context("the disk was removed")?;
        engine.virtual_size.store(disk.virtual_size, Relaxed);
        engine.store.lock().set_state_u64("virtual_size", disk.virtual_size)?;
    }
    let stats = stats(engine)?;
    engine.remote.report(engine.disk, stats).await
}

/// Waits until everything written so far is confirmed by the server.
pub async fn flush(engine: &Engine, timeout: Duration) -> Result<()> {
    let deadline = now_ns() + timeout.as_nanos() as i64;
    loop {
        let (ops, bytes) = {
            let i = engine.store.lock();
            (i.op_count()?, i.pending_bytes())
        };
        // A restored server may lack changes that were confirmed before.
        let compared = engine.remote.epoch().is_none_or(|e| known_epoch(engine).ok() == Some(e));
        if ops == 0 && bytes == 0 && compared {
            return Ok(());
        }
        if now_ns() > deadline {
            if !compared {
                bail!("the comparison with the restored server is not finished");
            }
            let reason = engine.storage_problem().or_else(|| engine.sync_error.lock().clone());
            let reason = reason.or_else(|| engine.remote.offline_reason()).unwrap_or_default();
            bail!("{ops} changes and {bytes} bytes are still waiting {reason}");
        }
        engine.upload.notify_one();
        engine.push.notify_one();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
