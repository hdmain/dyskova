//! Shared server state.

use crate::config::{Config, Settings};
use crate::db::{self, Db};
use crate::storage::spool::{SpoolStore, Spools};
use crate::storage::{self, BuildContext, SharedStore};
use crate::vault::{Keystore, Secret, Vault};
use anyhow::{Context, Result, bail};
use dyskova_common::ids::{ChunkHash, Id};
use dyskova_common::ratelimit::Limiter;
use dyskova_common::tls;
use parking_lot::Mutex;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Weak};
use tokio::sync::watch;

type ChunkLocks = HashMap<(Id, ChunkHash), Weak<tokio::sync::Mutex<()>>>;

/// Open storages, valid for one version of the configuration.
#[derive(Default)]
struct Stores {
    version: u64,
    open: HashMap<String, SharedStore>,
}

/// Traffic with all clients at one moment, for the chart on the dashboard.
#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct Sample {
    pub at: i64,
    /// Bytes per second since the sample before.
    pub received: u64,
    pub sent: u64,
}

const SAMPLE_SECS: u64 = 10;
const SAMPLES: usize = 360;

pub struct App {
    pub received: AtomicU64,
    pub sent: AtomicU64,
    pub samples: Mutex<VecDeque<Sample>>,
    pub config: Config,
    pub db: Arc<Db>,
    pub cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    settings: watch::Sender<Arc<Settings>>,
    /// Incoming and outgoing limits, seen from the clients.
    pub upload: Limiter,
    pub download: Limiter,
    vault: Mutex<Option<Arc<Vault>>>,
    stores: Mutex<Stores>,
    pub spools: Arc<Spools>,
    pub pbs: crate::pbs::State,
    /// Only one metadata backup runs at a time.
    pub backup_lock: tokio::sync::Mutex<()>,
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
        // A command may run while the server starts for the first time. Only one of them may
        // create the database and the certificate.
        let folder = std::fs::File::open(dir)?;
        folder.lock().context("cannot lock the data folder")?;
        let db = Db::open(&dir.join("dyskova.db"))?;
        db.tx(|c| {
            if db::get_meta(c, "epoch")?.is_none() {
                db::set_meta(c, "epoch", &Id::random().0)?;
            }
            Ok(())
        })?;
        let (cert, key) = load_or_create_cert(dir)?;
        let settings = load_settings(&db)?;
        let vault = Vault::load_auto(dir)?.map(Arc::new);
        Ok(Arc::new(Self {
            received: AtomicU64::default(),
            sent: AtomicU64::default(),
            samples: Mutex::default(),
            cert,
            key,
            upload: Limiter::new(settings.upload_limit),
            download: Limiter::new(settings.download_limit),
            settings: watch::Sender::new(Arc::new(settings)),
            vault: Mutex::new(vault),
            stores: Mutex::default(),
            spools: Arc::new(Spools::open(dir)?),
            pbs: Default::default(),
            backup_lock: tokio::sync::Mutex::default(),
            seqs: Mutex::default(),
            locks: Mutex::default(),
            db,
            config,
        }))
    }

    /// Records the traffic of the last hour.
    pub async fn sample_traffic(&self) {
        let (mut received, mut sent) = (0, 0);
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(SAMPLE_SECS)).await;
            let (r, s) = (self.received.load(Relaxed), self.sent.load(Relaxed));
            let mut samples = self.samples.lock();
            samples.push_back(Sample {
                at: dyskova_common::now_secs(),
                received: (r - received) / SAMPLE_SECS,
                sent: (s - sent) / SAMPLE_SECS,
            });
            if samples.len() > SAMPLES {
                samples.pop_front();
            }
            (received, sent) = (r, s);
        }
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

    pub fn has_keystore(&self) -> bool {
        Keystore::path(&self.config.data_dir).exists()
    }

    pub fn is_locked(&self) -> bool {
        self.has_keystore() && !matches!(self.vault_opt(), Ok(Some(_)))
    }

    /// The master key, if it is unlocked. Notices a key that the command line
    /// tool has just created.
    pub fn vault_opt(&self) -> Result<Option<Arc<Vault>>> {
        let mut vault = self.vault.lock();
        if vault.is_none() {
            *vault = Vault::load_auto(&self.config.data_dir)?.map(Arc::new);
        }
        Ok(vault.clone())
    }

    /// The master key, or an explanation why it is not available.
    pub fn vault(&self) -> Result<Arc<Vault>> {
        if let Some(vault) = self.vault_opt()? {
            return Ok(vault);
        }
        if self.has_keystore() {
            bail!("the server is locked; enter the encryption password first");
        }
        bail!("encryption is not set up yet (dyskova-server keys init)")
    }

    pub fn unlock(&self, secret: &Secret) -> Result<()> {
        let store = Keystore::load(&self.config.data_dir)?.context("encryption is not set up")?;
        let vault = store.unlock(secret)?;
        self.set_vault(vault);
        tracing::info!("the encryption key was unlocked");
        Ok(())
    }

    pub fn set_vault(&self, vault: Vault) {
        *self.vault.lock() = Some(Arc::new(vault));
        self.stores.lock().open.clear();
    }

    /// Waits for `secs` seconds, a value that may change while waiting.
    pub async fn pause(&self, secs: impl Fn(&Settings) -> u64) {
        let start = tokio::time::Instant::now();
        let mut settings = self.watch_settings();
        loop {
            let until = start + std::time::Duration::from_secs(secs(&settings.borrow_and_update()));
            tokio::select! {
                () = tokio::time::sleep_until(until) => return,
                _ = settings.changed() => {}
            }
        }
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
        let version = self.db.read(|c| db::get_meta(c, "storages_version"))?;
        let version = version.map_or(0, |v| db::counter(&v));
        {
            let mut stores = self.stores.lock();
            if stores.version != version {
                stores.open.clear();
                stores.version = version;
            } else if let Some(store) = stores.open.get(name) {
                return Ok(store.clone());
            }
        }
        let vault = self.vault_opt()?;
        let config = self.db.read(|c| {
            // Finds loops before following the references.
            storage::providers(c, vault.as_deref(), name)?;
            storage::load(c, vault.as_deref(), name)
        })?;
        let open = |below: &str| self.store(below);
        let context = BuildContext { vault, settings: self.settings.subscribe(), open: &open };
        let mut store = storage::build(&config, &context)?;
        if config.is_external() {
            let (shared, settings) = (self.spools.clone(), self.settings.subscribe());
            store = Arc::new(SpoolStore::new(name, store, config.parallel(), shared, settings)?);
        }
        let mut stores = self.stores.lock();
        if stores.version == version {
            stores.open.insert(name.to_owned(), store.clone());
        }
        Ok(store)
    }

    /// Builds a storage to try it out, without the upload cache.
    pub fn build_store(&self, config: &storage::StorageConfig) -> Result<SharedStore> {
        let open = |below: &str| {
            let vault = self.vault_opt()?;
            self.build_store(&self.db.read(|c| storage::load(c, vault.as_deref(), below))?)
        };
        let vault = self.vault_opt()?;
        storage::build(
            config,
            &BuildContext { vault, settings: self.settings.subscribe(), open: &open },
        )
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
