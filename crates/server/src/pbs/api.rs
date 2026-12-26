//! Requests of Proxmox outside of running backups, and the upgrade to those.

use super::db::{self, Group, Snapshot};
use super::format::{self, Digest, MAX_BLOB};
use super::prune::{self, Keep};
use super::session::{Backup, Reader, read_file};
use crate::app::App;
use anyhow::{Context, Result, bail, ensure};
use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, Request, Response, StatusCode, header};
use dyskova_common::ids::Id;
use percent_encoding::percent_decode_str;
use serde_json::{Map, Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Version of Proxmox Backup Server whose interface this is.
const VERSION: (&str, &str) = ("3.4", "1");
const MAX_BODY: usize = 4 << 20;
const BACKUP_PROTOCOL: &str = "proxmox-backup-protocol-v1";
const READER_PROTOCOL: &str = "proxmox-backup-reader-protocol-v1";
const MAX_NAMESPACE: usize = 256;
const MAX_DEPTH: usize = 7;

// ----- requests and answers ---------------------------------------------------

pub type Reply = Response<Body>;

pub fn reply_data(data: Value) -> Reply {
    let mut reply = Response::new(Body::from(json!({ "data": data }).to_string()));
    let kind = header::HeaderValue::from_static("application/json;charset=UTF-8");
    reply.headers_mut().insert(header::CONTENT_TYPE, kind);
    reply
}

pub fn reply_raw(raw: impl Into<Body>) -> Reply {
    let mut reply = Response::new(raw.into());
    let kind = header::HeaderValue::from_static("application/octet-stream");
    reply.headers_mut().insert(header::CONTENT_TYPE, kind);
    reply
}

pub fn reply_text(status: StatusCode, text: &str) -> Reply {
    let mut reply = Response::new(Body::from(text.to_owned()));
    *reply.status_mut() = status;
    let kind = header::HeaderValue::from_static("text/plain;charset=UTF-8");
    reply.headers_mut().insert(header::CONTENT_TYPE, kind);
    // Proxmox VE shows only the status line.
    let line: String = text.chars().filter(|c| c.is_ascii() && !c.is_ascii_control()).collect();
    if let Ok(reason) = hyper::ext::ReasonPhrase::try_from(line.into_bytes()) {
        reply.extensions_mut().insert(reason);
    }
    reply
}

pub fn fail(e: anyhow::Error) -> Reply {
    reply_text(StatusCode::BAD_REQUEST, &format!("{e:#}"))
}

pub fn parse_digest(text: &str) -> Result<Digest> {
    let mut digest = [0; 32];
    hex::decode_to_slice(text, &mut digest).context("a digest is not valid")?;
    Ok(digest)
}

/// Parameters of a request. Clients put them into the address or into the body.
pub struct Params(Map<String, Value>);

impl Params {
    pub fn of_query(query: Option<&str>) -> Self {
        let mut out = Self(Map::new());
        out.add_form(query.unwrap_or_default().as_bytes());
        out
    }

    fn add_form(&mut self, text: &[u8]) {
        for (name, value) in form_urlencoded::parse(text) {
            self.0.insert(name.into_owned(), Value::String(value.into_owned()));
        }
    }

    pub async fn read(r: Request<Body>) -> Result<Self> {
        let mut out = Self::of_query(r.uri().query());
        let kind = r.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok());
        let is_json = kind.is_some_and(|k| k.starts_with("application/json"));
        let body = axum::body::to_bytes(r.into_body(), MAX_BODY).await;
        let body = body.context("the request was interrupted or is too large")?;
        if is_json && !body.is_empty() {
            match serde_json::from_slice(&body).context("the request is not valid JSON")? {
                Value::Object(map) => out.0.extend(map),
                Value::Null => {}
                _ => bail!("the request is not an object"),
            }
        } else {
            out.add_form(&body);
        }
        Ok(out)
    }

    pub fn text(&self, name: &str) -> Option<&str> {
        self.0.get(name)?.as_str()
    }

    pub fn need(&self, name: &str) -> Result<&str> {
        self.text(name).with_context(|| format!("the parameter {name} is missing"))
    }

    /// A name of a file, safe to use anywhere.
    pub fn name(&self, name: &str) -> Result<String> {
        let value = self.need(name)?;
        ensure!(is_archive_name(value), "{value:?} is not a valid name");
        Ok(value.to_owned())
    }

    fn maybe_number(&self, name: &str) -> Result<Option<i64>> {
        let number = match self.0.get(name) {
            None | Some(Value::Null) => return Ok(None),
            Some(Value::String(s)) => s.parse().ok(),
            Some(v) => v.as_i64(),
        };
        let number = number.with_context(|| format!("the parameter {name} is not a number"))?;
        Ok(Some(number))
    }

    pub fn number(&self, name: &str) -> Result<u64> {
        let value = self.maybe_number(name)?;
        let value = value.with_context(|| format!("the parameter {name} is missing"))?;
        u64::try_from(value).with_context(|| format!("the parameter {name} is negative"))
    }

    fn flag(&self, name: &str) -> bool {
        match self.0.get(name) {
            Some(Value::Bool(b)) => *b,
            Some(Value::Number(n)) => n.as_i64() == Some(1),
            Some(Value::String(s)) => matches!(s.as_str(), "1" | "true" | "yes" | "on"),
            _ => false,
        }
    }

    pub fn list(&self, name: &str) -> Result<&[Value]> {
        let list = self.0.get(name).and_then(Value::as_array);
        Ok(list.with_context(|| format!("the parameter {name} is missing"))?)
    }

    pub fn digest(&self, name: &str) -> Result<Digest> {
        parse_digest(self.need(name)?)
    }
}

fn is_archive_name(name: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    name.starts_with(word)
        && name.len() <= 255
        && name.chars().all(|c| word(c) || c == '.' || c == '-')
}

fn check_namespace(ns: &str) -> Result<()> {
    let good = ns.is_empty() || ns.split('/').all(db::is_safe_name);
    ensure!(good && ns.len() <= MAX_NAMESPACE, "{ns:?} is not a valid namespace");
    ensure!(ns.split('/').count() <= MAX_DEPTH, "the namespace is too deep");
    Ok(())
}

// ----- service ----------------------------------------------------------------

struct Service {
    app: Arc<App>,
    stop: CancellationToken,
}

pub fn router(app: Arc<App>, stop: CancellationToken) -> Router {
    Router::new().fallback(entry).with_state(Arc::new(Service { app, stop }))
}

/// Somebody with a valid token.
struct Login {
    user: Id,
    name: String,
}

/// Reads `PBSAPIToken=user@pbs!token:secret`, with a space instead of `=` from some clients.
fn credentials(headers: &HeaderMap) -> Option<(String, String)> {
    let text = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let text = text.strip_prefix("PBSAPIToken")?.trim_start_matches(['=', ' ']);
    let text = percent_decode_str(text).decode_utf8().ok()?;
    let (name, secret) = text.split_once(':')?;
    Some((name.to_owned(), secret.to_owned()))
}

async fn entry(
    State(service): State<Arc<Service>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request<Body>,
) -> Reply {
    let what = format!("{} {}", request.method(), request.uri().path());
    let reply = service.answer(peer, request).await.unwrap_or_else(|e| {
        tracing::warn!("Proxmox request {what}: {e:#}");
        fail(e)
    });
    tracing::debug!(%peer, status = reply.status().as_u16(), "Proxmox request {what}");
    reply
}

impl Service {
    async fn login(&self, peer: SocketAddr, headers: &HeaderMap) -> Result<Login, Reply> {
        let refuse = |text: &str| reply_text(StatusCode::UNAUTHORIZED, text);
        let Some((name, secret)) = credentials(headers) else {
            return Err(refuse("sign in with an API token from the Dyskova panel"));
        };
        let (ip, limiter) = (peer.ip().to_canonical(), &self.app.pbs.limiter);
        if name.len() > 200 || secret.len() > 200 {
            return Err(refuse("the API token is not valid"));
        }
        if let Some(wait) = limiter.blocked(ip, &name) {
            let text = format!("too many failed attempts, try again in {wait} seconds");
            return Err(reply_text(StatusCode::TOO_MANY_REQUESTS, &text));
        }
        let (login, from) = (name.clone(), ip.to_string());
        let found = self.app.db.run(move |c| db::check_token(c, &login, &secret, &from)).await;
        match found {
            Ok(Some(user)) => Ok(Login { user, name }),
            Ok(None) => {
                limiter.failed(ip, &name);
                tracing::warn!("a Proxmox login as {name:?} from {ip} failed");
                Err(refuse("the API token is not valid"))
            }
            Err(e) => Err(fail(e)),
        }
    }

    async fn answer(&self, peer: SocketAddr, r: Request<Body>) -> Result<Reply> {
        let method = r.method().as_str().to_owned();
        let path = percent_decode_str(r.uri().path()).decode_utf8()?.into_owned();
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        let ["api2", "json", path @ ..] = parts.as_slice() else {
            return Ok(reply_text(StatusCode::NOT_FOUND, "this is the Proxmox service of Dyskova"));
        };
        if (&*method, path) == ("POST", &["access", "ticket"]) {
            let text = "passwords do not work here; use an API token from the Dyskova panel";
            return Ok(reply_text(StatusCode::UNAUTHORIZED, text));
        }
        if (&*method, path) == ("GET", &["ping"]) {
            return Ok(reply_data(json!({ "pong": true })));
        }
        let login = match self.login(peer, r.headers()).await {
            Ok(login) => login,
            Err(reply) => return Ok(reply),
        };
        match (&*method, path) {
            ("GET", ["version"]) => Ok(reply_data(json!({
                "version": VERSION.0, "release": VERSION.1, "repoid": "dyskova",
            }))),
            ("GET", ["admin", "datastore"]) => {
                let list = self.app.db.read(|c| db::datastores(c, login.user))?;
                let list = list.iter().map(|(_, name)| json!({ "store": name }));
                Ok(reply_data(list.collect()))
            }
            ("GET", ["status", "datastore-usage"]) => {
                let list = self.app.db.read(|c| {
                    let all = db::datastores(c, login.user)?.into_iter();
                    all.map(|(disk, name)| {
                        let mut row = usage(c, disk)?;
                        row["store"] = name.into();
                        Ok(row)
                    })
                    .collect::<Result<Vec<_>>>()
                })?;
                Ok(reply_data(json!(list)))
            }
            ("GET", ["backup"]) => self.start_backup(&login, r).await,
            ("GET", ["reader"]) => self.start_reader(&login, r).await,
            (_, ["admin", "datastore", store, action]) => {
                let disk = self.disk(&login, store)?;
                self.datastore(disk, &method, action, r).await
            }
            _ => Ok(reply_text(StatusCode::NOT_FOUND, "Dyskova does not offer this function")),
        }
    }

    fn disk(&self, login: &Login, store: &str) -> Result<Id> {
        let list = self.app.db.read(|c| db::datastores(c, login.user))?;
        let found = list.into_iter().find(|(_, name)| name == store);
        Ok(found.with_context(|| format!("there is no datastore {store:?} for this token"))?.0)
    }

    async fn datastore(
        &self,
        disk: Id,
        method: &str,
        action: &str,
        r: Request<Body>,
    ) -> Result<Reply> {
        let app = &self.app;
        if (method, action) == ("POST", "upload-backup-log") {
            let p = Params::of_query(r.uri().query());
            let snapshot = self.snapshot(disk, &p)?;
            let raw = axum::body::to_bytes(r.into_body(), MAX_BLOB).await;
            let raw = raw.context("the upload was interrupted or is too large")?;
            format::open_blob(&raw)?;
            app.db.tx(|c| {
                let name = "client.log.blob";
                ensure!(db::file(c, snapshot.id, name)?.is_none(), "the backup has a log already");
                db::save_file(c, snapshot.id, &db::FileRow::blob(name, raw.to_vec()))
            })?;
            return Ok(reply_data(Value::Null));
        }
        let p = Params::read(r).await?;
        let done = || Ok(reply_data(Value::Null));
        match (method, action) {
            ("GET", "status") => Ok(reply_data(app.db.read(|c| usage(c, disk))?)),
            ("GET", "snapshots") => self.list_snapshots(disk, p).await,
            ("GET", "groups") => self.list_groups(disk, p).await,
            ("GET", "files") => {
                let snapshot = self.snapshot(disk, &p)?;
                let files = app.db.read(|c| describe(c, &snapshot))?["files"].take();
                Ok(reply_data(files))
            }
            ("GET", "notes") => {
                let snapshot = self.snapshot(disk, &p)?;
                let manifest = app.db.read(|c| db::manifest(c, snapshot.id))?;
                Ok(reply_data(json!(manifest["unprotected"]["notes"].as_str().unwrap_or_default())))
            }
            ("PUT", "notes") => {
                let (snapshot, notes) = (self.snapshot(disk, &p)?, p.need("notes")?);
                app.db.tx(|c| db::change_manifest(c, snapshot.id, "notes", notes.into()))?;
                done()
            }
            ("GET", "protected") => Ok(reply_data(json!(self.snapshot(disk, &p)?.protected))),
            ("PUT", "protected") => {
                let snapshot = self.snapshot(disk, &p)?;
                app.db.tx(|c| db::protect(c, snapshot.id, p.flag("protected")))?;
                done()
            }
            ("DELETE", "snapshots") => {
                let snapshot = self.snapshot(disk, &p)?;
                super::delete_snapshot(app, snapshot).await?;
                done()
            }
            ("DELETE", "groups") => {
                let group = group(disk, &p)?;
                let list = app.db.read(|c| db::group_snapshots(c, &group))?;
                ensure!(!list.is_empty(), "there are no backups of {}/{}", group.kind, group.name);
                let left = super::delete_snapshots(app, list).await?;
                ensure!(left == 0, "{left} backups are protected or in use and remain");
                done()
            }
            ("POST", "prune") => self.prune(disk, &p).await,
            ("GET", "download") => {
                let (snapshot, name) = (self.snapshot(disk, &p)?, p.name("file-name")?);
                Ok(read_file(app, &snapshot, &name).await?.0)
            }
            ("GET", "namespace") => {
                let parent = p.text("parent").unwrap_or_default();
                let depth = p.maybe_number("max-depth")?.map_or(MAX_DEPTH, |d| d as usize);
                let steps = |ns: &str| if ns.is_empty() { 0 } else { ns.split('/').count() };
                let mut all = vec![String::new()];
                all.extend(app.db.read(|c| db::namespaces(c, disk))?);
                all.retain(|ns| db::is_below(ns, parent) && steps(ns) <= steps(parent) + depth);
                Ok(reply_data(all.iter().map(|ns| json!({ "ns": ns })).collect()))
            }
            ("POST", "namespace") => {
                let (parent, name) = (p.text("parent").unwrap_or_default(), p.need("name")?);
                let ns = if parent.is_empty() { name.into() } else { format!("{parent}/{name}") };
                check_namespace(&ns)?;
                app.db.tx(|c| db::add_namespace(c, disk, &ns))?;
                Ok(reply_data(ns.into()))
            }
            ("DELETE", "namespace") => self.delete_namespace(disk, &p).await,
            _ => Ok(reply_text(StatusCode::NOT_FOUND, "Dyskova does not offer this function")),
        }
    }

    fn snapshot(&self, disk: Id, p: &Params) -> Result<Snapshot> {
        self.app.db.read(|c| find_snapshot(c, &group(disk, p)?, time(p)?))
    }

    async fn list_snapshots(&self, disk: Id, p: Params) -> Result<Reply> {
        let ns = namespace(&p)?;
        let list = self.app.db.run(move |c| {
            let mut out = Vec::new();
            for s in db::snapshots(c, disk, Some(&ns))? {
                let wanted = |name, value: &str| p.text(name).is_none_or(|w| w == value);
                if wanted("backup-type", &s.group.kind) && wanted("backup-id", &s.group.name) {
                    out.push(describe(c, &s)?);
                }
            }
            Ok(out)
        });
        Ok(reply_data(json!(list.await?)))
    }

    async fn list_groups(&self, disk: Id, p: Params) -> Result<Reply> {
        let ns = namespace(&p)?;
        let list = self.app.db.run(move |c| {
            let mut out: Vec<(Group, Value)> = Vec::new();
            for s in db::snapshots(c, disk, Some(&ns))? {
                // The newest backup comes first and describes its group.
                if let Some((_, row)) = out.iter_mut().find(|(g, _)| *g == s.group) {
                    row["backup-count"] = json!(row["backup-count"].as_u64().unwrap_or(0) + 1);
                    continue;
                }
                let files = db::file_list(c, s.id)?.into_iter().map(|f| f.0);
                let row = json!({
                    "backup-type": s.group.kind, "backup-id": s.group.name, "owner": s.owner,
                    "last-backup": s.time, "backup-count": 1, "files": files.collect::<Vec<_>>(),
                });
                out.push((s.group, row));
            }
            Ok(out.into_iter().map(|(_, row)| row).collect::<Vec<_>>())
        });
        Ok(reply_data(json!(list.await?)))
    }

    async fn prune(&self, disk: Id, p: &Params) -> Result<Reply> {
        let group = group(disk, p)?;
        let count =
            |name| Ok::<_, anyhow::Error>(p.maybe_number(name)?.unwrap_or(0).max(0) as usize);
        let keep = Keep {
            last: count("keep-last")?,
            hourly: count("keep-hourly")?,
            daily: count("keep-daily")?,
            weekly: count("keep-weekly")?,
            monthly: count("keep-monthly")?,
            yearly: count("keep-yearly")?,
        };
        let list = self.app.db.read(|c| db::group_snapshots(c, &group))?;
        let times: Vec<_> = list.iter().map(|s| (s.time, s.protected)).collect();
        let fate = prune::choose(&times, keep);
        let mut rows = Vec::new();
        let mut unwanted = Vec::new();
        for (s, keep) in list.into_iter().zip(fate).rev() {
            rows.push(json!({
                "backup-type": s.group.kind, "backup-id": s.group.name, "backup-time": s.time,
                "keep": keep, "protected": s.protected,
            }));
            if !keep {
                unwanted.push(s);
            }
        }
        if !p.flag("dry-run") && !unwanted.is_empty() {
            let count = unwanted.len();
            let left = super::delete_snapshots(&self.app, unwanted).await?;
            tracing::info!("removed {} old backups of {}/{}", count - left, group.kind, group.name);
        }
        Ok(reply_data(json!(rows)))
    }

    async fn delete_namespace(&self, disk: Id, p: &Params) -> Result<Reply> {
        let ns = namespace(p)?;
        ensure!(!ns.is_empty(), "the main namespace cannot be deleted");
        let inside = |c: &rusqlite::Connection| {
            let mut all = db::snapshots(c, disk, None)?;
            all.retain(|s| db::is_below(&s.group.ns, &ns));
            Ok(all)
        };
        let list = self.app.db.read(inside)?;
        if !list.is_empty() {
            ensure!(p.flag("delete-groups"), "the namespace still has backups");
            let left = super::delete_snapshots(&self.app, list).await?;
            ensure!(left == 0, "{left} backups are protected or in use and remain");
        }
        self.app.db.tx(|c| {
            ensure!(inside(c)?.is_empty(), "the namespace still has backups");
            ensure!(db::has_namespace(c, disk, &ns)?, "the namespace does not exist");
            for name in db::namespaces(c, disk)?.iter().filter(|n| db::is_below(n, &ns)) {
                c.execute(
                    "DELETE FROM pbs_namespaces WHERE disk = ?1 AND name = ?2",
                    rusqlite::params![disk.0, name],
                )?;
            }
            Ok(())
        })?;
        Ok(reply_data(Value::Null))
    }

    async fn start_backup(&self, login: &Login, mut r: Request<Body>) -> Result<Reply> {
        let p = Params::of_query(r.uri().query());
        let upgrade = upgrade(&mut r, BACKUP_PROTOCOL)?;
        let disk = self.disk(login, p.need("store")?)?;
        let (group, time) = (group(disk, &p)?, time(&p)?);
        ensure!(!p.flag("benchmark"), "Dyskova does not support the benchmark");
        // Better now than after the first gigabytes.
        self.app.store_for_disk(disk)?;
        let backup = Backup::new(&self.app, group, time, login.name.clone()).await?;
        tokio::spawn(backup.run(upgrade, self.stop.clone()));
        Ok(switch(BACKUP_PROTOCOL))
    }

    async fn start_reader(&self, login: &Login, mut r: Request<Body>) -> Result<Reply> {
        let p = Params::of_query(r.uri().query());
        let upgrade = upgrade(&mut r, READER_PROTOCOL)?;
        let disk = self.disk(login, p.need("store")?)?;
        let (group, time) = (group(disk, &p)?, time(&p)?);
        let (snapshot, lock) = self.app.db.read(|c| {
            let snapshot = find_snapshot(c, &group, time)?;
            let lock = super::lock_snapshot(&self.app, snapshot.id);
            Ok((snapshot, lock))
        })?;
        tokio::spawn(Reader::new(&self.app, snapshot, lock).run(upgrade, self.stop.clone()));
        Ok(switch(READER_PROTOCOL))
    }
}

fn upgrade(r: &mut Request<Body>, protocol: &str) -> Result<hyper::upgrade::OnUpgrade> {
    let wanted = r.headers().get(header::UPGRADE).and_then(|v| v.to_str().ok());
    ensure!(wanted == Some(protocol), "the client must switch to {protocol}");
    Ok(hyper::upgrade::on(r))
}

fn switch(protocol: &'static str) -> Reply {
    let mut reply = Response::new(Body::empty());
    *reply.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let headers = reply.headers_mut();
    headers.insert(header::CONNECTION, header::HeaderValue::from_static("upgrade"));
    headers.insert(header::UPGRADE, header::HeaderValue::from_static(protocol));
    reply
}

fn namespace(p: &Params) -> Result<String> {
    let ns = p.text("ns").unwrap_or_default();
    check_namespace(ns)?;
    Ok(ns.to_owned())
}

fn group(disk: Id, p: &Params) -> Result<Group> {
    let kind = p.need("backup-type")?.to_owned();
    ensure!(["vm", "ct", "host"].contains(&&*kind), "{kind:?} is not a kind of backup");
    Ok(Group { disk, ns: namespace(p)?, kind, name: p.name("backup-id")? })
}

fn time(p: &Params) -> Result<i64> {
    let time = p.number("backup-time")? as i64;
    // Until the year 9999, which every client can show.
    ensure!((1..253_402_300_800).contains(&time), "the time of the backup is out of range");
    Ok(time)
}

fn find_snapshot(c: &rusqlite::Connection, group: &Group, time: i64) -> Result<Snapshot> {
    let mut list = db::group_snapshots(c, group)?;
    list.retain(|s| s.time == time);
    list.pop().with_context(|| format!("there is no such backup of {}/{}", group.kind, group.name))
}

fn usage(c: &rusqlite::Connection, disk: Id) -> Result<Value> {
    let total: i64 =
        c.query_row("SELECT virtual_size FROM disks WHERE id = ?1", [disk.0], |r| r.get(0))?;
    let (total, used) = (total as u64, crate::meta::used_bytes(c, disk)?);
    Ok(json!({ "total": total, "used": used, "avail": total.saturating_sub(used) }))
}

/// A snapshot as Proxmox shows it in lists.
pub fn describe(c: &rusqlite::Connection, s: &Snapshot) -> Result<Value> {
    let manifest = db::manifest(c, s.id)?;
    let mut size = 0;
    let (mut files, mut named) = (Vec::new(), Vec::new());
    for file in manifest["files"].as_array().into_iter().flatten() {
        let name = file["filename"].as_str().unwrap_or_default().to_owned();
        size += file["size"].as_u64().unwrap_or(0);
        let mode = file["crypt-mode"].as_str().unwrap_or("none");
        files.push(json!({ "filename": name, "crypt-mode": mode, "size": file["size"] }));
        named.push(name);
    }
    for (name, bytes) in db::file_list(c, s.id)? {
        if !named.contains(&name) {
            size += bytes;
            files.push(json!({ "filename": name, "size": bytes }));
        }
    }
    let mut row = json!({
        "backup-type": s.group.kind, "backup-id": s.group.name, "backup-time": s.time,
        "files": files, "size": size, "owner": s.owner, "protected": s.protected,
    });
    let extra = &manifest["unprotected"];
    if let Some(line) = extra["notes"].as_str().and_then(|n| n.lines().next()) {
        row["comment"] = line.into();
    }
    if let Some(key) = extra["key-fingerprint"].as_str() {
        row["fingerprint"] = key.into();
    }
    if let Some((at, good)) = s.verified {
        // Proxmox expects the number of the task that checked the backup.
        let upid = format!("UPID:dyskova:00000001:00000001:00000001:{at:08X}:verify::dyskova@pbs:");
        row["verification"] = json!({ "state": if good { "ok" } else { "failed" }, "upid": upid });
    }
    Ok(row)
}
