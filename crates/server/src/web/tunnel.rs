//! Devices and Proxmox behind a proxy that only passes HTTPS, such as a Cloudflare Tunnel.

use super::{ApiError, ApiResult, Shared};
use crate::app::App;
use crate::config::Settings;
use crate::{pbs, transfer};
use axum::body::Body;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use dyskova_common::tunnel::{self, PROXMOX, TRANSFER};
use hyper_util::rt::TokioIo;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

const VISITOR: &str = "cf-connecting-ip";

/// Replaces the address of a proxy on this computer by the one it reports, so that the
/// login limits and the logs mean the visitor and not the proxy.
pub async fn find_visitor(
    State(app): State<Arc<App>>,
    mut request: Request,
    next: Next,
) -> Response {
    let reported = visitor(request.headers());
    if let Some(ConnectInfo(peer)) = request.extensions_mut().get_mut::<ConnectInfo<SocketAddr>>()
        && app.config.trusted_proxies.contains(&peer.ip().to_canonical())
        && let Some(ip) = reported
    {
        peer.set_ip(ip);
    }
    next.run(request).await
}

fn visitor(headers: &HeaderMap) -> Option<IpAddr> {
    headers.get(VISITOR)?.to_str().ok()?.trim().parse().ok()
}

fn offered(settings: &Settings, service: &str) -> bool {
    match service {
        TRANSFER => settings.web,
        PROXMOX => settings.web && settings.pbs,
        _ => false,
    }
}

/// Returns when a service that was offered is turned off or gets other rules.
async fn turned_off(app: &App, service: &str) {
    let mut settings = app.watch_settings();
    let suites = settings.borrow_and_update().cipher_suites.clone();
    loop {
        let now = settings.borrow_and_update().clone();
        if !offered(&now, service) || now.cipher_suites != suites {
            return;
        }
        if settings.changed().await.is_err() {
            return;
        }
    }
}

pub async fn open(
    State(web): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(service): Path<String>,
    mut request: Request,
) -> ApiResult<Response> {
    if !offered(&web.app.settings(), &service) {
        return Err(ApiError::not_found("this service"));
    }
    let headers = request.headers();
    let wanted = headers
        .get(header::UPGRADE)
        .is_some_and(|v| v.to_str().is_ok_and(|v| v.eq_ignore_ascii_case("websocket")));
    let Some(key) = headers.get(header::SEC_WEBSOCKET_KEY).filter(|_| wanted) else {
        return Err(ApiError::bad("only for programs of Dyskova, and only over WebSocket"));
    };
    let accept = tunnel::accept_key(key.as_bytes());
    let Ok(permit) = web.tunnels.clone().try_acquire_owned() else {
        return Err(ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "too many connections"));
    };
    let upgrade = hyper::upgrade::on(&mut request);
    let stop = web.stop.child_token();
    tokio::spawn(async move {
        let _permit = permit;
        let _end = stop.clone().drop_guard();
        let io = match upgrade.await {
            Ok(io) => tunnel::accept(TokioIo::new(io)).await,
            Err(e) => return tracing::debug!(%peer, "WebSocket failed: {e}"),
        };
        let app = &web.app;
        let serve = async {
            if service == PROXMOX {
                pbs::serve_tunnel(app, io, peer).await
            } else {
                transfer::serve_tunnel(app, io, peer, stop.clone()).await
            }
        };
        tokio::select! {
            result = serve => if let Err(e) = result {
                tracing::debug!(%peer, "connection through the web port failed: {e:#}");
            },
            () = stop.cancelled() => {}
            () = turned_off(app, &service) => {}
        }
    });
    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_ACCEPT, accept)
        .body(Body::empty())
        .map_err(|e| anyhow::Error::from(e).into())
}
