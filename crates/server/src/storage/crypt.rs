//! Encrypts the contents and names of all objects before they leave the server.

use super::outage::Paused;
use super::{SharedStore, Space, Store, check_key};
use crate::config::Settings;
use crate::vault::Vault;
use anyhow::Result;
use async_trait::async_trait;
use bytes::Bytes;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::watch;

pub struct CryptStore {
    pub inner: SharedStore,
    pub vault: Arc<Vault>,
    /// New objects use the method chosen in the settings; old ones say
    /// themselves how they are encrypted.
    pub settings: watch::Receiver<Arc<Settings>>,
}

impl CryptStore {
    /// Encrypts every level of a key, bound to the levels above it.
    fn seal_key(&self, key: &str) -> Result<String> {
        check_key(key)?;
        let mut out = String::new();
        let mut start = 0;
        for part in key.split('/') {
            if start > 0 {
                out.push('/');
            }
            out.push_str(&self.vault.seal_name(&key[..start], part)?);
            start += part.len() + 1;
        }
        Ok(out)
    }

    fn open_key(&self, sealed: &str, known: &mut HashMap<String, String>) -> Result<String> {
        let (folder, name) = sealed.rsplit_once('/').unwrap_or(("", sealed));
        let mut out = match known.get(folder) {
            Some(f) => f.clone(),
            None if folder.is_empty() => String::new(),
            None => {
                let mut open = self.open_key(folder, known)?;
                open.push('/');
                known.insert(folder.to_owned(), open.clone());
                open
            }
        };
        let name = self.vault.open_name(&out, name)?;
        out.push_str(&name);
        Ok(out)
    }
}

#[async_trait]
impl Store for CryptStore {
    async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        let sealed_key = self.seal_key(key)?;
        let cipher = self.settings.borrow().encryption;
        let (vault, key) = (self.vault.clone(), key.to_owned());
        let sealed = tokio::task::spawn_blocking(move || vault.seal(cipher, &key, &data)).await??;
        self.inner.put(&sealed_key, sealed.into()).await
    }

    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        let Some(sealed) = self.inner.get(&self.seal_key(key)?).await? else { return Ok(None) };
        let (vault, key) = (self.vault.clone(), key.to_owned());
        Ok(Some(tokio::task::spawn_blocking(move || vault.open(&key, &sealed)).await??.into()))
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.inner.delete(&self.seal_key(key)?).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let start = if prefix.is_empty() { String::new() } else { self.seal_key(prefix)? };
        let mut known = HashMap::new();
        // Other objects, such as the metadata backup, are not ours to show.
        let mut out: Vec<String> = (self.inner.list(&start).await?.iter())
            .filter_map(|sealed| self.open_key(sealed, &mut known).ok())
            .collect();
        out.sort();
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::local::LocalStore;
    use crate::vault::{Cipher, tests::vault};

    #[tokio::test]
    async fn the_provider_sees_neither_names_nor_contents() {
        let dir = tempfile::tempdir().unwrap();
        let inner: SharedStore = Arc::new(LocalStore::open(&dir.path().join("s")).unwrap());
        let settings = watch::Sender::new(Arc::new(Settings::default()));
        let open = |seed| CryptStore {
            inner: inner.clone(),
            vault: Arc::new(vault(seed)),
            settings: settings.subscribe(),
        };
        let store = open(1);
        let text = b"a very recognisable text".as_slice();
        store.put("data/disk/report", Bytes::from_static(text)).await.unwrap();
        settings.send_replace(Arc::new(Settings {
            encryption: Cipher::Aes256Gcm,
            ..Default::default()
        }));
        store.put("data/disk/other", Bytes::from_static(text)).await.unwrap();

        let raw = inner.list("").await.unwrap();
        assert_eq!(raw.len(), 2);
        for key in &raw {
            assert!(!key.contains("data") && !key.contains("report"));
            let object = inner.get(key).await.unwrap().unwrap();
            assert!(!object.windows(text.len()).any(|w| w == text));
        }
        assert_eq!(store.list("").await.unwrap(), ["data/disk/other", "data/disk/report"]);
        assert_eq!(store.list("data/disk").await.unwrap().len(), 2);
        for key in ["data/disk/other", "data/disk/report"] {
            assert_eq!(store.get(key).await.unwrap().unwrap(), text);
        }

        let wrong = open(2);
        assert!(wrong.list("").await.unwrap().is_empty());
        assert!(wrong.get("data/disk/report").await.unwrap().is_none());

        // Swapping two objects at the provider is noticed.
        let object = inner.get(&raw[0]).await.unwrap().unwrap();
        inner.put(&raw[1], object).await.unwrap();
        assert_eq!(
            [store.get("data/disk/other").await, store.get("data/disk/report").await]
                .iter()
                .filter(|r| r.is_err())
                .count(),
            1
        );
        store.delete("data/disk/report").await.unwrap();
        assert_eq!(store.list("").await.unwrap(), ["data/disk/other"]);
        super::super::probe(&store).await.unwrap();
    }
}
