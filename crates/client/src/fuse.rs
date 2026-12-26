//! Linux front end: exposes an [`Engine`] as a FUSE file system.

use crate::engine::{Engine, Invalidate};
use crate::error::{FsError, FsResult};
use crate::store::Node;
use anyhow::{Context, Result, bail};
use dyskova_common::proto::Kind;
use fuser::{
    AccessFlags, BackgroundSession, BsdFileFlags, Config, Errno, FileAttr, FileHandle, FileType,
    Filesystem, FopenFlags, Generation, INodeNo, InitFlags, KernelConfig, LockOwner, MountOption,
    OpenFlags, RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty,
    ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, ReplyXattr, Request, SessionACL, TimeOrNow,
    WriteFlags,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::runtime::Handle;

/// Changes from other devices are announced with explicit invalidations, so
/// this only limits how long a missed announcement could matter.
const TTL: Duration = Duration::from_secs(1);
const BLOCK: u32 = 4096;
/// How long other programs may keep a mount that is being ended.
const PATIENCE: Duration = Duration::from_secs(3);

impl From<FsError> for Errno {
    fn from(e: FsError) -> Self {
        match e {
            FsError::NotFound => Errno::ENOENT,
            FsError::Exists => Errno::EEXIST,
            FsError::NotDir => Errno::ENOTDIR,
            FsError::IsDir => Errno::EISDIR,
            FsError::NotEmpty => Errno::ENOTEMPTY,
            FsError::NoSpace => Errno::ENOSPC,
            FsError::Invalid => Errno::EINVAL,
            FsError::NameTooLong => Errno::ENAMETOOLONG,
            FsError::BadHandle => Errno::EBADF,
            FsError::Offline(m) => {
                tracing::debug!("read failed while offline: {m}");
                Errno::EIO
            }
            FsError::Io(m) => {
                tracing::error!("input/output error: {m}");
                Errno::EIO
            }
        }
    }
}

struct DirEntry {
    ino: u64,
    kind: FileType,
    name: String,
}

struct Fs {
    engine: Arc<Engine>,
    rt: Handle,
    uid: u32,
    gid: u32,
    /// Folder listings are fixed when the folder is opened, so entries are
    /// neither skipped nor repeated while it changes.
    listings: Mutex<HashMap<u64, Arc<Vec<DirEntry>>>>,
    next_listing: AtomicU64,
}

fn file_type(kind: Kind) -> FileType {
    match kind {
        Kind::File => FileType::RegularFile,
        Kind::Dir => FileType::Directory,
        Kind::Symlink => FileType::Symlink,
    }
}

fn to_time(ns: i64) -> SystemTime {
    let d = Duration::from_nanos(ns.unsigned_abs());
    if ns >= 0 { UNIX_EPOCH + d } else { UNIX_EPOCH - d }
}

fn from_time(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos().min(i64::MAX as u128) as i64,
        Err(e) => -(e.duration().as_nanos().min(i64::MAX as u128) as i64),
    }
}

fn name(n: &OsStr) -> FsResult<&str> {
    // Names are exchanged with Windows clients and must be valid Unicode.
    n.to_str().ok_or(FsError::Invalid)
}

impl Fs {
    fn attr(&self, n: &Node) -> FileAttr {
        let mtime = to_time(n.mtime_ns);
        FileAttr {
            ino: INodeNo(n.ino as u64),
            size: n.size,
            blocks: n.size.div_ceil(512),
            atime: mtime,
            mtime,
            ctime: mtime,
            crtime: mtime,
            kind: file_type(n.kind),
            perm: if n.kind == Kind::Symlink { 0o777 } else { n.mode as u16 },
            nlink: if n.kind == Kind::Dir { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: BLOCK,
            flags: 0,
        }
    }

    fn entry(&self, result: FsResult<Node>, reply: ReplyEntry) {
        match result {
            Ok(n) => reply.entry(&TTL, &self.attr(&n), Generation(0)),
            Err(e) => reply.error(e.into()),
        }
    }
}

fn done(result: FsResult<()>, reply: ReplyEmpty) {
    match result {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(e.into()),
    }
}

impl Filesystem for Fs {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> std::io::Result<()> {
        let _ = config.set_max_write(1024 * 1024);
        let _ = config.set_max_readahead(1024 * 1024);
        let _ = config.set_max_background(64);
        let wanted = InitFlags::FUSE_ASYNC_READ | InitFlags::FUSE_PARALLEL_DIROPS;
        let _ = config.add_capabilities(wanted & config.capabilities());
        Ok(())
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, n: &OsStr, reply: ReplyEntry) {
        let result = name(n).and_then(|n| self.engine.lookup(parent.0 as i64, n));
        self.entry(result, reply);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.engine.getattr(ino.0 as i64) {
            Ok(n) => reply.attr(&TTL, &self.attr(&n)),
            Err(e) => reply.error(e.into()),
        }
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        // All files belong to the user who mounted the disk.
        if uid.is_some_and(|u| u != self.uid) || gid.is_some_and(|g| g != self.gid) {
            return reply.error(Errno::EPERM);
        }
        let mtime = mtime.map(|t| match t {
            TimeOrNow::SpecificTime(t) => from_time(t),
            TimeOrNow::Now => dyskova_common::now_ns(),
        });
        let (engine, ino) = (self.engine.clone(), ino.0 as i64);
        let attr = Fs {
            engine: engine.clone(),
            rt: self.rt.clone(),
            uid: self.uid,
            gid: self.gid,
            listings: Mutex::default(),
            next_listing: AtomicU64::new(0),
        };
        self.rt.spawn(async move {
            let result = async {
                if let Some(size) = size {
                    engine.truncate(ino, size).await?;
                }
                if mode.is_some() || mtime.is_some() {
                    engine.set_meta(ino, mode, mtime)?;
                }
                engine.getattr(ino)
            };
            match result.await {
                Ok(n) => reply.attr(&TTL, &attr.attr(&n)),
                Err(e) => reply.error(e.into()),
            }
        });
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        match self.engine.getattr(ino.0 as i64) {
            Ok(Node { target: Some(t), .. }) => reply.data(t.as_bytes()),
            Ok(_) => reply.error(Errno::EINVAL),
            Err(e) => reply.error(e.into()),
        }
    }

    fn mknod(
        &self,
        _req: &Request,
        parent: INodeNo,
        n: &OsStr,
        mode: u32,
        umask: u32,
        _rdev: u32,
        reply: ReplyEntry,
    ) {
        let kind = mode & libc::S_IFMT;
        if kind != libc::S_IFREG && kind != 0 {
            return reply.error(Errno::EPERM);
        }
        let result = name(n).and_then(|n| {
            self.engine.create(parent.0 as i64, n, Kind::File, mode & !umask & 0o7777, None)
        });
        self.entry(result, reply);
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        n: &OsStr,
        mode: u32,
        umask: u32,
        reply: ReplyEntry,
    ) {
        let result = name(n).and_then(|n| {
            self.engine.create(parent.0 as i64, n, Kind::Dir, mode & !umask & 0o7777, None)
        });
        self.entry(result, reply);
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, n: &OsStr, reply: ReplyEmpty) {
        done(name(n).and_then(|n| self.engine.remove(parent.0 as i64, n, false)), reply);
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, n: &OsStr, reply: ReplyEmpty) {
        done(name(n).and_then(|n| self.engine.remove(parent.0 as i64, n, true)), reply);
    }

    fn symlink(
        &self,
        _req: &Request,
        parent: INodeNo,
        n: &OsStr,
        target: &Path,
        reply: ReplyEntry,
    ) {
        let result = name(n).and_then(|n| {
            let target = target.to_str().ok_or(FsError::Invalid)?.to_owned();
            self.engine.create(parent.0 as i64, n, Kind::Symlink, 0o777, Some(target))
        });
        self.entry(result, reply);
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        n: &OsStr,
        new_parent: INodeNo,
        new_name: &OsStr,
        flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        if flags.intersects(RenameFlags::RENAME_EXCHANGE | RenameFlags::RENAME_WHITEOUT) {
            return reply.error(Errno::EINVAL);
        }
        let keep = flags.contains(RenameFlags::RENAME_NOREPLACE);
        let result = name(n).and_then(|n| {
            let new_name = name(new_name)?;
            self.engine.rename(parent.0 as i64, n, new_parent.0 as i64, new_name, keep)
        });
        done(result, reply);
    }

    fn open(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        match self.engine.open_file(ino.0 as i64) {
            Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::empty()),
            Err(e) => reply.error(e.into()),
        }
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        n: &OsStr,
        mode: u32,
        umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        let result = name(n).and_then(|n| {
            let mode = mode & !umask & 0o7777;
            let node = self.engine.create(parent.0 as i64, n, Kind::File, mode, None)?;
            Ok((self.engine.open_file(node.ino)?, node))
        });
        match result {
            Ok((fh, node)) => reply.created(
                &TTL,
                &self.attr(&node),
                Generation(0),
                FileHandle(fh),
                FopenFlags::empty(),
            ),
            Err(e) => reply.error(e.into()),
        }
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let engine = self.engine.clone();
        self.rt.spawn(async move {
            match engine.read(fh.0, offset, size as usize).await {
                Ok(data) => reply.data(&data),
                Err(e) => reply.error(e.into()),
            }
        });
    }

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let (engine, data) = (self.engine.clone(), data.to_vec());
        self.rt.spawn(async move {
            match engine.write(fh.0, offset, &data).await {
                Ok(()) => reply.written(data.len() as u32),
                Err(e) => reply.error(e.into()),
            }
        });
    }

    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        // Every write is already in the cache and the queue.
        reply.ok();
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        done(self.engine.release(fh.0), reply);
    }

    fn fsync(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        let engine = self.engine.clone();
        self.rt.spawn(async move { done(engine.fsync(ino.0 as i64).await, reply) });
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let result = self.engine.readdir(ino.0 as i64).and_then(|(dir, list)| {
            let parent = self.engine.parent_ino(&dir)?;
            let entry = |ino: i64, kind, name: &str| DirEntry {
                ino: ino as u64,
                kind: file_type(kind),
                name: name.to_owned(),
            };
            let mut out = vec![entry(dir.ino, Kind::Dir, "."), entry(parent, Kind::Dir, "..")];
            out.extend(list.iter().map(|n| entry(n.ino, n.kind, &n.name)));
            Ok(out)
        });
        match result {
            Ok(list) => {
                let fh = self.next_listing.fetch_add(1, Relaxed);
                self.listings.lock().insert(fh, Arc::new(list));
                reply.opened(FileHandle(fh), FopenFlags::empty());
            }
            Err(e) => reply.error(e.into()),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let Some(list) = self.listings.lock().get(&fh.0).cloned() else {
            return reply.error(Errno::EBADF);
        };
        for (i, e) in list.iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(e.ino), i as u64 + 1, e.kind, &e.name) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        self.listings.lock().remove(&fh.0);
        reply.ok();
    }

    fn fsyncdir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        done(self.engine.store.lock().sync(), reply);
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let s = self.engine.space();
        let blocks = s.total / u64::from(BLOCK);
        let free = s.total.saturating_sub(s.used) / u64::from(BLOCK);
        reply.statfs(blocks, free, free, u32::MAX.into(), u32::MAX.into(), BLOCK, 255, BLOCK);
    }

    fn getxattr(&self, _: &Request, _: INodeNo, _: &OsStr, _: u32, reply: ReplyXattr) {
        reply.error(Errno::EOPNOTSUPP);
    }

    fn listxattr(&self, _: &Request, _: INodeNo, _: u32, reply: ReplyXattr) {
        reply.error(Errno::EOPNOTSUPP);
    }

    fn setxattr(
        &self,
        _: &Request,
        _: INodeNo,
        _: &OsStr,
        _: &[u8],
        _: i32,
        _: u32,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::EOPNOTSUPP);
    }

    fn removexattr(&self, _: &Request, _: INodeNo, _: &OsStr, reply: ReplyEmpty) {
        reply.error(Errno::EOPNOTSUPP);
    }

    fn access(&self, _: &Request, _: INodeNo, _: AccessFlags, reply: ReplyEmpty) {
        // The kernel checks permissions itself (default_permissions).
        reply.ok();
    }
}

pub struct Mounted {
    session: Option<BackgroundSession>,
    mountpoint: std::path::PathBuf,
}

impl Mounted {
    /// Whether the kernel still serves the mount.
    pub fn alive(&self) -> bool {
        self.session.as_ref().is_some_and(|s| !s.guard.is_finished())
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        let Some(session) = self.session.take() else { return };
        // Containers that were given a folder above keep a copy of the mount, and then the
        // session would never end.
        let abort = abort_file(&self.mountpoint);
        let (done, wait) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            if wait.recv_timeout(PATIENCE) == Err(RecvTimeoutError::Timeout)
                && let Some(abort) = abort
            {
                tracing::warn!("another program still holds the mount, ending it");
                if let Err(e) = std::fs::write(&abort, "1") {
                    tracing::error!("cannot write {}: {e}", abort.display());
                }
            }
        });
        if let Err(e) = session.umount_and_join() {
            tracing::warn!("{} is busy ({e}), detaching it", self.mountpoint.display());
            detach(&self.mountpoint);
        }
        drop(done);
    }
}

/// The file that ends the connection of a mount for everybody.
fn abort_file(mountpoint: &Path) -> Option<std::path::PathBuf> {
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let number = connection_number(&mounts, mountpoint.to_str()?)?;
    Some(format!("/sys/fs/fuse/connections/{number}/abort").into())
}

fn connection_number(mounts: &str, mountpoint: &str) -> Option<u32> {
    let escaped = mountpoint.replace('\\', "\\134").replace(' ', "\\040");
    // The last one is on top.
    let line = mounts.lines().rev().find(|l| l.split(' ').nth(4) == Some(&escaped))?;
    line.split(' ').nth(2)?.strip_prefix("0:")?.parse().ok()
}

fn detach(mountpoint: &Path) {
    let _ = Command::new("fusermount3").args(["-u", "-z", "--"]).arg(mountpoint).status();
}

/// Path inside the disk, with `/` between its parts.
pub fn inside(path: &str) -> String {
    path.to_owned()
}

/// Full path on this computer of a path inside the disk.
pub fn outside(mountpoint: &Path, inside: &str) -> std::path::PathBuf {
    mountpoint.join(inside.trim_start_matches('/'))
}

pub fn mount(engine: &Arc<Engine>, config: &crate::config::MountConfig) -> Result<Mounted> {
    let mountpoint = &*config.mountpoint;
    if let Err(e) = std::fs::metadata(mountpoint) {
        if e.raw_os_error() == Some(libc::ENOTCONN) {
            // The previous process was killed and left a dead mount behind.
            detach(mountpoint);
        } else if e.kind() == std::io::ErrorKind::NotFound {
            std::fs::create_dir_all(mountpoint)
                .with_context(|| format!("cannot create {}", mountpoint.display()))?;
        }
    }
    let mut entries = std::fs::read_dir(mountpoint)
        .with_context(|| format!("cannot use mount point {}", mountpoint.display()))?;
    if entries.next().is_some() {
        bail!("the mount point {} is not empty", mountpoint.display());
    }
    // SAFETY: these calls have no arguments and cannot fail.
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let fs = Fs {
        engine: engine.clone(),
        rt: Handle::current(),
        uid,
        gid,
        listings: Mutex::default(),
        next_listing: AtomicU64::new(1),
    };
    let mut options = Config::default();
    options.mount_options = vec![
        MountOption::FSName("dyskova".into()),
        MountOption::Subtype("dyskova".into()),
        MountOption::DefaultPermissions,
        MountOption::NoSuid,
        MountOption::NoDev,
        MountOption::NoAtime,
    ];
    options.acl = if config.allow_other { SessionACL::All } else { SessionACL::Owner };
    options.n_threads = Some(4);
    let session = fuser::spawn_mount2(fs, mountpoint, &options)
        .with_context(|| format!("cannot mount {}", mountpoint.display()))?;
    let notifier = session.notifier();
    engine.set_invalidator(Arc::new(move |list| {
        for item in list {
            // Errors only mean that the kernel had nothing cached.
            let _ = match item {
                Invalidate::Data(ino) => notifier.inval_inode(INodeNo(ino as u64), 0, 0),
                Invalidate::Name(parent, name) => {
                    notifier.inval_entry(INodeNo(parent as u64), OsStr::new(&name))
                }
            };
        }
    }));
    Ok(Mounted { session: Some(session), mountpoint: mountpoint.to_owned() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_of_a_mount() {
        let mounts = "22 1 0:21 / /mnt/a rw - fuse dyskova rw\n\
            23 1 8:1 / /mnt/disk rw - ext4 /dev/sda1 rw\n\
            24 1 0:46 / /mnt/my\\040disk rw - fuse dyskova rw\n\
            25 1 0:47 / /mnt/a rw - fuse dyskova rw\n";
        assert_eq!(connection_number(mounts, "/mnt/a"), Some(47));
        assert_eq!(connection_number(mounts, "/mnt/my disk"), Some(46));
        assert_eq!(connection_number(mounts, "/mnt/disk"), None);
        assert_eq!(connection_number(mounts, "/mnt/b"), None);
    }

    #[test]
    fn times_before_1970_survive() {
        for ns in [0, 1, -1, 1_700_000_000_123_456_789, -86_400_000_000_000] {
            assert_eq!(from_time(to_time(ns)), ns);
        }
    }
}
