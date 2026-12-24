//! Object storage used for chunks.
//!
//! Every storage has a name. A storage is either a provider, or a layer on top
//! of another storage.

pub mod chunker;
pub mod combine;
pub mod compress;
pub mod crypt;
pub mod ftp;
#[cfg(test)]
mod layer_tests;
pub mod local;
pub mod outage;
pub mod remote;
pub mod spool;
pub mod union;

use crate::config::Settings;
use crate::db;
use crate::vault::{Cipher, Vault};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bytes::Bytes;
use outage::Paused;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::watch;
use union::Policy;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Space {
    pub total: u64,
    pub free: u64,
    /// File system, to count two folders on the same one only once.
    #[serde(skip)]
    pub device: Option<u64>,
}

/// Space of several storages together, or `None` when one of them has no limit.
fn total_space(spaces: Vec<Option<Space>>) -> Option<Space> {
    let mut seen = BTreeSet::new();
    let mut sum = Space::default();
    for space in spaces {
        let space = space?;
        if space.device.is_none_or(|d| seen.insert(d)) {
            sum.total += space.total;
            sum.free += space.free;
        }
    }
    Some(sum)
}

/// A flat object store. Keys are relative paths separated by `/`.
///
/// Keys of chunks contain the hash of their data, so a key always stands for the
/// same data. Layers rely on that: a copy can never be out of date.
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
    /// Why the storage does not work for this key at the moment, if that is known.
    /// Every key has the same answer except in combined storages.
    fn outage(&self, _key: &str) -> Option<Paused> {
        None
    }
    /// Whether it makes sense to send an object with this key now.
    fn accepts(&self, key: &str) -> bool {
        self.outage(key).is_none_or(|p| !p.blocked)
    }
    /// Stores an object at the provider itself, not in the upload cache.
    async fn put_through(&self, key: &str, data: Bytes) -> Result<()> {
        self.put(key, data).await
    }
    /// Sends what waits in the upload cache, until something fails.
    async fn send_waiting(&self) -> Result<()> {
        Ok(())
    }
    /// Lets the next request through during a pause.
    fn try_now(&self) {}
    /// Prefixes under which objects can be stored.
    fn folders(&self) -> Vec<String> {
        vec![String::new()]
    }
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
    /// A WebDAV server.
    Webdav {
        endpoint: String,
        #[serde(default)]
        folder: String,
        username: String,
        password: String,
    },
    /// An FTP server with TLS.
    Ftp {
        endpoint: String,
        #[serde(default)]
        folder: String,
        username: String,
        password: String,
        /// Connections at the same time. Every transfer opens a second one for its data.
        #[serde(default = "default_connections")]
        connections: usize,
    },
    /// Google Drive, with an OAuth client of the user.
    Gdrive {
        #[serde(default)]
        folder: String,
        client_id: String,
        client_secret: String,
        refresh_token: String,
    },
    /// Splits objects into parts.
    Chunker { storage: String, part_size: u64 },
    /// Compresses objects.
    Compress {
        storage: String,
        #[serde(default = "default_level")]
        level: i32,
    },
    /// Encrypts everything stored in another storage.
    Crypt { storage: String },
    /// Several storages as one.
    Union {
        storages: Vec<String>,
        #[serde(default)]
        policy: Policy,
    },
    /// Several storages as folders of one. Used through an alias.
    Combine { folders: BTreeMap<String, String> },
    /// A folder of another storage.
    Alias { storage: String, path: String },
}

/// Many providers accept only eight or ten connections.
fn default_connections() -> usize {
    4
}

fn default_level() -> i32 {
    3
}

impl StorageConfig {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Local { .. } => "local",
            Self::S3 { .. } => "s3",
            Self::Webdav { .. } => "webdav",
            Self::Ftp { .. } => "ftp",
            Self::Gdrive { .. } => "gdrive",
            Self::Chunker { .. } => "chunker",
            Self::Compress { .. } => "compress",
            Self::Crypt { .. } => "crypt",
            Self::Union { .. } => "union",
            Self::Combine { .. } => "combine",
            Self::Alias { .. } => "alias",
        }
    }

    /// Objects that are sent from the upload cache at the same time. Reading needs
    /// connections as well.
    pub fn parallel(&self) -> usize {
        match self {
            Self::Ftp { connections, .. } => (connections / 2).max(1),
            _ => 4,
        }
    }

    /// Whether objects leave this server.
    pub fn is_external(&self) -> bool {
        matches!(
            self,
            Self::S3 { .. } | Self::Webdav { .. } | Self::Ftp { .. } | Self::Gdrive { .. }
        )
    }

    /// Position of layers whose order matters: chunker, compress, crypt.
    /// Encrypted data cannot be compressed, and part sizes would leak through.
    fn rank(&self) -> Option<u8> {
        match self {
            Self::Chunker { .. } => Some(0),
            Self::Compress { .. } => Some(1),
            Self::Crypt { .. } => Some(2),
            _ => None,
        }
    }

    /// Names of the storages below this one.
    pub fn below(&self) -> Vec<&str> {
        match self {
            Self::Chunker { storage, .. }
            | Self::Compress { storage, .. }
            | Self::Crypt { storage }
            | Self::Alias { storage, .. } => vec![storage],
            Self::Union { storages, .. } => storages.iter().map(String::as_str).collect(),
            Self::Combine { folders } => folders.values().map(String::as_str).collect(),
            Self::Local { .. }
            | Self::S3 { .. }
            | Self::Webdav { .. }
            | Self::Ftp { .. }
            | Self::Gdrive { .. } => {
                vec![]
            }
        }
    }

    /// Fields that are never sent back to a browser.
    fn secrets(&mut self) -> Vec<&mut String> {
        match self {
            Self::S3 { secret_key, .. } => vec![secret_key],
            Self::Webdav { password, .. } | Self::Ftp { password, .. } => vec![password],
            Self::Gdrive { client_secret, refresh_token, .. } => vec![client_secret, refresh_token],
            _ => vec![],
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
            (Self::Webdav { folder: a, .. }, Self::Webdav { folder: b, .. })
            | (Self::Ftp { folder: a, .. }, Self::Ftp { folder: b, .. })
            | (Self::Gdrive { folder: a, .. }, Self::Gdrive { folder: b, .. }) => {
                a.trim_matches('/') == b.trim_matches('/')
            }
            _ => false,
        }
    }

    fn check(&self) -> Result<()> {
        match self {
            Self::S3 { endpoint, bucket, access_key, secret_key, .. } => {
                remote::check_endpoint(endpoint)?;
                if bucket.is_empty() || access_key.is_empty() || secret_key.is_empty() {
                    bail!("bucket, access_key and secret_key are required");
                }
            }
            Self::Webdav { endpoint, username, password, .. } => {
                remote::check_endpoint(endpoint)?;
                if username.is_empty() || password.is_empty() {
                    bail!("username and password are required");
                }
            }
            Self::Ftp { endpoint, folder, username, password, connections } => {
                ftp::check(endpoint, folder, username, password)?;
                if !(1..=16).contains(connections) {
                    bail!("the number of connections must be between 1 and 16");
                }
            }
            Self::Gdrive { client_id, client_secret, refresh_token, .. } => {
                if client_id.is_empty() || client_secret.is_empty() || refresh_token.is_empty() {
                    bail!("client_id, client_secret and refresh_token are required");
                }
            }
            Self::Chunker { part_size, .. } => {
                if !PART_SIZES.contains(part_size) {
                    bail!("the part size must be between 64 KiB and 4 MiB");
                }
            }
            Self::Compress { level, .. } => {
                if !(1..=19).contains(level) {
                    bail!("the compression level must be between 1 and 19");
                }
            }
            Self::Union { storages, .. } => {
                let different: BTreeSet<_> = storages.iter().collect();
                if storages.len() < 2 || different.len() != storages.len() {
                    bail!("a union needs at least two different storages");
                }
            }
            Self::Combine { folders } => {
                if folders.is_empty() {
                    bail!("a combined storage needs at least one folder");
                }
                for folder in folders.keys() {
                    check_key(folder)?;
                    if folder.contains(['/', '~']) {
                        bail!("a folder of a combined storage has no '/' or '~' in its name");
                    }
                }
            }
            Self::Alias { path, .. } => {
                check_key(path)?;
                if path.contains('~') {
                    bail!("the path of an alias has no '~'");
                }
            }
            Self::Local { .. } | Self::Crypt { .. } => {}
        }
        Ok(())
    }
}

/// Chunks have 4 MiB, larger parts would never be used.
const PART_SIZES: std::ops::RangeInclusive<u64> = (64 << 10)..=(4 << 20);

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
    for (other, _) in names(c)? {
        check_layers(c, vault, &other)?;
    }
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

/// Finds missing storages, loops and layers in the wrong order.
fn check_layers(c: &Connection, vault: Option<&Vault>, name: &str) -> Result<()> {
    let mut configs: Vec<StorageConfig> = Vec::new();
    walk(c, vault, &mut vec![name.to_owned()], &mut |path, config| {
        configs.truncate(path.len() - 1);
        let above = configs.iter().rev().find_map(StorageConfig::rank);
        if let (Some(above), Some(own)) = (above, config.rank())
            && above >= own
        {
            bail!("wrong order of layers; it must be chunker, compress, crypt, storage");
        }
        if let (Some(above), StorageConfig::Combine { folders }) = (configs.last(), config) {
            let known = match above {
                StorageConfig::Alias { path, .. } => {
                    folders.contains_key(path.split('/').next().unwrap_or_default())
                }
                _ => false,
            };
            if !known {
                bail!("a combined storage is used through an alias for one of its folders");
            }
        }
        configs.push(config.clone());
        Ok(())
    })
}

/// Contents and names must be encrypted before they reach an external provider.
pub fn check_for_disk(c: &Connection, vault: Option<&Vault>, name: &str) -> Result<()> {
    if matches!(load(c, vault, name)?, StorageConfig::Combine { .. }) {
        bail!("a combined storage is used through an alias for one of its folders");
    }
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
            Arc::new(remote::RemoteStore::new("the S3 storage", opendal::Operator::new(s3)?))
        }
        StorageConfig::Webdav { endpoint, folder, username, password } => {
            let webdav = opendal::services::Webdav::default()
                .endpoint(endpoint)
                .root(folder)
                .username(username)
                .password(password)
                // Many servers refuse to list a whole tree at once.
                .disable_depth_infinity(true)
                .disable_create_dir(true);
            Arc::new(remote::RemoteStore::with_folders(
                "the WebDAV server",
                opendal::Operator::new(webdav)?,
            ))
        }
        StorageConfig::Ftp { endpoint, folder, username, password, connections } => {
            Arc::new(ftp::FtpStore::new(endpoint, folder, username, password, *connections)?)
        }
        StorageConfig::Gdrive { folder, client_id, client_secret, refresh_token } => {
            let gdrive = opendal::services::Gdrive::default()
                .root(folder)
                .client_id(client_id)
                .client_secret(client_secret)
                .refresh_token(refresh_token);
            Arc::new(remote::RemoteStore::with_folders(
                "Google Drive",
                opendal::Operator::new(gdrive)?,
            ))
        }
        StorageConfig::Chunker { storage, part_size } => Arc::new(chunker::ChunkerStore {
            inner: (cx.open)(storage)?,
            part_size: *part_size as usize,
        }),
        StorageConfig::Compress { storage, level } => {
            Arc::new(compress::CompressStore { inner: (cx.open)(storage)?, level: *level })
        }
        StorageConfig::Union { storages, policy } => {
            let members = storages.iter().map(|s| (cx.open)(s)).collect::<Result<_>>()?;
            Arc::new(union::UnionStore::new(members, *policy))
        }
        StorageConfig::Combine { folders } => {
            let open = |(folder, s): (&String, &String)| Ok((folder.clone(), (cx.open)(s)?));
            let folders = folders.iter().map(open).collect::<Result<_>>()?;
            Arc::new(combine::CombineStore { folders })
        }
        StorageConfig::Alias { storage, path } => {
            Arc::new(combine::AliasStore { inner: (cx.open)(storage)?, path: path.clone() })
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
    for folder in store.folders() {
        let key = format!("{folder}probe/{}", dyskova_common::ids::Id::random());
        let data = Bytes::copy_from_slice(&dyskova_common::random_bytes::<64>());
        store.put(&key, data.clone()).await.context("writing a test object failed")?;
        let back = store.get(&key).await.context("reading a test object failed")?;
        store.delete(&key).await.context("deleting a test object failed")?;
        if back.as_ref() != Some(&data) {
            bail!("the storage returned different data than was written");
        }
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
    fn older_ftp_settings_still_load() {
        let old = r#"{"kind":"ftp","endpoint":"ftps://x.com","folder":"a","username":"u","password":"p"}"#;
        let config: StorageConfig = serde_json::from_str(old).unwrap();
        assert!(matches!(config, StorageConfig::Ftp { connections: 4, .. }));
        config.check().unwrap();
        for bad in ["0", "17"] {
            let new = old.replace("}", &format!(",\"connections\":{bad}}}"));
            assert!(serde_json::from_str::<StorageConfig>(&new).unwrap().check().is_err());
        }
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
