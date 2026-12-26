//! Page of the panel for the backups of Proxmox.

use super::api::{done, id};
use super::{ApiError, ApiResult, Shared, User};
use crate::auth::Role;
use crate::logs::AUDIT;
use crate::pbs::{self, db as store};
use anyhow::{Context, Result, ensure};
use axum::extract::{Path, State};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use dyskova_common::ids::Id;
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, json};

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/proxmox", get(overview))
        .route("/proxmox/tokens", post(create_token))
        .route("/proxmox/tokens/{name}", delete(delete_token))
        .route("/proxmox/backups/{id}", put(protect).delete(delete_backup))
}

fn disks(c: &Connection, user: &User) -> Result<Vec<(Id, String, String)>> {
    let mut stmt = c.prepare_cached(
        "SELECT id, name FROM disks WHERE ?1 OR owner = ?2
             OR id IN (SELECT disk FROM disk_access WHERE user_id = ?2) ORDER BY name",
    )?;
    let rows = stmt.query_map(params![user.role == Role::Admin, user.id.0], |r| {
        Ok((Id(r.get(0)?), r.get::<_, String>(1)?))
    })?;
    rows.map(|r| {
        let (id, name) = r?;
        let datastore = store::datastore_name(id, &name);
        Ok((id, name, datastore))
    })
    .collect()
}

async fn overview(State(web): State<Shared>, user: User) -> ApiResult {
    let settings = web.app.settings();
    let fingerprint = super::fingerprint(&web.app)?;
    let shared = web.clone();
    let mut answer = web
        .app
        .db
        .run(move |c| {
            let (mut datastores, mut backups) = (Vec::new(), Vec::new());
            for (disk, name, datastore) in disks(c, &user)? {
                for snapshot in store::snapshots(c, disk, None)? {
                    let mut row = pbs::describe(c, &snapshot)?;
                    row["id"] = snapshot.id.into();
                    row["disk"] = name.clone().into();
                    row["ns"] = snapshot.group.ns.into();
                    backups.push(row);
                }
                let bytes = store::usage(c, disk)?;
                datastores.push(json!({ "disk": name, "datastore": datastore, "bytes": bytes }));
            }
            let mut stmt = c.prepare_cached(
                "SELECT t.name, u.name, t.created_at, t.last_used, t.last_addr FROM pbs_tokens t
                 JOIN users u ON u.id = t.user_id WHERE ?1 OR u.id = ?2 ORDER BY t.name",
            )?;
            let tokens = stmt.query_map(params![user.role == Role::Admin, user.id.0], |r| {
                let (name, owner): (String, String) = (r.get(0)?, r.get(1)?);
                Ok(json!({
                    "name": name, "login": login(&owner, &name), "user": owner,
                    "created_at": r.get::<_, i64>(2)?, "last_used": r.get::<_, Option<i64>>(3)?,
                    "address": r.get::<_, Option<String>>(4)?,
                }))
            })?;
            let tokens = tokens.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(json!({ "datastores": datastores, "backups": backups, "tokens": tokens }))
        })
        .await?;
    answer["enabled"] = settings.pbs.into();
    answer["port"] = settings.pbs_port.into();
    answer["web"] = settings.web.into();
    answer["problem"] = json!(*shared.app.pbs.problem.lock());
    answer["fingerprint"] = fingerprint.into();
    Ok(Json(answer))
}

/// Name with which Proxmox signs in.
pub fn login(user: &str, token: &str) -> String {
    format!("{user}@pbs!{token}")
}

#[derive(Deserialize)]
struct NewToken {
    name: String,
    user: Option<String>,
}

async fn create_token(State(web): State<Shared>, user: User, Json(r): Json<NewToken>) -> ApiResult {
    let owner = match &r.user {
        Some(other) => id(other)?,
        None => user.id,
    };
    if owner != user.id && user.role != Role::Admin {
        let text = "you can only create your own tokens";
        return Err(ApiError::new(axum::http::StatusCode::FORBIDDEN, text));
    }
    let (secret, owner) = web.app.db.tx(|c| {
        let account = crate::auth::account(c, owner)?.context("the user does not exist")?;
        Ok((store::create_token(c, owner, r.name.trim())?, account.name))
    })?;
    let login = login(&owner, r.name.trim());
    tracing::info!(target: AUDIT, user = user.name, "created the Proxmox token {login:?}");
    Ok(Json(json!({ "login": login, "secret": secret })))
}

async fn delete_token(
    State(web): State<Shared>,
    user: User,
    Path(name): Path<String>,
) -> ApiResult {
    web.app.db.tx(|c| {
        let changed = c.execute(
            "DELETE FROM pbs_tokens WHERE name = ?1 AND (?2 OR user_id = ?3)",
            params![name, user.role == Role::Admin, user.id.0],
        )?;
        ensure!(changed > 0, "the token does not exist");
        Ok(())
    })?;
    tracing::info!(target: AUDIT, user = user.name, "deleted the Proxmox token {name:?}");
    Ok(Json(done()))
}

fn own_backup(c: &Connection, user: &User, id: i64) -> Result<store::Snapshot> {
    let snapshot = store::snapshot_by_id(c, id)?;
    let own = disks(c, user)?;
    snapshot
        .filter(|s| own.iter().any(|(disk, ..)| *disk == s.group.disk))
        .context("the backup does not exist")
}

#[derive(Deserialize)]
struct Protect {
    protected: bool,
}

async fn protect(
    State(web): State<Shared>,
    user: User,
    Path(id): Path<i64>,
    Json(r): Json<Protect>,
) -> ApiResult<Json<Value>> {
    web.app.db.tx(|c| store::protect(c, own_backup(c, &user, id)?.id, r.protected))?;
    Ok(Json(done()))
}

async fn delete_backup(State(web): State<Shared>, user: User, Path(id): Path<i64>) -> ApiResult {
    let snapshot = web.app.db.read(|c| own_backup(c, &user, id))?;
    let what = format!("{}/{}", snapshot.group.kind, snapshot.group.name);
    pbs::delete_snapshot(&web.app, snapshot).await?;
    tracing::info!(target: AUDIT, user = user.name, "deleted a Proxmox backup of {what}");
    Ok(Json(done()))
}
