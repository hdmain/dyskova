//! Messages exchanged between clients and the server.
//!
//! Every stream starts with a single `Hello` or `Pair` request. After that the
//! client sends one request at a time and waits for the response. Chunk bodies
//! follow their header as raw data frames.

use crate::ids::{ChunkHash, Id};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    File,
    Dir,
    Symlink,
}

impl Kind {
    pub fn as_i64(self) -> i64 {
        match self {
            Kind::File => 0,
            Kind::Dir => 1,
            Kind::Symlink => 2,
        }
    }

    pub fn from_i64(v: i64) -> Self {
        match v {
            1 => Kind::Dir,
            2 => Kind::Symlink,
            _ => Kind::File,
        }
    }
}

/// `None` marks a hole that reads as zeros.
pub type ChunkList = Vec<Option<ChunkHash>>;

/// Server side state of a file, folder or link.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeInfo {
    pub id: Id,
    pub parent: Id,
    pub name: String,
    pub kind: Kind,
    pub mode: u32,
    pub mtime_ns: i64,
    pub size: u64,
    /// Change number of the last content update; 0 when nothing was committed.
    pub content_rev: u64,
    /// Change number of the last change of any kind.
    pub seq: u64,
    pub deleted: bool,
    pub target: Option<String>,
    /// Present when the content changed after the point the client asked from.
    pub chunks: Option<ChunkList>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Op {
    Create {
        id: Id,
        parent: Id,
        name: String,
        kind: Kind,
        mode: u32,
        mtime_ns: i64,
        target: Option<String>,
    },
    Commit {
        id: Id,
        base_rev: u64,
        size: u64,
        mtime_ns: i64,
        chunks: ChunkList,
    },
    SetMeta {
        id: Id,
        mode: Option<u32>,
        mtime_ns: Option<i64>,
    },
    Rename {
        id: Id,
        parent: Id,
        name: String,
        /// Node the client expects to overwrite at the destination.
        replace: Option<Id>,
    },
    Delete {
        id: Id,
        base_rev: u64,
    },
}

/// An operation with a per-device number that makes retries harmless.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NumberedOp {
    pub op_id: u64,
    pub op: Op,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpResult {
    /// The change was stored. The node may carry a different name on collisions.
    Applied(NodeInfo),
    /// A folder with this name already existed; the client must use its id.
    Merged(NodeInfo),
    /// Another device changed the content first. Both versions are kept.
    Conflict { copy: NodeInfo, current: NodeInfo },
    /// Chunks the server does not have. Nothing was changed.
    MissingChunks(Vec<ChunkHash>),
    /// The change makes no sense any more, for example the node was purged.
    /// `current` is the state the client should adopt.
    Rejected { reason: String, current: Option<NodeInfo> },
    /// Temporary problem; the client keeps the operation and retries.
    Retry(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskInfo {
    pub id: Id,
    pub name: String,
    pub virtual_size: u64,
    pub used: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashEntry {
    pub id: Id,
    pub path: String,
    pub size: u64,
    pub deleted_at: i64,
    pub expires_at: i64,
}

/// Cache statistics a client reports for the dashboard.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientStats {
    pub cache_limit: u64,
    pub cache_used: u64,
    pub pinned_bytes: u64,
    pub pending_bytes: u64,
    pub pending_ops: u64,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub uploaded: u64,
    pub downloaded: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Request {
    Hello {
        version: u16,
        device: Id,
        token: [u8; 32],
    },
    Pair {
        version: u16,
        secret: Vec<u8>,
        name: String,
        platform: String,
    },
    ListDisks,
    /// Long poll: waits up to `wait_ms` when nothing changed after `since`.
    GetChanges {
        disk: Id,
        since: u64,
        wait_ms: u32,
    },
    GetNode {
        disk: Id,
        id: Id,
    },
    GetChunk {
        disk: Id,
        hash: ChunkHash,
        offset: u32,
    },
    PutChunk {
        disk: Id,
        hash: ChunkHash,
        len: u32,
    },
    PushOps {
        disk: Id,
        ops: Vec<NumberedOp>,
    },
    TrashList {
        disk: Id,
    },
    TrashRestore {
        disk: Id,
        id: Id,
    },
    ReportStats {
        disk: Id,
        stats: ClientStats,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorCode {
    Unauthorized,
    Forbidden,
    NotFound,
    BadRequest,
    Version,
    /// The server or its storage is temporarily unavailable.
    Unavailable,
    /// The data does not match its checksum.
    Corrupt,
    Internal,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Response {
    Ok,
    Error {
        code: ErrorCode,
        message: String,
    },
    /// `epoch` changes when the server was restored from a backup.
    Welcome {
        epoch: Id,
        server_name: String,
    },
    Paired {
        device: Id,
        token: [u8; 32],
    },
    Disks(Vec<DiskInfo>),
    Changes {
        nodes: Vec<NodeInfo>,
        next: u64,
        more: bool,
    },
    Node(Option<NodeInfo>),
    /// Data frames with bytes `offset..len` follow.
    ChunkData {
        len: u32,
        offset: u32,
    },
    /// The client must send bytes `offset..len` as data frames.
    SendFrom {
        offset: u32,
    },
    /// The chunk is stored durably.
    ChunkStored,
    OpResults(Vec<OpResult>),
    Trash(Vec<TrashEntry>),
}
