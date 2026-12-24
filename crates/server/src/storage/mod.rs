//! Object storage used for chunks.

pub mod local;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bytes::Bytes;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Space {
    pub total: u64,
    pub free: u64,
}

/// A flat object store. Keys are relative paths separated by `/`.
#[async_trait]
pub trait Store: Send + Sync {
    /// Stores an object. When this returns, the data must be durable.
    async fn put(&self, key: &str, data: Bytes) -> Result<()>;
    /// Reads an object, or `None` when it does not exist.
    async fn get(&self, key: &str) -> Result<Option<Bytes>>;
    /// Deletes an object. Deleting a missing object is not an error.
    async fn delete(&self, key: &str) -> Result<()>;
    /// Lists the keys of all objects whose key starts with the folder `prefix`.
    async fn list(&self, prefix: &str) -> Result<Vec<String>>;
    /// Capacity, when the storage can report it.
    async fn space(&self) -> Result<Option<Space>>;
}

pub type SharedStore = Arc<dyn Store>;

/// Configuration of one named storage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum StorageConfig {
    /// A folder on the server.
    Local { path: PathBuf },
}

impl StorageConfig {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Local { .. } => "local",
        }
    }
}

/// Rejects keys that could leave the storage folder.
pub fn check_key(key: &str) -> Result<()> {
    if key.is_empty()
        || key.starts_with('/')
        || key.contains(['\\', '\0'])
        || key.split('/').any(|p| p.is_empty() || p == "." || p == "..")
    {
        bail!("invalid object key {key:?}");
    }
    Ok(())
}

pub fn valid_storage_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn load(c: &Connection, name: &str) -> Result<StorageConfig> {
    let raw: Vec<u8> = c
        .query_row("SELECT config FROM storages WHERE name = ?1", [name], |r| r.get(0))
        .optional()?
        .with_context(|| format!("storage {name:?} does not exist"))?;
    Ok(serde_json::from_slice(&raw)?)
}

/// Names and kinds of all storages.
pub fn names(c: &Connection) -> Result<Vec<(String, String)>> {
    let mut stmt = c.prepare("SELECT name, kind FROM storages ORDER BY name")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn save(c: &Connection, name: &str, config: &StorageConfig) -> Result<()> {
    if !valid_storage_name(name) {
        bail!("a storage name has 1 to 32 letters, digits, '-' or '_'");
    }
    c.execute(
        "INSERT INTO storages (name, kind, config, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![name, config.kind(), serde_json::to_vec(config)?, dyskova_common::now_secs()],
    )
    .context("a storage with this name already exists")?;
    Ok(())
}

pub fn build(config: &StorageConfig) -> Result<SharedStore> {
    Ok(match config {
        StorageConfig::Local { path } => Arc::new(local::LocalStore::open(path)?),
    })
}

/// Writes, reads and deletes a small object to prove that a storage works.
pub async fn probe(store: &dyn Store) -> Result<()> {
    let key = format!("probe/{}", dyskova_common::ids::Id::random());
    let data = Bytes::copy_from_slice(&dyskova_common::random_bytes::<64>());
    store.put(&key, data.clone()).await.context("writing a test object failed")?;
    let back = store.get(&key).await.context("reading a test object failed")?;
    store.delete(&key).await.context("deleting a test object failed")?;
    if back.as_ref() != Some(&data) {
        bail!("the storage returned different data than was written");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dangerous_keys_are_refused() {
        for bad in ["", "/a", "a//b", "../a", "a/..", "a\\b", "a/./b"] {
            assert!(check_key(bad).is_err(), "{bad}");
        }
        assert!(check_key("data/aa/bb").is_ok());
    }
}
