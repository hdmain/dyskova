//! The background service: keeps all configured disks mounted.

use crate::config::{Config, MountConfig};
use crate::engine::{DEFAULT_WRITE_STALL, Engine};
#[cfg(not(windows))]
use crate::error::FsError;
use crate::ipc::{Answer, Command, DiskStatus, Handler};
use crate::remote::Remote;
use crate::{ipc, sync};
use anyhow::{Context, Result, bail};
use dyskova_common::ids::Id;
use dyskova_common::proto::ClientStats;
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[cfg(windows)]
use crate::folder as frontend;
#[cfg(target_os = "linux")]
use crate::fuse as frontend;

struct Disk {
    config: MountConfig,
    engine: Arc<Engine>,
    // Dropped first when the disk is removed: no request arrives after that.
    mounted: Option<frontend::Mounted>,
}

impl Disk {
    /// Whether the folder was deleted, so it has to be created again.
    fn is_broken(&self) -> bool {
        cfg!(windows) && !self.mounted.as_ref().is_some_and(frontend::Mounted::alive)
    }

    fn stop(mut self) {
        // Unmounting waits for programs that use the disk, so it must not
        // block the async runtime.
        tokio::task::block_in_place(|| self.mounted.take());
        self.engine.stop.cancel();
        if let Err(e) = self.engine.save_counters().and_then(|()| self.engine.store.lock().sync()) {
            tracing::error!("cannot save the state of {}: {e}", self.config.name);
        }
    }
}

pub struct Daemon {
    dir: PathBuf,
    stop: CancellationToken,
    remote: Mutex<Option<Arc<Remote>>>,
    disks: Mutex<BTreeMap<Id, Disk>>,
    /// Disks that could not be mounted, with the reason.
    failed: Mutex<BTreeMap<Id, (MountConfig, String)>>,
    loaded: Mutex<Config>,
    reloading: tokio::sync::Mutex<()>,
}

impl Daemon {
    pub fn new(dir: &Path, stop: CancellationToken) -> Arc<Self> {
        Arc::new(Self {
            dir: dir.to_owned(),
            stop,
            remote: Mutex::default(),
            disks: Mutex::default(),
            failed: Mutex::default(),
            loaded: Mutex::default(),
            reloading: tokio::sync::Mutex::new(()),
        })
    }

    /// Brings the running disks in line with the configuration file.
    fn reload(&self) -> Result<()> {
        let config = Config::load(&self.dir)?;
        let old = std::mem::replace(&mut *self.loaded.lock(), config.clone());
        let other_server = match (&old.server, &config.server) {
            (Some(a), Some(b)) => !a.same_device(b),
            (a, b) => a.is_some() != b.is_some(),
        };
        let restart = other_server || old.write_stall_secs != config.write_stall_secs;

        let gone: Vec<Disk> = {
            let mut disks = self.disks.lock();
            let keep = |d: &Disk| {
                !restart
                    && !d.is_broken()
                    && config.mounts.iter().any(|m| {
                        // A changed cache limit does not need a remount.
                        MountConfig { cache_limit: d.config.cache_limit, ..m.clone() } == d.config
                    })
            };
            let ids: Vec<Id> = disks.iter().filter(|(_, d)| !keep(d)).map(|(id, _)| *id).collect();
            ids.into_iter().filter_map(|id| disks.remove(&id)).collect()
        };
        for disk in gone {
            tracing::info!("unmounting {}", disk.config.mountpoint.display());
            disk.stop();
        }
        let Some(server) = config.server.clone() else {
            self.remote.lock().take();
            self.failed.lock().clear();
            tracing::info!("not paired yet; waiting for `dyskova pair`");
            return Ok(());
        };
        let remote = {
            let mut slot = self.remote.lock();
            if restart {
                slot.take();
            }
            slot.get_or_insert_with(|| {
                Arc::new(Remote::new(server.clone(), config.upload_limit, config.download_limit))
            })
            .clone()
        };
        if !restart && old.server.as_ref() != Some(&server) {
            // Another way to the same server does not need a remount.
            remote.move_to(server);
        }
        remote.upload.set_rate(config.upload_limit);
        remote.download.set_rate(config.download_limit);

        let mut failed = BTreeMap::new();
        for mount in &config.mounts {
            if let Some(disk) = self.disks.lock().get_mut(&mount.disk) {
                disk.engine.store.lock().set_limit(mount.cache_limit)?;
                #[cfg(windows)]
                disk.mounted.iter().for_each(|m| m.set_limit(mount.cache_limit));
                disk.config = mount.clone();
                continue;
            }
            match self.start(mount, &config, &remote) {
                Ok(disk) => {
                    tracing::info!("mounted {} at {}", mount.name, mount.mountpoint.display());
                    self.disks.lock().insert(mount.disk, disk);
                }
                Err(e) => {
                    failed.insert(mount.disk, (mount.clone(), format!("{e:#}")));
                }
            }
        }
        let problems: Vec<_> = failed.values().map(|(m, e)| format!("{}: {e}", m.name)).collect();
        *self.failed.lock() = failed;
        if problems.is_empty() { Ok(()) } else { bail!("{}", problems.join("; ")) }
    }

    fn start(&self, mount: &MountConfig, config: &Config, remote: &Arc<Remote>) -> Result<Disk> {
        let engine = Engine::open(
            mount.disk,
            &self.dir.join("disks").join(mount.disk.to_string()),
            mount.cache_limit,
            config.write_stall_secs.map_or(DEFAULT_WRITE_STALL, Duration::from_secs),
            remote.clone(),
            self.stop.child_token(),
        )?;
        let mounted = frontend::mount(&engine, mount)?;
        let mut tasks = sync::start(&engine);
        let name = mount.name.clone();
        tokio::spawn(async move {
            while let Some(result) = tasks.join_next().await {
                if let Err(e) = result {
                    tracing::error!("a background task of {name} failed: {e}");
                    // Without its loops the disk would silently stop syncing.
                    std::process::abort();
                }
            }
        });
        Ok(Disk { config: mount.clone(), engine, mounted: Some(mounted) })
    }

    fn engine(&self, name: &str) -> Result<Arc<Engine>> {
        let disks = self.disks.lock();
        let found = disks.values().find(|d| {
            d.config.name.eq_ignore_ascii_case(name) || d.config.mountpoint == Path::new(name)
        });
        Ok(found.with_context(|| format!("disk {name:?} is not mounted"))?.engine.clone())
    }

    fn engines(&self) -> Vec<(String, Arc<Engine>)> {
        self.disks.lock().values().map(|d| (d.config.name.clone(), d.engine.clone())).collect()
    }

    #[cfg(windows)]
    fn waiters(&self) -> Vec<(String, frontend::Waiter)> {
        let disks = self.disks.lock();
        let waiter = |d: &Disk| Some((d.config.name.clone(), d.mounted.as_ref()?.waiter()));
        disks.values().filter_map(waiter).collect()
    }

    /// Splits an absolute path into the disk and the path inside of it.
    #[cfg(not(windows))]
    fn locate(&self, path: &Path) -> Result<(Arc<Engine>, String)> {
        for disk in self.disks.lock().values() {
            if let Ok(rest) = path.strip_prefix(&disk.config.mountpoint) {
                let rest = rest.to_str().context("the path is not valid Unicode")?;
                return Ok((disk.engine.clone(), frontend::inside(rest)));
            }
        }
        bail!("{} is not on a Dyskova disk", path.display())
    }

    #[cfg(not(windows))]
    fn set_pin(&self, path: &Path, pin: bool) -> Result<()> {
        let (engine, inside) = self.locate(path)?;
        let node = engine.resolve(&inside)?;
        match engine.set_pin(node.ino, pin) {
            Err(FsError::NoSpace) => {
                bail!("pinned files may use at most 90 % of the cache; raise its limit")
            }
            other => Ok(other?),
        }
    }

    fn pins(&self) -> Result<Vec<String>> {
        let mut paths = Vec::new();
        #[cfg(windows)]
        for (_, waiter) in self.waiters() {
            paths.extend(waiter.pins()?.iter().map(|p| p.display().to_string()));
        }
        #[cfg(not(windows))]
        for disk in self.disks.lock().values() {
            let i = disk.engine.store.lock();
            for node in i.pins()? {
                let full = frontend::outside(&disk.config.mountpoint, &i.path(&node)?);
                paths.push(full.display().to_string());
            }
        }
        Ok(paths)
    }

    fn status(&self) -> Result<Vec<DiskStatus>> {
        let online = self.remote.lock().as_ref().is_some_and(|r| r.offline_reason().is_none());
        let failed: Vec<_> = self
            .failed
            .lock()
            .values()
            .map(|(mount, problem)| {
                Ok(DiskStatus {
                    name: mount.name.clone(),
                    mountpoint: mount.mountpoint.clone(),
                    mounted: false,
                    online,
                    problem: Some(problem.clone()),
                    virtual_size: 0,
                    used: 0,
                    receiving: 0,
                    stats: ClientStats { cache_limit: mount.cache_limit, ..Default::default() },
                    problems: Vec::new(),
                })
            })
            .collect();
        self.disks
            .lock()
            .values()
            .map(|d| {
                let space = d.engine.space();
                let offline = d.engine.remote.offline_reason();
                let receiving = d.engine.outside.lock().map_or(0, |o| o.receiving);
                Ok(DiskStatus {
                    name: d.config.name.clone(),
                    mountpoint: d.config.mountpoint.clone(),
                    mounted: d.mounted.as_ref().is_some_and(frontend::Mounted::alive),
                    online: offline.is_none(),
                    problem: offline
                        .or_else(|| d.engine.storage_problem())
                        .or_else(|| d.engine.sync_error.lock().clone()),
                    virtual_size: space.total,
                    used: space.used,
                    receiving,
                    stats: sync::stats(&d.engine)?,
                    problems: d.engine.store.lock().problems()?,
                })
            })
            .chain(failed)
            .collect()
    }

    async fn execute(&self, command: Command) -> Result<Answer> {
        let ok = |message: String| Ok(Answer::Done { message });
        if !matches!(command, Command::Reload | Command::Status) {
            // Right after the start the disks are not there yet.
            drop(self.reloading.lock().await);
        }
        match command {
            Command::Status => {
                let paired = self.loaded.lock().server.is_some();
                Ok(Answer::Status { paired, disks: self.status()? })
            }
            Command::Reload => {
                let _guard = self.reloading.lock().await;
                tokio::task::block_in_place(|| self.reload())?;
                ok("configuration applied".into())
            }
            Command::Pin { path, pin } => {
                #[cfg(windows)]
                {
                    let waiters = self.waiters();
                    let found = waiters.iter().find(|(_, w)| w.has(&path));
                    let (_, waiter) = found
                        .with_context(|| format!("{} is not on a Dyskova disk", path.display()))?;
                    tokio::task::block_in_place(|| waiter.pin(&path, pin))?;
                }
                #[cfg(not(windows))]
                self.set_pin(&path, pin)?;
                ok(format!("{} {}", if pin { "pinned" } else { "unpinned" }, path.display()))
            }
            Command::Pins => Ok(Answer::Paths { paths: self.pins()? }),
            Command::Trash { disk } => {
                let engine = self.engine(&disk)?;
                Ok(Answer::Trash { entries: engine.remote.trash(engine.disk).await? })
            }
            Command::Restore { disk, id } => {
                let engine = self.engine(&disk)?;
                engine.remote.trash_restore(engine.disk, id.parse()?).await?;
                ok("restored".into())
            }
            Command::Flush { timeout_secs } => {
                let timeout = Duration::from_secs(timeout_secs);
                #[cfg(windows)]
                let deadline = std::time::Instant::now() + timeout;
                #[cfg(windows)]
                for (name, waiter) in self.waiters() {
                    waiter.collected(false, deadline).await.with_context(|| name)?;
                }
                for (name, engine) in self.engines() {
                    sync::flush(&engine, timeout).await.with_context(|| name)?;
                }
                #[cfg(windows)]
                for (name, waiter) in self.waiters() {
                    waiter.collected(true, deadline).await.with_context(|| name)?;
                }
                ok("everything is uploaded".into())
            }
            Command::DropCache => {
                let mut freed = 0;
                #[cfg(windows)]
                for (_, waiter) in self.waiters() {
                    freed += waiter.free_all().await?;
                }
                for (_, engine) in self.engines() {
                    freed += engine.store.lock().drop_clean()?;
                }
                ok(format!("{freed} bytes freed"))
            }
        }
    }
}

impl Handler for Daemon {
    async fn handle(&self, command: Command) -> Answer {
        self.execute(command).await.unwrap_or_else(|e| Answer::Failed { message: format!("{e:#}") })
    }
}

/// Runs until `stop` is cancelled.
pub async fn run(dir: PathBuf, stop: CancellationToken) -> Result<()> {
    crate::config::create_data_dir(&dir)?;
    let daemon = Daemon::new(&dir, stop.clone());
    let loading = daemon.reloading.lock().await;
    let control = tokio::spawn({
        let (dir, daemon) = (dir.clone(), daemon.clone());
        async move { ipc::serve(&dir, daemon).await }
    });
    // Another running instance must be detected before the caches are opened.
    tokio::time::sleep(Duration::from_millis(100)).await;
    if control.is_finished() {
        return control.await?;
    }
    {
        if let Err(e) = tokio::task::block_in_place(|| daemon.reload()) {
            tracing::error!("some disks could not be mounted: {e:#}");
        }
        drop(loading);
    }
    // The reason may disappear, for example when a drive is connected.
    let retry = async {
        let mut every = tokio::time::interval(Duration::from_secs(30));
        loop {
            every.tick().await;
            let broken = daemon.disks.lock().values().any(Disk::is_broken);
            if broken || !daemon.failed.lock().is_empty() {
                let _guard = daemon.reloading.lock().await;
                if let Err(e) = tokio::task::block_in_place(|| daemon.reload()) {
                    tracing::debug!("still not mounted: {e:#}");
                }
            }
        }
    };
    tokio::select! {
        () = stop.cancelled() => {}
        () = retry => {}
        result = control => {
            tracing::error!("the control channel failed");
            result??;
        }
    }
    tracing::info!("shutting down");
    let disks = std::mem::take(&mut *daemon.disks.lock());
    for (_, disk) in disks {
        disk.stop();
    }
    Ok(())
}
