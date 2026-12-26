//! Web panel: HTTPS server, sessions and access control.

mod api;
pub(crate) mod limit;
pub mod proxmox;
pub mod setup;
#[cfg(test)]
mod tests;
mod tunnel;
pub mod upload;

use crate::app::App;
use crate::auth::{self, Role};
use anyhow::{Context, Result};
use axum::extract::{FromRequestParts, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header, request::Parts};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use dyskova_common::ids::Id;
use dyskova_common::random_bytes;
use parking_lot::Mutex;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use tokio_util::sync::CancellationToken;

const COOKIE: &str = "__Host-dyskova";
const CSRF_HEADER: &str = "x-dyskova-csrf";
const IDLE: Duration = Duration::from_secs(3600);
const LIFETIME: Duration = Duration::from_secs(12 * 3600);

struct Session {
    user: Id,
    csrf: String,
    created: Instant,
    used: Instant,
}

/// State of the panel. Sessions are kept in memory: a restart signs people out.
pub struct Web {
    pub app: Arc<App>,
    sessions: Mutex<HashMap<[u8; 32], Session>>,
    limiter: limit::LoginLimiter,
    /// Password hashing needs a lot of memory, so only a few run at a time.
    hashing: tokio::sync::Semaphore,
    setup: tokio::sync::Mutex<Option<setup::Pending>>,
    /// Second factors that were generated but not confirmed yet.
    new_totp: Mutex<HashMap<Id, Vec<u8>>>,
    /// Limits the connections of devices and Proxmox through this port.
    tunnels: Arc<tokio::sync::Semaphore>,
    /// Limits the transfers through upload links.
    uploads: tokio::sync::Semaphore,
    stop: CancellationToken,
}

type Shared = Arc<Web>;

/// An error shown to the person using the panel.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
    retry_after: Option<u64>,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self { status, message: message.into(), retry_after: None }
    }

    fn bad(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    fn not_found(what: &str) -> Self {
        Self::new(StatusCode::NOT_FOUND, format!("{what} does not exist"))
    }

    fn too_many(wait: u64) -> Self {
        let message = format!("too many failed attempts, try again in {wait} seconds");
        Self { retry_after: Some(wait), ..Self::new(StatusCode::TOO_MANY_REQUESTS, message) }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        // Without an explanation of our own the error is not the person's fault.
        if e.chain().count() == 1 && (e.is::<rusqlite::Error>() || e.is::<std::io::Error>()) {
            tracing::error!("web request failed: {e:#}");
            let message = "internal error, see the log";
            return Self::new(StatusCode::INTERNAL_SERVER_ERROR, message);
        }
        tracing::debug!("web request refused: {e:#}");
        Self::bad(e.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Json(serde_json::json!({ "error": self.message }));
        let mut response = (self.status, body).into_response();
        if let Some(wait) = self.retry_after {
            response.headers_mut().insert(header::RETRY_AFTER, wait.into());
        }
        response
    }
}

type ApiResult<T = Json<serde_json::Value>> = Result<T, ApiError>;

/// The person who sent a request.
#[derive(Clone, Debug)]
pub struct User {
    pub id: Id,
    pub name: String,
    pub role: Role,
    pub has_totp: bool,
    csrf: String,
}

/// Like [`User`], but only administrators get through.
pub struct Admin(pub User);

fn token_of(headers: &HeaderMap) -> Option<[u8; 32]> {
    let mut token = [0u8; 32];
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|v| {
            v.split(';').find_map(|c| {
                let (name, value) = c.trim().split_once('=')?;
                (name == COOKIE).then_some(value)
            })
        })
        .and_then(|v| hex::decode_to_slice(v, &mut token).ok())
        .map(|()| token)
}

impl Web {
    fn new(app: Arc<App>, stop: CancellationToken) -> Shared {
        Arc::new(Self {
            app,
            sessions: Mutex::default(),
            limiter: limit::LoginLimiter::default(),
            hashing: tokio::sync::Semaphore::new(2),
            setup: tokio::sync::Mutex::default(),
            new_totp: Mutex::default(),
            tunnels: Arc::new(tokio::sync::Semaphore::new(1024)),
            uploads: tokio::sync::Semaphore::new(16),
            stop,
        })
    }

    /// Looks up the person of a session. Their role is read from the database
    /// every time, so changes take effect immediately.
    fn user(&self, headers: &HeaderMap) -> ApiResult<Option<User>> {
        let Some(token) = token_of(headers) else { return Ok(None) };
        // Only the hash is kept, and looking it up reveals nothing by timing.
        let key = *blake3::hash(&token).as_bytes();
        let (id, csrf) = {
            let mut sessions = self.sessions.lock();
            sessions.retain(|_, s| s.used.elapsed() < IDLE && s.created.elapsed() < LIFETIME);
            let Some(s) = sessions.get_mut(&key) else { return Ok(None) };
            s.used = Instant::now();
            (s.user, s.csrf.clone())
        };
        let account = self.app.db.read(|c| auth::account(c, id))?;
        Ok(account.filter(|a| !a.disabled).map(|a| User {
            id,
            name: a.name,
            role: a.role,
            has_totp: a.totp_secret.is_some(),
            csrf,
        }))
    }

    /// Starts a session and returns its cookie.
    fn sign_in(&self, user: Id) -> HeaderValue {
        let token = random_bytes::<32>();
        let now = Instant::now();
        self.sessions.lock().insert(
            *blake3::hash(&token).as_bytes(),
            Session { user, csrf: hex::encode(random_bytes::<16>()), created: now, used: now },
        );
        let cookie =
            format!("{COOKIE}={}; Path=/; Secure; HttpOnly; SameSite=Strict", hex::encode(token));
        HeaderValue::from_str(&cookie).expect("hex is a valid header value")
    }

    fn sign_out(&self, headers: &HeaderMap) {
        if let Some(token) = token_of(headers) {
            self.sessions.lock().remove(blake3::hash(&token).as_bytes());
        }
    }

    /// Ends all sessions of a person, except the one that sent `keep`.
    fn end_sessions(&self, user: Id, keep: Option<&HeaderMap>) {
        let keep = keep.and_then(token_of).map(|t| *blake3::hash(&t).as_bytes());
        self.sessions.lock().retain(|k, s| s.user != user || Some(*k) == keep);
    }
}

impl FromRequestParts<Shared> for User {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, web: &Shared) -> Result<Self, ApiError> {
        let user = web
            .user(&parts.headers)?
            .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "sign in first"))?;
        if parts.method != Method::GET {
            let sent = parts.headers.get(CSRF_HEADER).map(HeaderValue::as_bytes);
            if !sent.is_some_and(|s| s.ct_eq(user.csrf.as_bytes()).into()) {
                return Err(ApiError::new(StatusCode::FORBIDDEN, "reload the page and try again"));
            }
        }
        Ok(user)
    }
}

impl FromRequestParts<Shared> for Admin {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, web: &Shared) -> Result<Self, ApiError> {
        let user = User::from_request_parts(parts, web).await?;
        if user.role != Role::Admin {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "only administrators may do this"));
        }
        Ok(Self(user))
    }
}

async fn add_headers(State(custom_cert): State<bool>, request: Request, next: Next) -> Response {
    let is_api = request.uri().path().starts_with("/api/");
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    let mut set = |name, value| headers.insert(name, HeaderValue::from_static(value));
    set(
        header::CONTENT_SECURITY_POLICY,
        "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
         connect-src 'self'; form-action 'none'; base-uri 'none'; frame-ancestors 'none'",
    );
    set(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(header::X_FRAME_OPTIONS, "DENY");
    set(header::REFERRER_POLICY, "no-referrer");
    set(header::CACHE_CONTROL, if is_api { "no-store" } else { "no-cache" });
    if custom_cert {
        set(header::STRICT_TRANSPORT_SECURITY, "max-age=31536000");
    }
    response
}

fn asset(kind: &'static str, body: &'static str) -> axum::routing::MethodRouter<Shared> {
    get(move || async move { ([(header::CONTENT_TYPE, kind)], body) })
}

fn router(web: Shared, custom_cert: bool) -> Router {
    let app = web.app.clone();
    let page = || asset("text/html; charset=utf-8", include_str!("../../assets/index.html"));
    Router::new()
        .route("/", page())
        .route("/app.js", asset("text/javascript", include_str!("../../assets/app.js")))
        .route("/style.css", asset("text/css", include_str!("../../assets/style.css")))
        .route("/logo.svg", asset("image/svg+xml", include_str!("../../assets/logo.svg")))
        .route("/send.js", asset("text/javascript", include_str!("../../assets/send.js")))
        .merge(upload::public_routes(include_str!("../../assets/send.html")))
        .nest(
            "/api",
            api::routes().merge(setup::routes()).merge(proxmox::routes()).merge(upload::routes()),
        )
        .route("/tunnel/{service}", get(tunnel::open))
        .fallback(|| async { ApiError::not_found("this page") })
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024))
        .layer(axum::middleware::from_fn_with_state(custom_cert, add_headers))
        .layer(axum::middleware::from_fn_with_state(app, tunnel::find_visitor))
        .with_state(web)
}

/// Certificate chain and key of the panel, and whether they are not our own.
fn identity(app: &App) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>, bool)> {
    let custom = app.config.web_cert.as_ref().zip(app.config.web_key.as_ref());
    Ok(match custom {
        Some((cert, key)) => (
            CertificateDer::pem_file_iter(cert)
                .and_then(Iterator::collect::<Result<Vec<_>, _>>)
                .with_context(|| format!("cannot read {}", cert.display()))?,
            PrivateKeyDer::from_pem_file(key)
                .with_context(|| format!("cannot read {}", key.display()))?,
            true,
        ),
        None => (vec![app.cert.clone()], app.tls_key(), false),
    })
}

/// SHA-256 of the certificate, written as Proxmox expects it.
fn fingerprint(app: &App) -> Result<String> {
    let (chain, ..) = identity(app)?;
    let digest = dyskova_common::tls::fingerprint(chain.first().context("no certificate")?);
    Ok(digest.map(|b| format!("{b:02x}")).join(":"))
}

/// TLS for the panel and for Proxmox, and whether the certificate is not our own.
pub fn tls_config(app: &App, protocols: &[&[u8]]) -> Result<(rustls::ServerConfig, bool)> {
    let (chain, key, custom) = identity(app)?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .context("the certificate of the web panel is not usable")?;
    tls.alpn_protocols = protocols.iter().map(|p| p.to_vec()).collect();
    Ok((tls, custom))
}

pub async fn run(app: Arc<App>, stop: CancellationToken) -> Result<()> {
    let addr = app.config.web_listen;
    let (tls, custom_cert) = tls_config(&app, &[b"h2", b"http/1.1"])?;
    let web = Web::new(app, stop.clone());
    setup::announce(&web.app)?;
    let handle = axum_server::Handle::new();
    let server = axum_server::bind_rustls(
        addr,
        axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(tls)),
    )
    .handle(handle.clone())
    .serve(router(web, custom_cert).into_make_service_with_connect_info::<SocketAddr>());
    tracing::info!("web panel on https://{addr}");
    tokio::spawn(async move {
        stop.cancelled().await;
        handle.graceful_shutdown(Some(Duration::from_secs(3)));
    });
    server.await.with_context(|| format!("the web panel cannot use {addr}"))
}
