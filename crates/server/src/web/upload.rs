//! Upload links: the page of the panel, and the addresses to which the links lead.

use super::api::{done, id};
use super::{ApiError, ApiResult, Shared, User};
use crate::app::App;
use crate::auth::Role;
use crate::logs::AUDIT;
use crate::uploads::{self, Link, Problem, Received, Source};
use anyhow::{Context, Result, ensure};
use axum::body::Body;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use data_encoding::BASE64;
use dyskova_common::{CHUNK_SIZE, now_secs};
use rusqlite::params;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use tokio::sync::SemaphorePermit;

/// The page sends files in requests of this many chunks. Cloudflare refuses requests above
/// 100 MB, and after an interruption only one piece is sent again.
const PIECE_CHUNKS: usize = 4;

/// Everything below `/api`.
pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/uploads", get(links).post(create_link))
        .route("/uploads/{id}", delete(delete_link))
        .route("/up/{secret}", get(describe).post(finish_all))
        .route("/up/{secret}/files", post(start_file))
        .route("/up/{secret}/files/{file}", post(finish_file))
        .route("/up/{secret}/files/{file}/{index}", put(receive_piece))
}

/// The links themselves, for browsers and for programs such as curl.
pub fn public_routes(page: &'static str) -> Router<Shared> {
    let show = move || async move { ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], page) };
    Router::new()
        .route("/up/{secret}", get(show).put(receive_archive))
        .route("/up/{secret}/", get(show).put(receive_archive))
        .route("/up/{secret}/{*path}", put(receive_file))
}

impl ApiError {
    fn of_upload(e: anyhow::Error) -> Self {
        let status = match e.downcast_ref() {
            Some(Problem::Gone) => StatusCode::GONE,
            Some(Problem::Full) => StatusCode::INSUFFICIENT_STORAGE,
            Some(Problem::Unavailable) => StatusCode::SERVICE_UNAVAILABLE,
            Some(Problem::Bad(_)) => StatusCode::BAD_REQUEST,
            None => {
                // An archive wraps the reason into an error of its reader.
                let reason = e.downcast_ref::<std::io::Error>().and_then(|e| e.get_ref());
                if let Some(reason) = reason {
                    return Self::bad(reason.to_string());
                }
                tracing::error!("an upload failed: {e:#}");
                let text = "the server could not store this, see its log";
                return Self::new(StatusCode::INTERNAL_SERVER_ERROR, text);
            }
        };
        Self::new(status, e.to_string())
    }
}

// ----- panel -----------------------------------------------------------------

/// SHA-256 of the public key, as curl expects it. With it curl trusts exactly this server,
/// although nobody signed its certificate.
pub fn key_pin(app: &App) -> Result<Option<String>> {
    if app.config.web_cert.is_some() && app.config.web_key.is_some() {
        return Ok(None);
    }
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    let key = provider.key_provider.load_private_key(app.tls_key())?;
    let public = key.public_key().context("the key of the server has no public part")?;
    Ok(Some(format!("sha256//{}", BASE64.encode(&Sha256::digest(public.as_ref())))))
}

async fn links(State(web): State<Shared>, user: User) -> ApiResult {
    let list = web.app.db.read(|c| {
        let mut stmt = c.prepare_cached(
            "SELECT l.id, l.name, d.name, u.name, l.folder, l.once, l.created_at, l.expires_at,
                 l.closed_at, l.used_at, l.files, l.bytes
             FROM upload_links l JOIN disks d ON d.id = l.disk JOIN users u ON u.id = l.user_id
             WHERE ?1 OR l.user_id = ?2 ORDER BY l.created_at DESC",
        )?;
        let now = now_secs();
        let rows = stmt.query_map(params![user.role == Role::Admin, user.id.0], |r| {
            let (expires, closed): (i64, Option<i64>) = (r.get(7)?, r.get(8)?);
            let state = match closed {
                Some(_) => "used",
                None if expires <= now => "expired",
                None => "open",
            };
            Ok(json!({
                "id": dyskova_common::ids::Id(r.get(0)?).to_string(), "name": r.get::<_, String>(1)?,
                "disk": r.get::<_, String>(2)?, "user": r.get::<_, String>(3)?,
                "folder": r.get::<_, String>(4)?, "once": r.get::<_, bool>(5)?,
                "created_at": r.get::<_, i64>(6)?, "expires_at": expires, "state": state,
                "used_at": r.get::<_, Option<i64>>(9)?,
                "files": r.get::<_, i64>(10)?, "bytes": r.get::<_, i64>(11)?,
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    Ok(Json(json!(list)))
}

#[derive(Deserialize)]
struct NewLink {
    disk: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    folder: String,
    valid_secs: i64,
    once: bool,
}

async fn create_link(State(web): State<Shared>, user: User, Json(r): Json<NewLink>) -> ApiResult {
    let disk = super::api::own_disk(&web, &user, &r.disk)?;
    let pin = key_pin(&web.app)?;
    let secret = web
        .app
        .db
        .tx(|c| uploads::create(c, user.id, disk, &r.name, &r.folder, r.valid_secs, r.once))?;
    tracing::info!(target: AUDIT, user = user.name, "created an upload link");
    Ok(Json(json!({ "path": format!("/up/{secret}/"), "pin": pin })))
}

async fn delete_link(State(web): State<Shared>, user: User, Path(link): Path<String>) -> ApiResult {
    let link = id(&link)?;
    web.app.db.tx(|c| {
        let changed = c.execute(
            "DELETE FROM upload_links WHERE id = ?1 AND (?2 OR user_id = ?3)",
            params![link.0, user.role == Role::Admin, user.id.0],
        )?;
        ensure!(changed > 0, "the link does not exist");
        Ok(())
    })?;
    tracing::info!(target: AUDIT, user = user.name, "deleted an upload link");
    Ok(Json(done()))
}

// ----- senders ---------------------------------------------------------------

fn find(web: &Shared, secret: &str) -> ApiResult<Link> {
    web.app.db.read(|c| uploads::open(c, secret)).map_err(ApiError::of_upload)
}

/// Every transfer keeps a chunk in memory, so only some run at a time.
async fn turn(web: &Shared) -> ApiResult<SemaphorePermit<'_>> {
    let wait = std::time::Duration::from_secs(30);
    match tokio::time::timeout(wait, web.uploads.acquire()).await {
        Ok(Ok(permit)) => Ok(permit),
        _ => Err(ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "too many transfers, try later")),
    }
}

fn log(peer: SocketAddr, link: &Link, got: &Received) {
    let ip = peer.ip().to_canonical();
    let (files, bytes) = (count(got.files), got.bytes);
    tracing::info!(target: AUDIT, %ip, "received {files}, {bytes} bytes through the upload link {:?}", link.name);
}

fn count(files: u64) -> String {
    if files == 1 { "1 file".into() } else { format!("{files} files") }
}

/// Answers of the links are read by people in a terminal.
fn text(result: ApiResult<String>) -> Response {
    match result {
        Ok(text) => format!("{text}\n").into_response(),
        Err(e) => {
            let mut text = format!("Error: {}\n", e.message);
            if e.status == StatusCode::INSUFFICIENT_STORAGE {
                text.push_str("Nothing of this file was kept.\n");
            }
            (e.status, text).into_response()
        }
    }
}

async fn receive_file(
    State(web): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path((secret, path)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let receive = async {
        let link = find(&web, &secret)?;
        if headers.contains_key(header::CONTENT_RANGE) {
            return Err(ApiError::bad("a file must be sent from its beginning"));
        }
        let _turn = turn(&web).await?;
        let size = headers.get(header::CONTENT_LENGTH);
        let size = size.and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok());
        let mut source = Source::new(&web.app, body);
        let got = uploads::receive_file(&web.app, &link, &path, size, &mut source)
            .await
            .map_err(ApiError::of_upload)?;
        log(peer, &link, &got);
        Ok(format!("Received {} ({} bytes).", got.name, got.bytes))
    };
    text(receive.await)
}

async fn receive_archive(
    State(web): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(secret): Path<String>,
    body: Body,
) -> Response {
    let receive = async {
        let link = find(&web, &secret)?;
        let _turn = turn(&web).await?;
        let got = uploads::receive_archive(&web.app, &link, Source::new(&web.app, body))
            .await
            .map_err(ApiError::of_upload)?;
        log(peer, &link, &got);
        let mut text = format!("Received {} ({} bytes).", count(got.files), got.bytes);
        if !got.skipped.is_empty() {
            text.push_str("\nNot taken over, because only files and folders can be sent:");
            for name in &got.skipped {
                text.push_str(&format!("\n  {}", name.escape_debug()));
            }
            if got.skipped_more > 0 {
                text.push_str(&format!("\n  and {} more", got.skipped_more));
            }
        }
        Ok(text)
    };
    text(receive.await)
}

async fn describe(State(web): State<Shared>, Path(secret): Path<String>) -> ApiResult {
    let link = find(&web, &secret)?;
    Ok(Json(json!({
        "server": web.app.config.server_name, "name": link.name, "once": link.once,
        "expires_at": link.expires_at, "chunk": CHUNK_SIZE, "piece": CHUNK_SIZE * PIECE_CHUNKS,
    })))
}

#[derive(Deserialize)]
struct NewFile {
    path: String,
    size: u64,
    /// Milliseconds, as browsers know it.
    mtime: i64,
}

async fn start_file(
    State(web): State<Shared>,
    Path(secret): Path<String>,
    Json(r): Json<NewFile>,
) -> ApiResult {
    let link = find(&web, &secret)?;
    let mtime = r.mtime.saturating_mul(1_000_000);
    let started = web
        .app
        .db
        .run(move |c| uploads::start(c, &link, &r.path, r.size, mtime))
        .await
        .map_err(ApiError::of_upload)?;
    Ok(Json(json!({ "file": started.file.to_string(), "next": started.next })))
}

async fn receive_piece(
    State(web): State<Shared>,
    Path((secret, file, index)): Path<(String, String, u64)>,
    body: Body,
) -> ApiResult<Json<Value>> {
    let link = find(&web, &secret)?;
    let file = id(&file)?;
    let _turn = turn(&web).await?;
    let mut source = Source::new(&web.app, body);
    uploads::receive_part(&web.app, &link, file, index, &mut source)
        .await
        .map_err(ApiError::of_upload)?;
    Ok(Json(done()))
}

async fn finish_file(
    State(web): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path((secret, file)): Path<(String, String)>,
) -> ApiResult {
    let link = find(&web, &secret)?;
    let got = uploads::finish(&web.app, &link, id(&file)?).await.map_err(ApiError::of_upload)?;
    log(peer, &link, &got);
    Ok(Json(json!({ "name": got.name })))
}

/// The page sent everything that was chosen.
async fn finish_all(State(web): State<Shared>, Path(secret): Path<String>) -> ApiResult {
    let link = find(&web, &secret)?;
    if link.once {
        web.app.db.tx(|c| uploads::close(c, link.id))?;
    }
    Ok(Json(done()))
}
