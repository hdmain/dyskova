//! Safe access to the Cloud Files API of Windows. It shows files that are not on this
//! computer yet ("placeholders") in a normal folder and asks for their data when needed.

use dyskova_common::ids::Id;
use std::ffi::{OsString, c_void};
use std::fs::{File, OpenOptions};
use std::io::{Error, Result};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, NTSTATUS, STATUS_SUCCESS};
use windows_sys::Win32::Storage::CloudFilters::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::IO::{CancelIoEx, DeviceIoControl};
use windows_sys::Win32::System::Ioctl::{FSCTL_READ_FILE_USN_DATA, USN_RECORD_V2};

/// NTSTATUS "the cloud file provider is not running"; programs show it as a network problem.
const NETWORK_PROBLEM: NTSTATUS = 0xC000_CF07_u32 as i32;
const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn check(result: i32) -> Result<()> {
    // An HRESULT made from a Windows error code contains that code in its lower half.
    match result {
        0.. => Ok(()),
        r if (r as u32) >> 16 == 0x8007 => Err(Error::from_raw_os_error(r & 0xffff)),
        r => Err(Error::other(format!("Cloud Files error {r:#010x}"))),
    }
}

/// Stored by Windows with every placeholder. The version names the exact content that the
/// file showed when it was written, so data of two versions never mixes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    pub disk: Id,
    /// Number in the local file tree, 0 for a file the tree does not contain yet.
    pub ino: i64,
    pub version: [u8; 32],
}

impl Identity {
    const LEN: usize = 56;

    fn to_bytes(self) -> [u8; Self::LEN] {
        let mut out = [0; Self::LEN];
        out[..16].copy_from_slice(&self.disk.0);
        out[16..24].copy_from_slice(&self.ino.to_le_bytes());
        out[24..].copy_from_slice(&self.version);
        out
    }

    fn from_bytes(b: &[u8]) -> Option<Self> {
        Some(Self {
            disk: Id::from_slice(b.get(..16)?)?,
            ino: i64::from_le_bytes(b.get(16..24)?.try_into().ok()?),
            version: b.get(24..Self::LEN)?.try_into().ok()?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pin {
    Unspecified,
    Pinned,
    Unpinned,
}

/// What the user chose in Explorer, from the attributes of a file.
pub fn pin_of(attributes: u32) -> Pin {
    if attributes & FILE_ATTRIBUTE_PINNED != 0 {
        Pin::Pinned
    } else if attributes & FILE_ATTRIBUTE_UNPINNED != 0 {
        Pin::Unpinned
    } else {
        Pin::Unspecified
    }
}

/// What Windows knows about a placeholder.
#[derive(Clone, Copy, Debug)]
pub struct Info {
    pub identity: Option<Identity>,
    pub in_sync: bool,
    /// Bytes of content on this computer.
    pub on_disk: u64,
}

/// Size and time of modification of a file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Meta {
    pub size: u64,
    /// In units of Windows, 100 ns since 1601.
    pub mtime: i64,
}

fn metadata(meta: Meta, dir: bool) -> CF_FS_METADATA {
    CF_FS_METADATA {
        BasicInfo: FILE_BASIC_INFO {
            CreationTime: meta.mtime,
            LastAccessTime: meta.mtime,
            LastWriteTime: meta.mtime,
            ChangeTime: meta.mtime,
            FileAttributes: if dir { FILE_ATTRIBUTE_DIRECTORY } else { FILE_ATTRIBUTE_ARCHIVE },
        },
        FileSize: if dir { 0 } else { meta.size as i64 },
    }
}

/// Opens a file or folder without touching its content.
pub fn open(path: &Path, access: u32) -> Result<File> {
    OpenOptions::new()
        .access_mode(access)
        .share_mode(SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

pub const LOOK: u32 = FILE_READ_ATTRIBUTES;
pub const CHANGE: u32 = FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | FILE_WRITE_DATA;

/// Opens a file for [`CHANGE`] while no program may write to it or, with `alone`, use it at
/// all. Fails with a sharing violation when one already does.
pub fn guard(path: &Path, alone: bool) -> Result<File> {
    OpenOptions::new()
        .access_mode(CHANGE)
        .share_mode(if alone { 0 } else { FILE_SHARE_READ | FILE_SHARE_DELETE })
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

fn handle(file: &File) -> HANDLE {
    file.as_raw_handle()
}

/// State of a placeholder, or `None` for a normal file.
pub fn info(file: &File) -> Result<Option<Info>> {
    const NOT_A_CLOUD_FILE: i32 = 376;
    // Aligned for the structure, with room for the longest identity.
    let mut buffer = [0u64; 600];
    let mut len = 0;
    // SAFETY: the buffer has the given size and the handle is open.
    let result = check(unsafe {
        CfGetPlaceholderInfo(
            handle(file),
            CF_PLACEHOLDER_INFO_STANDARD,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &mut len,
        )
    });
    match result {
        Err(e) if e.raw_os_error() == Some(NOT_A_CLOUD_FILE) => return Ok(None),
        other => other?,
    }
    // SAFETY: Windows filled in the structure, followed by the identity of the given length,
    // and all of it lies inside the buffer.
    let (raw, identity) = unsafe {
        let raw = buffer.as_ptr().cast::<CF_PLACEHOLDER_STANDARD_INFO>();
        let start = (&raw const (*raw).FileIdentity).cast::<u8>();
        let room = size_of_val(&buffer) - (start as usize - buffer.as_ptr() as usize);
        let len = ((*raw).FileIdentityLength as usize).min(room);
        (*raw, Identity::from_bytes(std::slice::from_raw_parts(start, len)))
    };
    Ok(Some(Info {
        identity,
        in_sync: raw.InSyncState == CF_IN_SYNC_STATE_IN_SYNC,
        on_disk: raw.OnDiskDataSize.max(0) as u64,
    }))
}

/// Number that grows with every change of a file.
pub fn usn(file: &File) -> Result<i64> {
    let mut buffer = [0u64; 128];
    let mut len = 0;
    // SAFETY: the output buffer has the given size, and no input is passed.
    let ok = unsafe {
        DeviceIoControl(
            handle(file),
            FSCTL_READ_FILE_USN_DATA,
            null(),
            0,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &mut len,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: without input Windows answers with a record of version 2.
    Ok(unsafe { (*buffer.as_ptr().cast::<USN_RECORD_V2>()).Usn })
}

/// Identifies a file on its drive even after it was moved.
pub fn file_id(file: &File) -> Result<u64> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is open and the structure is valid for writing.
    if unsafe { GetFileInformationByHandle(handle(file), &mut info) } == 0 {
        return Err(Error::last_os_error());
    }
    Ok(u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow))
}

/// What was given as the context when this folder was registered, by whatever program.
pub fn sync_root(path: &Path) -> Option<Vec<u8>> {
    // Aligned for the structure and large enough for it with the longest identity.
    let mut buffer = vec![0u64; (size_of::<CF_SYNC_ROOT_STANDARD_INFO>() + (64 << 10)) / 8];
    let mut len = 0;
    // SAFETY: the path ends with zero and the buffer has the given size.
    let result = unsafe {
        CfGetSyncRootInfoByPath(
            wide(path).as_ptr(),
            CF_SYNC_ROOT_INFO_STANDARD,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer[..]) as u32,
            &mut len,
        )
    };
    check(result).ok()?;
    // SAFETY: Windows filled the structure, and the identity follows in the same buffer.
    unsafe {
        let info = buffer.as_ptr().cast::<CF_SYNC_ROOT_STANDARD_INFO>();
        let len = (*info).SyncRootIdentityLength as usize;
        let start = (&raw const (*info).SyncRootIdentity).cast::<u8>();
        Some(std::slice::from_raw_parts(start, len.min(64 << 10)).to_vec())
    }
}

/// Full path of an open file or folder.
pub fn final_path(file: &File) -> Result<PathBuf> {
    let mut buffer = vec![0u16; 32768];
    // SAFETY: the handle is open and the buffer has the given length.
    let len = unsafe {
        GetFinalPathNameByHandleW(handle(file), buffer.as_mut_ptr(), buffer.len() as u32, 0)
    };
    match buffer.get(..len as usize) {
        Some(text) if !text.is_empty() => Ok(OsString::from_wide(text).into()),
        _ => Err(Error::last_os_error()),
    }
}

/// Current path of a file on the same drive as `near`, or `None` if it does not exist.
pub fn path_of(near: &File, id: u64) -> Result<Option<PathBuf>> {
    let descriptor = FILE_ID_DESCRIPTOR {
        dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: FileIdType,
        Anonymous: FILE_ID_DESCRIPTOR_0 { FileId: id as i64 },
    };
    // SAFETY: the descriptor is valid, and only a valid handle is given to `File`, which
    // closes it.
    let file = unsafe {
        let flags = FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT;
        let raw = OpenFileById(handle(near), &descriptor, LOOK, SHARE_ALL, null(), flags);
        if raw == INVALID_HANDLE_VALUE {
            let e = Error::last_os_error();
            // An unknown number is an "invalid parameter".
            return match e.raw_os_error() {
                Some(2 | 3 | 87) => Ok(None),
                _ => Err(e),
            };
        }
        File::from_raw_handle(raw)
    };
    final_path(&file).map(Some)
}

/// Reports changes below a folder until it is dropped.
pub struct Watcher {
    dir: Arc<File>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(thread) = self.thread.take() {
            while !thread.is_finished() {
                // SAFETY: the handle is open. Repeated, because the thread may just be
                // about to wait again.
                unsafe { CancelIoEx(handle(&self.dir), null()) };
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let _ = thread.join();
        }
    }
}

/// Calls `f` with the relative paths of changed files, or with `None` when there were more
/// changes than Windows could remember.
pub fn watch(root: &Path, f: impl Fn(Option<Vec<PathBuf>>) + Send + 'static) -> Result<Watcher> {
    let dir = Arc::new(
        OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY)
            .share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(root)?,
    );
    let stop = Arc::new(AtomicBool::new(false));
    let (d, s) = (dir.clone(), stop.clone());
    let thread = std::thread::Builder::new().name("watcher".into()).spawn(move || {
        let mut buffer = vec![0u32; 16 * 1024];
        while !s.load(Relaxed) {
            let mut len = 0;
            // SAFETY: the buffer is aligned, has the given size and outlives the call, which
            // returns only when it is filled or cancelled.
            let ok = unsafe {
                ReadDirectoryChangesW(
                    handle(&d),
                    buffer.as_mut_ptr().cast(),
                    size_of_val(&buffer[..]) as u32,
                    1,
                    FILE_NOTIFY_CHANGE_FILE_NAME
                        | FILE_NOTIFY_CHANGE_DIR_NAME
                        | FILE_NOTIFY_CHANGE_SIZE
                        | FILE_NOTIFY_CHANGE_LAST_WRITE
                        | FILE_NOTIFY_CHANGE_ATTRIBUTES,
                    &mut len,
                    null_mut(),
                    None,
                )
            };
            if s.load(Relaxed) {
                break;
            }
            if ok == 0 {
                tracing::warn!("cannot watch the folder: {}", Error::last_os_error());
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
            f((ok != 0 && len > 0).then(|| changed_paths(&buffer, len as usize)));
        }
    })?;
    Ok(Watcher { dir, stop, thread: Some(thread) })
}

fn changed_paths(buffer: &[u32], len: usize) -> Vec<PathBuf> {
    // SAFETY: every u32 consists of four valid bytes.
    let bytes = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), len) };
    let number = |at: usize| {
        bytes.get(at..at + 4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    };
    let (mut out, mut at) = (Vec::new(), 0);
    loop {
        // Offset of the next entry, kind of change, length of the name, name.
        let name = bytes.get(at + 12..at + 12 + number(at + 8)).unwrap_or_default();
        let name: Vec<u16> = name.as_chunks().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        out.push(OsString::from_wide(&name).into());
        match number(at) {
            0 => return out,
            next => at += next,
        }
    }
}

/// Creates a file or folder whose content is not here yet.
pub fn create(dir: &Path, name: &str, identity: Identity, meta: Meta, is_dir: bool) -> Result<()> {
    let (base, name) = (wide(dir), wide(Path::new(name)));
    let id = identity.to_bytes();
    let mut entry = CF_PLACEHOLDER_CREATE_INFO {
        RelativeFileName: name.as_ptr(),
        FsMetadata: metadata(meta, is_dir),
        FileIdentity: id.as_ptr().cast(),
        FileIdentityLength: id.len() as u32,
        Flags: CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC
            | CF_PLACEHOLDER_CREATE_FLAG_DISABLE_ON_DEMAND_POPULATION,
        Result: 0,
        CreateUsn: 0,
    };
    let mut done = 0;
    // SAFETY: all strings end with zero and, like the identity, outlive the call.
    let result = unsafe {
        CfCreatePlaceholders(base.as_ptr(), &mut entry, 1, CF_CREATE_FLAG_NONE, &mut done)
    };
    check(result)?;
    check(entry.Result)
}

/// Turns a normal file or folder into a placeholder that keeps its content.
pub fn convert(file: &File, identity: Identity, in_sync: bool) -> Result<()> {
    let id = identity.to_bytes();
    let flags = if in_sync { CF_CONVERT_FLAG_MARK_IN_SYNC } else { CF_CONVERT_FLAG_NONE };
    // SAFETY: the handle is open and the identity outlives the call.
    check(unsafe {
        CfConvertToPlaceholder(
            handle(file),
            id.as_ptr().cast(),
            id.len() as u32,
            flags,
            null_mut(),
            null_mut(),
        )
    })
}

/// Replaces identity, size and time of a placeholder and drops its old content. Fails when
/// the file has local changes.
pub fn replace(file: &File, identity: Identity, meta: Meta, is_dir: bool) -> Result<()> {
    let id = identity.to_bytes();
    let metadata = metadata(meta, is_dir);
    let mut flags = CF_UPDATE_FLAG_VERIFY_IN_SYNC | CF_UPDATE_FLAG_MARK_IN_SYNC;
    if !is_dir {
        flags |= CF_UPDATE_FLAG_DEHYDRATE;
    }
    // SAFETY: the handle is open, the identity and the metadata outlive the call.
    check(unsafe {
        CfUpdatePlaceholder(
            handle(file),
            &metadata,
            id.as_ptr().cast(),
            id.len() as u32,
            null(),
            0,
            flags,
            null_mut(),
            null_mut(),
        )
    })
}

/// Records that the server has the content of this file. The file must be guarded and
/// compared before, because this hides all changes made so far.
pub fn confirm(file: &File, identity: Identity) -> Result<()> {
    if info(file)?.is_none() {
        // Programs that create a file anew turn it into a normal one.
        return convert(file, identity, true);
    }
    let id = identity.to_bytes();
    let now = file.metadata()?;
    // Windows keeps the size on the server apart from the size of the file, and downloads
    // only that much later. The rest stays as it is.
    let mut meta =
        metadata(Meta { size: now.file_size(), mtime: now.last_write_time() as i64 }, false);
    meta.BasicInfo.CreationTime = now.creation_time() as i64;
    meta.BasicInfo.LastAccessTime = now.last_access_time() as i64;
    meta.BasicInfo.FileAttributes |=
        now.file_attributes() & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_READONLY);
    // SAFETY: the handle is open and the identity outlives the call.
    check(unsafe {
        CfUpdatePlaceholder(
            handle(file),
            &meta,
            id.as_ptr().cast(),
            id.len() as u32,
            null(),
            0,
            CF_UPDATE_FLAG_MARK_IN_SYNC,
            null_mut(),
            null_mut(),
        )
    })
}

/// Marks a folder as synced. Windows forgets that when it gets another name or place.
pub fn mark_folder(folder: &File) -> Result<()> {
    // SAFETY: the handle is open; no change number is asked for or compared.
    check(unsafe {
        CfSetInSyncState(
            handle(folder),
            CF_IN_SYNC_STATE_IN_SYNC,
            CF_SET_IN_SYNC_FLAG_NONE,
            null_mut(),
        )
    })
}

pub fn set_pin(file: &File, pin: Pin) -> Result<()> {
    let state = match pin {
        Pin::Pinned => CF_PIN_STATE_PINNED,
        Pin::Unpinned => CF_PIN_STATE_UNPINNED,
        Pin::Unspecified => CF_PIN_STATE_UNSPECIFIED,
    };
    // SAFETY: the handle is open.
    check(unsafe { CfSetPinState(handle(file), state, CF_SET_PIN_FLAG_NONE, null_mut()) })
}

/// Downloads everything that is missing. Waits until it is done.
pub fn hydrate(file: &File) -> Result<()> {
    // SAFETY: the handle is open; -1 stands for the whole file.
    check(unsafe { CfHydratePlaceholder(handle(file), 0, -1, CF_HYDRATE_FLAG_NONE, null_mut()) })
}

/// Removes the content from this computer. The file must be guarded with `alone` and
/// compared before: the mark that Windows keeps is not enough to protect every change.
pub fn dehydrate(file: &File) -> Result<()> {
    // SAFETY: the handle is open; -1 stands for the whole file.
    check(unsafe {
        CfDehydratePlaceholder(handle(file), 0, -1, CF_DEHYDRATE_FLAG_NONE, null_mut())
    })
}

/// Registers a folder without telling Explorer about it. For tests; the program uses the
/// registration that also adds an entry to the sidebar.
#[cfg(test)]
pub fn register_plain(root: &Path) -> Result<()> {
    let name: Vec<u16> = "Dyskova test\0".encode_utf16().collect();
    let version: Vec<u16> = "1\0".encode_utf16().collect();
    let registration = CF_SYNC_REGISTRATION {
        StructSize: size_of::<CF_SYNC_REGISTRATION>() as u32,
        ProviderName: name.as_ptr(),
        ProviderVersion: version.as_ptr(),
        ..Default::default()
    };
    let policies = CF_SYNC_POLICIES {
        StructSize: size_of::<CF_SYNC_POLICIES>() as u32,
        Hydration: CF_HYDRATION_POLICY {
            Primary: CF_HYDRATION_POLICY_FULL,
            Modifier: CF_HYDRATION_POLICY_MODIFIER_NONE,
        },
        Population: CF_POPULATION_POLICY {
            Primary: CF_POPULATION_POLICY_ALWAYS_FULL,
            Modifier: CF_POPULATION_POLICY_MODIFIER_NONE,
        },
        InSync: CF_INSYNC_POLICY_TRACK_FILE_LAST_WRITE_TIME,
        ..Default::default()
    };
    // SAFETY: all strings end with zero and outlive the call.
    check(unsafe {
        CfRegisterSyncRoot(
            wide(root).as_ptr(),
            &registration,
            &policies,
            CF_REGISTER_FLAG_DISABLE_ON_DEMAND_POPULATION_ON_ROOT
                | CF_REGISTER_FLAG_MARK_IN_SYNC_ON_ROOT,
        )
    })
}

#[cfg(test)]
pub fn unregister_plain(root: &Path) -> Result<()> {
    // SAFETY: the path ends with zero.
    check(unsafe { CfUnregisterSyncRoot(wide(root).as_ptr()) })
}

/// Windows needs a part of a file.
pub struct Fetch {
    pub identity: Option<Identity>,
    pub size: u64,
    pub offset: u64,
    pub len: u64,
    pub transfer: Transfer,
}

/// Where the data of a [`Fetch`] goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transfer {
    connection: CF_CONNECTION_KEY,
    pub key: i64,
    request: i64,
}

impl Transfer {
    fn execute(
        &self,
        status: NTSTATUS,
        buffer: *const c_void,
        offset: u64,
        len: u64,
    ) -> Result<()> {
        let info = CF_OPERATION_INFO {
            StructSize: size_of::<CF_OPERATION_INFO>() as u32,
            Type: CF_OPERATION_TYPE_TRANSFER_DATA,
            ConnectionKey: self.connection,
            TransferKey: self.key,
            RequestKey: self.request,
            ..Default::default()
        };
        let mut parameters = CF_OPERATION_PARAMETERS {
            ParamSize: (std::mem::offset_of!(CF_OPERATION_PARAMETERS, Anonymous)
                + size_of::<CF_OPERATION_PARAMETERS_0_0>()) as u32,
            Anonymous: CF_OPERATION_PARAMETERS_0 {
                TransferData: CF_OPERATION_PARAMETERS_0_0 {
                    Flags: CF_OPERATION_TRANSFER_DATA_FLAG_NONE,
                    CompletionStatus: status,
                    Buffer: buffer,
                    Offset: offset as i64,
                    Length: len as i64,
                },
            },
        };
        // SAFETY: both structures are complete, and callers pass a buffer of `len` bytes.
        check(unsafe { CfExecute(&info, &mut parameters) })
    }

    /// Hands over data. It must start at a multiple of 4096 and end at one or at the end of
    /// the file.
    pub fn send(&self, offset: u64, data: &[u8]) -> Result<()> {
        self.execute(STATUS_SUCCESS, data.as_ptr().cast(), offset, data.len() as u64)
    }

    /// Lets the program that waits for this part see an error.
    pub fn fail(&self, offset: u64, len: u64) -> Result<()> {
        self.execute(NETWORK_PROBLEM, null(), offset, len)
    }

    /// Shown by Explorer. Also tells Windows that the download is still alive, which it
    /// would give up after a minute.
    pub fn progress(&self, total: u64, done: u64) {
        // SAFETY: the call has no pointers; an outdated key is only an error.
        unsafe {
            CfReportProviderProgress(self.connection, self.key, total as i64, done as i64);
        }
    }
}

/// Requests from Windows. They arrive on its threads and must return quickly.
pub trait Provider: Send + Sync + 'static {
    fn fetch(&self, fetch: Fetch);
    /// Nobody waits for this part anymore.
    fn cancel(&self, key: i64, offset: u64, len: u64);
    /// A program opened or closed a file.
    fn used(&self, identity: Identity);
}

struct Shared {
    provider: Arc<dyn Provider>,
}

/// A folder served by this program until the value is dropped.
pub struct Connection {
    key: CF_CONNECTION_KEY,
    /// Used by callbacks, so it must live until the folder is disconnected.
    _shared: Box<Shared>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        // SAFETY: the key belongs to this value. The call waits for running callbacks.
        if let Err(e) = check(unsafe { CfDisconnectSyncRoot(self.key) }) {
            tracing::warn!("cannot disconnect the folder: {e}");
        }
    }
}

/// Starts to answer requests for the files below `root`, which must be registered.
pub fn connect(root: &Path, provider: Arc<dyn Provider>) -> Result<Connection> {
    let shared = Box::new(Shared { provider });
    let entry = |kind, callback| CF_CALLBACK_REGISTRATION { Type: kind, Callback: callback };
    let table = [
        entry(CF_CALLBACK_TYPE_FETCH_DATA, Some(on_fetch as _)),
        entry(CF_CALLBACK_TYPE_CANCEL_FETCH_DATA, Some(on_cancel as _)),
        entry(CF_CALLBACK_TYPE_NOTIFY_FILE_OPEN_COMPLETION, Some(on_use as _)),
        entry(CF_CALLBACK_TYPE_NOTIFY_FILE_CLOSE_COMPLETION, Some(on_use as _)),
        entry(CF_CALLBACK_TYPE_NONE, None),
    ];
    const NOT_FOUND: i32 = 1168;
    let mut attempt = 1;
    loop {
        let mut key = 0;
        // SAFETY: the table ends with its end mark, and the context lives in a box that the
        // result keeps until the folder is disconnected.
        let result = check(unsafe {
            CfConnectSyncRoot(
                wide(root).as_ptr(),
                table.as_ptr(),
                (&raw const *shared).cast(),
                CF_CONNECT_FLAG_NONE,
                &mut key,
            )
        });
        match result {
            Ok(()) => return Ok(Connection { key, _shared: shared }),
            // Seen on a new Windows right after the registration of its first folders.
            Err(e) if e.raw_os_error() == Some(NOT_FOUND) && attempt < 20 => {
                tracing::debug!("the folder is not known yet, attempt {attempt}");
                std::thread::sleep(std::time::Duration::from_millis(250));
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// # Safety
/// `info` must come from a callback of a [`Connection`] that is still alive.
unsafe fn context<'a>(info: *const CF_CALLBACK_INFO) -> (&'a CF_CALLBACK_INFO, &'a dyn Provider) {
    // SAFETY: guaranteed by the caller.
    unsafe { (&*info, &*(*(*info).CallbackContext.cast::<Shared>()).provider) }
}

fn identity(info: &CF_CALLBACK_INFO) -> Option<Identity> {
    if info.FileIdentity.is_null() {
        return None;
    }
    // SAFETY: Windows passes the identity with its length.
    Identity::from_bytes(unsafe {
        std::slice::from_raw_parts(info.FileIdentity.cast(), info.FileIdentityLength as usize)
    })
}

unsafe extern "system" fn on_fetch(
    info: *const CF_CALLBACK_INFO,
    parameters: *const CF_CALLBACK_PARAMETERS,
) {
    // SAFETY: Windows passes valid structures, and the union holds what belongs to this
    // kind of request.
    let ((info, provider), wanted) = unsafe { (context(info), (*parameters).Anonymous.FetchData) };
    provider.fetch(Fetch {
        identity: identity(info),
        size: info.FileSize.max(0) as u64,
        offset: wanted.RequiredFileOffset.max(0) as u64,
        len: wanted.RequiredLength.max(0) as u64,
        transfer: Transfer {
            connection: info.ConnectionKey,
            key: info.TransferKey,
            request: info.RequestKey,
        },
    });
}

unsafe extern "system" fn on_cancel(
    info: *const CF_CALLBACK_INFO,
    parameters: *const CF_CALLBACK_PARAMETERS,
) {
    // SAFETY: as in `on_fetch`.
    let ((info, provider), range) =
        unsafe { (context(info), (*parameters).Anonymous.Cancel.Anonymous.FetchData) };
    provider.cancel(info.TransferKey, range.FileOffset.max(0) as u64, range.Length.max(0) as u64);
}

unsafe extern "system" fn on_use(
    info: *const CF_CALLBACK_INFO,
    _parameters: *const CF_CALLBACK_PARAMETERS,
) {
    // SAFETY: as in `on_fetch`.
    let (info, provider) = unsafe { context(info) };
    if let Some(identity) = identity(info) {
        provider.used(identity);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::io::{Seek, SeekFrom, Write};
    use std::os::windows::fs::MetadataExt;

    const MIB: u64 = 1 << 20;

    fn byte(i: u64) -> u8 {
        (i.wrapping_mul(2_654_435_761) >> 24) as u8
    }

    #[derive(Default)]
    struct Pattern {
        broken: AtomicBool,
    }

    impl Provider for Pattern {
        fn fetch(&self, f: Fetch) {
            if self.broken.load(Relaxed) {
                return f.transfer.fail(f.offset, f.len).unwrap();
            }
            // Whole MiB pieces, as the real provider answers with whole chunks.
            let (from, to) = (f.offset / MIB * MIB, (f.offset + f.len).next_multiple_of(MIB));
            let data: Vec<u8> = (from..to.min(f.size)).map(byte).collect();
            f.transfer.send(from, &data).unwrap();
        }
        fn cancel(&self, _: i64, _: u64, _: u64) {}
        fn used(&self, _: Identity) {}
    }

    struct Root(tempfile::TempDir);

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = unregister_plain(self.0.path());
        }
    }

    fn id(ino: i64, version: u8) -> Identity {
        Identity { disk: Id([7; 16]), ino, version: [version; 32] }
    }

    fn look(path: &Path) -> Info {
        info(&open(path, LOOK).unwrap()).unwrap().unwrap()
    }

    #[test]
    fn content_arrives_when_a_file_is_opened() {
        let root = Root(tempfile::tempdir().unwrap());
        let dir = root.0.path();
        register_plain(dir).unwrap();
        let provider = Arc::new(Pattern::default());
        let connection = connect(dir, provider.clone()).unwrap();
        let size = 10 * MIB + 123;
        let meta = Meta { size, mtime: 133_000_000_000_000_000 };
        create(dir, "big.bin", id(5, 1), meta, false).unwrap();
        create(dir, "sub", id(6, 0), Meta { size: 0, ..meta }, true).unwrap();
        create(&dir.join("sub"), "zażółć.txt", id(7, 1), Meta { size: 5, ..meta }, false).unwrap();

        let big = dir.join("big.bin");
        assert_eq!(std::fs::metadata(&big).unwrap().len(), size);
        let state = look(&big);
        assert!(state.in_sync && state.on_disk == 0 && state.identity == Some(id(5, 1)));

        let all = std::fs::read(&big).unwrap();
        assert!(all.len() as u64 == size && all.iter().zip(0..).all(|(b, i)| *b == byte(i)));
        assert_eq!(look(&big).on_disk, size);
        assert_eq!(std::fs::read(dir.join("sub/zażółć.txt")).unwrap().len(), 5);

        dehydrate(&guard(&big, true).unwrap()).unwrap();
        assert_eq!(look(&big).on_disk, 0);
        provider.broken.store(true, Relaxed);
        assert!(std::fs::read(&big).is_err());
        provider.broken.store(false, Relaxed);
        hydrate(&open(&big, LOOK).unwrap()).unwrap();
        assert_eq!(look(&big).on_disk, size);
        let open_file = File::open(&big).unwrap();
        assert!(guard(&big, true).is_err(), "somebody reads the file");
        drop(open_file);
        drop(connection);
    }

    #[test]
    fn local_changes_are_never_replaced() {
        let root = Root(tempfile::tempdir().unwrap());
        let dir = root.0.path();
        register_plain(dir).unwrap();
        let _connection = connect(dir, Arc::new(Pattern::default())).unwrap();
        let meta = Meta { size: 3 * MIB, mtime: 133_000_000_000_000_000 };
        create(dir, "f", id(1, 1), meta, false).unwrap();
        let path = dir.join("f");
        let other = Meta { size: 2 * MIB, mtime: 133_000_000_100_000_000 };
        replace(&open(&path, CHANGE).unwrap(), id(1, 2), other, false).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 2 * MIB);
        assert_eq!(look(&path).identity, Some(id(1, 2)));

        let mut f = OpenOptions::new().write(true).open(&path).unwrap();
        f.seek(SeekFrom::Start(MIB)).unwrap();
        f.write_all(b"changed").unwrap();
        drop(f);
        assert!(!look(&path).in_sync);
        replace(&open(&path, CHANGE).unwrap(), id(1, 3), meta, false).unwrap_err();
        assert_eq!(look(&path).identity, Some(id(1, 2)));
        dehydrate(&guard(&path, true).unwrap()).unwrap_err();
        let data = std::fs::read(&path).unwrap();
        assert_eq!(&data[MIB as usize..][..7], b"changed");
        assert_eq!(data[0], byte(0));

        let before = usn(&open(&path, LOOK).unwrap()).unwrap();
        let mut writer = OpenOptions::new().append(true).open(&path).unwrap();
        writer.write_all(b"x").unwrap();
        assert!(guard(&path, false).is_err(), "somebody writes to the file");
        drop(writer);
        let guarded = guard(&path, false).unwrap();
        assert_ne!(usn(&guarded).unwrap(), before);
        confirm(&guarded, id(1, 4)).unwrap();
        drop(guarded);
        assert!(look(&path).in_sync && look(&path).identity == Some(id(1, 4)));

        set_pin(&open(&path, CHANGE).unwrap(), Pin::Pinned).unwrap();
        assert_eq!(pin_of(std::fs::metadata(&path).unwrap().file_attributes()), Pin::Pinned);

        std::fs::write(dir.join("new"), b"hello").unwrap();
        let new = open(&dir.join("new"), CHANGE).unwrap();
        assert!(info(&new).unwrap().is_none());
        convert(&new, id(0, 0), false).unwrap();
        assert!(!look(&dir.join("new")).in_sync);
        let number = file_id(&new).unwrap();
        std::fs::create_dir(dir.join("d")).unwrap();
        std::fs::rename(dir.join("new"), dir.join("d/moved")).unwrap();
        assert!(path_of(&new, number).unwrap().unwrap().ends_with("d/moved"));
        drop(new);
        std::fs::remove_file(dir.join("d/moved")).unwrap();
        // While another program still has it open, Windows keeps it in a hidden place.
        let gone = path_of(&open(dir, LOOK).unwrap(), number).unwrap();
        assert!(gone.is_none_or(|p| !p.ends_with("d/moved")));
    }

    #[test]
    fn folders_can_be_marked_again_after_a_new_name() {
        let root = Root(tempfile::tempdir().unwrap());
        let dir = root.0.path();
        register_plain(dir).unwrap();
        let _connection = connect(dir, Arc::new(Pattern::default())).unwrap();
        let (old, new) = (dir.join("New folder"), dir.join("photos"));
        std::fs::create_dir(&old).unwrap();
        convert(&open(&old, CHANGE).unwrap(), id(3, 0), true).unwrap();
        assert!(look(&old).in_sync);
        std::fs::rename(&old, &new).unwrap();
        assert!(!look(&new).in_sync, "Windows changed, so the mark is not needed any more");
        mark_folder(&open(&new, CHANGE).unwrap()).unwrap();
        assert!(look(&new).in_sync && look(&new).identity == Some(id(3, 0)));
    }

    /// Hands out whatever it holds, but only for the size and version it belongs to.
    struct Content(Mutex<(Vec<u8>, Identity)>);

    impl Provider for Content {
        fn fetch(&self, f: Fetch) {
            let (data, identity) = self.0.lock().clone();
            assert_eq!((f.size, f.identity), (data.len() as u64, Some(identity)));
            f.transfer.send(0, &data).unwrap();
        }
        fn cancel(&self, _: i64, _: u64, _: u64) {}
        fn used(&self, _: Identity) {}
    }

    /// Windows keeps the size on the server apart from the size of the file.
    #[test]
    fn changed_files_come_back_complete() {
        let cases = [
            (5, 9, "Append"),
            (5, 9, "Create"),
            (5000, 9000, "Append"),
            (3 * MIB as usize, 100, "Append"),
            (3 * MIB as usize, 100, "Create"),
            (0, 100, "Append"),
        ];
        for (i, (first, more, mode)) in cases.into_iter().enumerate() {
            let root = Root(tempfile::tempdir().unwrap());
            let dir = root.0.path();
            register_plain(dir).unwrap();
            let one = vec![b'a'; first];
            let content = Arc::new(Content(Mutex::new((one.clone(), id(1, 1)))));
            let _connection = connect(dir, content.clone()).unwrap();
            let meta = Meta { size: first as u64, mtime: 133_000_000_000_000_000 };
            create(dir, "f", id(1, 1), meta, false).unwrap();
            let path = dir.join("f");
            // Another program, because Windows treats changes by the provider differently.
            let script = format!(
                "$f = [IO.File]::Open('{}', '{mode}', 'Write'); $b = [byte[]](,98 * {more}); \
                 $f.Write($b, 0, $b.Length); $f.Close()",
                path.display()
            );
            let shell = std::process::Command::new("powershell")
                .args(["-NoProfile", "-Command", &script])
                .status()
                .unwrap();
            assert!(shell.success());
            let mut two = if mode == "Append" { one } else { Vec::new() };
            two.extend(vec![b'b'; more]);
            assert!(std::fs::read(&path).unwrap() == two, "case {i}");
            *content.0.lock() = (two.clone(), id(1, 2));
            confirm(&guard(&path, false).unwrap(), id(1, 2)).unwrap();
            dehydrate(&guard(&path, true).unwrap()).unwrap();
            assert_eq!((look(&path).on_disk, look(&path).in_sync), (0, true), "case {i}");
            assert!(std::fs::read(&path).unwrap() == two, "case {i}");
        }
    }
}
