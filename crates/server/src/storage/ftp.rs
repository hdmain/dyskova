//! Storage on an FTP server, over TLS.
//!
//! The FTP service of OpenDAL is not used: it takes every refused read for a
//! missing file, opens up to 64 connections and leaves interrupted uploads behind.

use super::outage::{Outage, Paused};
use super::{Space, Store, check_key, remote::parse_endpoint};
use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use bytes::Bytes;
use dyskova_common::{ids::Id, now_secs};
use futures::{StreamExt, TryStreamExt, stream};
use parking_lot::Mutex;
use rustls::NamedGroup;
use rustls::client::{
    ClientSessionStore, Resumption, Tls12ClientSessionValue, Tls13ClientSessionValue,
};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, SupportedProtocolVersion};
use rustls_platform_verifier::BuilderVerifierExt;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use suppaftp::tokio::{AsyncRustlsConnector, AsyncRustlsFtpStream as Ftp};
use suppaftp::types::{FileType, FtpError, FtpResult, Mode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio::time::{Instant, sleep, timeout};

const ATTEMPTS: u32 = 3;
/// Of connecting, before all requests pause.
const CONNECT_ATTEMPTS: u32 = 2;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const TIMEOUT: Duration = Duration::from_secs(120);
/// Unused connections are closed soon, because others may need the place.
const IDLE: Duration = Duration::from_secs(30);
/// How often to ask again when the server has too many connections.
const BUSY_ATTEMPTS: u32 = 15;
const BUSY_DELAY: Duration = Duration::from_secs(2);
/// Uploads go here first and get their name when they are complete.
const TMP: &str = "unfinished";
const IMPLICIT_TLS_PORT: u16 = 990;

type Idle = (Instant, Arc<Session>, Ftp);

pub struct FtpStore {
    host: String,
    port: u16,
    folder: String,
    username: String,
    password: String,
    /// `None` only for a server on this machine. The first one allows only TLS 1.2,
    /// because data connections can resume such a session any number of times. A TLS 1.3
    /// session is used up after one or two uploads, and then a new login is necessary.
    /// Providers count logins.
    tls: Option<[ClientConfig; 2]>,
    /// Set when the server does not want TLS 1.2.
    only_new_tls: AtomicBool,
    connections: usize,
    limit: Semaphore,
    outage: Outage,
    idle: Arc<Mutex<Vec<Idle>>>,
    /// Folders known to exist.
    folders: Mutex<HashSet<String>>,
    cleaned: AtomicBool,
}

/// Returns whether the connection is encrypted, the host and the port.
fn parse(endpoint: &str) -> Result<(bool, String, u16)> {
    let (secure, host, port) = parse_endpoint(endpoint, "ftps", "ftp")?;
    let rest = endpoint.split_once("://").map_or("", |(_, rest)| rest);
    if rest.trim_end_matches('/').contains(['/', '?', '#']) {
        bail!("the address has only a host and a port; the folder has its own field");
    }
    Ok((secure, host.to_owned(), port.unwrap_or(21)))
}

pub fn check(endpoint: &str, folder: &str, username: &str, password: &str) -> Result<()> {
    parse(endpoint)?;
    if username.is_empty() || password.is_empty() {
        bail!("username and password are required");
    }
    // A line break would start a new FTP command.
    if [endpoint, folder, username, password].iter().any(|s| s.contains(char::is_control)) {
        bail!("the FTP settings must not contain control characters");
    }
    Ok(())
}

impl FtpStore {
    pub fn new(
        endpoint: &str,
        folder: &str,
        username: &str,
        password: &str,
        connections: usize,
    ) -> Result<Self> {
        check(endpoint, folder, username, password)?;
        let (secure, host, port) = parse(endpoint)?;
        let tls = if secure {
            let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
            let config = |versions: &[&'static SupportedProtocolVersion]| -> Result<_> {
                Ok(ClientConfig::builder_with_provider(provider.clone())
                    .with_protocol_versions(versions)?
                    .with_platform_verifier()?
                    .with_no_client_auth())
            };
            Some([config(&[&rustls::version::TLS12])?, config(rustls::ALL_VERSIONS)?])
        } else {
            None
        };
        Ok(Self {
            host,
            port,
            folder: folder.to_owned(),
            username: username.to_owned(),
            password: password.to_owned(),
            tls,
            only_new_tls: AtomicBool::new(false),
            connections,
            limit: Semaphore::new(connections),
            outage: Outage::new("the FTP server"),
            idle: Arc::default(),
            folders: Mutex::default(),
            cleaned: AtomicBool::new(false),
        })
    }

    async fn connect(&self) -> FtpResult<(Arc<Session>, Ftp)> {
        let session = Arc::new(Session::default());
        let tcp = TcpStream::connect((self.host.as_str(), self.port)).await;
        let tcp = tcp.map_err(FtpError::ConnectionError)?;
        tcp.set_nodelay(true).map_err(FtpError::ConnectionError)?;
        let peer = tcp.peer_addr().map_err(FtpError::ConnectionError)?;
        let mut ftp = match &self.tls {
            None => Ftp::connect_with_stream(tcp).await?,
            Some(configs) => {
                let config = &configs[usize::from(self.only_new_tls.load(Ordering::Relaxed))];
                // Servers want data connections to resume the TLS session of their own
                // control connection, so sessions are not shared between connections.
                let mut config = config.clone();
                config.resumption = Resumption::store(session.clone());
                let tls = tokio_rustls::TlsConnector::from(Arc::new(config));
                let tls = AsyncRustlsConnector::from(tls);
                if self.port == IMPLICIT_TLS_PORT {
                    Ftp::connect_secure_implicit_with_stream(tcp, tls, &self.host).await?
                } else {
                    Ftp::connect_with_stream(tcp).await?.into_secure(tls, &self.host).await?
                }
            }
        };
        ftp.login(&self.username, &self.password).await?;
        ftp.transfer_type(FileType::Binary).await?;
        if peer.is_ipv6() {
            ftp.set_mode(Mode::ExtendedPassive);
        } else {
            // Servers behind a router often announce their private address.
            ftp.set_passive_nat_workaround(true);
        }
        if !self.folder.is_empty() {
            match ftp.cwd(&self.folder).await {
                Err(e) if refused(&e) => {
                    for folder in ancestors(self.folder.trim_end_matches('/')) {
                        let _ = accept_refusal(ftp.mkdir(folder).await)?;
                    }
                    ftp.cwd(&self.folder).await?;
                }
                other => other?,
            }
        }
        Ok((session, ftp))
    }

    /// Runs `work` with a connection, again on another one after a failure that can
    /// pass. A connection is only used again after a success, because replies could
    /// be left over otherwise. When the server does not answer, all requests pause.
    async fn run<T, F>(&self, work: impl Fn(Ftp) -> F) -> Result<T, Failure>
    where
        F: Future<Output = FtpResult<(Ftp, T)>>,
    {
        let _permit = self.limit.acquire().await.map_err(|e| Failure::Other(e.into()))?;
        let pass = self.outage.enter().map_err(|p| Failure::Other(p.into()))?;
        let (mut attempt, mut busy) = (1, 0);
        loop {
            if let Some(paused) = pass.stopped() {
                return Err(Failure::Other(paused.into()));
            }
            let old = self.idle.lock().pop();
            let fresh = old.is_none();
            let mut connected = !fresh;
            let once = async {
                let (session, ftp) = match old {
                    Some((_, session, ftp)) => (session, ftp),
                    None => timeout(CONNECT_TIMEOUT, self.connect())
                        .await
                        .map_err(|e| FtpError::ConnectionError(e.into()))??,
                };
                connected = true;
                let (ftp, result) = work(ftp).await?;
                Ok::<_, FtpError>((session, ftp, result))
            };
            let error = match timeout(TIMEOUT, once).await {
                Ok(Ok((session, ftp, result))) => {
                    if session.is_usable() {
                        self.keep(session, ftp);
                    }
                    pass.works();
                    return Ok(result);
                }
                Ok(Err(e)) => e,
                Err(e) => FtpError::ConnectionError(e.into()),
            };
            if connected && refused(&error) {
                pass.works();
                return Err(Failure::Refused(self.explain(error)));
            }
            if fresh && is_full(&error) && busy < BUSY_ATTEMPTS {
                busy += 1;
                sleep(BUSY_DELAY).await;
                continue;
            }
            if fresh
                && !connected
                && old_tls_refused(&error)
                && !self.only_new_tls.swap(true, Ordering::Relaxed)
            {
                continue;
            }
            // The server may just have closed an idle connection.
            tracing::debug!("{error}; trying again");
            if !fresh {
                continue;
            }
            // A server that cannot be reached is left alone soon. One that refuses the
            // account would only lock it after more attempts.
            let last = pass.probe
                || refused(&error)
                || attempt == if connected { ATTEMPTS } else { CONNECT_ATTEMPTS };
            if last {
                let answered = matches!(&error, FtpError::UnexpectedResponse(_));
                let problem = match answered {
                    true if connected && !is_full(&error) => {
                        pass.works();
                        return Err(Failure::Other(self.explain(error)));
                    }
                    true => "refuses the connection",
                    false => "is not answering",
                };
                // They most likely do not work either, and must not hide the problem.
                self.idle.lock().clear();
                let paused = pass.failed(problem, format!("{:#}", self.explain(error)));
                return Err(Failure::Other(paused.into()));
            }
            sleep(Duration::from_millis(300) * attempt * attempt).await;
            attempt += 1;
        }
    }

    /// Keeps a connection for a short time.
    fn keep(&self, session: Arc<Session>, ftp: Ftp) {
        self.idle.lock().push((Instant::now(), session, ftp));
        let idle = self.idle.clone();
        tokio::spawn(async move {
            sleep(IDLE).await;
            idle.lock().retain(|(since, ..)| since.elapsed() < IDLE);
        });
    }

    fn explain(&self, e: FtpError) -> anyhow::Error {
        anyhow!("FTP server {}: {}", self.host, e.to_string().trim_end())
    }

    async fn make_folder(&self, ftp: &mut Ftp, path: &str) -> FtpResult<()> {
        for folder in ancestors(path) {
            if !self.folders.lock().contains(folder) {
                // Refused when it exists. Otherwise the upload fails and tells why.
                let _ = accept_refusal(ftp.mkdir(folder).await)?;
                self.folders.lock().insert(folder.to_owned());
            }
        }
        Ok(())
    }

    async fn upload(&self, ftp: &mut Ftp, key: &str, data: &[u8]) -> FtpResult<()> {
        self.make_folder(ftp, TMP).await?;
        let tmp = format!("{TMP}/{}-{}", now_secs(), Id::random());
        let mut stream = ftp.put_with_stream(&tmp).await?;
        stream.write_all(data).await.map_err(FtpError::ConnectionError)?;
        stream.finish().await?;
        match ftp.size(&tmp).await {
            Ok(size) if size != data.len() => return Err(FtpError::BadResponse),
            Err(e) if !refused(&e) => return Err(e),
            // Not every server knows the command.
            _ => {}
        }
        if let Some((folder, _)) = key.rsplit_once('/') {
            self.make_folder(ftp, folder).await?;
        }
        let renamed = replace(ftp, &tmp, key).await;
        if renamed.as_ref().is_err_and(refused) {
            let _ = accept_refusal(ftp.rm(&tmp).await)?;
        }
        renamed
    }

    /// Deletes what interrupted uploads left behind more than a day ago.
    async fn clean(&self) -> Result<(), Failure> {
        self.run(|mut ftp| async move {
            for (_, name) in entries(&mut ftp, TMP).await? {
                let since = name.split('-').next().and_then(|t| t.parse::<i64>().ok());
                if since.is_some_and(|t| t < now_secs() - 86_400) {
                    let _ = accept_refusal(ftp.rm(format!("{TMP}/{name}")).await)?;
                }
            }
            Ok((ftp, ()))
        })
        .await
    }
}

/// The TLS session of one control connection. Many servers, such as ProFTPD, refuse
/// data connections that do not resume it. With TLS 1.3 each one uses up a ticket.
/// Downloads bring a new one, uploads do not.
#[derive(Debug, Default)]
struct Session {
    group: Mutex<Option<NamedGroup>>,
    tls12: Mutex<Option<Tls12ClientSessionValue>>,
    tls13: Mutex<Vec<Tls13ClientSessionValue>>,
    had_tickets: AtomicBool,
}

impl Session {
    /// Whether another data connection can resume the session. A server that never
    /// sent a ticket does not ask for that.
    fn is_usable(&self) -> bool {
        !self.had_tickets.load(Ordering::Relaxed) || !self.tls13.lock().is_empty()
    }
}

impl ClientSessionStore for Session {
    fn set_kx_hint(&self, _: ServerName<'static>, group: NamedGroup) {
        *self.group.lock() = Some(group);
    }

    fn kx_hint(&self, _: &ServerName<'_>) -> Option<NamedGroup> {
        *self.group.lock()
    }

    fn set_tls12_session(&self, _: ServerName<'static>, value: Tls12ClientSessionValue) {
        *self.tls12.lock() = Some(value);
    }

    fn tls12_session(&self, _: &ServerName<'_>) -> Option<Tls12ClientSessionValue> {
        self.tls12.lock().clone()
    }

    fn remove_tls12_session(&self, _: &ServerName<'static>) {
        *self.tls12.lock() = None;
    }

    fn insert_tls13_ticket(&self, _: ServerName<'static>, value: Tls13ClientSessionValue) {
        self.had_tickets.store(true, Ordering::Relaxed);
        self.tls13.lock().push(value);
    }

    fn take_tls13_ticket(&self, _: &ServerName<'static>) -> Option<Tls13ClientSessionValue> {
        self.tls13.lock().pop()
    }
}

enum Failure {
    /// The server understood the request and said no.
    Refused(anyhow::Error),
    Other(anyhow::Error),
}

impl From<Failure> for anyhow::Error {
    fn from(f: Failure) -> Self {
        match f {
            Failure::Refused(e) | Failure::Other(e) => e,
        }
    }
}

/// Whether the server answered with a permanent error (5xx).
fn refused(e: &FtpError) -> bool {
    // The library does not know every code, but the text starts with it.
    matches!(e, FtpError::UnexpectedResponse(r) if r.body.first() == Some(&b'5'))
}

/// Whether the server does not support TLS 1.2.
fn old_tls_refused(e: &FtpError) -> bool {
    e.to_string().to_lowercase().contains("protocolversion")
}

/// Whether the server has too many connections, or closes this one.
fn is_full(e: &FtpError) -> bool {
    matches!(e, FtpError::UnexpectedResponse(r) if r.body.starts_with(b"421"))
}

/// Whether a folder could not be listed, perhaps because it does not exist.
/// ProFTPD calls that a temporary problem.
fn no_listing(e: &FtpError) -> bool {
    refused(e) || matches!(e, FtpError::UnexpectedResponse(r) if r.body.starts_with(b"450"))
}

/// Turns a refusal into `false` and keeps other errors.
fn accept_refusal(result: FtpResult<()>) -> FtpResult<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(e) if refused(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

/// `a/b/c` gives `a`, `a/b` and `a/b/c`.
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    let ends = path.char_indices().filter(|&(i, c)| c == '/' && i > 0).map(|(i, _)| i);
    ends.chain([path.len()]).map(|end| &path[..end]).filter(|p| !p.is_empty())
}

/// Moves `tmp` to `key`. Some servers refuse that when `key` exists; the old
/// object is then kept aside until the new one is in place.
async fn replace(ftp: &mut Ftp, tmp: &str, key: &str) -> FtpResult<()> {
    let first = ftp.rename(tmp, key).await;
    if !first.as_ref().is_err_and(refused) {
        return first;
    }
    let old = format!("{tmp}-old");
    if !accept_refusal(ftp.rename(key, old.as_str()).await)? {
        return first;
    }
    let second = ftp.rename(tmp, key).await;
    match &second {
        Ok(()) => accept_refusal(ftp.rm(&old).await)?,
        Err(_) => accept_refusal(ftp.rename(old.as_str(), key).await)?,
    };
    second
}

/// One line of a listing: whether it is a folder, and its name. Names of objects
/// have no spaces, so the name is always the last word.
fn parse_entry(line: &str) -> FtpResult<Option<(bool, String)>> {
    let mut words = line.split_whitespace();
    let (Some(first), Some(name)) = (words.next(), words.next_back()) else { return Ok(None) };
    let folder = match first.as_bytes()[0] {
        _ if name == "." || name == ".." || first == "total" => return Ok(None),
        b'd' if first.len() >= 10 => true,
        b'-' if first.len() >= 10 => false,
        // Links, devices and pipes are not ours.
        b'l' | b'b' | b'c' | b'p' | b's' if first.len() >= 10 => return Ok(None),
        // Windows: 04-08-24  03:09PM  <DIR>  name
        b'0'..=b'9' if first.contains('-') => line.contains("<DIR>"),
        _ => return Err(FtpError::BadResponse),
    };
    Ok(Some((folder, name.to_owned())))
}

async fn entries(ftp: &mut Ftp, folder: &str) -> FtpResult<Vec<(bool, String)>> {
    let lines = ftp.list((!folder.is_empty()).then_some(folder)).await?;
    lines.iter().filter_map(|l| parse_entry(l).transpose()).collect()
}

/// The same error code means "does not exist" and "not allowed", so the folder has
/// to tell which one it was.
async fn is_missing(ftp: &mut Ftp, mut path: &str) -> FtpResult<bool> {
    loop {
        let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
        match entries(ftp, folder).await {
            Ok(list) => return Ok(!list.iter().any(|(_, n)| n == name)),
            Err(e) if no_listing(&e) && !folder.is_empty() => path = folder,
            Err(e) => return Err(e),
        }
    }
}

async fn download(ftp: &mut Ftp, key: &str) -> FtpResult<Option<Bytes>> {
    let mut stream = match ftp.retr_as_stream(key).await {
        Err(e) if refused(&e) => {
            return if is_missing(ftp, key).await? { Ok(None) } else { Err(e) };
        }
        other => other?,
    };
    let mut data = Vec::new();
    stream.read_to_end(&mut data).await.map_err(FtpError::ConnectionError)?;
    stream.finish().await?;
    Ok(Some(data.into()))
}

#[async_trait]
impl Store for FtpStore {
    async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        check_key(key)?;
        let data = &data;
        let upload = || {
            self.run(move |mut ftp| async move {
                self.upload(&mut ftp, key, data).await?;
                Ok((ftp, ()))
            })
        };
        match upload().await {
            Err(Failure::Refused(_)) => {
                // Perhaps somebody removed the folder.
                self.folders.lock().clear();
                upload().await?;
            }
            other => other?,
        }
        if !self.cleaned.swap(true, Ordering::Relaxed)
            && let Err(Failure::Refused(e) | Failure::Other(e)) = self.clean().await
        {
            tracing::warn!("cannot delete old interrupted uploads: {e:#}");
        }
        Ok(())
    }

    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        check_key(key)?;
        let data = self.run(move |mut ftp| async move {
            let data = download(&mut ftp, key).await?;
            Ok((ftp, data))
        });
        Ok(data.await?)
    }

    async fn delete(&self, key: &str) -> Result<()> {
        check_key(key)?;
        let done = self.run(move |mut ftp| async move {
            match ftp.rm(key).await {
                Err(e) if refused(&e) && is_missing(&mut ftp, key).await? => {}
                other => other?,
            }
            Ok((ftp, ()))
        });
        Ok(done.await?)
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        if !prefix.is_empty() {
            check_key(prefix)?;
        }
        let read = |folder: String| async move {
            let path = folder.as_str();
            let found = self.run(move |mut ftp| async move {
                let found = match entries(&mut ftp, path).await {
                    // Deleted in the meantime, or never created.
                    Err(e) if no_listing(&e) && !path.is_empty() => {
                        if !is_missing(&mut ftp, path).await? {
                            return Err(e);
                        }
                        Vec::new()
                    }
                    other => other?,
                };
                Ok((ftp, found))
            });
            let full = |(is_folder, name): (bool, String)| {
                (is_folder, if path.is_empty() { name } else { format!("{path}/{name}") })
            };
            anyhow::Ok(found.await?.into_iter().map(full).collect::<Vec<_>>())
        };
        let (mut folders, mut out) = (vec![prefix.to_owned()], Vec::new());
        while !folders.is_empty() {
            let level: Vec<_> = stream::iter(folders)
                .map(read)
                .buffer_unordered(self.connections)
                .try_collect()
                .await?;
            folders = Vec::new();
            for (is_folder, path) in level.into_iter().flatten() {
                match is_folder {
                    true if path == TMP => {}
                    true => folders.push(path),
                    false => out.push(path),
                }
            }
        }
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
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    #[test]
    fn listings_of_unix_and_windows_servers_are_understood() {
        let entry = |line| parse_entry(line).unwrap();
        let some = |folder, name: &str| Some((folder, name.to_owned()));
        assert_eq!(entry("-rw-r--r--    1 ftp ftp  12 Nov  5 2018 a1b2"), some(false, "a1b2"));
        assert_eq!(
            entry("drwxr-xr-x+ 2 the user group 4096 Nov  5 12:01 data"),
            some(true, "data")
        );
        assert_eq!(entry("10-19-20  03:19PM       <DIR>          data"), some(true, "data"));
        assert_eq!(entry("04-08-2014  03:09PM                  128 a.txt"), some(false, "a.txt"));
        for ignored in [
            "total 12",
            "",
            "drwxr-xr-x 2 u g 4096 Nov  5 2018 ..",
            "lrwxrwxrwx 1 u g 1 Nov 5 2018 a -> b",
        ] {
            assert_eq!(entry(ignored), None, "{ignored}");
        }
        assert!(parse_entry("something else").is_err(), "unknown formats are not skipped silently");
    }

    #[test]
    fn settings_are_checked() {
        let ok = |endpoint| check(endpoint, "backup", "me", "pw");
        assert_eq!(parse("ftps://nas.example.com").unwrap(), (true, "nas.example.com".into(), 21));
        assert_eq!(parse("ftps://[2001:db8::1]:990/").unwrap(), (true, "2001:db8::1".into(), 990));
        assert_eq!(parse("ftp://127.0.0.1:2121").unwrap(), (false, "127.0.0.1".into(), 2121));
        for bad in [
            "ftp://nas.example.com",
            "https://x.com",
            "ftps://x.com/folder",
            "ftps://x.com:x",
            "ftps://",
        ] {
            assert!(ok(bad).is_err(), "{bad}");
        }
        assert!(check("ftps://x.com", "a\r\nDELE b", "me", "pw").is_err());
        assert!(check("ftps://x.com", "a", "me", "").is_err());
        assert_eq!(ancestors("/a/b/c").collect::<Vec<_>>(), ["/a", "/a/b", "/a/b/c"]);
        assert_eq!(ancestors("a").collect::<Vec<_>>(), ["a"]);
    }

    async fn exercise(kind: &str, files: &Path, config: &str) {
        let config = serde_json::from_str(config).unwrap();
        let crate::storage::StorageConfig::Ftp {
            endpoint,
            folder,
            username,
            password,
            connections,
        } = config
        else {
            panic!("not an FTP storage")
        };
        let store = FtpStore::new(&endpoint, &folder, &username, &password, connections).unwrap();
        let store = Arc::new(store);
        let files = files.join(&folder);
        assert!(store.get("data/none").await.unwrap().is_none(), "{kind}: missing folder");
        assert!(store.list("").await.unwrap().is_empty());
        assert!(store.list("data/none").await.unwrap().is_empty());
        store.delete("data/none").await.unwrap();

        // Line ends must survive, and so must an empty object.
        let big: Bytes = dyskova_common::random_bytes::<4096>().repeat(1024).into();
        for (key, data) in
            [("data/aa/big", big.clone()), ("text", "a\nb\r\nc\r".into()), ("empty", Bytes::new())]
        {
            store.put(key, data.clone()).await.unwrap();
            assert_eq!(store.get(key).await.unwrap().unwrap(), data, "{kind}: {key}");
        }
        store.put("text", "new and longer".into()).await.unwrap();
        assert_eq!(store.get("text").await.unwrap().unwrap(), "new and longer", "{kind}: replaced");
        assert!(store.get("data/aa/none").await.unwrap().is_none());

        let many = |i: usize| {
            let store = store.clone();
            async move {
                let (key, data) = (format!("many/{}/{i}", i % 5), Bytes::from(vec![i as u8; 9999]));
                store.put(&key, data.clone()).await.unwrap();
                assert_eq!(store.get(&key).await.unwrap().unwrap(), data);
            }
        };
        futures::future::join_all((0..40).map(many)).await;
        assert_eq!(store.list("many").await.unwrap().len(), 40, "{kind}");
        assert_eq!(store.list("many/3").await.unwrap().len(), 8);
        assert_eq!(store.list("").await.unwrap().len(), 43);
        assert_eq!(std::fs::read_dir(files.join(TMP)).unwrap().count(), 0, "{kind}: left over");

        // "Not allowed" must never look like "does not exist".
        let secret = files.join("text");
        std::os::unix::fs::chown(&secret, Some(0), Some(0)).unwrap();
        std::fs::set_permissions(&secret, PermissionsExt::from_mode(0o600)).unwrap();
        let error = store.get("text").await.unwrap_err();
        assert!(format!("{error:#}").contains("55"), "{kind}: {error:#}");

        // Somebody removes the folders, and an old interrupted upload is found.
        std::fs::remove_dir_all(files.join("data")).unwrap();
        std::fs::remove_dir_all(files.join(TMP)).unwrap();
        store.put("data/aa/again", big.clone()).await.unwrap();
        for age in [90_000, 100] {
            std::fs::write(files.join(TMP).join(format!("{}-{age}", now_secs() - age)), "x")
                .unwrap();
        }
        std::os::unix::fs::chown(files.join(TMP), Some(1234), None).unwrap();
        store.clean().await.map_err(anyhow::Error::from).unwrap();
        assert_eq!(std::fs::read_dir(files.join(TMP)).unwrap().count(), 1, "{kind}: cleaned");

        store.delete("data/aa/again").await.unwrap();
        store.delete("data/aa/again").await.unwrap();
        assert!(store.get("data/aa/again").await.unwrap().is_none());
        println!("{kind}: ok");
    }

    /// A server that accepts connections but says nothing, or is not there at all.
    #[tokio::test]
    async fn a_dead_server_is_asked_rarely() {
        use std::sync::atomic::AtomicUsize;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("ftp://{}", listener.local_addr().unwrap());
        let seen = Arc::new(AtomicUsize::new(0));
        let count = seen.clone();
        let server = tokio::spawn(async move {
            // Every connection ends at once.
            while let Ok((stream, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::Relaxed);
                drop(stream);
            }
        });
        let store = FtpStore::new(&address, "", "me", "pw", 4).unwrap();
        let get = || async { store.get("a").await.unwrap_err().to_string() };
        let all = futures::future::join_all((0..50).map(|_| get())).await;
        assert!(all.iter().all(|e| e.contains("the FTP server is not answering")), "{all:?}");
        let first = seen.load(Ordering::Relaxed);
        assert!(first <= 8, "{first} connections");
        futures::future::join_all((0..50).map(|_| get())).await;
        assert_eq!(seen.load(Ordering::Relaxed), first, "no attempts during the pause");
        store.try_now();
        futures::future::join_all((0..50).map(|_| get())).await;
        assert_eq!(seen.load(Ordering::Relaxed), first + 1, "one attempt after it");
        server.abort();
    }

    /// Started by `scripts/test-ftp.sh`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs FTP servers"]
    async fn real_servers() {
        // Shows requests that needed another attempt.
        tracing_subscriber::fmt().with_env_filter("dyskova_server=debug").init();
        let servers = std::env::var("DYSKOVA_FTP_SERVERS").unwrap();
        for line in servers.lines() {
            let mut words = line.splitn(3, ' ');
            let mut next = || words.next().unwrap();
            exercise(next(), Path::new(next()), next()).await;
        }
    }
}
