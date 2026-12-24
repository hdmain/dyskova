//! First start: creates the administrator and the encryption key.
//!
//! There is no default password. Whoever sets the server up must know the setup
//! code, which only appears on the server itself.

use super::{ApiError, ApiResult, Shared, api};
use crate::app::App;
use crate::auth::{self, Role};
use crate::logs::AUDIT;
use crate::vault::{Keystore, Secret, Vault};
use anyhow::Result;
use axum::extract::{ConnectInfo, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use dyskova_common::pairing::encode_groups;
use dyskova_common::random_bytes;
use serde::Deserialize;
use serde_json::json;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use subtle::ConstantTimeEq;

/// A setup that waits until the recovery key was confirmed.
pub struct Pending {
    name: String,
    pw_hash: String,
    keys: Option<(Keystore, Vault)>,
    manual_unlock: bool,
}

fn code_path(dir: &Path) -> PathBuf {
    dir.join("setup-code")
}

pub fn is_needed(app: &App) -> Result<bool> {
    app.db.read(|c| Ok(auth::count_users(c)? == 0))
}

/// The setup code, created when it does not exist yet.
pub fn code(app: &App) -> Result<String> {
    let path = code_path(&app.config.data_dir);
    if let Ok(code) = std::fs::read_to_string(&path) {
        return Ok(code);
    }
    let code = encode_groups(&random_bytes::<8>());
    crate::app::write_private(&path, code.as_bytes())?;
    Ok(code)
}

pub fn announce(app: &App) -> Result<()> {
    if is_needed(app)? {
        code(app)?;
        // The code itself stays out of the log.
        tracing::warn!("open the web panel to set up; show the code: dyskova-server setup-code");
    }
    Ok(())
}

pub fn routes() -> Router<Shared> {
    Router::new().route("/setup/start", post(start)).route("/setup/finish", post(finish))
}

fn check_code(web: &Shared, ip: SocketAddr, sent: &str) -> ApiResult<()> {
    if !is_needed(&web.app)? {
        return Err(ApiError::bad("this server is already set up"));
    }
    if let Some(wait) = web.limiter.blocked(ip.ip(), "setup") {
        return Err(ApiError::too_many(wait));
    }
    let clean = |t: &str| t.replace(['-', ' '], "").to_uppercase();
    if !bool::from(clean(sent).as_bytes().ct_eq(clean(&code(&web.app)?).as_bytes())) {
        web.limiter.failed(ip.ip(), "setup");
        return Err(ApiError::bad("the setup code is wrong"));
    }
    Ok(())
}

#[derive(Deserialize)]
struct Start {
    code: String,
    name: String,
    password: String,
    encryption_password: String,
    manual_unlock: bool,
}

async fn start(
    State(web): State<Shared>,
    ConnectInfo(ip): ConnectInfo<SocketAddr>,
    Json(r): Json<Start>,
) -> ApiResult {
    let mut pending = web.setup.lock().await;
    check_code(&web, ip, &r.code)?;
    auth::check_user_name(&r.name)?;
    auth::check_password_rules(&r.password)?;
    // The key may already exist when it was created on the command line.
    let with_keys = !web.app.has_keystore();
    if with_keys && r.password == r.encryption_password {
        return Err(ApiError::bad("the encryption password must differ from the login password"));
    }
    let (new, recovery) = tokio::task::spawn_blocking(move || -> Result<_> {
        let pw_hash = auth::hash_password(&r.password)?;
        let (keys, recovery) = if with_keys {
            let (store, vault, recovery) = Keystore::create(&r.encryption_password)?;
            (Some((store, vault)), Some(recovery.to_string()))
        } else {
            (None, None)
        };
        Ok((Pending { name: r.name, pw_hash, keys, manual_unlock: r.manual_unlock }, recovery))
    })
    .await
    .map_err(anyhow::Error::from)??;
    *pending = Some(new);
    Ok(Json(json!({ "recovery_key": recovery })))
}

#[derive(Deserialize)]
struct Finish {
    code: String,
    recovery_key: Option<String>,
}

async fn finish(
    State(web): State<Shared>,
    ConnectInfo(ip): ConnectInfo<SocketAddr>,
    Json(r): Json<Finish>,
) -> ApiResult<Response> {
    let mut slot = web.setup.lock().await;
    check_code(&web, ip, &r.code)?;
    let Some(pending) = slot.as_ref() else {
        return Err(ApiError::bad("start the setup again"));
    };
    if let Some((store, _)) = &pending.keys {
        store
            .unlock(&Secret::new(r.recovery_key.unwrap_or_default(), true))
            .map_err(|_| ApiError::bad("this is not the recovery key shown before"))?;
    }
    let Some(pending) = slot.take() else { return Err(ApiError::bad("start the setup again")) };
    let dir = &web.app.config.data_dir;
    if let Some((store, vault)) = pending.keys {
        if !pending.manual_unlock {
            vault.save_auto(dir)?;
        }
        store.save(dir)?;
        web.app.set_vault(vault);
    }
    let (name, hash) = (pending.name.clone(), pending.pw_hash);
    let id = web.app.db.run(move |c| auth::create_user(c, &name, &hash, Role::Admin)).await?;
    let _ = std::fs::remove_file(code_path(dir));
    tracing::info!(target: AUDIT, user = pending.name, "the server was set up");
    let cookie = web.sign_in(id);
    Ok(([(header::SET_COOKIE, cookie)], Json(api::done())).into_response())
}
