//! Compresses objects with Zstandard when that makes them smaller.
//!
//! Objects start with one byte: 0 means the data follows as it is, 1 that it
//! follows compressed.

use super::outage::Paused;
use super::{SharedStore, Space, Store};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bytes::{BufMut, Bytes, BytesMut};

const RAW: u8 = 0;
const ZSTD: u8 = 1;
/// Larger than any object. Protects against objects made to exhaust memory.
const MAX_SIZE: u64 = 64 << 20;

pub struct CompressStore {
    pub inner: SharedStore,
    pub level: i32,
}

fn pack(data: &[u8], level: i32) -> Result<Bytes> {
    let packed = zstd::bulk::compress(data, level)?;
    let (kind, body) = if packed.len() < data.len() { (ZSTD, &packed[..]) } else { (RAW, data) };
    let mut out = BytesMut::with_capacity(body.len() + 1);
    out.put_u8(kind);
    out.put(body);
    Ok(out.freeze())
}

fn unpack(raw: &Bytes) -> Result<Bytes> {
    match raw.first() {
        Some(&RAW) => Ok(raw.slice(1..)),
        Some(&ZSTD) => {
            let size = zstd::zstd_safe::get_frame_content_size(&raw[1..])
                .ok()
                .flatten()
                .filter(|s| *s <= MAX_SIZE)
                .context("a compressed object is damaged")?;
            Ok(zstd::bulk::decompress(&raw[1..], size as usize)?.into())
        }
        _ => bail!("an object was not written by the compress layer"),
    }
}

#[async_trait]
impl Store for CompressStore {
    async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        let level = self.level;
        let packed = tokio::task::spawn_blocking(move || pack(&data, level)).await??;
        self.inner.put(key, packed).await
    }

    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        let Some(raw) = self.inner.get(key).await? else { return Ok(None) };
        Ok(Some(tokio::task::spawn_blocking(move || unpack(&raw)).await??))
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.inner.delete(key).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        self.inner.list(prefix).await
    }

    async fn space(&self) -> Result<Option<Space>> {
        self.inner.space().await
    }

    fn outage(&self, key: &str) -> Option<Paused> {
        self.inner.outage(key)
    }

    fn accepts(&self, key: &str) -> bool {
        self.inner.accepts(key)
    }

    fn try_now(&self) {
        self.inner.try_now();
    }
}
