//! Errors reported to programs that use the virtual disk.

use std::fmt;

#[derive(Clone, Debug)]
pub enum FsError {
    NotFound,
    Exists,
    NotDir,
    IsDir,
    NotEmpty,
    NoSpace,
    Invalid,
    NameTooLong,
    BadHandle,
    /// The data is not cached and the server cannot be reached.
    Offline(String),
    Io(String),
}

pub type FsResult<T> = Result<T, FsError>;

impl fmt::Display for FsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("not found"),
            Self::Exists => f.write_str("already exists"),
            Self::NotDir => f.write_str("not a folder"),
            Self::IsDir => f.write_str("is a folder"),
            Self::NotEmpty => f.write_str("the folder is not empty"),
            Self::NoSpace => f.write_str("no space left"),
            Self::Invalid => f.write_str("invalid argument"),
            Self::NameTooLong => f.write_str("the name is too long"),
            Self::BadHandle => f.write_str("invalid file handle"),
            Self::Offline(m) => write!(f, "the server cannot be reached: {m}"),
            Self::Io(m) => write!(f, "input/output error: {m}"),
        }
    }
}

impl std::error::Error for FsError {}

impl From<std::io::Error> for FsError {
    fn from(e: std::io::Error) -> Self {
        match e.kind() {
            std::io::ErrorKind::StorageFull => Self::NoSpace,
            _ => Self::Io(e.to_string()),
        }
    }
}

impl From<rusqlite::Error> for FsError {
    fn from(e: rusqlite::Error) -> Self {
        match e.sqlite_error_code() {
            Some(rusqlite::ErrorCode::DiskFull) => Self::NoSpace,
            _ => Self::Io(e.to_string()),
        }
    }
}
