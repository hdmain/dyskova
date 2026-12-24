//! Storage at an external provider, accessed through Apache OpenDAL.

use super::outage::{Outage, Paused};
use super::{Space, Store, check_key};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bytes::Bytes;
use futures::TryStreamExt;
use opendal::layers::TimeoutLayer;
use opendal::{ErrorKind, Operator};
use std::collections::HashSet;
use std::time::Duration;

const ATTEMPTS: u32 = 4;

pub struct RemoteStore {
    op: Operator,
    outage: Outage,
    /// Folders known to exist, for providers with real folders. They are created
    /// one at a time: parallel attempts fail with WebDAV and make two folders of
    /// the same name at Google Drive.
    folders: Option<tokio::sync::Mutex<HashSet<String>>>,
}

impl RemoteStore {
    /// For providers with real folders.
    pub fn with_folders(what: &'static str, op: Operator) -> Self {
        Self { folders: Some(Default::default()), ..Self::new(what, op) }
    }

    pub fn new(what: &'static str, op: Operator) -> Self {
        let timeout = TimeoutLayer::new()
            .with_timeout(Duration::from_secs(20))
            .with_io_timeout(Duration::from_secs(60));
        Self { op: op.layer(timeout), outage: Outage::new(what), folders: None }
    }

    /// Runs a request unless the provider pauses. The inner result is an answer of the
    /// provider, the outer error means that there was none.
    ///
    /// The retry layer of OpenDAL is not used, because it marks every error as one that
    /// was repeated without success, even "not found".
    async fn ask<T, F>(&self, work: impl Fn(Operator) -> F) -> Result<opendal::Result<T>>
    where
        F: Future<Output = opendal::Result<T>>,
    {
        let pass = self.outage.enter()?;
        let mut attempt = 1;
        loop {
            let problem = match work(self.op.clone()).await {
                Err(e) if e.kind() == ErrorKind::RateLimited => ("asks for fewer requests", e),
                Err(e) if e.is_temporary() => ("is not answering", e),
                answer => {
                    pass.works();
                    return Ok(answer);
                }
            };
            if pass.probe || attempt == ATTEMPTS {
                return Err(pass.failed(problem.0, problem.1.to_string()).into());
            }
            tokio::time::sleep(Duration::from_millis(300) * attempt * attempt).await;
            if let Some(paused) = pass.stopped() {
                return Err(paused.into());
            }
            attempt += 1;
        }
    }

    async fn create_folder(&self, key: &str) -> Result<()> {
        if let (Some(folders), Some((folder, _))) = (&self.folders, key.rsplit_once('/')) {
            let mut known = folders.lock().await;
            if !known.contains(folder) {
                let path = &format!("{folder}/");
                self.ask(|op| async move { op.create_dir(path).await }).await??;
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
        let write = |op: Operator| {
            let data = data.clone();
            async move { op.write(key, data).await }
        };
        let first = self.ask(write).await?;
        if let (Err(_), Some(folders)) = (&first, &self.folders) {
            // Perhaps somebody removed the folder.
            folders.lock().await.clear();
            self.create_folder(key).await?;
            self.ask(write).await??;
            return Ok(());
        }
        first?;
        Ok(())
    }

    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        check_key(key)?;
        match self.ask(|op| async move { op.read(key).await }).await? {
            Ok(data) => Ok(Some(data.to_bytes())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    async fn delete(&self, key: &str) -> Result<()> {
        check_key(key)?;
        match self.ask(|op| async move { op.delete(key).await }).await? {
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
        let start = start.as_str();
        let read = |op: Operator| async move {
            let mut out = Vec::new();
            let mut lister = op.lister_with(start).recursive(true).await?;
            while let Some(entry) = lister.try_next().await? {
                if entry.metadata().is_file() {
                    out.push(entry.path().to_owned());
                }
            }
            Ok(out)
        };
        let mut out = match self.ask(read).await? {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![]),
            other => other?,
        };
        out.sort();
        Ok(out)
    }

    async fn space(&self) -> Result<Option<Space>> {
        Ok(None)
    }

    fn outage(&self, _: &str) -> Option<Paused> {
        self.outage.now()
    }

    fn try_now(&self) {
        self.outage.try_now();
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
