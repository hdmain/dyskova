//! Shared server state.

use crate::config::{Config, Settings};
use crate::db::{self, Db};
use crate::storage::{self, SharedStore};
use anyhow::{Context, Result};
use dyskova_common::ids::{ChunkHash, Id};
use dyskova_common::ratelimit::Limiter;
use dyskova_common::tls;
use parking_lot::Mutex;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use tokio::sync::watch;

type ChunkLocks = HashMap<(Id, ChunkHash), Weak<tokio::sync::Mutex<()>>>;

pub struct App {
    pub config: Config,
    pub db: Arc<Db>,
    pub cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    settings: watch::Sender<Arc<Settings>>,
    /// Incoming and outgoing limits, seen from the clients.
    pub upload: Limiter,
    pub download: Limiter,
    stores: Mutex<HashMap<String, SharedStore>>,
    seqs: Mutex<HashMap<Id, watch::Sender<u64>>>,
    locks: Mutex<ChunkLocks>,
}

/// Writes a private file so that it is complete or absent, never partial.
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("new");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("cannot write {}", tmp.display()))?;
    file.write_all(data)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

pub fn cert_path(dir: &Path) -> PathBuf {
    dir.join("tls-cert.pem")
}

pub fn key_path(dir: &Path) -> PathBuf {
    dir.join("tls-key.pem")
}

fn load_or_create_cert(dir: &Path) -> Result<(CertificateDer<'static>, PrivateKeyDer<'static>)> {
    let (cert_file, key_file) = (cert_path(dir), key_path(dir));
    if !cert_file.exists() {
        let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
        let host = host.trim();
        let mut names = vec!["dyskova".to_owned(), "localhost".to_owned()];
        if !host.is_empty() && host.is_ascii() && host != "localhost" {
            names.push(host.to_owned());
        }
        let key = rcgen::KeyPair::generate()?;
        let mut params = rcgen::CertificateParams::new(names)?;
        params.distinguished_name.push(rcgen::DnType::CommonName, "Dyskova server");
        // Clients pin this certificate, so replacing it means pairing again.
        params.not_before = rcgen::date_time_ymd(2024, 1, 1);
        params.not_after = rcgen::date_time_ymd(2099, 1, 1);
        let cert = params.self_signed(&key)?;
        write_private(&key_file, key.serialize_pem().as_bytes())?;
        write_private(&cert_file, cert.pem().as_bytes())?;
        tracing::info!("created a new TLS certificate");
    }
    let cert = CertificateDer::from_pem_file(&cert_file).context("cannot read the certificate")?;
    let key = PrivateKeyDer::from_pem_file(&key_file).context("cannot read the TLS key")?;
    Ok((cert, key))
}

pub fn load_settings(db: &Db) -> Result<Settings> {
    match db.read(|c| db::get_meta(c, "settings"))? {
        Some(raw) => serde_json::from_slice(&raw).context("the stored settings are invalid"),
        None => Ok(Settings::default()),
    }
}

impl App {
    pub fn open(config: Config) -> Result<Arc<Self>> {
        let dir = &config.data_dir;
        std::fs::create_dir_all(dir.join("staging"))
            .with_context(|| format!("cannot use data folder {}", dir.display()))?;
        let db = Db::open(&dir.join("dyskova.db"))?;
        db.tx(|c| {
            if db::get_meta(c, "epoch")?.is_none() {
                db::set_meta(c, "epoch", &Id::random().0)?;
            }
            Ok(())
        })?;
        let (cert, key) = load_or_create_cert(dir)?;
        let settings = load_settings(&db)?;
        Ok(Arc::new(Self {
            cert,
            key,
            upload: Limiter::new(settings.upload_limit),
            download: Limiter::new(settings.download_limit),
            settings: watch::Sender::new(Arc::new(settings)),
            stores: Mutex::default(),
            seqs: Mutex::default(),
            locks: Mutex::default(),
            db,
            config,
        }))
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        tls::fingerprint(&self.cert)
    }

    pub fn tls_key(&self) -> PrivateKeyDer<'static> {
        self.key.clone_key()
    }

    pub fn epoch(&self) -> Result<Id> {
        let raw = self.db.read(|c| db::get_meta(c, "epoch"))?.context("the epoch is missing")?;
        Id::from_slice(&raw).context("the epoch is invalid")
    }

    pub fn settings(&self) -> Arc<Settings> {
        self.settings.borrow().clone()
    }

    pub fn watch_settings(&self) -> watch::Receiver<Arc<Settings>> {
        self.settings.subscribe()
    }

    pub fn save_settings(&self, new: &Settings) -> Result<()> {
        new.validate()?;
        self.db.tx(|c| db::set_meta(c, "settings", &serde_json::to_vec(new)?))?;
        self.reload_settings()
    }

    /// Picks up settings changed by the command line tool.
    pub fn reload_settings(&self) -> Result<()> {
        let new = load_settings(&self.db)?;
        self.settings.send_if_modified(|current| {
            let changed = **current != new;
            if changed {
                self.upload.set_rate(new.upload_limit);
                self.download.set_rate(new.download_limit);
                *current = Arc::new(new);
            }
            changed
        });
        Ok(())
    }

    /// Store that holds the chunks of a disk.
    pub fn store_for_disk(&self, disk: Id) -> Result<SharedStore> {
        let name: String = self.db.read(|c| {
            c.query_row("SELECT storage FROM disks WHERE id = ?1", [disk.0], |r| r.get(0))
                .context("the disk does not exist")
        })?;
        self.store(&name)
    }

    pub fn store(&self, name: &str) -> Result<SharedStore> {
        if let Some(store) = self.stores.lock().get(name) {
            return Ok(store.clone());
        }
        let config = self.db.read(|c| storage::load(c, name))?;
        let store = storage::build(&config)?;
        self.stores.lock().insert(name.to_owned(), store.clone());
        Ok(store)
    }

    /// Wakes clients waiting for changes on this disk.
    pub fn announce(&self, disk: Id, seq: u64) {
        let mut seqs = self.seqs.lock();
        let tx = seqs.entry(disk).or_insert_with(|| watch::Sender::new(0));
        tx.send_if_modified(|v| {
            let newer = seq > *v;
            *v = seq.max(*v);
            newer
        });
    }

    pub fn watch_disk(&self, disk: Id) -> watch::Receiver<u64> {
        self.seqs.lock().entry(disk).or_insert_with(|| watch::Sender::new(0)).subscribe()
    }

    /// Serialises storing and deleting the same chunk.
    pub async fn lock_chunk(&self, disk: Id, hash: ChunkHash) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.locks.lock();
            if locks.len() > 4096 {
                locks.retain(|_, l| l.strong_count() > 0);
            }
            match locks.get(&(disk, hash)).and_then(Weak::upgrade) {
                Some(l) => l,
                None => {
                    let l = Arc::new(tokio::sync::Mutex::new(()));
                    locks.insert((disk, hash), Arc::downgrade(&l));
                    l
                }
            }
        };
        lock.lock_owned().await
    }
}
