//! JSON API of the web panel. Every answer comes from the database, the storage
//! providers or counters of the running server.

use super::{Admin, ApiError, ApiResult, Shared, User, setup};
use crate::auth::{self, Role};
use crate::config::Settings;
use crate::logs::{self, AUDIT};
use crate::storage::{self, StorageConfig};
use crate::vault::{Keystore, Secret, auto_unlock_path};
use crate::{backup, meta};
use anyhow::{Context, Result};
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use dyskova_common::ids::Id;
use dyskova_common::{now_secs, random_bytes};
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::SocketAddr;

/// Devices report every five seconds, so silence means they are gone.
const ONLINE_SECS: i64 = 30;
const PAGE: u32 = 200;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/state", get(state))
        .route("/login", post(login))
        .route("/logout", post(logout))
        .route("/unlock", post(unlock))
        .route("/dashboard", get(dashboard))
        .route("/disks", get(disks).post(create_disk))
        .route("/disks/{id}", put(change_disk).delete(delete_disk))
        .route("/disks/{id}/trash", get(trash).delete(empty_trash))
        .route("/disks/{id}/trash/{node}", post(restore_file).delete(purge_file))
        .route("/storages", get(storages).post(create_storage))
        .route("/storages/{name}", put(change_storage).delete(delete_storage))
        .route("/storages/{name}/test", post(test_storage))
        .route("/backups", get(backups).post(run_backup))
        .route("/devices", get(devices))
        .route("/devices/{id}", put(change_device).delete(delete_device))
        .route("/pairing", post(pairing))
        .route("/users", get(users).post(create_user))
        .route("/users/{id}", put(change_user).delete(delete_user))
        .route("/logs", get(log_entries))
        .route("/settings", get(settings).put(change_settings))
        .route("/keys", get(keys).put(change_keys))
        .route("/account/password", post(change_password))
        .route("/account/totp", post(start_totp).put(finish_totp))
        .route("/account/totp/disable", post(disable_totp))
}

pub fn done() -> Value {
    json!({ "ok": true })
}

fn ok() -> ApiResult {
    Ok(Json(done()))
}

pub fn id(text: &str) -> ApiResult<Id> {
    let mut raw = [0; 16];
    hex::decode_to_slice(text, &mut raw).map_err(|_| ApiError::bad("invalid id"))?;
    Ok(Id(raw))
}

/// Runs a query and turns every row into JSON.
fn rows(
    c: &Connection,
    sql: &str,
    args: impl rusqlite::Params,
    f: impl Fn(&rusqlite::Row<'_>) -> rusqlite::Result<Value>,
) -> Result<Vec<Value>> {
    let mut stmt = c.prepare_cached(sql)?;
    let rows = stmt.query_map(args, |r| f(r))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn hex_id(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<String> {
    Ok(Id(r.get(i)?).to_string())
}

// ----- session --------------------------------------------------------------

async fn state(State(web): State<Shared>, headers: HeaderMap) -> ApiResult {
    let user = web.user(&headers)?;
    let session = user.as_ref().map(|u| {
        json!({ "id": u.id.to_string(), "name": u.name, "role": u.role, "totp": u.has_totp,
                "csrf": u.csrf })
    });
    Ok(Json(json!({
        "setup": setup::is_needed(&web.app)?,
        "setup_keys": !web.app.has_keystore(),
        "server_name": web.app.config.server_name,
        "version": user.is_some().then_some(env!("CARGO_PKG_VERSION")),
        "locked": user.is_some() && web.app.is_locked(),
        "session": session,
    })))
}

/// Checks a password without blocking other work. Unknown users take as long as
/// known ones.
async fn password_matches(web: &Shared, hash: Option<String>, password: String) -> Result<bool> {
    let _slot = web.hashing.acquire().await?;
    Ok(tokio::task::spawn_blocking(move || match hash {
        Some(hash) => auth::verify_password(&hash, &password),
        None => {
            let _ = auth::hash_password(&password);
            false
        }
    })
    .await?)
}

async fn new_hash(web: &Shared, password: String) -> Result<String> {
    auth::check_password_rules(&password)?;
    let _slot = web.hashing.acquire().await?;
    tokio::task::spawn_blocking(move || auth::hash_password(&password)).await?
}

#[derive(Deserialize)]
struct Login {
    name: String,
    password: String,
    code: Option<String>,
}

async fn login(
    State(web): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(r): Json<Login>,
) -> ApiResult<Response> {
    let ip = peer.ip();
    if r.password.len() > 1024 || r.name.len() > 64 {
        return Err(ApiError::bad("the name or password is too long"));
    }
    if let Some(wait) = web.limiter.blocked(ip, &r.name) {
        return Err(ApiError::too_many(wait));
    }
    // Counted before the slow check, so parallel attempts gain nothing.
    web.limiter.failed(ip, &r.name);
    let refuse = |reason: &str| {
        tracing::warn!(target: AUDIT, user = r.name, %ip, "sign-in refused: {reason}");
        ApiError::new(StatusCode::UNAUTHORIZED, "the name, password or code is wrong")
    };
    let name = r.name.clone();
    let account = web
        .app
        .db
        .read(|c| auth::user_by_name(c, &name).ok().map_or(Ok(None), |id| auth::account(c, id)))?;
    let hash = account.as_ref().map(|a| a.pw_hash.clone());
    if !password_matches(&web, hash, r.password.clone()).await? {
        return Err(refuse("wrong name or password"));
    }
    let Some(account) = account.filter(|a| !a.disabled) else {
        return Err(refuse("the account is disabled"));
    };
    if let Some(secret) = &account.totp_secret {
        let Some(code) = r.code.as_deref().filter(|c| !c.trim().is_empty()) else {
            // Still counts as an attempt; otherwise codes could be guessed without limit.
            return Ok(Json(json!({ "need_code": true })).into_response());
        };
        // Checked and stored in one transaction: a code works only once.
        let step = web.app.db.tx(|c| {
            let last = auth::account(c, account.id)?.map_or(i64::MAX, |a| a.totp_step);
            let step = auth::check_totp(secret, code, last)?;
            if let Some(step) = step {
                auth::set_totp(c, account.id, Some(secret), step)?;
            }
            Ok(step)
        })?;
        if step.is_none() {
            return Err(refuse("wrong second factor"));
        }
    }
    web.limiter.succeeded(ip, &r.name);
    tracing::info!(target: AUDIT, user = account.name, %ip, "signed in");
    Ok(([(header::SET_COOKIE, web.sign_in(account.id))], Json(done())).into_response())
}

async fn logout(State(web): State<Shared>, _user: User, headers: HeaderMap) -> ApiResult {
    web.sign_out(&headers);
    ok()
}

#[derive(Deserialize)]
struct Unlock {
    secret: String,
    recovery: bool,
}

async fn unlock(
    State(web): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Admin(user): Admin,
    Json(r): Json<Unlock>,
) -> ApiResult {
    if let Some(wait) = web.limiter.blocked(peer.ip(), "unlock") {
        return Err(ApiError::too_many(wait));
    }
    let _slot = web.hashing.acquire().await.map_err(anyhow::Error::from)?;
    let app = web.app.clone();
    let result =
        tokio::task::spawn_blocking(move || app.unlock(&Secret::new(r.secret, r.recovery)))
            .await
            .map_err(anyhow::Error::from)?;
    if let Err(e) = result {
        web.limiter.failed(peer.ip(), "unlock");
        return Err(e.into());
    }
    tracing::info!(target: AUDIT, user = user.name, "unlocked the encryption key");
    ok()
}

// ----- dashboard ------------------------------------------------------------

async fn dashboard(State(web): State<Shared>, user: User) -> ApiResult {
    let is_admin = user.role == Role::Admin;
    let owner = (!is_admin).then_some(user.id.0);
    let online = now_secs() - ONLINE_SECS;
    let mut answer = web.app.db.read(|c| {
        let caches = rows(
            c,
            "SELECT v.name, d.name, u.name, s.stats, s.at FROM device_stats s
             JOIN devices v ON v.id = s.device JOIN disks d ON d.id = s.disk
             JOIN users u ON u.id = v.user_id
             WHERE v.revoked = 0 AND (?1 IS NULL OR v.user_id = ?1) ORDER BY v.name, d.name",
            [owner],
            |r| {
                let stats: String = r.get(3)?;
                let at: i64 = r.get(4)?;
                Ok(json!({
                    "device": r.get::<_, String>(0)?, "disk": r.get::<_, String>(1)?,
                    "user": r.get::<_, String>(2)?, "at": at, "online": at > online,
                    "stats": serde_json::from_str::<Value>(&stats).unwrap_or_default(),
                }))
            },
        )?;
        let (total, active): (i64, i64) = c.query_row(
            "SELECT COUNT(*), COALESCE(SUM(MAX(COALESCE(last_seen, 0), COALESCE((SELECT MAX(at)
                 FROM device_stats WHERE device = id), 0)) > ?2), 0)
             FROM devices WHERE revoked = 0 AND (?1 IS NULL OR user_id = ?1)",
            params![owner, online],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(json!({
            "caches": caches, "devices": total, "devices_online": active,
            "disks": disk_rows(c, &user)?,
        }))
    })?;
    if is_admin {
        let state = web.app.db.read(backup::state)?;
        answer["traffic"] = json!(web.app.samples.lock().iter().collect::<Vec<_>>());
        answer["backup"] = json!({
            "enabled": web.app.settings().backup && web.app.has_keystore(),
            "complete_at": state.complete_at, "error": state.error,
        });
        answer["storages"] = json!(storage_rows(&web).await?);
    }
    Ok(Json(answer))
}

// ----- disks ----------------------------------------------------------------

fn disk_rows(c: &Connection, user: &User) -> Result<Vec<Value>> {
    let access = |disk: &[u8; 16]| {
        rows(
            c,
            "SELECT u.id, u.name FROM disk_access a JOIN users u ON u.id = a.user_id
             WHERE a.disk = ?1 ORDER BY u.name",
            [disk],
            |r| Ok(json!({ "id": hex_id(r, 0)?, "name": r.get::<_, String>(1)? })),
        )
    };
    let mut out = rows(
        c,
        "SELECT d.id, d.name, u.name, d.storage, d.virtual_size, d.created_at, d.owner,
             (SELECT COALESCE(SUM(size), 0) FROM nodes WHERE disk = d.id AND deleted_at IS NULL),
             (SELECT COUNT(*) FROM nodes WHERE disk = d.id AND deleted_at IS NULL AND kind = 0),
             (SELECT COALESCE(SUM(size), 0) FROM chunks WHERE disk = d.id),
             (SELECT COUNT(*) FROM nodes WHERE disk = d.id AND deleted_at IS NOT NULL
                  AND purged = 0 AND kind != 1),
             COALESCE((SELECT bytes FROM pbs_usage WHERE disk = d.id), 0)
         FROM disks d JOIN users u ON u.id = d.owner
         WHERE ?1 OR d.owner = ?2
             OR EXISTS (SELECT 1 FROM disk_access WHERE disk = d.id AND user_id = ?2)
         ORDER BY d.name",
        params![user.role == Role::Admin, user.id.0],
        |r| {
            let backups: i64 = r.get(11)?;
            Ok(json!({
                "id": hex_id(r, 0)?, "name": r.get::<_, String>(1)?, "backups": backups,
                "owner": r.get::<_, String>(2)?, "owner_id": hex_id(r, 6)?,
                "storage": r.get::<_, String>(3)?, "size": r.get::<_, i64>(4)?,
                "created_at": r.get::<_, i64>(5)?, "used": r.get::<_, i64>(7)? + backups,
                "files": r.get::<_, i64>(8)?, "stored": r.get::<_, i64>(9)? + backups,
                "trash": r.get::<_, i64>(10)?,
            }))
        },
    )?;
    for disk in &mut out {
        let raw = hex::decode(disk["id"].as_str().unwrap_or_default())?;
        disk["access"] = json!(access(raw.as_slice().try_into()?)?);
    }
    Ok(out)
}

async fn disks(State(web): State<Shared>, user: User) -> ApiResult {
    Ok(Json(json!(web.app.db.read(|c| disk_rows(c, &user))?)))
}

#[derive(Deserialize)]
struct NewDisk {
    name: String,
    owner: String,
    storage: String,
    size: u64,
}

async fn create_disk(
    State(web): State<Shared>,
    Admin(user): Admin,
    Json(r): Json<NewDisk>,
) -> ApiResult {
    let owner = id(&r.owner)?;
    web.app.store(&r.storage)?;
    let vault = web.app.vault_opt()?;
    let disk = web.app.db.tx(|c| {
        storage::check_for_disk(c, vault.as_deref(), &r.storage)?;
        meta::create_disk(c, &r.name, owner, &r.storage, r.size)
    })?;
    tracing::info!(target: AUDIT, user = user.name, "created disk {:?}", r.name);
    Ok(Json(json!({ "id": disk.to_string() })))
}

#[derive(Deserialize)]
struct ChangeDisk {
    name: String,
    size: u64,
    owner: String,
    access: Vec<String>,
}

async fn change_disk(
    State(web): State<Shared>,
    Admin(user): Admin,
    Path(disk): Path<String>,
    Json(r): Json<ChangeDisk>,
) -> ApiResult {
    let (disk, owner) = (id(&disk)?, id(&r.owner)?);
    let access = r.access.iter().map(|a| id(a)).collect::<ApiResult<Vec<_>>>()?;
    web.app.db.tx(|c| {
        meta::check_disk_values(&r.name, r.size)?;
        let changed = c
            .execute(
                "UPDATE disks SET name = ?2, virtual_size = ?3, owner = ?4 WHERE id = ?1",
                params![disk.0, r.name.trim(), r.size as i64, owner.0],
            )
            .context("the name is taken or the owner does not exist")?;
        anyhow::ensure!(changed > 0, "the disk does not exist");
        c.execute("DELETE FROM disk_access WHERE disk = ?1", [disk.0])?;
        for person in access.iter().filter(|p| **p != owner) {
            c.execute("INSERT INTO disk_access VALUES (?1, ?2)", params![disk.0, person.0])
                .context("a user does not exist")?;
        }
        Ok(())
    })?;
    tracing::info!(target: AUDIT, user = user.name, "changed disk {:?}", r.name);
    ok()
}

async fn delete_disk(
    State(web): State<Shared>,
    Admin(user): Admin,
    Path(disk): Path<String>,
) -> ApiResult {
    let disk = id(&disk)?;
    let name = web
        .app
        .db
        .run(move |c| {
            let name: String = c
                .query_row("SELECT name FROM disks WHERE id = ?1", [disk.0], |r| r.get(0))
                .context("the disk does not exist")?;
            meta::delete_disk(c, disk)?;
            Ok(name)
        })
        .await?;
    tracing::info!(target: AUDIT, user = user.name, "deleted disk {name:?}");
    ok()
}

pub fn own_disk(web: &Shared, user: &User, disk: &str) -> ApiResult<Id> {
    let disk = id(disk)?;
    let allowed =
        user.role == Role::Admin || web.app.db.read(|c| meta::may_access(c, disk, user.id))?;
    if allowed { Ok(disk) } else { Err(ApiError::not_found("this disk")) }
}

async fn trash(State(web): State<Shared>, user: User, Path(disk): Path<String>) -> ApiResult {
    let disk = own_disk(&web, &user, &disk)?;
    let days = web.app.settings().trash_days;
    let entries = web.app.db.run(move |c| meta::trash_list(c, disk, days)).await?;
    let list: Vec<Value> = entries
        .iter()
        .map(|e| {
            json!({ "id": e.id.to_string(), "path": e.path, "size": e.size,
                    "deleted_at": e.deleted_at, "expires_at": e.expires_at })
        })
        .collect();
    Ok(Json(json!(list)))
}

async fn restore_file(
    State(web): State<Shared>,
    user: User,
    Path((disk, node)): Path<(String, String)>,
) -> ApiResult {
    let (disk, node) = (own_disk(&web, &user, &disk)?, id(&node)?);
    let (found, seq) = web
        .app
        .db
        .run(move |c| Ok((meta::trash_restore(c, disk, node)?, meta::disk_seq(c, disk)?)))
        .await?;
    web.app.announce(disk, seq);
    if found { ok() } else { Err(ApiError::not_found("this file")) }
}

async fn purge_file(
    State(web): State<Shared>,
    user: User,
    Path((disk, node)): Path<(String, String)>,
) -> ApiResult {
    let (disk, node) = (own_disk(&web, &user, &disk)?, id(&node)?);
    let count = web.app.db.run(move |c| meta::trash_empty(c, disk, Some(node))).await?;
    if count > 0 { ok() } else { Err(ApiError::not_found("this file")) }
}

async fn empty_trash(State(web): State<Shared>, user: User, Path(disk): Path<String>) -> ApiResult {
    let disk = own_disk(&web, &user, &disk)?;
    let count = web.app.db.run(move |c| meta::trash_empty(c, disk, None)).await?;
    tracing::info!(target: AUDIT, user = user.name, "emptied a trash with {count} entries");
    ok()
}

// ----- storages -------------------------------------------------------------

async fn storage_rows(web: &Shared) -> Result<Vec<Value>> {
    let app = &web.app;
    let vault = app.vault_opt()?;
    let list = app.db.read(|c| {
        storage::names(c)?
            .into_iter()
            .map(|(name, kind)| {
                let config = storage::load(c, vault.as_deref(), &name);
                let disks = rows(
                    c,
                    "SELECT name FROM disks WHERE storage = ?1 ORDER BY name",
                    [&name],
                    |r| Ok(json!(r.get::<_, String>(0)?)),
                )?;
                let for_disks = storage::check_for_disk(c, vault.as_deref(), &name).is_ok();
                Ok((name, kind, config, disks, for_disks))
            })
            .collect::<Result<Vec<_>>>()
    })?;
    let mut out = Vec::new();
    for (name, kind, config, disks, for_disks) in list {
        let (space, outage) = match app.store(&name) {
            Ok(store) => (store.space().await, store.outage("")),
            Err(e) => (Err(e), None),
        };
        let (space, error) = match space {
            Ok(s) => (s, None),
            Err(e) => (None, Some(format!("{e:#}"))),
        };
        let error = outage.map(|p| p.to_string()).or(error);
        out.push(json!({
            "name": name, "kind": kind, "disks": disks, "for_disks": for_disks, "space": space,
            "waiting": app.spools.waiting(&name), "error": error, "config": config.ok().map(|c| c.redacted()),
        }));
    }
    Ok(out)
}

async fn storages(State(web): State<Shared>, _: Admin) -> ApiResult {
    Ok(Json(json!(storage_rows(&web).await?)))
}

#[derive(Deserialize)]
struct NewStorage {
    name: String,
    config: StorageConfig,
}

async fn save(web: &Shared, name: &str, config: &StorageConfig, replace: bool) -> ApiResult<()> {
    let checked = async { storage::probe(&*web.app.build_store(config)?).await };
    checked.await.map_err(|e| ApiError::bad(format!("the storage does not work: {e:#}")))?;
    let vault = web.app.vault_opt()?;
    Ok(web.app.db.tx(|c| storage::save(c, vault.as_deref(), name, config, replace))?)
}

async fn create_storage(
    State(web): State<Shared>,
    Admin(user): Admin,
    Json(r): Json<NewStorage>,
) -> ApiResult {
    if !storage::valid_storage_name(&r.name) {
        return Err(ApiError::bad("a storage name has 1 to 32 letters, digits, '-' or '_'"));
    }
    save(&web, &r.name, &r.config, false).await?;
    tracing::info!(target: AUDIT, user = user.name, "added storage {:?}", r.name);
    ok()
}

async fn change_storage(
    State(web): State<Shared>,
    Admin(user): Admin,
    Path(name): Path<String>,
    Json(mut config): Json<StorageConfig>,
) -> ApiResult {
    let vault = web.app.vault_opt()?;
    let old = web.app.db.read(|c| storage::load(c, vault.as_deref(), &name))?;
    config.keep_secrets(&old);
    save(&web, &name, &config, true).await?;
    tracing::info!(target: AUDIT, user = user.name, "changed storage {name:?}");
    ok()
}

async fn delete_storage(
    State(web): State<Shared>,
    Admin(user): Admin,
    Path(name): Path<String>,
) -> ApiResult {
    let vault = web.app.vault_opt()?;
    web.app.db.tx(|c| storage::remove(c, vault.as_deref(), &name))?;
    tracing::info!(target: AUDIT, user = user.name, "removed storage {name:?}");
    ok()
}

async fn test_storage(State(web): State<Shared>, _: Admin, Path(name): Path<String>) -> ApiResult {
    let start = std::time::Instant::now();
    let result = async {
        let vault = web.app.vault_opt()?;
        let config = web.app.db.read(|c| storage::load(c, vault.as_deref(), &name))?;
        storage::probe(&*web.app.build_store(&config)?).await?;
        // It works, so nothing has to wait any longer.
        web.app.store(&name)?.try_now();
        anyhow::Ok(())
    }
    .await;
    let error = result.err().map(|e| format!("{e:#}"));
    Ok(Json(json!({ "error": error, "ms": start.elapsed().as_millis() as u64 })))
}

// ----- backups and keys -----------------------------------------------------

async fn backups(State(web): State<Shared>, _: Admin) -> ApiResult {
    let state = web.app.db.read(backup::state)?;
    let mut copies = Vec::new();
    for name in &state.providers {
        let list = async { backup::list(&*web.app.store(name)?).await }.await;
        match list {
            Ok(ids) => copies.extend(
                ids.iter()
                    .map(|id| json!({ "storage": name, "id": id, "at": backup::created_at(id) })),
            ),
            Err(e) => copies.push(json!({ "storage": name, "error": format!("{e:#}") })),
        }
    }
    Ok(Json(json!({
        "complete_at": state.complete_at, "tried_at": state.tried_at, "error": state.error,
        "enabled": web.app.settings().backup, "copies": copies,
    })))
}

async fn run_backup(State(web): State<Shared>, Admin(user): Admin) -> ApiResult {
    match backup::run(&web.app, true).await {
        Ok(true) => {}
        Ok(false) => return Err(ApiError::bad("there is no disk yet, so nothing to back up")),
        Err(e) => return Err(ApiError::bad(format!("{e:#}"))),
    }
    tracing::info!(target: AUDIT, user = user.name, "made a metadata backup");
    ok()
}

async fn keys(State(web): State<Shared>, _: Admin) -> ApiResult {
    let dir = &web.app.config.data_dir;
    Ok(Json(json!({
        "id": Keystore::load(dir)?.map(|k| k.id), "locked": web.app.is_locked(),
        "auto_unlock": auto_unlock_path(dir).exists(),
    })))
}

#[derive(Deserialize)]
struct ChangeKeys {
    /// Current password or recovery key.
    secret: String,
    recovery: bool,
    new_password: Option<String>,
    auto_unlock: Option<bool>,
}

async fn change_keys(
    State(web): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Admin(user): Admin,
    Json(r): Json<ChangeKeys>,
) -> ApiResult {
    if let Some(wait) = web.limiter.blocked(peer.ip(), "unlock") {
        return Err(ApiError::too_many(wait));
    }
    let dir = web.app.config.data_dir.clone();
    let mut store = Keystore::load(&dir)?.context("encryption is not set up")?;
    let secret = Secret::new(r.secret, r.recovery);
    let _slot = web.hashing.acquire().await.map_err(anyhow::Error::from)?;
    let what = if r.new_password.is_some() { "encryption password" } else { "automatic unlock" };
    let limits = web.clone();
    let result = tokio::task::spawn_blocking(move || -> ApiResult<()> {
        let vault = store.unlock(&secret).map_err(|e| {
            limits.limiter.failed(peer.ip(), "unlock");
            ApiError::from(e)
        })?;
        if let Some(password) = r.new_password {
            store.change_password(&vault, &password)?;
            store.save(&dir)?;
        }
        match r.auto_unlock {
            Some(true) => vault.save_auto(&dir)?,
            Some(false) => match std::fs::remove_file(auto_unlock_path(&dir)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(anyhow::Error::from(e).into());
                }
                _ => {}
            },
            None => {}
        }
        Ok(())
    });
    result.await.map_err(anyhow::Error::from)??;
    tracing::info!(target: AUDIT, user = user.name, "changed the {what}");
    ok()
}

// ----- devices --------------------------------------------------------------

async fn devices(State(web): State<Shared>, user: User) -> ApiResult {
    let owner = (user.role != Role::Admin).then_some(user.id.0);
    let online = now_secs() - ONLINE_SECS;
    let list = web.app.db.read(|c| {
        rows(
            c,
            "SELECT d.id, d.name, u.name, d.platform, d.created_at, d.last_addr, d.revoked,
                 MAX(COALESCE(d.last_seen, 0),
                     COALESCE((SELECT MAX(at) FROM device_stats WHERE device = d.id), 0))
             FROM devices d JOIN users u ON u.id = d.user_id
             WHERE ?1 IS NULL OR d.user_id = ?1 ORDER BY d.revoked, d.name",
            [owner],
            |r| {
                let (seen, revoked): (i64, bool) = (r.get(7)?, r.get(6)?);
                Ok(json!({
                    "id": hex_id(r, 0)?, "name": r.get::<_, String>(1)?,
                    "user": r.get::<_, String>(2)?, "platform": r.get::<_, String>(3)?,
                    "created_at": r.get::<_, i64>(4)?,
                    "address": r.get::<_, Option<String>>(5)?, "revoked": revoked,
                    "last_seen": (seen > 0).then_some(seen), "online": !revoked && seen > online,
                }))
            },
        )
    })?;
    Ok(Json(json!(list)))
}

/// Fails unless the device belongs to the person or they are an administrator.
fn own_device(c: &Connection, user: &User, device: Id) -> Result<()> {
    let found: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM devices WHERE id = ?1 AND (?2 OR user_id = ?3))",
        params![device.0, user.role == Role::Admin, user.id.0],
        |r| r.get(0),
    )?;
    anyhow::ensure!(found, "the device does not exist");
    Ok(())
}

#[derive(Deserialize)]
struct ChangeDevice {
    name: Option<String>,
    #[serde(default)]
    revoke: bool,
}

async fn change_device(
    State(web): State<Shared>,
    user: User,
    Path(device): Path<String>,
    Json(r): Json<ChangeDevice>,
) -> ApiResult {
    let device = id(&device)?;
    web.app.db.tx(|c| {
        own_device(c, &user, device)?;
        if let Some(name) = r.name.as_deref().map(str::trim) {
            let valid = !name.is_empty() && name.len() <= 64 && !name.contains(char::is_control);
            anyhow::ensure!(valid, "a device name has 1 to 64 characters");
            c.execute("UPDATE devices SET name = ?2 WHERE id = ?1", params![device.0, name])?;
        }
        if r.revoke {
            c.execute("UPDATE devices SET revoked = 1 WHERE id = ?1", [device.0])?;
        }
        Ok(())
    })?;
    if r.revoke {
        tracing::info!(target: AUDIT, user = user.name, "revoked device {device}");
    }
    ok()
}

async fn delete_device(
    State(web): State<Shared>,
    user: User,
    Path(device): Path<String>,
) -> ApiResult {
    let device = id(&device)?;
    web.app.db.tx(|c| {
        own_device(c, &user, device)?;
        let changed = c.execute("DELETE FROM devices WHERE id = ?1 AND revoked = 1", [device.0])?;
        anyhow::ensure!(changed > 0, "revoke the device before you remove it");
        Ok(())
    })?;
    ok()
}

#[derive(Deserialize)]
struct Pairing {
    user: Option<String>,
}

async fn pairing(State(web): State<Shared>, user: User, Json(r): Json<Pairing>) -> ApiResult {
    let target = match &r.user {
        Some(other) if id(other)? != user.id => {
            if user.role != Role::Admin {
                let text = "you can only pair your own devices";
                return Err(ApiError::new(StatusCode::FORBIDDEN, text));
            }
            id(other)?
        }
        _ => user.id,
    };
    let fingerprint = web.app.fingerprint();
    let code = web.app.db.tx(|c| {
        auth::account(c, target)?.context("the user does not exist")?;
        auth::new_pairing_code(c, target, &fingerprint)
    })?;
    tracing::info!(target: AUDIT, user = user.name, "created a pairing code");
    Ok(Json(json!({
        "code": code, "valid_secs": auth::PAIRING_VALID_SECS,
        "port": web.app.config.transfer_listen.port(), "web": web.app.settings().web,
    })))
}

// ----- users ----------------------------------------------------------------

async fn users(State(web): State<Shared>, _: Admin) -> ApiResult {
    let list = web.app.db.read(|c| {
        rows(
            c,
            "SELECT id, name, role, disabled, totp_secret IS NOT NULL, created_at,
                 (SELECT COUNT(*) FROM devices WHERE user_id = users.id AND revoked = 0),
                 (SELECT COUNT(*) FROM disks WHERE owner = users.id)
             FROM users ORDER BY name",
            [],
            |r| {
                Ok(json!({
                    "id": hex_id(r, 0)?, "name": r.get::<_, String>(1)?,
                    "role": r.get::<_, String>(2)?, "disabled": r.get::<_, bool>(3)?,
                    "totp": r.get::<_, bool>(4)?, "created_at": r.get::<_, i64>(5)?,
                    "devices": r.get::<_, i64>(6)?, "disks": r.get::<_, i64>(7)?,
                }))
            },
        )
    })?;
    Ok(Json(json!(list)))
}

#[derive(Deserialize)]
struct NewUser {
    name: String,
    password: String,
    role: Role,
}

async fn create_user(
    State(web): State<Shared>,
    Admin(user): Admin,
    Json(r): Json<NewUser>,
) -> ApiResult {
    auth::check_user_name(&r.name)?;
    let hash = new_hash(&web, r.password).await?;
    web.app.db.tx(|c| auth::create_user(c, &r.name, &hash, r.role))?;
    tracing::info!(target: AUDIT, user = user.name, "created user {:?}", r.name);
    ok()
}

#[derive(Deserialize)]
struct ChangeUser {
    role: Role,
    disabled: bool,
    password: Option<String>,
    #[serde(default)]
    reset_totp: bool,
}

async fn change_user(
    State(web): State<Shared>,
    Admin(user): Admin,
    Path(other): Path<String>,
    headers: HeaderMap,
    Json(r): Json<ChangeUser>,
) -> ApiResult {
    let other = id(&other)?;
    let hash = match r.password.filter(|p| !p.is_empty()) {
        Some(p) => Some(new_hash(&web, p).await?),
        None => None,
    };
    let name = web.app.db.tx(|c| {
        let account = auth::account(c, other)?.context("the user does not exist")?;
        c.execute(
            "UPDATE users SET role = ?2, disabled = ?3 WHERE id = ?1",
            params![other.0, r.role.as_str(), r.disabled],
        )?;
        auth::check_admin_left(c)?;
        if let Some(hash) = &hash {
            auth::set_password(c, other, hash)?;
        }
        if r.reset_totp {
            auth::set_totp(c, other, None, 0)?;
        }
        Ok(account.name)
    })?;
    if hash.is_some() || r.disabled || r.reset_totp {
        web.end_sessions(other, Some(&headers));
    }
    tracing::info!(target: AUDIT, user = user.name, "changed user {name:?}");
    ok()
}

async fn delete_user(
    State(web): State<Shared>,
    Admin(user): Admin,
    Path(other): Path<String>,
) -> ApiResult {
    let other = id(&other)?;
    let name = web.app.db.tx(|c| {
        let account = auth::account(c, other)?.context("the user does not exist")?;
        let disks: i64 =
            c.query_row("SELECT COUNT(*) FROM disks WHERE owner = ?1", [other.0], |r| r.get(0))?;
        anyhow::ensure!(disks == 0, "this user owns disks; give them to somebody else first");
        c.execute("DELETE FROM users WHERE id = ?1", [other.0])?;
        auth::check_admin_left(c)?;
        Ok(account.name)
    })?;
    web.end_sessions(other, None);
    tracing::info!(target: AUDIT, user = user.name, "deleted user {name:?}");
    ok()
}

// ----- logs and settings ----------------------------------------------------

#[derive(Deserialize)]
struct LogQuery {
    level: Option<String>,
    search: Option<String>,
    before: Option<i64>,
}

async fn log_entries(State(web): State<Shared>, _: Admin, Query(q): Query<LogQuery>) -> ApiResult {
    let level = match q.level.as_deref() {
        Some("error") => 1,
        Some("warning") => 2,
        _ => 3,
    };
    let dir = web.app.config.data_dir.clone();
    let search = q.search.unwrap_or_default();
    let entries = tokio::task::spawn_blocking(move || {
        logs::query(&dir, level, search.trim(), q.before, PAGE)
    })
    .await
    .map_err(anyhow::Error::from)??;
    Ok(Json(json!({ "entries": entries, "page": PAGE })))
}

async fn settings(State(web): State<Shared>, _: Admin) -> ApiResult<Json<Settings>> {
    Ok(Json((*web.app.settings()).clone()))
}

async fn change_settings(
    State(web): State<Shared>,
    Admin(user): Admin,
    Json(new): Json<Settings>,
) -> ApiResult {
    web.app.save_settings(&new)?;
    tracing::info!(target: AUDIT, user = user.name, "changed the settings");
    ok()
}

// ----- own account ----------------------------------------------------------

/// Asks for the password again before something sensitive.
async fn confirm(web: &Shared, peer: SocketAddr, user: &User, password: String) -> ApiResult<()> {
    if let Some(wait) = web.limiter.blocked(peer.ip(), &user.name) {
        return Err(ApiError::too_many(wait));
    }
    let hash = web.app.db.read(|c| auth::account(c, user.id))?.map(|a| a.pw_hash);
    if password_matches(web, hash, password).await? {
        return Ok(());
    }
    web.limiter.failed(peer.ip(), &user.name);
    Err(ApiError::bad("the current password is wrong"))
}

#[derive(Deserialize)]
struct NewPassword {
    current: String,
    new: String,
}

async fn change_password(
    State(web): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    user: User,
    headers: HeaderMap,
    Json(r): Json<NewPassword>,
) -> ApiResult {
    confirm(&web, peer, &user, r.current).await?;
    let hash = new_hash(&web, r.new).await?;
    web.app.db.tx(|c| auth::set_password(c, user.id, &hash))?;
    web.end_sessions(user.id, Some(&headers));
    tracing::info!(target: AUDIT, user = user.name, "changed their password");
    ok()
}

#[derive(Deserialize)]
struct Password {
    password: String,
}

/// Generates a second factor. It becomes active once a code was confirmed.
async fn start_totp(
    State(web): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    user: User,
    Json(r): Json<Password>,
) -> ApiResult {
    confirm(&web, peer, &user, r.password).await?;
    let secret = random_bytes::<20>().to_vec();
    let url = auth::totp_url(&secret, &user.name, &web.app.config.server_name)?;
    let qr = qrcode::QrCode::new(url.as_bytes()).map_err(|e| anyhow::anyhow!("{e}"))?;
    let size = qr.width();
    let modules: Vec<u8> =
        qr.to_colors().iter().map(|c| u8::from(*c == qrcode::Color::Dark)).collect();
    let text = data_encoding::BASE32_NOPAD.encode(&secret);
    web.new_totp.lock().insert(user.id, secret);
    Ok(Json(json!({ "secret": text, "qr_size": size, "qr": modules })))
}

#[derive(Deserialize)]
struct Code {
    code: String,
}

async fn finish_totp(State(web): State<Shared>, user: User, Json(r): Json<Code>) -> ApiResult {
    let secret = web.new_totp.lock().get(&user.id).cloned();
    let secret = secret.ok_or_else(|| ApiError::bad("start again"))?;
    let Some(step) = auth::check_totp(&secret, &r.code, 0)? else {
        return Err(ApiError::bad("the code is wrong; check the clock of your phone"));
    };
    web.app.db.tx(|c| auth::set_totp(c, user.id, Some(&secret), step))?;
    web.new_totp.lock().remove(&user.id);
    tracing::info!(target: AUDIT, user = user.name, "turned on the second factor");
    ok()
}

async fn disable_totp(
    State(web): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    user: User,
    Json(r): Json<Password>,
) -> ApiResult {
    confirm(&web, peer, &user, r.password).await?;
    web.app.db.tx(|c| auth::set_totp(c, user.id, None, 0))?;
    tracing::info!(target: AUDIT, user = user.name, "turned off the second factor");
    ok()
}
