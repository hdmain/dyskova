//! Joins several storages into one tree, each in a folder of its own, and
//! `alias`, which gives a folder of a storage a name.

use super::outage::Paused;
use super::{SharedStore, Space, Store, check_key, total_space};
use anyhow::{Context, Result};
use async_trait::async_trait;
use bytes::Bytes;
use futures::future::try_join_all;
use std::collections::BTreeMap;

pub struct CombineStore {
    pub folders: BTreeMap<String, SharedStore>,
}

impl CombineStore {
    fn find<'k>(&self, key: &'k str) -> Result<(&SharedStore, &'k str)> {
        let (folder, rest) = key.split_once('/').unwrap_or((key, ""));
        let store = self
            .folders
            .get(folder)
            .with_context(|| format!("the combined storage has no folder {folder:?}"))?;
        Ok((store, rest))
    }
}

#[async_trait]
impl Store for CombineStore {
    async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        let (store, key) = self.find(key)?;
        store.put(key, data).await
    }

    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        let (store, key) = self.find(key)?;
        store.get(key).await
    }

    async fn delete(&self, key: &str) -> Result<()> {
        let (store, key) = self.find(key)?;
        store.delete(key).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let list = |folder: String, store: SharedStore, rest: String| async move {
            let keys = store.list(&rest).await?;
            anyhow::Ok(keys.into_iter().map(|k| format!("{folder}/{k}")).collect::<Vec<_>>())
        };
        if !prefix.is_empty() {
            let (store, rest) = self.find(prefix)?;
            let folder = prefix.split('/').next().unwrap_or_default();
            return list(folder.to_owned(), store.clone(), rest.to_owned()).await;
        }
        let all = self.folders.iter().map(|(f, s)| list(f.clone(), s.clone(), String::new()));
        Ok(try_join_all(all).await?.concat())
    }

    async fn space(&self) -> Result<Option<Space>> {
        Ok(total_space(try_join_all(self.folders.values().map(|s| s.space())).await?))
    }

    fn outage(&self, key: &str) -> Option<Paused> {
        if key.is_empty() {
            return self.folders.values().find_map(|s| s.outage(""));
        }
        let (store, key) = self.find(key).ok()?;
        store.outage(key)
    }

    fn accepts(&self, key: &str) -> bool {
        self.find(key).is_ok_and(|(store, key)| store.accepts(key))
    }

    fn try_now(&self) {
        self.folders.values().for_each(|s| s.try_now());
    }

    fn folders(&self) -> Vec<String> {
        self.folders.keys().map(|f| format!("{f}/")).collect()
    }
}

pub struct AliasStore {
    pub inner: SharedStore,
    pub path: String,
}

impl AliasStore {
    fn full(&self, key: &str) -> Result<String> {
        check_key(key)?;
        Ok(format!("{}/{key}", self.path))
    }
}

#[async_trait]
impl Store for AliasStore {
    async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        self.inner.put(&self.full(key)?, data).await
    }

    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        self.inner.get(&self.full(key)?).await
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.inner.delete(&self.full(key)?).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let start = if prefix.is_empty() { self.path.clone() } else { self.full(prefix)? };
        let keys = self.inner.list(&start).await?;
        let own = |k: &String| Some(k.strip_prefix(&self.path)?.strip_prefix('/')?.to_owned());
        Ok(keys.iter().filter_map(own).collect())
    }

    async fn space(&self) -> Result<Option<Space>> {
        self.inner.space().await
    }

    fn outage(&self, key: &str) -> Option<Paused> {
        self.inner.outage(&format!("{}/{key}", self.path))
    }

    fn accepts(&self, key: &str) -> bool {
        self.inner.accepts(&format!("{}/{key}", self.path))
    }

    fn try_now(&self) {
        self.inner.try_now();
    }
}
