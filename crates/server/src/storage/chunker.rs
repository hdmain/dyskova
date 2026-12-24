//! Splits large objects into parts, for providers that dislike large files.
//!
//! The main object starts with one byte: 0 means that the data follows, 1 that
//! a [`Manifest`] follows and the data is in the objects `<key>~0`, `<key>~1`...
//! The main object is written last and deleted last. An object with missing or
//! foreign parts therefore counts as absent and is simply uploaded again.

use super::outage::Paused;
use super::{SharedStore, Space, Store, check_key};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bytes::{BufMut, Bytes, BytesMut};
use dyskova_common::ids::ChunkHash;
use futures::{StreamExt, TryStreamExt, stream};
use serde::{Deserialize, Serialize};

const INLINE: u8 = 0;
const SPLIT: u8 = 1;
const PARALLEL: usize = 4;

#[derive(Serialize, Deserialize)]
struct Manifest {
    size: usize,
    parts: usize,
    hash: String,
}

pub struct ChunkerStore {
    pub inner: SharedStore,
    pub part_size: usize,
}

fn part_key(key: &str, i: usize) -> String {
    format!("{key}~{i}")
}

fn manifest(raw: &[u8]) -> Result<Option<Manifest>> {
    match raw.split_first() {
        Some((&INLINE, _)) => Ok(None),
        Some((&SPLIT, rest)) => Ok(Some(serde_json::from_slice(rest)?)),
        _ => bail!("an object was not written by the chunker"),
    }
}

impl ChunkerStore {
    async fn delete_parts(&self, keys: Vec<String>) -> Result<()> {
        stream::iter(keys)
            .map(|k| async move { self.inner.delete(&k).await })
            .buffer_unordered(PARALLEL)
            .try_collect()
            .await
    }
}

#[async_trait]
impl Store for ChunkerStore {
    async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        check_key(key)?;
        if key.contains('~') {
            bail!("'~' is reserved by the chunker");
        }
        let mut main = BytesMut::new();
        if data.len() <= self.part_size {
            main.put_u8(INLINE);
            main.put(data);
        } else {
            let parts = data.len().div_ceil(self.part_size);
            stream::iter(0..parts)
                .map(|i| {
                    let start = i * self.part_size;
                    let part = data.slice(start..data.len().min(start + self.part_size));
                    async move { self.inner.put(&part_key(key, i), part).await }
                })
                .buffer_unordered(PARALLEL)
                .try_collect::<()>()
                .await?;
            let hash = ChunkHash::of(&data).to_string();
            main.put_u8(SPLIT);
            main.put(&*serde_json::to_vec(&Manifest { size: data.len(), parts, hash })?);
        }
        self.inner.put(key, main.freeze()).await
    }

    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        let Some(main) = self.inner.get(key).await? else { return Ok(None) };
        let Some(m) = manifest(&main).with_context(|| format!("object {key}"))? else {
            return Ok(Some(main.slice(1..)));
        };
        let mut parts = stream::iter(0..m.parts)
            .map(|i| async move { self.inner.get(&part_key(key, i)).await })
            .buffered(PARALLEL);
        let mut data = BytesMut::new();
        while let Some(part) = parts.try_next().await? {
            match part {
                Some(p) => data.put(p),
                None => return Ok(None),
            }
        }
        let complete = data.len() == m.size && ChunkHash::of(&data).to_string() == m.hash;
        Ok(complete.then(|| data.freeze()))
    }

    async fn delete(&self, key: &str) -> Result<()> {
        let parts = match self.inner.get(key).await? {
            Some(main) => match manifest(&main) {
                Ok(m) => (0..m.map_or(0, |m| m.parts)).map(|i| part_key(key, i)).collect(),
                Err(_) => vec![],
            },
            // Perhaps left over from an upload that was never finished.
            None => {
                let folder = key.rsplit_once('/').map_or("", |(folder, _)| folder);
                let mut found = self.inner.list(folder).await?;
                found.retain(|k| k.strip_prefix(key).is_some_and(|r| r.starts_with('~')));
                found
            }
        };
        self.delete_parts(parts).await?;
        self.inner.delete(key).await
    }

    /// Also names objects of which only parts exist, so they can be deleted.
    async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let mut out = self.inner.list(prefix).await?;
        for key in &mut out {
            if let Some(end) = key.rfind('~') {
                key.truncate(end);
            }
        }
        out.sort();
        out.dedup();
        Ok(out)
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
