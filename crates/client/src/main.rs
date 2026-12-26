//! Dyskova client: background service and command line tool.

mod backoff;
#[cfg(windows)]
mod cfapi;
mod config;
mod daemon;
#[cfg_attr(windows, allow(dead_code, reason = "files of the folder keep their content themselves"))]
mod engine;
mod error;
#[cfg(windows)]
mod explorer;
#[cfg(windows)]
mod folder;
#[cfg(target_os = "linux")]
mod fuse;
mod ipc;
#[cfg(windows)]
mod placed;
mod relay;
mod remote;
#[cfg_attr(windows, allow(dead_code, reason = "files of the folder keep their content themselves"))]
mod store;
mod sync;
#[cfg(test)]
mod tests;
#[cfg(windows)]
mod windows;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use config::{Config, MountConfig};
use dyskova_common::DEFAULT_TRANSFER_PORT;
use dyskova_common::tls::CipherSuite;
use dyskova_common::transport::TransportKind;
use dyskova_common::tunnel::{self, AccessToken, Target};
use ipc::{Answer, Command as Control};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(name = "dyskova", version, about = "Virtual disk with a small local cache")]
struct Cli {
    /// Data folder with the configuration and the cache
    #[arg(long, env = "DYSKOVA_DATA", global = true)]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the background service in the foreground
    Run {
        /// Write messages to a file in the data folder and stop when standard input ends
        #[cfg(windows)]
        #[arg(long, hide = true)]
        background: bool,
    },
    /// Connect this device to a server with a one-time code
    Pair {
        /// Server address: HOST, HOST:PORT or, for example through a Cloudflare Tunnel, https://HOST
        server: String,
        /// Pairing code; read from standard input when omitted
        code: Option<String>,
        /// Name shown on the server; the host name by default
        #[arg(long)]
        name: Option<String>,
        /// quic or tcp; an address with https:// uses neither
        #[arg(long, default_value = "quic", value_parser = parse_transport)]
        transport: TransportKind,
        #[command(flatten)]
        access: Access,
    },
    /// Let Proxmox VE on this computer reach a Dyskova server over HTTPS, for example
    /// through a Cloudflare Tunnel. The storage in Proxmox then uses the address given
    /// with --listen
    Proxmox {
        /// Address of the web panel, https://HOST
        server: String,
        /// Address on this computer for Proxmox
        #[arg(long, default_value = "127.0.0.1:8007")]
        listen: std::net::SocketAddr,
        #[command(flatten)]
        access: Access,
    },
    /// List the disks this device may use
    Disks,
    /// Manage mounted disks
    #[command(subcommand)]
    Mount(MountCommand),
    /// Show cache usage, pending uploads and problems
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Always keep a file or folder on this device
    Pin { path: PathBuf },
    /// Stop keeping a file or folder on this device
    Unpin { path: PathBuf },
    /// List pinned files and folders
    Pins,
    /// List or restore deleted files
    #[command(subcommand)]
    Trash(TrashCommand),
    /// Wait until all changes are uploaded
    Flush {
        /// Seconds to wait before giving up
        #[arg(long, default_value_t = 600)]
        timeout: u64,
    },
    /// Remove everything from the cache that is stored on the server
    DropCache,
    /// Take all folders out of Explorer; the installer runs this when Dyskova is removed
    #[cfg(windows)]
    #[command(hide = true)]
    Forget,
    /// Change a setting: upload-limit, download-limit (bytes per second, for
    /// example 5M, 0 is unlimited), write-stall (seconds), transport (quic or
    /// tcp), cipher-suites (comma separated) or server (a new address of the same
    /// server: HOST, HOST:PORT or https://HOST)
    Set { key: String, value: String },
}

/// Service token, for servers behind Cloudflare Access.
#[derive(clap::Args)]
struct Access {
    /// Client ID of a service token of Cloudflare Access
    #[arg(long = "access-id", env = "DYSKOVA_ACCESS_ID", requires = "secret")]
    id: Option<String>,
    /// Client secret of the token; better set DYSKOVA_ACCESS_SECRET, which others cannot see
    #[arg(
        long = "access-secret",
        env = "DYSKOVA_ACCESS_SECRET",
        requires = "id",
        hide_env_values = true
    )]
    secret: Option<String>,
}

impl Access {
    fn token(self) -> Option<AccessToken> {
        self.id.zip(self.secret).map(|(id, secret)| AccessToken { id, secret })
    }
}

#[derive(Subcommand)]
enum MountCommand {
    /// Mount a disk now and at every start
    Add {
        disk: String,
        /// Empty or new folder for the files
        #[cfg(not(windows))]
        mountpoint: PathBuf,
        /// Folder for the files; Dyskova\DISK in the folder of the account by default
        #[cfg(windows)]
        mountpoint: Option<PathBuf>,
        /// Maximum size of the local cache, for example 15G
        #[arg(long, value_parser = parse_size, default_value = "15G")]
        cache: u64,
        /// Let other users of this computer access the files (Linux needs
        /// user_allow_other in /etc/fuse.conf for this)
        #[arg(long)]
        allow_other: bool,
    },
    /// Change the cache limit of a mounted disk
    Cache {
        disk: String,
        #[arg(value_parser = parse_size)]
        limit: u64,
    },
    /// Unmount a disk. Its cache is kept until --delete-cache is given
    Remove {
        disk: String,
        /// Delete the local cache; refused while changes wait for upload
        #[arg(long)]
        delete_cache: bool,
    },
    /// List configured disks
    List,
}

#[derive(Subcommand)]
enum TrashCommand {
    List { disk: String },
    Restore { disk: String, id: String },
}

fn parse_transport(text: &str) -> Result<TransportKind, String> {
    match text {
        "quic" => Ok(TransportKind::Quic),
        "tcp" => Ok(TransportKind::Tcp),
        _ => Err("use quic or tcp".into()),
    }
}

/// Adds the usual port unless there is one.
fn full_address(server: &str) -> Result<String> {
    let server = server.trim();
    if tunnel::is_web(server) {
        Target::new(server, None)?;
    } else if !server.contains(':') || server.ends_with(']') {
        return Ok(format!("{server}:{DEFAULT_TRANSFER_PORT}"));
    }
    Ok(server.to_owned())
}

/// Parses sizes such as `500G`, `15GB`, `100MiB` (powers of 1024).
fn parse_size(text: &str) -> Result<u64, String> {
    let text = text.trim();
    let digits = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    let number: u64 = text[..digits].parse().map_err(|_| format!("invalid size {text:?}"))?;
    let shift = match text[digits..].trim().to_ascii_uppercase().as_str() {
        "" | "B" => 0,
        "K" | "KB" | "KIB" => 10,
        "M" | "MB" | "MIB" => 20,
        "G" | "GB" | "GIB" => 30,
        "T" | "TB" | "TIB" => 40,
        _ => return Err(format!("invalid size {text:?}")),
    };
    number.checked_mul(1 << shift).ok_or_else(|| "the size is too large".into())
}

fn human(n: u64) -> String {
    let (mut value, mut unit) = (n as f64, "B");
    for next in ["KiB", "MiB", "GiB", "TiB"] {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = next;
    }
    if unit == "B" { format!("{n} B") } else { format!("{value:.1} {unit}") }
}

fn host_name() -> String {
    let from_env = std::env::var("COMPUTERNAME").ok();
    from_env
        .or_else(|| std::fs::read_to_string("/proc/sys/kernel/hostname").ok())
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "device".into())
}

/// Resolves a path without touching the disk itself, so symbolic links on it
/// can be pinned as well.
fn absolute(path: &Path) -> Result<PathBuf> {
    Ok(std::path::absolute(path)?)
}

fn log_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_env("DYSKOVA_LOG")
        .unwrap_or_else(|_| "info,quinn=warn,fuser=error".into())
}

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        // Blocking file access must not starve network tasks on small machines.
        .worker_threads(std::thread::available_parallelism().map_or(4, |n| n.get().max(4)))
        .enable_all()
        .build()
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let dir = cli.data_dir.unwrap_or_else(config::default_data_dir);
    #[cfg(windows)]
    if matches!(cli.command, Command::Run { background: true }) {
        // Started without a console, so the messages go to a file.
        let log = open_log(&dir)?;
        tracing_subscriber::fmt()
            .with_env_filter(log_filter())
            .with_writer(std::sync::Mutex::new(log))
            .with_ansi(false)
            .init();
        return runtime()?.block_on(execute(cli.command, dir)).inspect_err(|e| {
            tracing::error!("stopped: {e:#}");
        });
    }
    tracing_subscriber::fmt()
        .with_env_filter(log_filter())
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    runtime()?.block_on(execute(cli.command, dir))
}

/// Opens `client.log`. A large file from earlier runs is kept as `client.old.log`.
#[cfg(windows)]
fn open_log(dir: &Path) -> Result<std::fs::File> {
    config::create_data_dir(dir)?;
    let path = dir.join("client.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 5 << 20) {
        std::fs::rename(&path, dir.join("client.old.log"))?;
    }
    Ok(std::fs::OpenOptions::new().create(true).append(true).open(path)?)
}

async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

async fn control(dir: &Path, command: Control) -> Result<Answer> {
    match ipc::send(dir, &command).await? {
        Answer::Failed { message } => bail!("{message}"),
        other => Ok(other),
    }
}

async fn done(dir: &Path, command: Control) -> Result<()> {
    if let Answer::Done { message } = control(dir, command).await? {
        println!("{message}");
    }
    Ok(())
}

/// Saves the configuration and lets a running service apply it.
async fn apply(dir: &Path, config: &Config) -> Result<()> {
    config.save(dir)?;
    if ipc::running(dir).await {
        control(dir, Control::Reload).await?;
    } else {
        println!("saved; start the service to apply the change");
    }
    Ok(())
}

async fn execute(command: Command, dir: PathBuf) -> Result<()> {
    match command {
        Command::Run { .. } => {
            let stop = CancellationToken::new();
            #[cfg(windows)]
            if matches!(command, Command::Run { background: true }) {
                // The program that started this one holds the other end.
                let trigger = stop.clone();
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
                    trigger.cancel();
                });
            }
            let trigger = stop.clone();
            tokio::spawn(async move {
                wait_for_signal().await;
                trigger.cancel();
            });
            daemon::run(dir, stop).await
        }
        Command::Pair { server, code, name, transport, access } => {
            let address = full_address(&server)?;
            let mut config = Config::load(&dir)?;
            if config.server.is_some() && !config.mounts.is_empty() {
                bail!("this device is already paired; remove its mounts before pairing again");
            }
            // The code works only once, so find out now whether the result can be kept.
            config.save(&dir)?;
            let code = match code {
                Some(c) => c,
                None => {
                    eprintln!("Pairing code: ");
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line)?;
                    line
                }
            };
            let name = name.unwrap_or_else(host_name);
            let access = access.token();
            let suites = &CipherSuite::ALL;
            let paired =
                remote::pair(&address, &code, &name, transport, suites, access.as_ref()).await?;
            config.server = Some(paired);
            apply(&dir, &config).await?;
            println!("paired with {address} as {name}");
            Ok(())
        }
        Command::Proxmox { server, listen, access } => {
            let target = Target::new(&server, access.token())?;
            tokio::select! {
                result = relay::run(target, listen) => result,
                () = wait_for_signal() => Ok(()),
            }
        }
        Command::Disks => {
            let config = Config::load(&dir)?;
            let remote = remote::Remote::new(config.server()?.clone(), 0, 0);
            for d in remote.disks().await? {
                println!("{}\t{} of {} used", d.name, human(d.used), human(d.virtual_size));
            }
            Ok(())
        }
        Command::Mount(command) => mount(command, &dir).await,
        Command::Status { json } => {
            let Answer::Status { disks, .. } = control(&dir, Control::Status).await? else {
                bail!("unexpected answer")
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&disks)?);
            } else {
                disks.iter().for_each(print_status);
            }
            Ok(())
        }
        Command::Pin { path } => {
            done(&dir, Control::Pin { path: absolute(&path)?, pin: true }).await
        }
        Command::Unpin { path } => {
            done(&dir, Control::Pin { path: absolute(&path)?, pin: false }).await
        }
        Command::Pins => {
            if let Answer::Paths { paths } = control(&dir, Control::Pins).await? {
                paths.iter().for_each(|p| println!("{p}"));
            }
            Ok(())
        }
        Command::Trash(TrashCommand::List { disk }) => {
            if let Answer::Trash { entries } = control(&dir, Control::Trash { disk }).await? {
                let now = dyskova_common::now_secs();
                for e in entries {
                    let days = (e.expires_at - now).max(0) / 86_400;
                    println!("{}\t{}\t{} days left\t{}", e.id, human(e.size), days, e.path);
                }
            }
            Ok(())
        }
        Command::Trash(TrashCommand::Restore { disk, id }) => {
            done(&dir, Control::Restore { disk, id }).await
        }
        Command::Flush { timeout } => done(&dir, Control::Flush { timeout_secs: timeout }).await,
        #[cfg(windows)]
        Command::Forget => {
            for mount in Config::load(&dir)?.mounts {
                if cfapi::sync_root(&mount.mountpoint).is_some() {
                    folder::Mounted::forget(&mount.mountpoint)?;
                }
            }
            Ok(())
        }
        Command::DropCache => done(&dir, Control::DropCache).await,
        Command::Set { key, value } => {
            let mut config = Config::load(&dir)?;
            let size = || parse_size(&value).map_err(anyhow::Error::msg);
            match key.as_str() {
                "upload-limit" => config.upload_limit = size()?,
                "download-limit" => config.download_limit = size()?,
                "write-stall" => config.write_stall_secs = Some(value.parse()?),
                "server" => {
                    let server = config.server.as_mut().context("pair this device first")?;
                    server.address = full_address(&value)?;
                    server.transport = match tunnel::is_web(&server.address) {
                        true => TransportKind::Web,
                        false if server.transport == TransportKind::Web => TransportKind::Quic,
                        false => server.transport,
                    };
                }
                "transport" | "cipher-suites" => {
                    let server = config.server.as_mut().context("pair this device first")?;
                    if key == "transport" {
                        if tunnel::is_web(&server.address) {
                            bail!("an address with https:// has no other transport");
                        }
                        server.transport = parse_transport(&value).map_err(anyhow::Error::msg)?;
                    } else {
                        let names: Vec<_> = value.split(',').map(str::trim).collect();
                        server.cipher_suites = serde_json::from_value(serde_json::json!(names))
                            .context("unknown cipher suite")?;
                    }
                }
                _ => bail!("unknown setting {key:?}, see `dyskova set --help`"),
            }
            apply(&dir, &config).await
        }
    }
}

async fn mount(command: MountCommand, dir: &Path) -> Result<()> {
    let mut config = Config::load(dir)?;
    let find = |config: &Config, name: &str| {
        config
            .mounts
            .iter()
            .position(|m| m.name.eq_ignore_ascii_case(name) || m.mountpoint == Path::new(name))
            .with_context(|| format!("disk {name:?} is not configured"))
    };
    match command {
        MountCommand::Add { disk, mountpoint, cache, allow_other } => {
            if cache < store::MIN_CACHE {
                bail!("the cache needs at least {}", human(store::MIN_CACHE));
            }
            let remote = remote::Remote::new(config.server()?.clone(), 0, 0);
            let found = remote.disks().await?;
            let found = found
                .into_iter()
                .find(|d| d.name.eq_ignore_ascii_case(&disk))
                .with_context(|| format!("the server has no disk {disk:?} for this device"))?;
            #[cfg(windows)]
            let mountpoint = match mountpoint {
                Some(path) => path,
                None => folder::default_place(&found.name)?,
            };
            let mountpoint = absolute(&mountpoint)?;
            #[cfg(windows)]
            folder::check_place(&mountpoint, dir)?;
            config.add_mount(MountConfig {
                disk: found.id,
                name: found.name,
                mountpoint,
                cache_limit: cache,
                allow_other,
            })?;
            apply(dir, &config).await
        }
        MountCommand::Cache { disk, limit } => {
            if limit < store::MIN_CACHE {
                bail!("the cache needs at least {}", human(store::MIN_CACHE));
            }
            let at = find(&config, &disk)?;
            config.mounts[at].cache_limit = limit;
            apply(dir, &config).await
        }
        MountCommand::Remove { disk, delete_cache } => {
            let at = find(&config, &disk)?;
            let removed = config.mounts.remove(at);
            apply(dir, &config).await?;
            #[cfg(windows)]
            if cfapi::sync_root(&removed.mountpoint).is_some() {
                folder::Mounted::forget(&removed.mountpoint)?;
            }
            let cache = dir.join("disks").join(removed.disk.to_string());
            if delete_cache && cache.exists() {
                let store = store::Store::open(&cache, removed.cache_limit)?;
                let (ops, bytes) = {
                    let i = store.lock();
                    (i.op_count()?, i.pending_bytes())
                };
                if ops > 0 || bytes > 0 {
                    bail!(
                        "{ops} changes ({}) are not uploaded yet; the cache was kept. Mount the \
                         disk again and run `dyskova flush`",
                        human(bytes)
                    );
                }
                drop(store);
                std::fs::remove_dir_all(&cache)?;
            }
            Ok(())
        }
        MountCommand::List => {
            for m in &config.mounts {
                println!("{}\t{}\tcache {}", m.name, m.mountpoint.display(), human(m.cache_limit));
            }
            Ok(())
        }
    }
}

fn print_status(d: &ipc::DiskStatus) {
    let s = &d.stats;
    let reads = s.hits + s.misses;
    let state = match (d.mounted, d.online) {
        (false, _) => "not mounted",
        (true, true) => "online",
        (true, false) => "offline",
    };
    println!("{} at {} ({state})", d.name, d.mountpoint.display());
    if !d.mounted {
        println!("  problem  {}", d.problem.as_deref().unwrap_or("the mount was removed"));
        return;
    }
    println!("  disk     {} of {}", human(d.used), human(d.virtual_size));
    println!(
        "  cache    {} of {}, {} pinned",
        human(s.cache_used),
        human(s.cache_limit),
        human(s.pinned_bytes)
    );
    if reads > 0 {
        println!("  hit rate {:.1} %", s.hits as f64 * 100.0 / reads as f64);
    }
    println!("  pending  {} changes, {}", s.pending_ops, human(s.pending_bytes));
    if let Some(p) = &d.problem {
        println!("  problem  {p}");
    }
    for (_, text) in d.problems.iter().rev().take(5) {
        println!("  note     {text}");
    }
}
