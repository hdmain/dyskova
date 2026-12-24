//! Lets the command line tool talk to the running service, for example to
//! unlock it. Only the service user and root can reach the socket.

use crate::app::App;
use crate::vault::Secret;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Command {
    Unlock { secret: String, recovery: bool },
}

#[derive(Serialize, Deserialize)]
struct Answer {
    error: Option<String>,
}

fn socket(dir: &Path) -> PathBuf {
    dir.join("control.sock")
}

pub async fn serve(app: Arc<App>) -> Result<()> {
    let path = socket(&app.config.data_dir);
    // The server lock guarantees that no other instance uses it.
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).context("cannot create the control socket")?;
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    loop {
        let (stream, _) = listener.accept().await?;
        let app = app.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(&app, stream).await {
                tracing::debug!("control connection: {e:#}");
            }
        });
    }
}

async fn handle(app: &Arc<App>, mut stream: UnixStream) -> Result<()> {
    let mut line = String::new();
    BufReader::new((&mut stream).take(8192)).read_line(&mut line).await?;
    let result = match serde_json::from_str(&line)? {
        Command::Unlock { secret, recovery } => {
            let (app, secret) = (app.clone(), Secret::new(secret, recovery));
            tokio::task::spawn_blocking(move || app.unlock(&secret)).await?
        }
    };
    let answer = Answer { error: result.err().map(|e| format!("{e:#}")) };
    let mut text = serde_json::to_string(&answer)?;
    text.push('\n');
    Ok(stream.write_all(text.as_bytes()).await?)
}

pub async fn send(dir: &Path, command: &Command) -> Result<()> {
    let mut stream =
        UnixStream::connect(socket(dir)).await.context("the Dyskova service is not running")?;
    let mut text = serde_json::to_string(command)?;
    text.push('\n');
    stream.write_all(text.as_bytes()).await?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).await?;
    match serde_json::from_str::<Answer>(&line)?.error {
        None => Ok(()),
        Some(e) => bail!(e),
    }
}
