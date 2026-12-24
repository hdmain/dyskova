//! Control channel between the command line tool and the running service.

use anyhow::{Context, Result, bail};
use dyskova_common::proto::{ClientStats, TrashEntry};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    Status,
    /// Applies changes of the configuration file.
    Reload,
    Pin {
        path: PathBuf,
        pin: bool,
    },
    Pins,
    Trash {
        disk: String,
    },
    Restore {
        disk: String,
        id: String,
    },
    Flush {
        timeout_secs: u64,
    },
    DropCache,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Answer {
    Done { message: String },
    Failed { message: String },
    Status { paired: bool, disks: Vec<DiskStatus> },
    Paths { paths: Vec<String> },
    Trash { entries: Vec<TrashEntry> },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DiskStatus {
    pub name: String,
    pub mountpoint: PathBuf,
    pub mounted: bool,
    pub online: bool,
    pub problem: Option<String>,
    pub virtual_size: u64,
    pub used: u64,
    /// Bytes of files that are being downloaded, as far as they are missing.
    pub receiving: u64,
    pub stats: ClientStats,
    /// Time in seconds and text of past problems, oldest first.
    pub problems: Vec<(i64, String)>,
}

/// Something that executes commands.
pub trait Handler: Send + Sync + 'static {
    fn handle(&self, command: Command) -> impl Future<Output = Answer> + Send;
}

async fn serve_one<S, H>(stream: S, handler: &H) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
    H: Handler,
{
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await?;
    let answer = match serde_json::from_str(&line) {
        Ok(command) => handler.handle(command).await,
        Err(e) => Answer::Failed { message: format!("invalid command: {e}") },
    };
    let mut text = serde_json::to_string(&answer)?;
    text.push('\n');
    stream.write_all(text.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    command: &Command,
) -> Result<Answer> {
    let mut stream = BufReader::new(stream);
    let mut text = serde_json::to_string(command)?;
    text.push('\n');
    stream.write_all(text.as_bytes()).await?;
    stream.flush().await?;
    let mut line = String::new();
    stream.read_line(&mut line).await?;
    if line.is_empty() {
        bail!("the service closed the connection");
    }
    Ok(serde_json::from_str(&line)?)
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;

    fn path(dir: &Path) -> PathBuf {
        dir.join("control.sock")
    }

    pub async fn serve<H: Handler>(dir: &Path, handler: Arc<H>) -> Result<()> {
        let path = path(dir);
        if tokio::net::UnixStream::connect(&path).await.is_ok() {
            bail!("the Dyskova service is already running for {}", dir.display());
        }
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        loop {
            let (stream, _) = listener.accept().await?;
            let handler = handler.clone();
            tokio::spawn(async move {
                if let Err(e) = serve_one(stream, &*handler).await {
                    tracing::debug!("control connection failed: {e:#}");
                }
            });
        }
    }

    pub async fn connect(dir: &Path) -> std::io::Result<tokio::net::UnixStream> {
        tokio::net::UnixStream::connect(path(dir)).await
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::sync::Arc;
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, ServerOptions};

    /// The data folder is part of the name, so test instances do not collide.
    fn name(dir: &Path) -> String {
        let id = dyskova_common::ids::ChunkHash::of(dir.as_os_str().as_encoded_bytes());
        format!(r"\\.\pipe\dyskova-{}", &id.to_string()[..16])
    }

    pub async fn serve<H: Handler>(dir: &Path, handler: Arc<H>) -> Result<()> {
        let name = name(dir);
        // The default permissions let only the account of the service and
        // administrators send commands.
        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&name)
            .context("the Dyskova service is already running")?;
        loop {
            server.connect().await?;
            let next = ServerOptions::new().reject_remote_clients(true).create(&name)?;
            let stream = std::mem::replace(&mut server, next);
            let handler = handler.clone();
            tokio::spawn(async move {
                if let Err(e) = serve_one(stream, &*handler).await {
                    tracing::debug!("control connection failed: {e:#}");
                }
            });
        }
    }

    pub async fn connect(dir: &Path) -> std::io::Result<NamedPipeClient> {
        const PIPE_BUSY: i32 = 231;
        let name = name(dir);
        for _ in 0..50 {
            match ClientOptions::new().open(&name) {
                Err(e) if e.raw_os_error() == Some(PIPE_BUSY) => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                other => return other,
            }
        }
        Err(std::io::ErrorKind::TimedOut.into())
    }
}

pub use platform::serve;

/// Sends a command to the running service.
pub async fn send(dir: &Path, command: &Command) -> Result<Answer> {
    let stream = platform::connect(dir).await.context(
        "cannot reach the Dyskova service; is it running and are you allowed to use it?",
    )?;
    exchange(stream, command).await
}

/// Whether a service is running for this data folder.
pub async fn running(dir: &Path) -> bool {
    platform::connect(dir).await.is_ok()
}
