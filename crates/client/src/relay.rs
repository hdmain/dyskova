//! Lets Proxmox VE reach a Dyskova server that is only available over HTTPS.
//!
//! Proxmox switches from HTTP to a protocol of its own, which proxies such as Cloudflare do
//! not pass. This relay puts its connections into a WebSocket. It sees only encrypted data:
//! Proxmox checks the fingerprint of the server and signs in by itself.

use anyhow::{Context, Result};
use dyskova_common::tunnel::{PROXMOX, Target};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

pub async fn run(target: Target, listen: SocketAddr) -> Result<()> {
    let listener =
        TcpListener::bind(listen).await.with_context(|| format!("cannot listen on {listen}"))?;
    tracing::info!("Proxmox can use the server {listen}");
    let target = Arc::new(target);
    loop {
        let (mut tcp, _) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                tracing::warn!("cannot accept a connection: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let target = target.clone();
        tokio::spawn(async move {
            let _ = tcp.set_nodelay(true);
            match target.open(PROXMOX, None).await {
                Ok(mut tunnel) => {
                    let _ = tokio::io::copy_bidirectional(&mut tcp, &mut tunnel).await;
                }
                Err(e) => tracing::warn!("{e:#}"),
            }
        });
    }
}
