//! File formats of Proxmox Backup Server: blobs and the two kinds of index.
//!
//! Written from the description in its manual ("File Formats").

use anyhow::{Context, Result, bail};
use sha2::{Digest as _, Sha256};

pub type Digest = [u8; 32];

/// Chunks of disk images. Those of file archives have different sizes.
pub const FIXED_CHUNK: u64 = 4 << 20;
/// Largest content of a blob or chunk.
pub const MAX_DATA: usize = 16 << 20;
pub const MAX_BLOB: usize = MAX_DATA + SEALED_HEAD;

const PLAIN: [u8; 8] = [66, 171, 56, 7, 190, 131, 112, 161];
const PLAIN_ZSTD: [u8; 8] = [49, 185, 88, 66, 111, 182, 163, 127];
const SEALED: [u8; 8] = [123, 103, 133, 190, 34, 45, 76, 240];
const SEALED_ZSTD: [u8; 8] = [230, 89, 27, 191, 11, 191, 216, 11];
/// Magic number and checksum.
const HEAD: usize = 12;
/// The same, followed by the initialization vector and the tag.
const SEALED_HEAD: usize = HEAD + 32;

const FIXED_INDEX: [u8; 8] = [47, 127, 65, 237, 145, 253, 15, 205];
const DYNAMIC_INDEX: [u8; 8] = [28, 145, 78, 165, 25, 186, 179, 205];
const INDEX_HEAD: usize = 4096;

/// Checks a blob and returns its content, or `None` when the client encrypted it.
pub fn open_blob(raw: &[u8]) -> Result<Option<Vec<u8>>> {
    let magic: [u8; 8] = raw.get(..8).context("the blob is too short")?.try_into()?;
    let head = match magic {
        PLAIN | PLAIN_ZSTD => HEAD,
        SEALED | SEALED_ZSTD => SEALED_HEAD,
        _ => bail!("the blob has an unknown format"),
    };
    let data = raw.get(head..).context("the blob is too short")?;
    if data.len() > MAX_DATA {
        bail!("the blob is too large");
    }
    let crc = u32::from_le_bytes(raw[8..HEAD].try_into()?);
    if crc32fast::hash(data) != crc {
        bail!("the checksum of the blob is wrong");
    }
    Ok(match magic {
        PLAIN => Some(data.to_vec()),
        PLAIN_ZSTD => {
            Some(zstd::bulk::decompress(data, MAX_DATA).context("the blob cannot be unpacked")?)
        }
        _ => None,
    })
}

/// Checks a chunk against its digest. Only the client can do that for encrypted ones.
pub fn check_chunk(raw: &[u8], digest: &Digest, size: usize) -> Result<()> {
    let Some(data) = open_blob(raw)? else { return Ok(()) };
    if data.len() != size {
        bail!("the chunk has {} bytes instead of {size}", data.len());
    }
    if Digest::from(Sha256::digest(&data)) != *digest {
        bail!("the chunk does not match its digest");
    }
    Ok(())
}

pub fn make_blob(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEAD + data.len());
    out.extend_from_slice(&PLAIN);
    out.extend_from_slice(&crc32fast::hash(data).to_le_bytes());
    out.extend_from_slice(data);
    out
}

/// The chunks of one archive, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Index {
    /// A disk image: every chunk but the last one has 4 MiB.
    Fixed { size: u64, chunks: Vec<Digest> },
    /// A file archive: every chunk with the offset at which it ends.
    Dynamic { chunks: Vec<(u64, Digest)> },
}

impl Index {
    pub fn size(&self) -> u64 {
        match self {
            Self::Fixed { size, .. } => *size,
            Self::Dynamic { chunks } => chunks.last().map_or(0, |c| c.0),
        }
    }

    /// Checksum by which clients recognise an index.
    pub fn checksum(&self) -> Digest {
        let mut hash = Sha256::new();
        match self {
            Self::Fixed { chunks, .. } => chunks.iter().for_each(|d| hash.update(d)),
            Self::Dynamic { chunks } => {
                for (end, digest) in chunks {
                    hash.update(end.to_le_bytes());
                    hash.update(digest);
                }
            }
        }
        hash.finalize().into()
    }

    /// The file as clients expect it.
    pub fn to_file(&self, uuid: [u8; 16], time: i64) -> Vec<u8> {
        let mut out = Vec::with_capacity(INDEX_HEAD);
        let magic = if matches!(self, Self::Fixed { .. }) { FIXED_INDEX } else { DYNAMIC_INDEX };
        out.extend_from_slice(&magic);
        out.extend_from_slice(&uuid);
        out.extend_from_slice(&time.to_le_bytes());
        out.extend_from_slice(&self.checksum());
        if let Self::Fixed { size, .. } = self {
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&FIXED_CHUNK.to_le_bytes());
        }
        out.resize(INDEX_HEAD, 0);
        match self {
            Self::Fixed { chunks, .. } => chunks.iter().for_each(|d| out.extend_from_slice(d)),
            Self::Dynamic { chunks } => {
                for (end, digest) in chunks {
                    out.extend_from_slice(&end.to_le_bytes());
                    out.extend_from_slice(digest);
                }
            }
        }
        out
    }
}

/// Packs the numbers of the chunks of an index for the database. Neighbours are usually
/// uploaded together, so the differences are small.
pub fn pack(numbers: impl Iterator<Item = i64>) -> Result<Vec<u8>> {
    let mut raw = Vec::new();
    let mut last = 0i64;
    for n in numbers {
        let step = n.wrapping_sub(last);
        last = n;
        let mut rest = ((step << 1) ^ (step >> 63)) as u64;
        while rest >= 0x80 {
            raw.push(rest as u8 | 0x80);
            rest >>= 7;
        }
        raw.push(rest as u8);
    }
    Ok(zstd::encode_all(&raw[..], 3)?)
}

pub fn unpack(packed: &[u8]) -> Result<Vec<i64>> {
    let raw = zstd::decode_all(packed)?;
    let (mut out, mut last, mut value, mut shift) = (Vec::new(), 0i64, 0u64, 0);
    for byte in raw {
        if shift > 63 {
            bail!("a stored index is damaged");
        }
        value |= u64::from(byte & 0x7f) << shift;
        shift += 7;
        if byte & 0x80 == 0 {
            last = last.wrapping_add((value >> 1) as i64 ^ -((value & 1) as i64));
            out.push(last);
            (value, shift) = (0, 0);
        }
    }
    if shift != 0 {
        bail!("a stored index is damaged");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blobs_are_checked() {
        let blob = make_blob(b"hello");
        assert_eq!(open_blob(&blob).unwrap().unwrap(), b"hello");
        let digest = Sha256::digest(b"hello").into();
        check_chunk(&blob, &digest, 5).unwrap();
        assert!(check_chunk(&blob, &digest, 4).is_err());
        assert!(check_chunk(&blob, &[0; 32], 5).is_err());

        let data = vec![7; 100_000];
        let mut packed = zstd::bulk::compress(&data, 1).unwrap();
        let crc = crc32fast::hash(&packed).to_le_bytes();
        packed.splice(..0, PLAIN_ZSTD.into_iter().chain(crc));
        assert_eq!(open_blob(&packed).unwrap().unwrap(), data);
        for at in [0, 9, packed.len() - 1] {
            let mut bad = packed.clone();
            bad[at] ^= 1;
            assert!(open_blob(&bad).is_err(), "{at}");
        }
        assert!(open_blob(&[]).is_err() && open_blob(&PLAIN).is_err());

        let mut sealed = SEALED.to_vec();
        sealed.extend_from_slice(&crc32fast::hash(b"secret").to_le_bytes());
        sealed.extend_from_slice(&[1; 32]);
        sealed.extend_from_slice(b"secret");
        assert_eq!(open_blob(&sealed).unwrap(), None);
    }

    #[test]
    fn numbers_survive_packing() {
        for list in [vec![], vec![5, 6, 7, 3, i64::MAX, i64::MIN, -1, 0], (0..1000).collect()] {
            assert_eq!(unpack(&pack(list.iter().copied()).unwrap()).unwrap(), list);
        }
        // A disk of 1 TiB stays small in the database.
        assert!(pack(1000..263_144).unwrap().len() < 1000);
    }

    #[test]
    fn index_files_have_the_documented_layout() {
        let index = Index::Fixed { size: FIXED_CHUNK + 1, chunks: vec![[1; 32], [2; 32]] };
        let file = index.to_file([9; 16], 77);
        assert_eq!(file.len(), 4096 + 64);
        assert_eq!(file[8..24], [9; 16]);
        assert_eq!(file[24..32], 77i64.to_le_bytes());
        assert_eq!(file[32..64], Sha256::digest(&file[4096..])[..]);
        assert_eq!(file[64..72], (FIXED_CHUNK + 1).to_le_bytes());
        let index = Index::Dynamic { chunks: vec![(10, [1; 32]), (30, [2; 32])] };
        let file = index.to_file([9; 16], 77);
        assert_eq!((file.len(), index.size()), (4096 + 80, 30));
        assert_eq!(file[32..64], Sha256::digest(&file[4096..])[..]);
        assert_eq!(file[4096 + 40..4096 + 48], 30u64.to_le_bytes());
    }
}
