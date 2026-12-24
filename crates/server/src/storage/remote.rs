//! Storage at an external provider, accessed through Apache OpenDAL.

use super::{Space, Store, check_key};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bytes::Bytes;
use futures::TryStreamExt;
use opendal::layers::{RetryLayer, TimeoutLayer};
use opendal::{ErrorKind, Operator};
use std::collections::HashSet;
use std::time::Duration;

pub struct RemoteStore {
    op: Operator,
    /// Folders known to exist, for providers with real folders. They are created
    /// one at a time: parallel attempts fail with WebDAV and make two folders of
    /// the same name at Google Drive.
    folders: Option<tokio::sync::Mutex<HashSet<String>>>,
}

impl RemoteStore {
    /// For providers with real folders.
    pub fn with_folders(op: Operator) -> Self {
        Self { folders: Some(Default::default()), ..Self::new(op) }
    }

    pub fn new(op: Operator) -> Self {
        // The retry layer is outermost, so an attempt that timed out is repeated.
        let timeout = TimeoutLayer::new()
            .with_timeout(Duration::from_secs(20))
            .with_io_timeout(Duration::from_secs(60));
        let retry = RetryLayer::new()
            .with_jitter()
            .with_max_times(3)
            .with_min_delay(Duration::from_millis(300))
            .with_max_delay(Duration::from_secs(5));
        Self { op: op.layer(timeout).layer(retry), folders: None }
    }

    async fn create_folder(&self, key: &str) -> Result<()> {
        if let (Some(folders), Some((folder, _))) = (&self.folders, key.rsplit_once('/')) {
            let mut known = folders.lock().await;
            if !known.contains(folder) {
                self.op.create_dir(&format!("{folder}/")).await?;
                known.insert(folder.to_owned());
            }
        }
        Ok(())
    }
}

/// Splits an address into whether it is encrypted, the host and the port. An
/// unencrypted one is only acceptable when it never leaves this machine.
pub fn parse_endpoint<'a>(
    url: &'a str,
    secure: &str,
    plain: &str,
) -> Result<(bool, &'a str, Option<u16>)> {
    let wrong = || format!("the address must start with {secure}://");
    let (scheme, rest) = url.split_once("://").with_context(wrong)?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if host.is_empty() || host.contains('@') {
        bail!("the address must contain a host name and no user name");
    }
    let (name, port) = match host.strip_prefix('[') {
        Some(v6) => {
            let (name, rest) = v6.split_once(']').context("the address has no closing ']'")?;
            (name, rest.strip_prefix(':'))
        }
        None => host.rsplit_once(':').map_or((host, None), |(name, port)| (name, Some(port))),
    };
    let port = port.map(str::parse).transpose().context("the port in the address is invalid")?;
    let local = name.eq_ignore_ascii_case("localhost")
        || name.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if scheme == secure || (scheme == plain && local) {
        Ok((scheme == secure, name, port))
    } else if scheme == plain {
        bail!("unencrypted {plain}:// is only allowed for this machine itself; use {secure}://")
    } else {
        bail!(wrong())
    }
}

pub fn check_endpoint(url: &str) -> Result<()> {
    parse_endpoint(url, "https", "http").map(drop)
}

#[async_trait]
impl Store for RemoteStore {
    async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        check_key(key)?;
        self.create_folder(key).await?;
        let first = self.op.write(key, data.clone()).await;
        if let (Err(_), Some(folders)) = (&first, &self.folders) {
            // Perhaps somebody removed the folder.
            folders.lock().await.clear();
            self.create_folder(key).await?;
            self.op.write(key, data).await?;
            return Ok(());
        }
        first?;
        Ok(())
    }

    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        check_key(key)?;
        match self.op.read(key).await {
            Ok(data) => Ok(Some(data.to_bytes())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    async fn delete(&self, key: &str) -> Result<()> {
        check_key(key)?;
        match self.op.delete(key).await {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let start = if prefix.is_empty() {
            String::new()
        } else {
            check_key(prefix)?;
            format!("{prefix}/")
        };
        let mut lister = match self.op.lister_with(&start).recursive(true).await {
            Ok(l) => l,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e.into()),
        };
        let mut out = Vec::new();
        loop {
            match lister.try_next().await {
                Ok(Some(entry)) if entry.metadata().is_file() => out.push(entry.path().to_owned()),
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) if e.kind() == ErrorKind::NotFound => break,
                Err(e) => return Err(e.into()),
            }
        }
        out.sort();
        Ok(out)
    }

    async fn space(&self) -> Result<Option<Space>> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unencrypted_addresses_are_refused() {
        for ok in ["https://s3.example.com", "http://127.0.0.1:9000", "http://[::1]:9000/x"] {
            assert!(check_endpoint(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://s3.example.com",
            "http://localhost.example.com",
            "http://127.0.0.1.example.com",
            "http://localhost@example.com/",
            "ftp://localhost",
            "s3.example.com",
            "https://",
        ] {
            assert!(check_endpoint(bad).is_err(), "{bad}");
        }
    }
}
