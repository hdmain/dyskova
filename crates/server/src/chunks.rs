//! Chunk contents: storing, reading, adopting and deleting.

use crate::app::App;
use crate::backup;
use crate::{meta, pbs, uploads};
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use dyskova_common::ids::{ChunkHash, Id};
use std::path::PathBuf;
use std::sync::Arc;

pub fn object_key(disk: Id, hash: ChunkHash) -> String {
    let hash = hash.to_string();
    format!("data/{disk}/{}/{}", &hash[..2], hash)
}

/// File that collects a partially received chunk, so uploads can resume.
pub fn staging_path(app: &App, disk: Id, hash: ChunkHash) -> PathBuf {
    app.config.data_dir.join("staging").join(format!("{disk}-{hash}.part"))
}

/// Writes a verified chunk to the storage and records it.
pub async fn store(app: &App, disk: Id, hash: ChunkHash, data: Bytes, device: Id) -> Result<()> {
    if ChunkHash::of(&data) != hash {
        bail!("chunk checksum mismatch");
    }
    let size = data.len();
    app.store_for_disk(disk)?.put(&object_key(disk, hash), data).await?;
    app.db.run(move |c| meta::record_chunk(c, disk, hash, size, Some(device))).await
}

/// Reads and verifies a chunk.
pub async fn load(app: &App, disk: Id, hash: ChunkHash) -> Result<Bytes> {
    let data = app
        .store_for_disk(disk)?
        .get(&object_key(disk, hash))
        .await?
        .with_context(|| format!("chunk {hash} is missing in the storage"))?;
    if ChunkHash::of(&data) != hash {
        bail!("chunk {hash} is damaged in the storage");
    }
    Ok(data)
}

/// Finds chunks that are in the storage but unknown to the database. That
/// happens when the database was restored from a backup made before the upload.
pub async fn adopt(app: &App, disk: Id, hashes: &[ChunkHash], device: Id) -> Result<()> {
    let store = app.store_for_disk(disk)?;
    for &hash in hashes {
        let _guard = app.lock_chunk(disk, hash).await;
        if let Some(data) = store.get(&object_key(disk, hash)).await?
            && ChunkHash::of(&data) == hash
        {
            let size = data.len();
            app.db.run(move |c| meta::record_chunk(c, disk, hash, size, Some(device))).await?;
            tracing::info!(%hash, "adopted a chunk that was already in the storage");
        }
    }
    Ok(())
}

/// Purges expired trash and deletes chunks nobody needs any more.
pub async fn maintenance(app: &Arc<App>) -> Result<()> {
    let settings = app.settings();
    let days = settings.trash_days;
    app.db.run(uploads::clean).await?;
    let purged = app.db.run(move |c| meta::purge_expired(c, days)).await?;
    let mut before = dyskova_common::now_secs() - settings.gc_grace_secs as i64;
    // The newest metadata backup must never refer to a deleted chunk.
    if settings.backup && app.has_keystore() {
        before = before.min(app.db.read(backup::covered_until)?);
    }
    let garbage = app.db.run(move |c| meta::collect_garbage(c, before)).await?;
    let mut removed = 0usize;
    for (disk, hash) in garbage {
        // It stays on the list until the storage answers again.
        let store = app.store_for_disk(disk)?;
        if store.outage(&object_key(disk, hash)).is_some_and(|p| p.blocked) {
            continue;
        }
        let _guard = app.lock_chunk(disk, hash).await;
        // Forget the chunk first: if deleting the object fails, only space is
        // wasted, and a new upload of the same data stores it again.
        if app.db.run(move |c| meta::forget_orphan(c, disk, hash)).await? {
            match store.delete(&object_key(disk, hash)).await {
                Ok(()) => removed += 1,
                Err(e) => tracing::warn!("cannot delete chunk {hash}: {e:#}"),
            }
        }
    }
    removed += pbs::collect_garbage(app, before).await?;
    for (disk, storage) in app.db.read(|c| meta::deleted_disks(c, before))? {
        let store = app.store(&storage)?;
        if store.outage(&format!("data/{disk}")).is_some_and(|p| p.blocked) {
            continue;
        }
        // Deleting an object can reveal parts left over from older uploads.
        for _ in 0..3 {
            let keys = store.list(&format!("data/{disk}")).await?;
            if keys.is_empty() {
                break;
            }
            for key in keys {
                store.delete(&key).await?;
                removed += 1;
            }
        }
        app.db.tx(|c| Ok(c.execute("DELETE FROM deleted_disks WHERE id = ?1", [disk.0])?))?;
        tracing::info!("the data of a deleted disk was removed");
    }
    clean_staging(app)?;
    if purged + removed > 0 {
        tracing::info!("maintenance removed {purged} trash entries and {removed} chunks");
    }
    Ok(())
}

fn clean_staging(app: &App) -> Result<()> {
    for entry in std::fs::read_dir(app.config.data_dir.join("staging"))?.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age.as_secs() > 7 * 86_400));
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}
