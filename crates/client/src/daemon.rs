//! The background service: keeps all configured disks mounted.

use crate::config::{Config, MountConfig};
use crate::engine::{DEFAULT_WRITE_STALL, Engine};
use crate::error::FsError;
use crate::ipc::{Answer, Command, DiskStatus, Handler};
use crate::remote::Remote;
use crate::{ipc, sync};
use anyhow::{Context, Result, bail};
use dyskova_common::ids::Id;
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[cfg(target_os = "linux")]
use crate::fuse as frontend;

struct Disk {
    config: MountConfig,
    engine: Arc<Engine>,
    // Dropped first when the disk is removed: no request arrives after that.
    mounted: Option<frontend::Mounted>,
}

impl Disk {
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
            loaded: Mutex::default(),
            reloading: tokio::sync::Mutex::new(()),
        })
    }

    /// Brings the running disks in line with the configuration file.
    fn reload(&self) -> Result<()> {
        let config = Config::load(&self.dir)?;
        let old = std::mem::replace(&mut *self.loaded.lock(), config.clone());
        let restart =
            old.server != config.server || old.write_stall_secs != config.write_stall_secs;

        let gone: Vec<Disk> = {
            let mut disks = self.disks.lock();
            let keep = |d: &Disk| {
                !restart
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
            tracing::info!("not paired yet; waiting for `dyskova pair`");
            return Ok(());
        };
        let remote = {
            let mut slot = self.remote.lock();
            if restart {
                slot.take();
            }
            slot.get_or_insert_with(|| {
                Arc::new(Remote::new(server, config.upload_limit, config.download_limit))
            })
            .clone()
        };
        remote.upload.set_rate(config.upload_limit);
        remote.download.set_rate(config.download_limit);

        let mut problems = Vec::new();
        for mount in &config.mounts {
            if let Some(disk) = self.disks.lock().get_mut(&mount.disk) {
                disk.engine.store.lock().set_limit(mount.cache_limit)?;
                disk.config = mount.clone();
                continue;
            }
            match self.start(mount, &config, &remote) {
                Ok(disk) => {
                    tracing::info!("mounted {} at {}", mount.name, mount.mountpoint.display());
                    self.disks.lock().insert(mount.disk, disk);
                }
                Err(e) => problems.push(format!("{}: {e:#}", mount.name)),
            }
        }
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
        let mounted = frontend::mount(&engine, &mount.mountpoint, mount.allow_other)?;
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

    /// Splits an absolute path into the disk and the path inside of it.
    fn locate(&self, path: &Path) -> Result<(Arc<Engine>, String)> {
        for disk in self.disks.lock().values() {
            if let Ok(rest) = path.strip_prefix(&disk.config.mountpoint) {
                let rest = rest.to_str().context("the path is not valid Unicode")?;
                return Ok((disk.engine.clone(), rest.to_owned()));
            }
        }
        bail!("{} is not on a Dyskova disk", path.display())
    }

    fn status(&self) -> Result<Vec<DiskStatus>> {
        self.disks
            .lock()
            .values()
            .map(|d| {
                let space = d.engine.space();
                let offline = d.engine.remote.offline_reason();
                Ok(DiskStatus {
                    name: d.config.name.clone(),
                    mountpoint: d.config.mountpoint.clone(),
                    mounted: d.mounted.as_ref().is_some_and(frontend::Mounted::alive),
                    online: offline.is_none(),
                    problem: offline.or_else(|| d.engine.sync_error.lock().clone()),
                    virtual_size: space.total,
                    used: space.used,
                    stats: sync::stats(&d.engine)?,
                    problems: d.engine.store.lock().problems()?,
                })
            })
            .collect()
    }

    async fn execute(&self, command: Command) -> Result<Answer> {
        let ok = |message: String| Ok(Answer::Done { message });
        match command {
            Command::Status => Ok(Answer::Status { disks: self.status()? }),
            Command::Reload => {
                let _guard = self.reloading.lock().await;
                tokio::task::block_in_place(|| self.reload())?;
                ok("configuration applied".into())
            }
            Command::Pin { path, pin } => {
                let (engine, inside) = self.locate(&path)?;
                let node = engine.resolve(&inside, cfg!(windows))?;
                match engine.set_pin(node.ino, pin) {
                    Err(FsError::NoSpace) => {
                        bail!("pinned files may use at most 90 % of the cache; raise its limit")
                    }
                    other => other?,
                }
                ok(format!("{} {}", if pin { "pinned" } else { "unpinned" }, path.display()))
            }
            Command::Pins => {
                let mut paths = Vec::new();
                for disk in self.disks.lock().values() {
                    let i = disk.engine.store.lock();
                    for node in i.pins()? {
                        let inside = i.path(&node)?;
                        let full = disk.config.mountpoint.join(inside.trim_start_matches('/'));
                        paths.push(full.display().to_string());
                    }
                }
                Ok(Answer::Paths { paths })
            }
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
                for (name, engine) in self.engines() {
                    sync::flush(&engine, Duration::from_secs(timeout_secs))
                        .await
                        .with_context(|| name)?;
                }
                ok("everything is uploaded".into())
            }
            Command::DropCache => {
                let mut freed = 0;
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
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("cannot create data folder {}", dir.display()))?;
    let daemon = Daemon::new(&dir, stop.clone());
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
        let _guard = daemon.reloading.lock().await;
        if let Err(e) = tokio::task::block_in_place(|| daemon.reload()) {
            tracing::error!("some disks could not be mounted: {e:#}");
        }
    }
    tokio::select! {
        () = stop.cancelled() => {}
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
