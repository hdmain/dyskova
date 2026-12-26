//! Encrypted copies of the metadata at the storage providers, and restoring
//! them onto a clean installation.
//!
//! Layout at every provider used by a disk:
//!   dyskova-meta/keystore.json            wrapped master key
//!   dyskova-meta/backups/<id>/<n>         encrypted parts
//!   dyskova-meta/backups/<id>/manifest    encrypted, written last
//!
//! A backup without a manifest is incomplete and ignored.

use crate::app::{self, App};
use crate::db::{self, Db};
use crate::storage::{self, SharedStore, StorageConfig, Store};
use crate::vault::{Cipher, Keystore, Secret, Vault};
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use dyskova_common::ids::Id;
use dyskova_common::{now_secs, random_bytes};
use rusqlite::{Connection, types::ValueRef};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const ROOT: &str = "dyskova-meta";
const PART: usize = 4 * 1024 * 1024;
const DB_FILE: &str = "dyskova.db";

#[derive(Clone, Debug, Serialize, Deserialize)]
struct FileEntry {
    name: String,
    size: u64,
    blake3: String,
    parts: Vec<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
    version: u32,
    pub created_at: i64,
    pub server_name: String,
    files: Vec<FileEntry>,
}

/// Result of the last backup, shown to the administrator.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// Start of the last backup that reached every provider.
    pub complete_at: i64,
    pub tried_at: i64,
    pub error: Option<String>,
    pub providers: Vec<String>,
    digest: String,
}

pub fn state(c: &Connection) -> Result<State> {
    Ok(match db::get_meta(c, "backup_state")? {
        Some(raw) => serde_json::from_slice(&raw).unwrap_or_default(),
        None => State::default(),
    })
}

/// Chunks unused since before this time are not part of the newest backup.
pub fn covered_until(c: &Connection) -> Result<i64> {
    Ok(state(c)?.complete_at - 1)
}

/// Fingerprint of everything worth a new backup. Statistics and "last seen"
/// times are left out, otherwise every interval would produce a copy.
fn digest(c: &Connection, keystore: &Keystore) -> Result<String> {
    let mut hash = blake3::Hasher::new();
    hash.update(&keystore.to_json()?);
    for sql in [
        "SELECT id, name, pw_hash, role, disabled, totp_secret FROM users ORDER BY id",
        "SELECT id, user_id, name, token_hash, revoked FROM devices ORDER BY id",
        "SELECT name, config FROM storages ORDER BY name",
        "SELECT id, name, owner, storage, virtual_size, seq FROM disks ORDER BY id",
        "SELECT id FROM deleted_disks ORDER BY id",
        "SELECT disk, user_id FROM disk_access ORDER BY disk, user_id",
        "SELECT value FROM meta WHERE key = 'settings'",
        "SELECT COUNT(*), COUNT(orphaned_at) FROM chunks",
        "SELECT COUNT(*) FROM nodes WHERE purged = 1",
        "SELECT name, user_id, token_hash FROM pbs_tokens ORDER BY name",
        "SELECT disk, name FROM pbs_namespaces ORDER BY disk, name",
        "SELECT id, protected, verified_at FROM pbs_snapshots ORDER BY id",
        "SELECT snapshot, name, uuid, size FROM pbs_files ORDER BY snapshot, name",
        "SELECT COUNT(*), COUNT(orphaned_at), MAX(id), SUM(damaged) FROM pbs_chunks",
    ] {
        let mut stmt = c.prepare(sql)?;
        let columns = stmt.column_count();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            for i in 0..columns {
                let value = match row.get_ref(i)? {
                    ValueRef::Null => vec![],
                    ValueRef::Integer(n) => n.to_le_bytes().to_vec(),
                    ValueRef::Real(f) => f.to_le_bytes().to_vec(),
                    ValueRef::Text(b) | ValueRef::Blob(b) => b.to_vec(),
                };
                hash.update(&(value.len() as u64).to_le_bytes());
                hash.update(&value);
            }
        }
        hash.update(b"\0table");
    }
    Ok(hash.finalize().to_hex().to_string())
}

/// Providers that hold data of a disk, directly below all layers.
fn targets(app: &App) -> Result<Vec<String>> {
    let vault = app.vault()?;
    app.db.read(|c| {
        let mut names = BTreeSet::new();
        for used in storage::used_by_disks(c)? {
            for (name, _) in storage::providers(c, Some(&vault), &used)? {
                names.insert(name);
            }
        }
        Ok(names.into_iter().collect())
    })
}

/// Makes a backup when something changed since the last one, or always when
/// `force` is set. Returns whether one was made.
pub async fn run(app: &Arc<App>, force: bool) -> Result<bool> {
    let _guard = app.backup_lock.lock().await;
    let keystore = Keystore::load(&app.config.data_dir)?.context("encryption is not set up")?;
    let targets = targets(app)?;
    if targets.is_empty() {
        return Ok(false);
    }
    let (old, new) = app.db.read(|c| Ok((state(c)?, digest(c, &keystore)?)))?;
    if !force && old.error.is_none() && old.digest == new && old.providers == targets {
        return Ok(false);
    }
    let started = now_secs();
    let result = make(app, &keystore, &targets).await;
    let mut state = State { tried_at: started, providers: targets, ..old };
    match &result {
        Ok(()) => (state.complete_at, state.error, state.digest) = (started, None, new),
        Err(e) => state.error = Some(format!("{e:#}")),
    }
    app.db.tx(|c| db::set_meta(c, "backup_state", &serde_json::to_vec(&state)?))?;
    result.map(|()| true)
}

async fn make(app: &Arc<App>, keystore: &Keystore, targets: &[String]) -> Result<()> {
    // A copy of the database is a lot of work for nothing.
    let blocked = |t: &String| app.store(t).ok()?.outage(ROOT).filter(|p| p.blocked);
    let paused: Vec<_> = targets.iter().filter_map(blocked).collect();
    if let Some(first) = paused.first().filter(|_| paused.len() == targets.len()) {
        bail!("backup not possible: {first}");
    }
    let dir = &app.config.data_dir;
    let snapshot = TempFile(dir.join("staging").join(format!("backup-{}.db", Id::random())));
    let (source, copy) = (dir.join(DB_FILE), snapshot.0.clone());
    // A second connection, so clients keep working during the copy.
    tokio::task::spawn_blocking(move || -> Result<()> {
        let conn = Connection::open(source)?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        let path = copy.to_str().context("the data folder has an unusual name")?;
        conn.execute("VACUUM INTO ?1", [path]).context("copying the database failed")?;
        Ok(())
    })
    .await??;
    let files = vec![
        (DB_FILE.to_owned(), snapshot.0.clone()),
        ("tls-cert.pem".to_owned(), app::cert_path(dir)),
        ("tls-key.pem".to_owned(), app::key_path(dir)),
    ];
    let id = format!("{:012}-{}", now_secs(), hex::encode(random_bytes::<4>()));
    let vault = app.vault()?;
    let cipher = app.settings().encryption;
    let mut failed = Vec::new();
    for target in targets {
        let upload = async {
            let store = app.store(target)?;
            // A copy must not mention data that only this server has.
            store.send_waiting().await.context("sending waiting data")?;
            let work = Upload {
                store: &*store,
                vault: &vault,
                cipher,
                id: &id,
                name: &app.config.server_name,
            };
            work.run(keystore, &files).await?;
            prune(&*store, app.settings().backup_keep as usize, now_secs()).await
        };
        if let Err(e) = upload.await {
            failed.push(format!("{target}: {e:#}"));
        }
    }
    if failed.is_empty() { Ok(()) } else { bail!("backup failed for {}", failed.join("; ")) }
}

struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn keystore_key() -> String {
    format!("{ROOT}/keystore.json")
}

fn object(id: &str, part: impl std::fmt::Display) -> String {
    format!("{ROOT}/backups/{id}/{part}")
}

struct Upload<'a> {
    store: &'a dyn Store,
    vault: &'a Vault,
    cipher: Cipher,
    id: &'a str,
    name: &'a str,
}

impl Upload<'_> {
    async fn put(&self, part: &str, data: &[u8]) -> Result<()> {
        let key = object(self.id, part);
        let packed = zstd::encode_all(data, 3)?;
        let sealed = self.vault.seal(self.cipher, &key, &packed)?;
        self.store.put_through(&key, sealed.into()).await
    }

    async fn run(&self, keystore: &Keystore, files: &[(String, PathBuf)]) -> Result<()> {
        if let Some(raw) = self.store.get(&keystore_key()).await? {
            let known: Keystore = serde_json::from_slice(&raw)
                .context("the keystore copy at the provider is damaged")?;
            if known.id != keystore.id {
                bail!("this place already holds the backup of another Dyskova server");
            }
        }
        self.store.put_through(&keystore_key(), keystore.to_json()?.into()).await?;
        let (mut entries, mut next) = (Vec::new(), 0u32);
        for (name, path) in files {
            let mut file = std::fs::File::open(path)
                .with_context(|| format!("cannot read {}", path.display()))?;
            let (mut hash, mut size, mut parts) = (blake3::Hasher::new(), 0, Vec::new());
            loop {
                let mut piece = Vec::with_capacity(PART);
                (&mut file).take(PART as u64).read_to_end(&mut piece)?;
                if piece.is_empty() {
                    break;
                }
                hash.update(&piece);
                size += piece.len() as u64;
                self.put(&next.to_string(), &piece).await?;
                parts.push(next);
                next += 1;
            }
            let blake3 = hash.finalize().to_hex().to_string();
            entries.push(FileEntry { name: name.clone(), size, blake3, parts });
        }
        let manifest = Manifest {
            version: 1,
            created_at: now_secs(),
            server_name: self.name.to_owned(),
            files: entries,
        };
        self.put("manifest", &serde_json::to_vec(&manifest)?).await
    }
}

/// Backups at a provider, oldest first, with their objects.
async fn all(store: &dyn Store) -> Result<BTreeMap<String, Vec<String>>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for key in store.list(&format!("{ROOT}/backups")).await? {
        if let Some(id) = key.split('/').nth(2) {
            out.entry(id.to_owned()).or_default().push(key);
        }
    }
    Ok(out)
}

fn is_complete(id: &str, objects: &[String]) -> bool {
    objects.contains(&object(id, "manifest"))
}

/// Ids of complete backups, oldest first.
pub async fn list(store: &dyn Store) -> Result<Vec<String>> {
    Ok(all(store)
        .await?
        .into_iter()
        .filter(|(id, o)| is_complete(id, o))
        .map(|(id, _)| id)
        .collect())
}

/// Time at which a backup was made, taken from its id.
pub fn created_at(id: &str) -> i64 {
    id.split('-').next().and_then(|t| t.parse().ok()).unwrap_or(0)
}

/// Keeps the newest copies and one for each of the last seven days.
fn choose_kept(ids: &[String], keep: usize, now: i64) -> HashSet<String> {
    let mut kept: HashSet<String> = ids.iter().rev().take(keep).cloned().collect();
    let mut days = HashSet::new();
    for id in ids.iter().rev() {
        let day = created_at(id).div_euclid(86_400);
        if now.div_euclid(86_400) - day < 7 && days.insert(day) {
            kept.insert(id.clone());
        }
    }
    kept
}

async fn prune(store: &dyn Store, keep: usize, now: i64) -> Result<()> {
    let all = all(store).await?;
    let complete: Vec<String> =
        all.iter().filter(|(id, o)| is_complete(id, o)).map(|(id, _)| id.clone()).collect();
    let kept = choose_kept(&complete, keep, now);
    for (id, mut objects) in all {
        // Remains of an interrupted backup; a day protects one still running.
        let abandoned = !is_complete(&id, &objects) && now - created_at(&id) > 86_400;
        if abandoned || (is_complete(&id, &objects) && !kept.contains(&id)) {
            // The manifest goes first, so a half deleted backup is never used.
            objects.sort_by_key(|o| !o.ends_with("/manifest"));
            for key in objects {
                store.delete(&key).await?;
            }
        }
    }
    Ok(())
}

async fn fetch(store: &dyn Store, vault: &Vault, id: &str, part: &str) -> Result<Vec<u8>> {
    let key = object(id, part);
    let sealed = store.get(&key).await?.with_context(|| format!("{key} is missing"))?;
    let packed = vault.open(&key, &sealed)?;
    let mut out = Vec::new();
    zstd::Decoder::new(&packed[..])?.take(PART as u64 + 1).read_to_end(&mut out)?;
    if out.len() > PART {
        bail!("{key} is too large");
    }
    Ok(out)
}

pub struct RestoreOptions {
    pub config: StorageConfig,
    /// Backup to use; the newest one when absent.
    pub id: Option<String>,
    pub auto_unlock: bool,
}

/// Opens a provider before there is a database or an unlocked vault.
pub fn open_provider(config: &StorageConfig) -> Result<SharedStore> {
    if !config.below().is_empty() {
        bail!("name the provider itself, not a layer on top of it");
    }
    let settings = tokio::sync::watch::Sender::new(Arc::default());
    let open = |_: &str| -> Result<SharedStore> { bail!("not available during a restore") };
    storage::build(
        config,
        &storage::BuildContext { vault: None, settings: settings.subscribe(), open: &open },
    )
}

pub async fn fetch_keystore(store: &dyn Store) -> Result<Keystore> {
    let raw: Bytes = store
        .get(&keystore_key())
        .await
        .context("cannot read from the storage")?
        .context("there is no Dyskova backup in this storage")?;
    serde_json::from_slice(&raw).context("the keystore copy is damaged")
}

/// Fails unless the installation has no users yet, so nothing gets overwritten.
pub fn check_clean(dir: &Path) -> Result<()> {
    let path = dir.join(DB_FILE);
    if path.exists() {
        let users: i64 = Db::open(&path)?
            .read(|c| Ok(c.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))?))?;
        if users > 0 {
            bail!(
                "this server is already set up; restore onto a clean installation, or move {} away",
                dir.display()
            );
        }
    }
    Ok(())
}

/// Restores the metadata onto a clean installation. The caller holds the server
/// lock, so no service is running.
pub async fn restore(dir: &Path, options: &RestoreOptions, secret: &Secret) -> Result<Manifest> {
    check_clean(dir)?;
    let store = open_provider(&options.config)?;
    let keystore = fetch_keystore(&*store).await?;
    let vault = keystore.unlock(secret)?;
    let ids = list(&*store).await?;
    let id = match &options.id {
        Some(id) => ids.iter().find(|i| *i == id).context("this backup does not exist")?,
        None => ids.last().context("the storage has no complete backup")?,
    };
    let manifest: Manifest = serde_json::from_slice(&fetch(&*store, &vault, id, "manifest").await?)
        .context("the backup manifest is damaged")?;
    if manifest.version != 1 {
        bail!("the backup was made by a newer version of Dyskova");
    }

    std::fs::create_dir_all(dir.join("staging"))?;
    let mut ready = Vec::new();
    for file in &manifest.files {
        let known = [DB_FILE, "tls-cert.pem", "tls-key.pem"];
        let name = known.into_iter().find(|n| *n == file.name).context("unexpected file")?;
        let tmp = TempFile(dir.join("staging").join(format!("restore-{name}")));
        app::write_private(&tmp.0, b"")?;
        let mut out = std::fs::OpenOptions::new().append(true).open(&tmp.0)?;
        let mut hash = blake3::Hasher::new();
        for part in &file.parts {
            let piece = fetch(&*store, &vault, id, &part.to_string()).await?;
            hash.update(&piece);
            out.write_all(&piece)?;
        }
        out.sync_all()?;
        if hash.finalize().to_hex().as_str() != file.blake3 {
            bail!("{name} in the backup is damaged");
        }
        ready.push((name, tmp));
    }
    if ready.len() != 3 {
        bail!("the backup is not complete");
    }
    let db_copy = &ready.iter().find(|(n, _)| *n == DB_FILE).context("no database")?.1.0;
    prepare(db_copy, &vault, &options.config)?;

    // The database comes last: only it makes the installation count as set up.
    keystore.save(dir)?;
    if options.auto_unlock {
        vault.save_auto(dir)?;
    }
    ready.sort_by_key(|(name, _)| *name == DB_FILE);
    for suffix in ["", "-wal", "-shm"] {
        let old = dir.join(format!("{DB_FILE}{suffix}"));
        if old.exists() {
            std::fs::remove_file(old)?;
        }
    }
    for (name, tmp) in &ready {
        std::fs::rename(&tmp.0, dir.join(name))?;
    }
    std::fs::File::open(dir)?.sync_all()?;
    Ok(manifest)
}

/// Adjusts the restored database.
fn prepare(path: &Path, vault: &Vault, config: &StorageConfig) -> Result<()> {
    let db = Db::open(path)?;
    db.tx(|c| {
        let check: String = c.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        if check != "ok" {
            bail!("the restored database is damaged: {check}");
        }
        // Clients notice the new epoch and compare everything. Change numbers
        // continue far above every number given out before, also when the same
        // backup is restored twice.
        db::set_meta(c, "epoch", &Id::random().0)?;
        let jump = now_secs().saturating_mul(1_000_000);
        c.execute("UPDATE disks SET seq = MAX(seq + 1, ?1)", [jump])?;
        c.execute("DELETE FROM pair_codes", [])?;
        // A link that was used after the backup must not work again.
        c.execute("DELETE FROM upload_links", [])?;
        // The provider may have a new address or new credentials.
        for (name, _) in storage::names(c)? {
            let old = storage::load(c, Some(vault), &name)?;
            if old != *config && old.same_place(config) {
                storage::save(c, Some(vault), &name, config, true)?;
                tracing::info!("storage {name} now uses the given address and credentials");
            }
        }
        Ok(())
    })?;
    // Leaves a single file without a write-ahead log.
    db.read(|c| {
        let _: String = c.query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_and_daily_copies_are_kept() {
        let day = 86_400;
        let now = 100 * day + 3600;
        let ids: Vec<String> =
            (0..20 * 24).rev().map(|hours| format!("{:012}-00", now - hours * 3600)).collect();
        let kept = choose_kept(&ids, 3, now);
        assert!(ids[ids.len() - 3..].iter().all(|i| kept.contains(i)));
        assert_eq!(kept.len(), 3 - 2 + 6 + 1, "{kept:?}");
        assert!(kept.iter().all(|i| now - created_at(i) < 7 * day));
        let old = vec![format!("{:012}-00", 5), format!("{:012}-00", 6)];
        assert_eq!(choose_kept(&old, 2, now).len(), 2, "old copies stay when there are no others");
    }
}
