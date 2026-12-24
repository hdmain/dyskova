//! Objects on the disk of the server that still have to go to a provider.
//!
//! An upload is finished for a client when its data is here. From here it goes to the
//! provider in the background, at the pace the provider allows. Objects lie below all
//! layers, so they are encrypted like at the provider.

use super::outage::Paused;
use super::{SharedStore, Space, Store, local::LocalStore};
use crate::config::Settings;
use anyhow::{Context, Result};
use async_trait::async_trait;
use bytes::Bytes;
use futures::{StreamExt, stream};
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::{Notify, watch};

/// Part of the file system that is never used, so the server itself keeps working.
const KEEP_FREE: u64 = 1 << 30;
const ROUND: Duration = Duration::from_secs(5);
const LONGEST_PAUSE: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Waiting {
    pub objects: u64,
    pub bytes: u64,
}

/// Objects of one storage. Another process, such as `dyskova-server backup`, can send
/// some of them, so each one is known by its name.
#[derive(Default)]
struct Queue {
    /// Position in the queue and size.
    objects: HashMap<String, (u64, u64)>,
    bytes: u64,
    last: u64,
}

impl Queue {
    fn add(&mut self, key: &str, bytes: u64) {
        self.remove(key);
        self.last += 1;
        self.objects.insert(key.to_owned(), (self.last, bytes));
        self.bytes += bytes;
    }

    fn remove(&mut self, key: &str) {
        if let Some((_, bytes)) = self.objects.remove(key) {
            self.bytes -= bytes;
        }
    }
}

type Lock = Arc<tokio::sync::Mutex<()>>;
type WeakLock = Weak<tokio::sync::Mutex<()>>;

/// What the spools of all storages share. Storages are opened again after every change of
/// the configuration, this stays.
pub struct Spools {
    dir: PathBuf,
    queues: Mutex<HashMap<String, Queue>>,
    /// Storing, sending and deleting the same object never overlap.
    locks: Mutex<HashMap<(String, String), WeakLock>>,
    added: Notify,
    /// Ends the pauses after failures.
    pub hurry: Notify,
}

impl Spools {
    pub fn open(data_dir: &Path) -> Result<Self> {
        let dir = data_dir.join("spool");
        let mut queues = HashMap::new();
        if dir.exists() {
            for entry in std::fs::read_dir(&dir)?.flatten() {
                let mut queue = Queue::default();
                let mut list = files(&entry.path())?;
                list.sort_by_key(|(_, _, time)| *time);
                for (path, size, _) in list {
                    if let Some(key) = path.strip_prefix(entry.path())?.to_str() {
                        queue.add(key, size);
                    }
                }
                if let Ok(name) = entry.file_name().into_string() {
                    queues.insert(name, queue);
                }
            }
        }
        Ok(Self {
            dir,
            queues: Mutex::new(queues),
            locks: Mutex::default(),
            added: Notify::new(),
            hurry: Notify::new(),
        })
    }

    pub fn waiting(&self, storage: &str) -> Waiting {
        let queues = self.queues.lock();
        queues.get(storage).map_or_else(Waiting::default, |q| Waiting {
            objects: q.objects.len() as u64,
            bytes: q.bytes,
        })
    }

    fn lock(&self, storage: &str, key: &str) -> Lock {
        let mut locks = self.locks.lock();
        if locks.len() > 4096 {
            locks.retain(|_, l| l.strong_count() > 0);
        }
        let id = (storage.to_owned(), key.to_owned());
        if let Some(lock) = locks.get(&id).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Lock::default();
        locks.insert(id, Arc::downgrade(&lock));
        lock
    }

    fn removed(&self, storage: &str, key: &str) {
        if let Some(queue) = self.queues.lock().get_mut(storage) {
            queue.remove(key);
        }
    }
}

/// Path, size and time of every complete object below a folder.
fn files(dir: &Path) -> Result<Vec<(PathBuf, u64, std::time::SystemTime)>> {
    let (mut out, mut stack) = (Vec::new(), vec![dir.to_owned()]);
    while let Some(folder) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else { continue };
        for entry in entries {
            let entry = entry?;
            // An object can disappear at any time, because it was sent.
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_dir() {
                out.push((entry.path(), meta.len(), meta.modified()?));
            } else if !(folder == dir && entry.file_name() == super::local::TMP) {
                stack.push(entry.path());
            }
        }
    }
    Ok(out)
}

pub struct SpoolStore {
    name: String,
    local: LocalStore,
    inner: SharedStore,
    /// Objects sent at the same time.
    parallel: usize,
    shared: Arc<Spools>,
    settings: watch::Receiver<Arc<Settings>>,
}

impl SpoolStore {
    pub fn new(
        name: &str,
        inner: SharedStore,
        parallel: usize,
        shared: Arc<Spools>,
        settings: watch::Receiver<Arc<Settings>>,
    ) -> Result<Self> {
        std::fs::create_dir_all(&shared.dir).context("cannot create the upload cache")?;
        let local = LocalStore::open(&shared.dir.join(name))?;
        Ok(Self { name: name.to_owned(), local, inner, parallel, shared, settings })
    }

    /// Claims space for an object if there is some.
    async fn claim(&self, key: &str, bytes: u64) -> bool {
        let limit = self.settings.borrow().upload_cache;
        let free = self.local.space().await.ok().flatten().map_or(0, |s| s.free);
        if free < bytes + KEEP_FREE {
            return false;
        }
        let mut queues = self.shared.queues.lock();
        if queues.values().map(|q| q.bytes).sum::<u64>() + bytes > limit {
            return false;
        }
        queues.entry(self.name.clone()).or_default().add(key, bytes);
        true
    }

    fn has_room(&self) -> bool {
        let used: u64 = self.shared.queues.lock().values().map(|q| q.bytes).sum();
        used + (dyskova_common::CHUNK_SIZE as u64) * 2 <= self.settings.borrow().upload_cache
    }

    async fn drop_local(&self, key: &str) -> Result<()> {
        self.local.delete(key).await?;
        self.shared.removed(&self.name, key);
        Ok(())
    }

    async fn send(&self, key: &str) -> Result<()> {
        let lock = self.shared.lock(&self.name, key);
        let _guard = lock.lock().await;
        // Deleted in the meantime when it is not there any more.
        if let Some(data) = self.local.get(key).await? {
            self.inner.put(key, data).await?;
        }
        self.drop_local(key).await
    }
}

#[async_trait]
impl Store for SpoolStore {
    async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        super::check_key(key)?;
        let lock = self.shared.lock(&self.name, key);
        let _guard = lock.lock().await;
        self.drop_local(key).await?;
        if !self.claim(key, data.len() as u64).await {
            return self.inner.put(key, data).await;
        }
        if let Err(e) = self.local.put(key, data.clone()).await {
            self.shared.removed(&self.name, key);
            tracing::warn!("cannot use the upload cache: {e:#}");
            return self.inner.put(key, data).await;
        }
        self.shared.added.notify_one();
        Ok(())
    }

    async fn put_through(&self, key: &str, data: Bytes) -> Result<()> {
        let lock = self.shared.lock(&self.name, key);
        let _guard = lock.lock().await;
        self.inner.put(key, data).await?;
        self.drop_local(key).await
    }

    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        // It leaves this place only after it has arrived at the other one.
        match self.local.get(key).await? {
            Some(data) => Ok(Some(data)),
            None => self.inner.get(key).await,
        }
    }

    async fn delete(&self, key: &str) -> Result<()> {
        let lock = self.shared.lock(&self.name, key);
        let _guard = lock.lock().await;
        self.drop_local(key).await?;
        self.inner.delete(key).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let mut out = self.local.list(prefix).await?;
        out.extend(self.inner.list(prefix).await?);
        out.sort();
        out.dedup();
        Ok(out)
    }

    async fn space(&self) -> Result<Option<Space>> {
        self.inner.space().await
    }

    fn outage(&self, key: &str) -> Option<Paused> {
        self.inner.outage(key)
    }

    fn accepts(&self, key: &str) -> bool {
        self.has_room() || self.inner.accepts(key)
    }

    fn try_now(&self) {
        self.inner.try_now();
        self.shared.hurry.notify_waiters();
    }

    async fn send_waiting(&self) -> Result<()> {
        let mut list: Vec<(u64, String)> = match self.shared.queues.lock().get(&self.name) {
            Some(queue) => queue.objects.iter().map(|(k, (n, _))| (*n, k.clone())).collect(),
            None => return Ok(()),
        };
        // The oldest first, so nothing waits forever.
        list.sort_unstable();
        let stop = AtomicBool::new(false);
        let failed = Mutex::new(None);
        stream::iter(list)
            .for_each_concurrent(self.parallel, |(_, key)| {
                let (stop, failed) = (&stop, &failed);
                async move {
                    if stop.load(Relaxed) {
                        return;
                    }
                    if let Err(e) = self.send(&key).await {
                        stop.store(true, Relaxed);
                        failed.lock().get_or_insert(e);
                    }
                }
            })
            .await;
        failed.into_inner().map_or(Ok(()), Err)
    }
}

/// Sends waiting objects as long as the server runs.
pub async fn run(app: Arc<crate::app::App>) {
    let mut tasks: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
    loop {
        let names: Vec<String> = {
            let queues = app.spools.queues.lock();
            queues.iter().filter(|(_, q)| !q.objects.is_empty()).map(|(n, _)| n.clone()).collect()
        };
        for name in names {
            if tasks.get(&name).is_none_or(tokio::task::JoinHandle::is_finished) {
                tasks.insert(name.clone(), tokio::spawn(send_all(app.clone(), name)));
            }
        }
        let _ = tokio::time::timeout(ROUND, app.spools.added.notified()).await;
        // Several objects that arrive together are one round.
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn send_all(app: Arc<crate::app::App>, name: String) {
    let mut pause = Duration::from_secs(5);
    loop {
        let work = async {
            let known = app.db.read(super::names)?.iter().any(|(n, _)| *n == name);
            if !known {
                // A storage can only be removed when no disk needs its data.
                app.spools.queues.lock().remove(&name);
                tokio::fs::remove_dir_all(app.spools.dir.join(&name)).await?;
                return Ok(());
            }
            if app.is_locked() {
                anyhow::bail!("the server is locked");
            }
            let store = app.store(&name)?;
            let result = store.send_waiting().await;
            if let (Err(_), Some(paused)) = (&result, store.outage("")) {
                // It was already logged.
                return Err(paused.into());
            }
            result
        };
        let error: anyhow::Error = match work.await {
            Ok(()) => return,
            Err(e) => e,
        };
        let wait = match error.downcast_ref::<Paused>() {
            Some(paused) => paused.wait + Duration::from_millis(100),
            None => {
                tracing::error!("cannot send waiting data to storage {name}: {error:#}");
                pause = (pause * 2).min(LONGEST_PAUSE);
                pause
            }
        };
        let _ = tokio::time::timeout(wait, app.spools.hurry.notified()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &Path, limit: u64) -> (SpoolStore, Arc<LocalStore>, Arc<Spools>) {
        let provider = Arc::new(LocalStore::open(&dir.join("provider")).unwrap());
        let shared = Arc::new(Spools::open(dir).unwrap());
        let settings = Settings { upload_cache: limit, ..Default::default() };
        let settings = watch::Sender::new(Arc::new(settings)).subscribe();
        let spool = SpoolStore::new("x", provider.clone(), 2, shared.clone(), settings).unwrap();
        (spool, provider, shared)
    }

    #[tokio::test]
    async fn objects_wait_here_and_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let limit = 40;
        let (spool, provider, shared) = store(dir.path(), limit);
        spool.put("a/1", vec![1; 20].into()).await.unwrap();
        spool.put("a/2", vec![2; 20].into()).await.unwrap();
        assert!(provider.list("").await.unwrap().is_empty());
        assert_eq!(shared.waiting("x"), Waiting { objects: 2, bytes: 40 });
        // No room any more, so it goes to the provider at once.
        spool.put("a/3", vec![3; 20].into()).await.unwrap();
        assert_eq!(provider.list("").await.unwrap(), ["a/3"]);
        assert_eq!(spool.list("a").await.unwrap(), ["a/1", "a/2", "a/3"]);
        assert_eq!(spool.get("a/1").await.unwrap().unwrap(), vec![1; 20]);
        spool.delete("a/2").await.unwrap();
        drop((spool, shared));

        let (spool, provider, shared) = store(dir.path(), limit);
        assert_eq!(shared.waiting("x"), Waiting { objects: 1, bytes: 20 });
        // Storing the same object again must not count twice.
        spool.put("a/1", vec![1; 20].into()).await.unwrap();
        assert_eq!(shared.waiting("x"), Waiting { objects: 1, bytes: 20 });
        spool.put_through("backup", "b".into()).await.unwrap();
        spool.send_waiting().await.unwrap();
        assert_eq!(shared.waiting("x"), Waiting::default());
        assert_eq!(provider.list("").await.unwrap(), ["a/1", "a/3", "backup"]);
        assert_eq!(spool.get("a/1").await.unwrap().unwrap(), vec![1; 20]);
        assert!(spool.local.list("").await.unwrap().is_empty());
    }
}
