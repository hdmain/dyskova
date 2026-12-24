//! Windows front end: exposes an [`Engine`] as a drive through WinFsp.

use crate::engine::Engine;
use crate::error::{FsError, FsResult};
use crate::store::Node;
use anyhow::{Result, anyhow, bail};
use dyskova_common::proto::Kind;
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::runtime::Handle;
use winfsp_wrs::{
    CleanupFlags, CreateFileInfo, CreateOptions, DirInfo, FileAccessRights, FileAttributes,
    FileInfo, FileSystem, FileSystemInterface, NTSTATUS, PSecurityDescriptor, Params,
    SecurityDescriptor, U16CStr, U16CString, U16String, VolumeInfo, WriteMode,
};
use winfsp_wrs::{
    STATUS_ACCESS_DENIED, STATUS_CANNOT_DELETE, STATUS_DIRECTORY_NOT_EMPTY, STATUS_DISK_FULL,
    STATUS_END_OF_FILE, STATUS_FILE_IS_A_DIRECTORY, STATUS_INVALID_HANDLE, STATUS_IO_DEVICE_ERROR,
    STATUS_NAME_TOO_LONG, STATUS_NETWORK_UNREACHABLE, STATUS_NOT_A_DIRECTORY,
    STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_INVALID, STATUS_OBJECT_NAME_NOT_FOUND,
};

const SECTOR: u16 = 4096;
/// How long Windows may use file information without asking, in milliseconds.
const TIMEOUT: u32 = 1000;
/// 1 January 1970 in units of 100 ns since 1601.
const EPOCH: i64 = 116_444_736_000_000_000;
/// Write permission of the owner; a file without it is read-only on Windows.
const WRITABLE: u32 = 0o200;

impl From<FsError> for Status {
    fn from(e: FsError) -> Self {
        Self(match e {
            FsError::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
            FsError::Exists => STATUS_OBJECT_NAME_COLLISION,
            FsError::NotDir => STATUS_NOT_A_DIRECTORY,
            FsError::IsDir => STATUS_FILE_IS_A_DIRECTORY,
            FsError::NotEmpty => STATUS_DIRECTORY_NOT_EMPTY,
            FsError::NoSpace => STATUS_DISK_FULL,
            FsError::Invalid => STATUS_OBJECT_NAME_INVALID,
            FsError::NameTooLong => STATUS_NAME_TOO_LONG,
            FsError::BadHandle => STATUS_INVALID_HANDLE,
            FsError::Offline(m) => {
                tracing::debug!("read failed while offline: {m}");
                STATUS_NETWORK_UNREACHABLE
            }
            FsError::Io(m) => {
                tracing::error!("input/output error: {m}");
                STATUS_IO_DEVICE_ERROR
            }
        })
    }
}

/// Lets `?` turn errors of the engine into status codes of Windows.
struct Status(NTSTATUS);

impl From<Status> for NTSTATUS {
    fn from(s: Status) -> Self {
        s.0
    }
}

fn nt<T>(result: FsResult<T>) -> Result<T, NTSTATUS> {
    result.map_err(|e| Status::from(e).0)
}

// ----- names -----------------------------------------------------------------

/// Characters that names on Linux may contain, but names on Windows may not.
/// They are shown as characters of a private Unicode range, the same way WSL
/// and Cygwin do it.
fn is_forbidden(c: char) -> bool {
    matches!(c, '\u{1}'..='\u{1f}' | '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\\')
}

const PRIVATE: u32 = 0xf000;

fn hide(c: char) -> char {
    char::from_u32(PRIVATE + c as u32).unwrap_or(c)
}

/// Name as shown on Windows.
pub fn to_windows(name: &str) -> String {
    let mut out: String = name.chars().map(|c| if is_forbidden(c) { hide(c) } else { c }).collect();
    // Windows removes these at the end of a name.
    if let Some(last) = out.pop() {
        out.push(if matches!(last, '.' | ' ') { hide(last) } else { last });
    }
    out
}

/// Name as stored on the disk.
pub fn from_windows(name: &str) -> String {
    name.chars()
        .map(|c| match (c as u32).checked_sub(PRIVATE).and_then(char::from_u32) {
            Some(plain) if is_forbidden(plain) || matches!(plain, '.' | ' ') => plain,
            _ => c,
        })
        .collect()
}

/// Path inside the disk, with `/` between its parts.
pub fn inside(path: &str) -> String {
    let parts: Vec<String> =
        path.split(['\\', '/']).filter(|p| !p.is_empty()).map(from_windows).collect();
    parts.join("/")
}

/// Full path on this computer of a path inside the disk.
pub fn outside(mountpoint: &Path, inside: &str) -> PathBuf {
    let mut out = mountpoint.as_os_str().to_owned();
    for part in inside.split('/').filter(|p| !p.is_empty()) {
        out.push("\\");
        out.push(to_windows(part));
    }
    out.into()
}

fn text(name: &U16CStr) -> Result<String, NTSTATUS> {
    name.to_string().map_err(|_| STATUS_OBJECT_NAME_INVALID)
}

fn to_filetime(ns: i64) -> u64 {
    (ns / 100 + EPOCH).max(0) as u64
}

fn from_filetime(t: u64) -> i64 {
    i64::try_from(t).unwrap_or(i64::MAX).saturating_sub(EPOCH).saturating_mul(100)
}

fn attributes(n: &Node) -> FileAttributes {
    let kind = match n.kind {
        Kind::Dir => FileAttributes::DIRECTORY,
        Kind::File | Kind::Symlink => FileAttributes::ARCHIVE,
    };
    if n.kind == Kind::File && n.mode & WRITABLE == 0 {
        return FileAttributes(kind.0 | FileAttributes::READONLY.0);
    }
    kind
}

/// `None` when Windows did not ask for a change.
fn mode(old: u32, wanted: FileAttributes) -> Option<u32> {
    if wanted == FileAttributes::INVALID || wanted.0 == 0 {
        return None;
    }
    let read_only = wanted.is(FileAttributes::READONLY);
    (read_only == (old & WRITABLE != 0)).then_some(if read_only {
        old & !0o222
    } else {
        old | WRITABLE
    })
}

fn info(n: &Node) -> FileInfo {
    let mut info = FileInfo::default();
    let size = if n.kind == Kind::Dir { 0 } else { n.size };
    info.set_file_attributes(attributes(n))
        .set_file_size(size)
        .set_allocation_size(size.next_multiple_of(SECTOR.into()))
        .set_time(to_filetime(n.mtime_ns))
        .set_index_number(n.ino as u64);
    info
}

// ----- file system -----------------------------------------------------------

/// An open file or folder.
pub struct Open {
    ino: i64,
    /// Handle of the engine; folders and symbolic links have none.
    fh: Option<u64>,
    /// Listing of a folder, fixed while it is being read.
    listing: Mutex<Vec<(U16CString, FileInfo)>>,
}

pub struct Fs {
    engine: Arc<Engine>,
    rt: Handle,
    security: SecurityDescriptor,
    label: U16String,
}

impl Fs {
    fn new(engine: &Arc<Engine>, label: &str, sddl: &str) -> Result<Self> {
        let sddl = U16CString::from_str(sddl)?;
        let label: Vec<u16> = label.encode_utf16().take(32).collect();
        Ok(Self {
            engine: engine.clone(),
            rt: Handle::current(),
            security: SecurityDescriptor::from_wstr(&sddl).map_err(|e| anyhow!(e))?,
            label: U16String::from_vec(label),
        })
    }

    fn find(&self, path: &U16CStr) -> Result<Node, NTSTATUS> {
        nt(self.engine.resolve(&inside(&text(path)?), true))
    }

    /// The folder that contains a path, and the last part of the path.
    fn split(&self, path: &U16CStr) -> Result<(Node, String), NTSTATUS> {
        let path = inside(&text(path)?);
        let (folder, name) = path.rsplit_once('/').unwrap_or(("", &path));
        Ok((nt(self.engine.resolve(folder, true))?, name.to_owned()))
    }

    fn node(&self, open: &Open) -> Result<Node, NTSTATUS> {
        nt(self.engine.getattr(open.ino))
    }

    fn opened(&self, node: &Node) -> Result<(Arc<Open>, FileInfo), NTSTATUS> {
        let fh = match node.kind {
            Kind::File => Some(nt(self.engine.open_file(node.ino))?),
            Kind::Dir | Kind::Symlink => None,
        };
        Ok((Arc::new(Open { ino: node.ino, fh, listing: Mutex::default() }), info(node)))
    }
}

impl FileSystemInterface for Fs {
    type FileContext = Arc<Open>;

    const GET_VOLUME_INFO_DEFINED: bool = true;
    const GET_SECURITY_BY_NAME_DEFINED: bool = true;
    const CREATE_DEFINED: bool = true;
    const OPEN_DEFINED: bool = true;
    const OVERWRITE_DEFINED: bool = true;
    const CLEANUP_DEFINED: bool = true;
    const CLOSE_DEFINED: bool = true;
    const READ_DEFINED: bool = true;
    const WRITE_DEFINED: bool = true;
    const FLUSH_DEFINED: bool = true;
    const GET_FILE_INFO_DEFINED: bool = true;
    const SET_BASIC_INFO_DEFINED: bool = true;
    const SET_FILE_SIZE_DEFINED: bool = true;
    const CAN_DELETE_DEFINED: bool = true;
    const RENAME_DEFINED: bool = true;
    const GET_SECURITY_DEFINED: bool = true;
    const READ_DIRECTORY_DEFINED: bool = true;

    fn get_volume_info(&self) -> Result<VolumeInfo, NTSTATUS> {
        let s = self.engine.space();
        VolumeInfo::new(s.total, s.total.saturating_sub(s.used), &self.label)
            .map_err(|_| STATUS_OBJECT_NAME_INVALID)
    }

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        _find_reparse_point: impl Fn() -> Option<FileAttributes>,
    ) -> Result<(FileAttributes, PSecurityDescriptor, bool), NTSTATUS> {
        let node = self.find(file_name)?;
        Ok((attributes(&node), self.security.as_ptr(), false))
    }

    fn create(
        &self,
        file_name: &U16CStr,
        create: CreateFileInfo,
        _security: SecurityDescriptor,
    ) -> Result<(Arc<Open>, FileInfo), NTSTATUS> {
        let (folder, name) = self.split(file_name)?;
        let path = inside(&text(file_name)?);
        // Another spelling of the same name also counts as existing.
        match self.engine.resolve(&path, true) {
            Err(FsError::NotFound) => {}
            Ok(_) => return Err(STATUS_OBJECT_NAME_COLLISION),
            Err(e) => return nt(Err(e)),
        }
        let (kind, bits) = if create.create_options.is(CreateOptions::FILE_DIRECTORY_FILE) {
            (Kind::Dir, 0o755)
        } else if create.file_attributes.is(FileAttributes::READONLY) {
            (Kind::File, 0o444)
        } else {
            (Kind::File, 0o644)
        };
        let node = nt(self.engine.create(folder.ino, &name, kind, bits, None))?;
        self.opened(&node)
    }

    fn open(
        &self,
        file_name: &U16CStr,
        options: CreateOptions,
        _access: FileAccessRights,
    ) -> Result<(Arc<Open>, FileInfo), NTSTATUS> {
        let node = self.find(file_name)?;
        let folder = node.kind == Kind::Dir;
        if folder && options.is(CreateOptions::FILE_NON_DIRECTORY_FILE) {
            return Err(STATUS_FILE_IS_A_DIRECTORY);
        }
        if !folder && options.is(CreateOptions::FILE_DIRECTORY_FILE) {
            return Err(STATUS_NOT_A_DIRECTORY);
        }
        self.opened(&node)
    }

    fn overwrite(
        &self,
        open: Arc<Open>,
        attributes: FileAttributes,
        _replace: bool,
        _allocation_size: u64,
    ) -> Result<FileInfo, NTSTATUS> {
        if open.fh.is_none() {
            return Err(STATUS_ACCESS_DENIED);
        }
        let node = nt(self.rt.block_on(self.engine.truncate(open.ino, 0)))?;
        let now = Some(dyskova_common::now_ns());
        Ok(info(&nt(self.engine.set_meta(open.ino, mode(node.mode, attributes), now))?))
    }

    fn cleanup(&self, open: Arc<Open>, _file_name: Option<&U16CStr>, flags: CleanupFlags) {
        if !flags.is(CleanupFlags::DELETE) {
            return;
        }
        let delete = || {
            let node = self.engine.getattr(open.ino)?;
            let parent = self.engine.parent_ino(&node)?;
            self.engine.remove(parent, &node.name, node.kind == Kind::Dir)
        };
        if let Err(e) = delete() {
            tracing::warn!("cannot delete a file: {e}");
        }
    }

    fn close(&self, open: Arc<Open>) {
        if let Some(fh) = open.fh
            && let Err(e) = self.engine.release(fh)
        {
            tracing::warn!("cannot close a file: {e}");
        }
    }

    fn read(&self, open: Arc<Open>, buffer: &mut [u8], offset: u64) -> Result<usize, NTSTATUS> {
        let data = match open.fh {
            Some(fh) => nt(self.rt.block_on(self.engine.read(fh, offset, buffer.len())))?,
            // A symbolic link is shown as a small file with its target.
            None => {
                let target = self.node(&open)?.target.ok_or(STATUS_FILE_IS_A_DIRECTORY)?;
                let rest = target.as_bytes().get(offset as usize..).unwrap_or_default();
                rest[..rest.len().min(buffer.len())].to_vec()
            }
        };
        if data.is_empty() && !buffer.is_empty() {
            return Err(STATUS_END_OF_FILE);
        }
        buffer[..data.len()].copy_from_slice(&data);
        Ok(data.len())
    }

    fn write(
        &self,
        open: Arc<Open>,
        buffer: &[u8],
        place: WriteMode,
    ) -> Result<(usize, FileInfo), NTSTATUS> {
        let fh = open.fh.ok_or(STATUS_ACCESS_DENIED)?;
        let size = self.node(&open)?.size;
        let (offset, data) = match place {
            WriteMode::Normal { offset } => (offset, buffer),
            WriteMode::WriteToEOF => (size, buffer),
            // Data that the cache of Windows writes back must not grow the file.
            WriteMode::ConstrainedIO { offset } => {
                let room = size.saturating_sub(offset).min(buffer.len() as u64) as usize;
                (offset, &buffer[..room])
            }
        };
        if !data.is_empty() {
            nt(self.rt.block_on(self.engine.write(fh, offset, data)))?;
        }
        Ok((data.len(), info(&self.node(&open)?)))
    }

    fn flush(&self, open: Arc<Open>) -> Result<FileInfo, NTSTATUS> {
        nt(self.rt.block_on(self.engine.fsync(open.ino)))?;
        Ok(info(&self.node(&open)?))
    }

    fn get_file_info(&self, open: Arc<Open>) -> Result<FileInfo, NTSTATUS> {
        Ok(info(&self.node(&open)?))
    }

    fn set_basic_info(
        &self,
        open: Arc<Open>,
        attributes: FileAttributes,
        _creation: u64,
        _last_access: u64,
        last_write: u64,
        _change: u64,
    ) -> Result<FileInfo, NTSTATUS> {
        let node = self.node(&open)?;
        let bits = if node.kind == Kind::File { mode(node.mode, attributes) } else { None };
        let mtime = (last_write != 0 && last_write != u64::MAX).then(|| from_filetime(last_write));
        if bits.is_none() && mtime.is_none() {
            return Ok(info(&node));
        }
        Ok(info(&nt(self.engine.set_meta(open.ino, bits, mtime))?))
    }

    fn set_file_size(
        &self,
        open: Arc<Open>,
        new_size: u64,
        allocation_only: bool,
    ) -> Result<FileInfo, NTSTATUS> {
        let node = self.node(&open)?;
        // Space is not reserved in advance, but less space than data cuts the file.
        if new_size == node.size || (allocation_only && new_size > node.size) {
            return Ok(info(&node));
        }
        if open.fh.is_none() {
            return Err(STATUS_ACCESS_DENIED);
        }
        Ok(info(&nt(self.rt.block_on(self.engine.truncate(open.ino, new_size)))?))
    }

    fn can_delete(&self, open: Arc<Open>, _file_name: &U16CStr) -> Result<(), NTSTATUS> {
        let node = self.node(&open)?;
        match node.kind {
            Kind::Dir if !nt(self.engine.readdir(open.ino))?.1.is_empty() => {
                Err(STATUS_DIRECTORY_NOT_EMPTY)
            }
            Kind::File if node.mode & WRITABLE == 0 => Err(STATUS_CANNOT_DELETE),
            _ => Ok(()),
        }
    }

    fn rename(
        &self,
        open: Arc<Open>,
        _file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace: bool,
    ) -> Result<(), NTSTATUS> {
        let node = self.node(&open)?;
        let parent = nt(self.engine.parent_ino(&node))?;
        let (folder, name) = self.split(new_file_name)?;
        let mut target = name.clone();
        match self.engine.resolve(&inside(&text(new_file_name)?), true) {
            Err(FsError::NotFound) => {}
            Err(e) => return nt(Err(e)),
            // Only the spelling changes.
            Ok(other) if other.ino == node.ino => {}
            Ok(_) if !replace => return Err(STATUS_OBJECT_NAME_COLLISION),
            Ok(other) if other.kind == Kind::Dir || other.mode & WRITABLE == 0 => {
                return Err(STATUS_ACCESS_DENIED);
            }
            Ok(other) => target = other.name,
        }
        nt(self.engine.rename(parent, &node.name, folder.ino, &target, !replace))?;
        if target != name {
            nt(self.engine.rename(folder.ino, &target, folder.ino, &name, true))?;
        }
        Ok(())
    }

    fn get_security(&self, _open: Arc<Open>) -> Result<PSecurityDescriptor, NTSTATUS> {
        Ok(self.security.as_ptr())
    }

    fn read_directory(
        &self,
        open: Arc<Open>,
        marker: Option<&U16CStr>,
        mut add: impl FnMut(DirInfo) -> bool,
    ) -> Result<(), NTSTATUS> {
        let mut listing = open.listing.lock();
        if marker.is_none() {
            let (dir, children) = nt(self.engine.readdir(open.ino))?;
            let mut list = Vec::with_capacity(children.len() + 2);
            if dir.ino != crate::store::ROOT_INO {
                let parent = nt(self.engine.getattr(nt(self.engine.parent_ino(&dir))?))?;
                list.push((U16CString::from_str_truncate("."), info(&dir)));
                list.push((U16CString::from_str_truncate(".."), info(&parent)));
            }
            for child in &children {
                list.push((U16CString::from_str_truncate(to_windows(&child.name)), info(child)));
            }
            *listing = list;
        }
        // Windows continues after the last name it received.
        let start = match marker {
            Some(last) => listing
                .iter()
                .position(|(name, _)| name.as_slice() == last.as_slice())
                .map_or(listing.len(), |i| i + 1),
            None => 0,
        };
        for (name, info) in &listing[start..] {
            if !add(DirInfo::new(*info, name)) {
                break;
            }
        }
        Ok(())
    }
}

// ----- mounting --------------------------------------------------------------

/// Full access for the system, administrators and the person who added the
/// disk, and with `everyone` for all users of this computer.
fn access_rules(owner: Option<&str>, everyone: bool) -> String {
    let mut rules = String::from("D:P(A;;FA;;;SY)(A;;FA;;;BA)");
    if let Some(sid) = owner {
        rules.push_str(&format!("(A;;FA;;;{sid})"));
    }
    if everyone {
        rules.push_str("(A;;FA;;;BU)");
    }
    format!("O:{0}G:{0}{rules}", owner.unwrap_or("BA"))
}

/// Accepts `x`, `X:` and `X:\` for a drive, or the path of a folder that does
/// not exist yet.
pub fn parse_mountpoint(path: &Path) -> Result<PathBuf> {
    let text = path.to_str().unwrap_or_default().trim_end_matches(['\\', '/']);
    let mut chars = text.chars();
    match (chars.next(), chars.next(), chars.next()) {
        (Some(c), None | Some(':'), None) if c.is_ascii_alphabetic() => {
            Ok(format!("{}:", c.to_ascii_uppercase()).into())
        }
        _ if path.is_absolute() => Ok(path.to_owned()),
        _ => bail!("use a drive letter such as X: or the full path of a new folder"),
    }
}

pub struct Mounted(Option<FileSystem>);

impl Mounted {
    pub fn alive(&self) -> bool {
        self.0.is_some()
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if let Some(fs) = self.0.take() {
            fs.stop();
        }
    }
}

pub fn mount(engine: &Arc<Engine>, config: &crate::config::MountConfig) -> Result<Mounted> {
    winfsp_wrs::init()
        .map_err(|_| anyhow!("WinFsp is not installed; get it from https://winfsp.dev"))?;
    let mountpoint = parse_mountpoint(&config.mountpoint)?;
    if mountpoint.exists() {
        bail!("{} is already in use", mountpoint.display());
    }
    let rules = access_rules(config.owner.as_deref(), config.allow_other);
    let fs = Fs::new(engine, &config.name, &rules)?;
    let mut params = Params::default();
    let serial = u32::from_le_bytes(config.disk.0[..4].try_into()?);
    params
        .volume_params
        .set_sector_size(SECTOR)
        .set_sectors_per_allocation_unit(1)
        .set_max_component_length(255)
        .set_volume_creation_time(EPOCH as u64)
        .set_volume_serial_number(serial)
        .set_file_info_timeout(TIMEOUT)
        .set_case_sensitive_search(false)
        .set_case_preserved_names(true)
        .set_unicode_on_disk(true)
        .set_persistent_acls(false)
        .set_post_cleanup_when_modified_only(true);
    let name = U16CString::from_str("Dyskova")?;
    let _ = params.volume_params.set_file_system_name(&name);
    let at = U16CString::from_os_str(mountpoint.as_os_str())?;
    let fs = FileSystem::start(params, Some(&at), fs)
        .map_err(|e| anyhow!("WinFsp cannot mount {}: {e:#010x}", mountpoint.display()))?;
    Ok(Mounted(Some(fs)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::engine;

    fn wide(text: &str) -> U16CString {
        U16CString::from_str(text).unwrap()
    }

    /// Calls the same functions that WinFsp calls, but without its driver.
    struct Drive(Fs, #[expect(dead_code, reason = "keeps the folder")] tempfile::TempDir);

    impl Drive {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let fs = Fs::new(&engine(dir.path()), "test", &access_rules(None, true)).unwrap();
            Self(fs, dir)
        }

        fn create(&self, path: &str, folder: bool) -> Result<Arc<Open>, NTSTATUS> {
            let options =
                if folder { CreateOptions::FILE_DIRECTORY_FILE } else { CreateOptions(0) };
            let create = CreateFileInfo {
                create_options: options,
                granted_access: FileAccessRights::FILE_ALL_ACCESS,
                file_attributes: FileAttributes::NORMAL,
                allocation_size: 0,
            };
            self.0.create(&wide(path), create, self.0.security.clone()).map(|(open, _)| open)
        }

        fn open(&self, path: &str) -> Result<(Arc<Open>, FileInfo), NTSTATUS> {
            self.0.open(&wide(path), CreateOptions(0), FileAccessRights::FILE_ALL_ACCESS)
        }

        fn names(&self, path: &str, per_call: usize) -> Vec<String> {
            let (open, _) = self.open(path).unwrap();
            let mut names: Vec<String> = Vec::new();
            loop {
                let marker = names.last().map(|n| wide(n));
                let mut room = per_call;
                let before = names.len();
                self.0
                    .read_directory(open.clone(), marker.as_deref(), |d| {
                        if room == 0 {
                            return false;
                        }
                        room -= 1;
                        let end = d.file_name.iter().position(|c| *c == 0).unwrap_or(255);
                        names.push(String::from_utf16(&d.file_name[..end]).unwrap());
                        true
                    })
                    .unwrap();
                if names.len() == before {
                    self.0.close(open);
                    return names;
                }
            }
        }
    }

    // WinFsp calls from threads of its own, outside of the async runtime.
    async fn on_drive(test: impl FnOnce(Drive) + Send + 'static) {
        let drive = Drive::new();
        std::thread::spawn(move || test(drive)).join().unwrap();
    }

    #[test]
    fn names_from_linux_survive() {
        for name in ["a:b", "what?", "tab\there", "end.", "end ", "back\\slash", "zażółć", "a.b c"]
        {
            let shown = to_windows(name);
            assert!(!shown.contains(is_forbidden) && !shown.ends_with(['.', ' ']), "{name}");
            assert_eq!(from_windows(&shown), name);
        }
        assert_eq!(to_windows("plain name.txt"), "plain name.txt");
        assert_eq!(inside(r"\one\two"), "one/two");
        assert_eq!(outside(Path::new("X:"), "/a/b:c"), Path::new("X:\\a\\b\u{f03a}c"));
    }

    #[test]
    fn mount_points_are_normalised() {
        for text in ["x", "x:", "X:\\", "X:/"] {
            assert_eq!(parse_mountpoint(Path::new(text)).unwrap(), Path::new("X:"));
        }
        assert_eq!(
            parse_mountpoint(Path::new(r"C:\Data\Disk")).unwrap(),
            Path::new(r"C:\Data\Disk")
        );
        assert!(parse_mountpoint(Path::new("relative")).is_err());
        assert!(parse_mountpoint(Path::new("")).is_err());
    }

    #[test]
    fn times_are_converted_exactly() {
        assert_eq!(to_filetime(0), EPOCH as u64);
        for ns in [0, 100, 1_700_000_000_123_456_700, -86_400_000_000_000] {
            assert_eq!(from_filetime(to_filetime(ns)), ns);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn files_are_written_read_and_cut() {
        on_drive(|d| {
            let f = d.create(r"\Report.TXT", false).unwrap();
            let data: Vec<u8> = (0..5_000_000u32).map(|i| (i / 7) as u8).collect();
            assert_eq!(
                d.0.write(f.clone(), &data, WriteMode::Normal { offset: 0 }).unwrap().0,
                data.len()
            );
            let (n, info) = d.0.write(f.clone(), b"end", WriteMode::WriteToEOF).unwrap();
            assert_eq!((n, info.file_size()), (3, 5_000_003));
            // The cache manager must not make the file longer.
            let late = WriteMode::ConstrainedIO { offset: 5_000_002 };
            let (n, info) = d.0.write(f.clone(), b"DDDD", late).unwrap();
            assert_eq!((n, info.file_size()), (1, 5_000_003));
            d.0.close(f);

            let (f, _) = d.open(r"\report.txt").unwrap();
            let mut buffer = vec![0; 6_000_000];
            assert_eq!(d.0.read(f.clone(), &mut buffer, 0).unwrap(), 5_000_003);
            assert!(buffer[..5_000_000] == data && &buffer[5_000_000..5_000_003] == b"enD");
            assert_eq!(d.0.read(f.clone(), &mut buffer, 5_000_003), Err(STATUS_END_OF_FILE));
            assert_eq!(d.0.set_file_size(f.clone(), 1 << 30, true).unwrap().file_size(), 5_000_003);
            assert_eq!(d.0.set_file_size(f.clone(), 10, false).unwrap().file_size(), 10);
            let stamp = to_filetime(1_000_000_000_000_000_000);
            let info =
                d.0.set_basic_info(f.clone(), FileAttributes::READONLY, 0, 0, stamp, 0).unwrap();
            assert!(info.file_attributes().is(FileAttributes::READONLY));
            assert_eq!(info.last_write_time(), stamp);
            assert_eq!(d.0.can_delete(f.clone(), &wide("")), Err(STATUS_CANNOT_DELETE));
            let unchanged =
                d.0.set_basic_info(f.clone(), FileAttributes::INVALID, 0, 0, 0, 0).unwrap();
            assert!(unchanged.file_attributes().is(FileAttributes::READONLY));
            let info = d.0.overwrite(f.clone(), FileAttributes::NORMAL, true, 0).unwrap();
            assert_eq!(info.file_size(), 0);
            assert!(!info.file_attributes().is(FileAttributes::READONLY));
            d.0.flush(f.clone()).unwrap();
            d.0.close(f);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn case_is_kept_but_does_not_matter() {
        on_drive(|d| {
            let folder = d.create(r"\Docs", true).unwrap();
            let f = d.create(r"\docs\One.txt", false).unwrap();
            let g = d.create(r"\DOCS\two.txt", false).unwrap();
            assert_eq!(d.create(r"\Docs\ONE.TXT", false).err(), Some(STATUS_OBJECT_NAME_COLLISION));
            assert_eq!(d.names(r"\Docs", 1), [".", "..", "One.txt", "two.txt"]);
            assert_eq!(d.names(r"\Docs", 100), [".", "..", "One.txt", "two.txt"]);
            assert_eq!(d.names(r"\", 2), ["Docs"]);

            let (one, two) = (wide(r"\Docs\One.txt"), wide(r"\Docs\two.txt"));
            d.0.rename(f.clone(), &one, &wide(r"\Docs\ONE.txt"), false).unwrap();
            assert_eq!(d.0.rename(g.clone(), &two, &one, false), Err(STATUS_OBJECT_NAME_COLLISION));
            d.0.rename(g.clone(), &two, &one, true).unwrap();
            assert_eq!(d.names(r"\Docs", 9), [".", "..", "One.txt"]);

            assert_eq!(d.0.can_delete(folder.clone(), &wide("")), Err(STATUS_DIRECTORY_NOT_EMPTY));
            d.0.can_delete(g.clone(), &one).unwrap();
            d.0.cleanup(g.clone(), Some(&one), CleanupFlags::DELETE);
            d.0.close(g);
            d.0.close(f);
            assert_eq!(d.open(r"\Docs\One.txt").err(), Some(STATUS_OBJECT_NAME_NOT_FOUND));
            d.0.cleanup(folder.clone(), None, CleanupFlags::DELETE);
            d.0.close(folder);
            assert!(d.names(r"\", 5).is_empty());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn files_made_on_linux_can_be_used() {
        on_drive(|d| {
            let e = &d.0.engine;
            let root = crate::store::ROOT_INO;
            e.create(root, "a:b?", Kind::File, 0o644, None).unwrap();
            e.create(root, "Same", Kind::File, 0o644, None).unwrap();
            let lower = e.create(root, "same", Kind::File, 0o644, None).unwrap();
            e.create(root, "link", Kind::Symlink, 0o777, Some("some/where".into())).unwrap();
            let shown = to_windows("a:b?");
            let names = d.names(r"\", 3);
            assert!(names.contains(&shown) && names.len() == 4);
            let (f, _) = d.open(&format!(r"\{shown}")).unwrap();
            d.0.close(f);
            // The exact spelling wins.
            assert_eq!(d.open(r"\same").unwrap().1.index_number(), lower.ino as u64);

            let (link, info) = d.open(r"\link").unwrap();
            let mut buffer = [0; 50];
            assert_eq!(d.0.read(link.clone(), &mut buffer, 0).unwrap(), 10);
            assert_eq!((&buffer[..10], info.file_size()), (b"some/where".as_slice(), 10));
            let write = d.0.write(link, b"x", WriteMode::Normal { offset: 0 });
            assert_eq!(write.err(), Some(STATUS_ACCESS_DENIED));

            let space = d.0.get_volume_info().unwrap();
            assert_eq!(space.volume_label().to_string().unwrap(), "test");
        })
        .await;
    }

    /// Uses a real server: `scripts/test-windows.ps1` pairs a client and runs it.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs a server"]
    async fn a_server_keeps_the_files() {
        let folder = PathBuf::from(std::env::var_os("DYSKOVA_TEST_DATA").unwrap());
        let config = crate::config::Config::load(&folder).unwrap();
        let remote = Arc::new(crate::remote::Remote::new(config.server().unwrap().clone(), 0, 0));
        let disk = remote.disks().await.unwrap().remove(0).id;
        let stop = tokio_util::sync::CancellationToken::new();
        let cache = tempfile::tempdir().unwrap();
        // The file is twice as large as the cache.
        let limit = 32 << 20;
        let stall = std::time::Duration::from_secs(60);
        let e = Engine::open(disk, cache.path(), limit, stall, remote, stop.clone()).unwrap();
        let mut tasks = crate::sync::start(&e);
        let rules = access_rules(Some(&crate::windows::current_user().unwrap()), false);
        let fs = Fs::new(&e, "live", &rules).unwrap();
        let drive = Drive(fs, cache);
        tokio::task::spawn_blocking(move || {
            let data: Vec<u8> = (0..64u32 << 20)
                .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8 ^ (i >> 22) as u8)
                .collect();
            // The disk may still have the file of an earlier run.
            let name = format!(r"\large-{}.bin", dyskova_common::now_ns());
            let f = drive.create(&name, false).unwrap();
            for (i, part) in data.chunks(1 << 20).enumerate() {
                let offset = (i as u64) << 20;
                drive.0.write(f.clone(), part, WriteMode::Normal { offset }).unwrap();
            }
            drive.0.close(f);
            let (f, _) = drive.open(&name.to_uppercase()).unwrap();
            let mut middle = vec![0; 100_000];
            assert_eq!(drive.0.read(f.clone(), &mut middle, 30_000_000).unwrap(), 100_000);
            assert!(middle == data[30_000_000..30_100_000]);
            for (i, want) in data.chunks(1 << 20).enumerate() {
                let mut part = vec![0; 1 << 20];
                let n = drive.0.read(f.clone(), &mut part, (i as u64) << 20).unwrap();
                assert!(n == part.len() && part == want, "MiB {i}");
            }
            drive.0.close(f);
            let stats = crate::sync::stats(&drive.0.engine).unwrap();
            assert!(stats.cache_used <= limit, "{} bytes in the cache", stats.cache_used);
        })
        .await
        .unwrap();
        stop.cancel();
        while tasks.join_next().await.is_some() {}
    }

    #[test]
    fn access_is_limited_to_the_owner() {
        let sid = "S-1-5-21-1-2-3-1001";
        let own = access_rules(Some(sid), false);
        assert!(own.starts_with(&format!("O:{sid}G:{sid}D:P")) && !own.contains("BU"));
        for rules in [own, access_rules(None, false), access_rules(Some(sid), true)] {
            SecurityDescriptor::from_wstr(&wide(&rules)).unwrap();
        }
    }
}
