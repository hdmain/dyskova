//! Object storage used for chunks.
//!
//! Every storage has a name. A storage is either a provider, or a layer on top
//! of another storage.

pub mod crypt;
pub mod local;
pub mod remote;

use crate::config::Settings;
use crate::db;
use crate::vault::{Cipher, Vault};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bytes::Bytes;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::watch;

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
    /// Amazon S3 or a compatible service.
    S3 {
        endpoint: String,
        region: String,
        bucket: String,
        #[serde(default)]
        prefix: String,
        access_key: String,
        secret_key: String,
        /// Puts the bucket into the host name instead of the path.
        #[serde(default)]
        virtual_host: bool,
    },
    /// Encrypts everything stored in another storage.
    Crypt { storage: String },
}

impl StorageConfig {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Local { .. } => "local",
            Self::S3 { .. } => "s3",
            Self::Crypt { .. } => "crypt",
        }
    }

    /// Whether objects leave this server.
    pub fn is_external(&self) -> bool {
        matches!(self, Self::S3 { .. })
    }

    /// Names of the storages below this one.
    pub fn below(&self) -> Vec<&str> {
        match self {
            Self::Crypt { storage } => vec![storage],
            Self::Local { .. } | Self::S3 { .. } => vec![],
        }
    }

    /// Fields that are never sent back to a browser.
    fn secrets(&mut self) -> Vec<&mut String> {
        match self {
            Self::S3 { secret_key, .. } => vec![secret_key],
            Self::Local { .. } | Self::Crypt { .. } => vec![],
        }
    }

    /// Copy with empty secrets.
    pub fn redacted(&self) -> Self {
        let mut copy = self.clone();
        copy.secrets().into_iter().for_each(String::clear);
        copy
    }

    /// Takes over the secrets of `old` where this configuration has none.
    pub fn keep_secrets(&mut self, old: &Self) {
        let mut old = old.clone();
        if old.kind() == self.kind() {
            for (new, old) in self.secrets().into_iter().zip(old.secrets()) {
                if new.is_empty() {
                    new.clone_from(old);
                }
            }
        }
    }

    /// Whether both describe the same place, perhaps with other credentials.
    pub fn same_place(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Local { path: a }, Self::Local { path: b }) => a == b,
            (Self::S3 { bucket: a, prefix: pa, .. }, Self::S3 { bucket: b, prefix: pb, .. }) => {
                a == b && pa.trim_matches('/') == pb.trim_matches('/')
            }
            _ => false,
        }
    }

    fn check(&self) -> Result<()> {
        if let Self::S3 { endpoint, bucket, access_key, secret_key, .. } = self {
            remote::check_endpoint(endpoint)?;
            if bucket.is_empty() || access_key.is_empty() || secret_key.is_empty() {
                bail!("bucket, access_key and secret_key are required");
            }
        }
        Ok(())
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

/// Reads a stored configuration. Those with credentials are encrypted.
pub fn load(c: &Connection, vault: Option<&Vault>, name: &str) -> Result<StorageConfig> {
    let raw: Vec<u8> = c
        .query_row("SELECT config FROM storages WHERE name = ?1", [name], |r| r.get(0))
        .optional()?
        .with_context(|| format!("storage {name:?} does not exist"))?;
    if raw.first() == Some(&b'{') {
        return Ok(serde_json::from_slice(&raw)?);
    }
    let vault = vault.context("the server is locked; enter the encryption password first")?;
    Ok(serde_json::from_slice(&vault.open(&config_label(name), &raw)?)?)
}

fn config_label(name: &str) -> String {
    format!("storage config {name}")
}

/// Names and kinds of all storages.
pub fn names(c: &Connection) -> Result<Vec<(String, String)>> {
    let mut stmt = c.prepare("SELECT name, kind FROM storages ORDER BY name")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Adds a storage, or replaces the configuration of an existing one.
pub fn save(
    c: &Connection,
    vault: Option<&Vault>,
    name: &str,
    config: &StorageConfig,
    replace: bool,
) -> Result<()> {
    if !valid_storage_name(name) {
        bail!("a storage name has 1 to 32 letters, digits, '-' or '_'");
    }
    config.check()?;
    let mut raw = serde_json::to_vec(config)?;
    if config.is_external() || matches!(config, StorageConfig::Crypt { .. }) {
        let vault = vault.context("set up encryption first (dyskova-server keys init)")?;
        raw = vault.seal(Cipher::default(), &config_label(name), &raw)?;
    }
    if replace {
        let changed = c.execute(
            "UPDATE storages SET kind = ?2, config = ?3 WHERE name = ?1",
            params![name, config.kind(), raw],
        )?;
        if changed == 0 {
            bail!("storage {name:?} does not exist");
        }
    } else {
        c.execute(
            "INSERT INTO storages (name, kind, config, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![name, config.kind(), raw, dyskova_common::now_secs()],
        )
        .context("a storage with this name already exists")?;
    }
    // Finds loops and missing storages.
    providers(c, vault, name)?;
    for disk_storage in used_by_disks(c)? {
        check_for_disk(c, vault, &disk_storage)?;
    }
    db::bump(c, "storages_version")
}

/// Removes a storage that nothing refers to. The data in it stays.
pub fn remove(c: &Connection, vault: Option<&Vault>, name: &str) -> Result<()> {
    let used: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM disks WHERE storage = ?1)
             OR EXISTS (SELECT 1 FROM deleted_disks WHERE storage = ?1)",
        [name],
        |r| r.get(0),
    )?;
    if used {
        bail!("a disk uses this storage, or its data is still being deleted");
    }
    for (other, _) in names(c)? {
        if other != name && load(c, vault, &other)?.below().contains(&name) {
            bail!("storage {other:?} is built on top of this one");
        }
    }
    if c.execute("DELETE FROM storages WHERE name = ?1", [name])? == 0 {
        bail!("storage {name:?} does not exist");
    }
    db::bump(c, "storages_version")
}

/// Storages that disks use directly.
pub fn used_by_disks(c: &Connection) -> Result<BTreeSet<String>> {
    let mut stmt = c.prepare("SELECT DISTINCT storage FROM disks")?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn walk(
    c: &Connection,
    vault: Option<&Vault>,
    path: &mut Vec<String>,
    visit: &mut dyn FnMut(&[String], &StorageConfig) -> Result<()>,
) -> Result<()> {
    let name = path.last().cloned().unwrap_or_default();
    let config = load(c, vault, &name)?;
    visit(path, &config)?;
    for below in config.below() {
        if path.iter().any(|p| p == below) {
            bail!("storage {below:?} would contain itself");
        }
        path.push(below.to_owned());
        walk(c, vault, path, visit)?;
        path.pop();
    }
    Ok(())
}

/// Names and configurations of the providers a storage finally writes to.
pub fn providers(
    c: &Connection,
    vault: Option<&Vault>,
    name: &str,
) -> Result<Vec<(String, StorageConfig)>> {
    let mut out: Vec<(String, StorageConfig)> = Vec::new();
    walk(c, vault, &mut vec![name.to_owned()], &mut |path, config| {
        let own = &path[path.len() - 1];
        if config.below().is_empty() && !out.iter().any(|(n, _)| n == own) {
            out.push((own.clone(), config.clone()));
        }
        Ok(())
    })?;
    Ok(out)
}

/// Contents and names must be encrypted before they reach an external provider.
pub fn check_for_disk(c: &Connection, vault: Option<&Vault>, name: &str) -> Result<()> {
    walk(c, vault, &mut vec![name.to_owned()], &mut |path, config| {
        if !config.is_external() {
            return Ok(());
        }
        for above in path {
            if matches!(load(c, vault, above)?, StorageConfig::Crypt { .. }) {
                return Ok(());
            }
        }
        let own = &path[path.len() - 1];
        bail!("storage {own:?} is external; put a crypt storage on top of it and use that")
    })
}

/// What a storage needs from the server.
pub struct BuildContext<'a> {
    pub vault: Option<Arc<Vault>>,
    pub settings: watch::Receiver<Arc<Settings>>,
    /// Opens the storages below.
    pub open: &'a dyn Fn(&str) -> Result<SharedStore>,
}

pub fn build(config: &StorageConfig, cx: &BuildContext<'_>) -> Result<SharedStore> {
    config.check()?;
    Ok(match config {
        StorageConfig::Local { path } => Arc::new(local::LocalStore::open(path)?),
        StorageConfig::S3 {
            endpoint,
            region,
            bucket,
            prefix,
            access_key,
            secret_key,
            virtual_host,
        } => {
            let mut s3 = opendal::services::S3::default()
                .endpoint(endpoint)
                .region(region)
                .bucket(bucket)
                .root(prefix)
                .access_key_id(access_key)
                .secret_access_key(secret_key)
                .disable_config_load()
                .disable_ec2_metadata();
            if *virtual_host {
                s3 = s3.enable_virtual_host_style();
            }
            Arc::new(remote::RemoteStore::new(opendal::Operator::new(s3)?))
        }
        StorageConfig::Crypt { storage } => Arc::new(crypt::CryptStore {
            inner: (cx.open)(storage)?,
            vault: cx.vault.clone().context("the server is locked")?,
            settings: cx.settings.clone(),
        }),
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

    #[test]
    fn external_storage_needs_encryption_and_hides_credentials() {
        let vault = crate::vault::tests::vault(1);
        let v = Some(&vault);
        let s3 = StorageConfig::S3 {
            endpoint: "https://s3.example.com".into(),
            region: "eu".into(),
            bucket: "b".into(),
            prefix: "p".into(),
            access_key: "access".into(),
            secret_key: "top-secret-value".into(),
            virtual_host: false,
        };
        crate::db::Db::in_memory()
            .tx(|c| {
                assert!(save(c, None, "s3", &s3, false).is_err());
                save(c, v, "s3", &s3, false)?;
                let raw: Vec<u8> = c.query_row("SELECT config FROM storages", [], |r| r.get(0))?;
                assert!(!raw.windows(6).any(|w| w == b"secret"));
                assert_eq!(load(c, v, "s3")?, s3);
                assert!(load(c, None, "s3").is_err(), "locked");

                assert!(check_for_disk(c, v, "s3").is_err());
                let crypt = |on: &str| StorageConfig::Crypt { storage: on.into() };
                save(c, v, "safe", &crypt("s3"), false)?;
                check_for_disk(c, v, "safe")?;
                assert_eq!(providers(c, v, "safe")?, [("s3".to_owned(), s3.clone())]);
                assert!(save(c, v, "bad", &crypt("missing"), false).is_err());
                Ok(())
            })
            .unwrap();
        crate::db::Db::in_memory()
            .tx(|c| {
                let local = StorageConfig::Local { path: "/x".into() };
                save(c, v, "a", &local, false)?;
                let onto = |n: &str| StorageConfig::Crypt { storage: n.into() };
                save(c, v, "b", &onto("a"), false)?;
                assert!(save(c, v, "a", &onto("b"), true).is_err(), "loop");
                Ok(())
            })
            .unwrap();
    }
}
