//! Dyskova server: keeps the metadata and moves chunks to storage providers.

#[cfg(not(target_os = "linux"))]
compile_error!("dyskova-server supports Linux only");

mod app;
mod auth;
mod chunks;
mod config;
mod db;
mod meta;
mod storage;
#[cfg(test)]
mod tests;
mod transfer;

use anyhow::{Context, Result, bail};
use app::App;
use auth::Role;
use clap::{Parser, Subcommand};
use config::Config;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(name = "dyskova-server", version, about = "Dyskova storage server")]
struct Cli {
    /// Configuration file
    #[arg(long, short, default_value = "/etc/dyskova/server.toml", env = "DYSKOVA_CONFIG")]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server
    Run,
    /// Manage users
    #[command(subcommand)]
    User(UserCommand),
    /// Manage storages
    #[command(subcommand)]
    Storage(StorageCommand),
    /// Manage virtual disks
    #[command(subcommand)]
    Disk(DiskCommand),
    /// Print a one-time code that pairs a device with a user
    Pair { user: String },
    /// Show or change settings
    Settings {
        /// Changes as key=value; the value is JSON, for example trash_days=14
        changes: Vec<String>,
    },
}

#[derive(Subcommand)]
enum UserCommand {
    /// Add a user; the password is read from the terminal or standard input
    Add {
        name: String,
        #[arg(long)]
        admin: bool,
    },
    /// List users
    List,
}

#[derive(Subcommand)]
enum StorageCommand {
    /// Add a storage described by a JSON document read from standard input
    Add { name: String },
    /// Add a storage in a folder on this server
    AddLocal { name: String, path: PathBuf },
    /// List storages
    List,
}

#[derive(Subcommand)]
enum DiskCommand {
    /// Create a virtual disk
    Create {
        name: String,
        #[arg(long)]
        owner: String,
        #[arg(long)]
        storage: String,
        /// Size shown to clients, for example 500G
        #[arg(long, value_parser = parse_size)]
        size: u64,
    },
    /// List virtual disks
    List,
    /// Compare the metadata of a disk with the objects in its storage
    Check {
        name: String,
        /// Also read every chunk and verify its checksum
        #[arg(long)]
        read: bool,
    },
    /// Permanently delete everything in the trash of a disk
    EmptyTrash { name: String },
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

/// Reads a secret without echo, or one line when input is not a terminal.
fn read_secret(prompt: &str) -> Result<String> {
    use std::io::{IsTerminal, stdin};
    if stdin().is_terminal() {
        let first = rpassword::prompt_password(format!("{prompt}: "))?;
        if rpassword::prompt_password("Repeat: ")? != first {
            bail!("the entries do not match");
        }
        return Ok(first);
    }
    let mut line = String::new();
    stdin().read_line(&mut line)?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

/// Commands started by root continue as the owner of the data folder, so they
/// never leave files behind that the service cannot read.
fn drop_root(data_dir: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: these calls take plain integers and no pointers except a null list.
    unsafe {
        if libc::geteuid() != 0 {
            return Ok(());
        }
        let owner = std::fs::metadata(data_dir)
            .with_context(|| format!("data folder {} does not exist", data_dir.display()))?;
        if owner.uid() == 0 {
            return Ok(());
        }
        if libc::setgroups(0, std::ptr::null()) != 0
            || libc::setgid(owner.gid()) != 0
            || libc::setuid(owner.uid()) != 0
        {
            return Err(std::io::Error::last_os_error())
                .context("cannot switch to the service user");
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = Config::load(&cli.config)?;
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("DYSKOVA_LOG")
                .unwrap_or_else(|_| "info,quinn=warn".into()),
        )
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("cannot set up cryptography"))?;
    drop_root(&config.data_dir)?;
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(execute(cli, config))
}

async fn execute(cli: Cli, config: Config) -> Result<()> {
    let app = App::open(config)?;
    match cli.command {
        Command::Run => serve(app).await,
        Command::User(UserCommand::Add { name, admin }) => {
            let password = read_secret("Password")?;
            auth::check_password_rules(&password)?;
            let hash = auth::hash_password(&password)?;
            let role = if admin { Role::Admin } else { Role::User };
            app.db.tx(|c| auth::create_user(c, &name, &hash, role))?;
            println!("user {name} created");
            Ok(())
        }
        Command::User(UserCommand::List) => app.db.read(|c| {
            let mut stmt = c.prepare("SELECT name, role FROM users ORDER BY name")?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                println!("{}\t{}", r.get::<_, String>(0)?, r.get::<_, String>(1)?);
            }
            Ok(())
        }),
        Command::Storage(StorageCommand::Add { name }) => {
            let config = serde_json::from_reader(std::io::stdin().lock())
                .context("the storage description is not valid")?;
            add_storage(&app, &name, &config).await
        }
        Command::Storage(StorageCommand::AddLocal { name, path }) => {
            add_storage(&app, &name, &storage::StorageConfig::Local { path }).await
        }
        Command::Storage(StorageCommand::List) => {
            for (name, kind) in app.db.read(storage::names)? {
                let space = match app.store(&name) {
                    Ok(store) => store.space().await,
                    Err(e) => Err(e),
                };
                let space = match space {
                    Ok(Some(s)) => format!("{} of {} bytes free", s.free, s.total),
                    Ok(None) => "capacity unknown".into(),
                    Err(e) => format!("unavailable: {e:#}"),
                };
                println!("{name}\t{kind}\t{space}");
            }
            Ok(())
        }
        Command::Disk(DiskCommand::Create { name, owner, storage, size }) => {
            app.store(&storage)?;
            let id = app.db.tx(|c| {
                let owner = auth::user_by_name(c, &owner)?;
                meta::create_disk(c, &name, owner, &storage, size)
            })?;
            println!("{id}");
            Ok(())
        }
        Command::Disk(DiskCommand::List) => app.db.read(|c| {
            let mut stmt =
                c.prepare("SELECT id, name, storage, virtual_size FROM disks ORDER BY name")?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let id = dyskova_common::ids::Id(r.get(0)?);
                let (name, storage): (String, String) = (r.get(1)?, r.get(2)?);
                println!("{id}\t{name}\t{storage}\t{}", r.get::<_, i64>(3)?);
            }
            Ok(())
        }),
        Command::Disk(DiskCommand::Check { name, read }) => check_disk(&app, &name, read).await,
        Command::Disk(DiskCommand::EmptyTrash { name }) => {
            let count = app.db.tx(|c| {
                let disk = meta::disk_by_name(c, &name)?;
                meta::trash_empty(c, disk, None)
            })?;
            println!("{count} entries deleted");
            Ok(())
        }
        Command::Pair { user } => {
            let code = app.db.tx(|c| {
                let user = auth::user_by_name(c, &user)?;
                auth::new_pairing_code(c, user, &app.fingerprint())
            })?;
            println!("{code}");
            Ok(())
        }
        Command::Settings { changes } => {
            let mut value = serde_json::to_value(&*app.settings())?;
            for change in &changes {
                let (key, raw) = change.split_once('=').context("use key=value")?;
                let slot = value.get_mut(key).with_context(|| format!("unknown setting {key}"))?;
                *slot = serde_json::from_str(raw)
                    .unwrap_or_else(|_| serde_json::Value::String(raw.to_owned()));
            }
            if !changes.is_empty() {
                app.save_settings(&serde_json::from_value(value.clone())?)?;
            }
            println!("{}", serde_json::to_string_pretty(&value)?);
            Ok(())
        }
    }
}

async fn add_storage(app: &App, name: &str, config: &storage::StorageConfig) -> Result<()> {
    let store = storage::build(config)?;
    storage::probe(&*store).await.context("the storage does not work")?;
    app.db.tx(|c| storage::save(c, name, config))?;
    println!("storage {name} added");
    Ok(())
}

/// Reports chunks that are missing or damaged. Objects without metadata are
/// harmless leftovers, for example of an interrupted upload.
async fn check_disk(app: &App, name: &str, read: bool) -> Result<()> {
    let (disk, chunks) = app.db.read(|c| {
        let disk = meta::disk_by_name(c, name)?;
        Ok((disk, meta::disk_chunks(c, disk)?))
    })?;
    let store = app.store_for_disk(disk)?;
    let objects: std::collections::HashSet<String> =
        store.list(&format!("data/{disk}")).await?.into_iter().collect();
    let mut bad = 0usize;
    for &hash in &chunks {
        if !objects.contains(&chunks::object_key(disk, hash)) {
            println!("missing: {hash}");
            bad += 1;
        } else if read && let Err(e) = chunks::load(app, disk, hash).await {
            println!("damaged: {hash}: {e:#}");
            bad += 1;
        }
    }
    let extra = (objects.len() + bad).saturating_sub(chunks.len());
    println!("{} chunks, {bad} bad, {extra} unreferenced objects", chunks.len());
    if bad > 0 { bail!("the disk has missing or damaged chunks") } else { Ok(()) }
}

async fn serve(app: Arc<App>) -> Result<()> {
    let stop = CancellationToken::new();
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "Dyskova server starting");

    let watcher = app.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if let Err(e) = watcher.reload_settings() {
                tracing::warn!("cannot reload settings: {e:#}");
            }
        }
    });
    let keeper = app.clone();
    tokio::spawn(async move {
        loop {
            let pause = keeper.settings().maintenance_interval_secs;
            tokio::time::sleep(Duration::from_secs(pause)).await;
            if let Err(e) = chunks::maintenance(&keeper).await {
                tracing::error!("maintenance failed: {e:#}");
            }
        }
    });
    let mut transfer = tokio::spawn(transfer::run(app, stop.clone()));

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        result = &mut transfer => return result?,
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    tracing::info!("shutting down");
    stop.cancel();
    transfer.await?
}
