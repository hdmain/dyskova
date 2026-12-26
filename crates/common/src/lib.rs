//! Shared protocol, transport and types for the Dyskova server and client.

pub mod frame;
pub mod ids;
pub mod names;
pub mod pairing;
pub mod proto;
pub mod ratelimit;
pub mod tls;
pub mod transport;
pub mod tunnel;

/// Size of a content chunk. Every file is split at multiples of this size.
pub const CHUNK_SIZE: usize = 4 * 1024 * 1024;
/// Bulk data is sent in pieces of this size so limits and resume stay fine grained.
pub const DATA_PIECE: usize = 128 * 1024;
/// Version of the wire protocol. Peers with a different version are refused.
pub const PROTO_VERSION: u16 = 1;
/// Default port for the transfer protocol (UDP for QUIC, TCP for TLS).
pub const DEFAULT_TRANSFER_PORT: u16 = 7443;

/// Current wall clock time in nanoseconds since the Unix epoch.
pub fn now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

/// Current wall clock time in seconds since the Unix epoch.
pub fn now_secs() -> i64 {
    now_ns() / 1_000_000_000
}

/// Number of chunks needed for a file of `size` bytes.
pub fn chunk_count(size: u64) -> u64 {
    size.div_ceil(CHUNK_SIZE as u64)
}

/// Fills an array with bytes from the operating system's random generator.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    getrandom::fill(&mut out).expect("the operating system random generator failed");
    out
}
