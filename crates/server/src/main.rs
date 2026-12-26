//! Dyskova server: keeps the metadata and moves chunks to storage providers.

#[cfg(not(target_os = "linux"))]
compile_error!("dyskova-server supports Linux only");

mod app;
mod auth;
mod backup;
mod chunks;
mod config;
mod control;
mod db;
mod logs;
mod meta;
mod pbs;
mod storage;
#[cfg(test)]
mod tests;
mod transfer;
mod uploads;
mod vault;
mod web;

use anyhow::{Context, Result, bail};
use app::App;
use auth::Role;
use clap::{Parser, Subcommand};
use config::Config;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use storage::StorageConfig;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use vault::{Keystore, Secret, Vault};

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
    /// Manage the encryption key
    #[command(subcommand)]
    Keys(KeysCommand),
    /// Back up the metadata to the storages of the disks, or list the copies
    Backup {
        /// Show the copies in this storage instead of making one
        #[arg(long)]
        list: Option<String>,
    },
    /// Restore the metadata onto a clean installation
    Restore {
        /// JSON file that describes the storage with the backup
        #[arg(long)]
        storage: PathBuf,
        /// Ask for the recovery key instead of the encryption password
        #[arg(long)]
        recovery_key: bool,
        /// Copy to restore instead of the newest one
        #[arg(long)]
        id: Option<String>,
        /// Only show the available copies
        #[arg(long)]
        list: bool,
        /// Do not store the key for automatic start
        #[arg(long)]
        manual_unlock: bool,
    },
    /// Show the code that the web panel asks for at the first start
    SetupCode,
    /// Print a one-time code that pairs a device with a user
    Pair { user: String },
    /// Create a link through which a computer without Dyskova can send files to a disk
    UploadLink {
        disk: String,
        /// Folder on the disk; it is created when something arrives
        #[arg(long, default_value = "Received")]
        folder: String,
        /// How long the link works
        #[arg(long, default_value_t = 24)]
        hours: u32,
        /// Do not close the link after the first transfer
        #[arg(long)]
        many: bool,
        /// Address of this server for the sender
        #[arg(long, default_value = "https://SERVER:8443")]
        address: String,
    },
    /// Show or change settings
    Settings {
        /// Changes as key=value; the value is JSON, for example trash_days=14
        changes: Vec<String>,
    },
}

#[derive(Subcommand)]
enum KeysCommand {
    /// Create the encryption key and show the recovery key once
    Init {
        /// Ask for the password at every start instead of storing the key
        #[arg(long)]
        manual_unlock: bool,
    },
    /// Show whether encryption is set up
    Status,
    /// Unlock the running service
    Unlock {
        #[arg(long)]
        recovery_key: bool,
    },
    /// Set a new encryption password
    ChangePassword {
        /// Authorise the change with the recovery key
        #[arg(long)]
        recovery_key: bool,
    },
    /// Store the key for automatic start, or remove it
    AutoUnlock {
        #[arg(value_parser = ["on", "off"])]
        mode: String,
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
    /// Set a new password for a user, read from the terminal or standard input
    Password { name: String },
    /// Turn off the second factor of a user who lost their phone
    ResetTotp { name: String },
    /// Create an API token with which Proxmox stores backups on the disks of a user
    ProxmoxToken { name: String, token: String },
}

#[derive(Subcommand)]
enum StorageCommand {
    /// Add a storage described by a JSON document read from standard input
    Add { name: String },
    /// Replace the description of a storage, for example with new credentials
    Set { name: String },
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
fn read_secret(prompt: &str, repeat: bool) -> Result<String> {
    use std::io::{IsTerminal, stdin};
    if stdin().is_terminal() {
        let first = rpassword::prompt_password(format!("{prompt}: "))?;
        if repeat && rpassword::prompt_password("Repeat: ")? != first {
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
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("cannot set up cryptography"))?;
    drop_root(&config.data_dir)?;
    // Only the service keeps its log for the panel.
    let logs = match cli.command {
        Command::Run => Some(logs::start(&config.data_dir).context("cannot open the log")?),
        _ => None,
    };
    let filter = tracing_subscriber::EnvFilter::try_from_env("DYSKOVA_LOG")
        .unwrap_or_else(|_| "info,quinn=warn".into());
    let output = tracing_subscriber::fmt::layer().with_writer(std::io::stderr).with_ansi(false);
    tracing_subscriber::registry().with(filter).with(output).with(logs).init();
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(execute(cli, config))
}

/// Makes sure that only one service, or a restore, uses the data folder.
fn lock_server(dir: &Path) -> Result<std::fs::File> {
    let path = dir.join("server.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("cannot use {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => {
            bail!("the Dyskova service is running; stop it first")
        }
        Err(std::fs::TryLockError::Error(e)) => Err(e).context("cannot lock the data folder"),
    }
}

fn read_storage_config(input: impl std::io::Read) -> Result<StorageConfig> {
    serde_json::from_reader(input).context("the storage description is not valid")
}

fn print_backup(id: &str) {
    let at = time::OffsetDateTime::from_unix_timestamp(backup::created_at(id))
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    println!(
        "{id}\t{}",
        at.format(&time::format_description::well_known::Rfc3339).unwrap_or_default()
    );
}

async fn restore(dir: &Path, command: Command) -> Result<()> {
    let Command::Restore { storage, recovery_key, id, list, manual_unlock } = command else {
        bail!("not a restore")
    };
    let file = std::fs::File::open(&storage)
        .with_context(|| format!("cannot read {}", storage.display()))?;
    let config = read_storage_config(file)?;
    if list {
        for id in backup::list(&*backup::open_provider(&config)?).await? {
            print_backup(&id);
        }
        return Ok(());
    }
    let _lock = lock_server(dir)?;
    backup::check_clean(dir)?;
    let prompt = if recovery_key { "Recovery key" } else { "Encryption password" };
    let secret = Secret::new(read_secret(prompt, false)?, recovery_key);
    let options = backup::RestoreOptions { config, id, auto_unlock: !manual_unlock };
    let manifest = backup::restore(dir, &options, &secret).await?;
    let at = time::OffsetDateTime::from_unix_timestamp(manifest.created_at)?
        .format(&time::format_description::well_known::Rfc3339)?;
    println!("restored the metadata of {:?} from {at}", manifest.server_name);
    println!("start the service, then run: dyskova-server disk check NAME");
    Ok(())
}

async fn keys(app: &Arc<App>, command: KeysCommand) -> Result<()> {
    let dir = &app.config.data_dir;
    let load = || Keystore::load(dir)?.context("encryption is not set up yet");
    match command {
        KeysCommand::Init { manual_unlock } => {
            if app.has_keystore() {
                bail!("encryption is already set up");
            }
            let password = read_secret("Encryption password", true)?;
            let (store, vault, recovery) = Keystore::create(&password)?;
            println!("Recovery key, shown only this once:\n\n  {}\n", *recovery);
            println!("Write it down and keep it away from this server. Without it, a");
            println!("forgotten password makes all encrypted data unreadable.");
            use std::io::IsTerminal;
            if std::io::stdin().is_terminal() {
                let typed = rpassword::prompt_password("Type the recovery key to confirm: ")?;
                store.unlock(&Secret::new(typed, true)).context("nothing was saved")?;
            }
            if !manual_unlock {
                vault.save_auto(dir)?;
            }
            store.save(dir)
        }
        KeysCommand::Status => {
            let auto = vault::auto_unlock_path(dir).exists();
            match Keystore::load(dir)? {
                None => println!("encryption is not set up"),
                Some(k) if auto => println!("key {}, automatic unlock", k.id),
                Some(k) => println!("key {}, manual unlock", k.id),
            }
            Ok(())
        }
        KeysCommand::Unlock { recovery_key } => {
            let prompt = if recovery_key { "Recovery key" } else { "Encryption password" };
            let secret = read_secret(prompt, false)?;
            control::send(dir, &control::Command::Unlock { secret, recovery: recovery_key })
                .await?;
            println!("unlocked");
            Ok(())
        }
        KeysCommand::ChangePassword { recovery_key } => {
            let mut store = load()?;
            let prompt = if recovery_key { "Recovery key" } else { "Current password" };
            let vault = store.unlock(&Secret::new(read_secret(prompt, false)?, recovery_key))?;
            store.change_password(&vault, &read_secret("New password", true)?)?;
            store.save(dir)?;
            println!("the password was changed; the next backup uses it");
            Ok(())
        }
        KeysCommand::AutoUnlock { mode } => {
            if mode == "off" {
                match std::fs::remove_file(vault::auto_unlock_path(dir)) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                    _ => return Ok(()),
                }
            }
            let secret = Secret::new(read_secret("Encryption password", false)?, false);
            let vault: Vault = load()?.unlock(&secret)?;
            vault.save_auto(dir)
        }
    }
}

async fn execute(cli: Cli, config: Config) -> Result<()> {
    if matches!(cli.command, Command::Restore { .. }) {
        return restore(&config.data_dir, cli.command).await;
    }
    let _lock = match cli.command {
        Command::Run => Some(lock_server(&config.data_dir)?),
        _ => None,
    };
    let app = App::open(config)?;
    match cli.command {
        Command::Run => serve(app).await,
        Command::Restore { .. } => bail!("handled above"),
        Command::Keys(command) => keys(&app, command).await,
        Command::Backup { list: Some(name) } => {
            for id in backup::list(&*app.store(&name)?).await? {
                print_backup(&id);
            }
            Ok(())
        }
        Command::Backup { list: None } => {
            if !backup::run(&app, true).await? {
                bail!("there is no disk yet, so there is nothing to back up");
            }
            println!("backup finished");
            Ok(())
        }
        Command::User(UserCommand::Add { name, admin }) => {
            let password = read_secret("Password", true)?;
            auth::check_password_rules(&password)?;
            let hash = auth::hash_password(&password)?;
            let role = if admin { Role::Admin } else { Role::User };
            app.db.tx(|c| auth::create_user(c, &name, &hash, role))?;
            println!("user {name} created");
            Ok(())
        }
        Command::User(UserCommand::Password { name }) => {
            let password = read_secret("New password", true)?;
            auth::check_password_rules(&password)?;
            let hash = auth::hash_password(&password)?;
            app.db.tx(|c| auth::set_password(c, auth::user_by_name(c, &name)?, &hash))?;
            println!("password changed");
            Ok(())
        }
        Command::User(UserCommand::ProxmoxToken { name, token }) => {
            let secret =
                app.db.tx(|c| pbs::db::create_token(c, auth::user_by_name(c, &name)?, &token))?;
            println!("{}\n{secret}", web::proxmox::login(&name, &token));
            Ok(())
        }
        Command::User(UserCommand::ResetTotp { name }) => {
            app.db.tx(|c| auth::set_totp(c, auth::user_by_name(c, &name)?, None, 0))?;
            println!("second factor of {name} turned off");
            Ok(())
        }
        Command::SetupCode => {
            if !web::setup::is_needed(&app)? {
                bail!("this server is already set up");
            }
            println!("{}", web::setup::code(&app)?);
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
            let config = read_storage_config(std::io::stdin().lock())?;
            save_storage(&app, &name, &config, false).await
        }
        Command::Storage(StorageCommand::Set { name }) => {
            let config = read_storage_config(std::io::stdin().lock())?;
            save_storage(&app, &name, &config, true).await
        }
        Command::Storage(StorageCommand::AddLocal { name, path }) => {
            save_storage(&app, &name, &StorageConfig::Local { path }, false).await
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
            let vault = app.vault().ok();
            let id = app.db.tx(|c| {
                storage::check_for_disk(c, vault.as_deref(), &storage)?;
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
        Command::UploadLink { disk, folder, hours, many, address } => {
            let secret = app.db.tx(|c| {
                let disk = meta::disk_by_name(c, &disk)?;
                let owner =
                    c.query_row("SELECT owner FROM disks WHERE id = ?1", [disk.0], |r| {
                        r.get(0).map(dyskova_common::ids::Id)
                    })?;
                uploads::create(c, owner, disk, "", &folder, i64::from(hours) * 3600, !many)
            })?;
            let link = format!("{}/up/{secret}/", address.trim_end_matches('/'));
            // A proxy, on the usual port, has a certificate of its own.
            let own = address.trim_end_matches('/').rsplit(':').next().is_some_and(|port| {
                !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) && port != "443"
            });
            let trust = web::upload::key_pin(&app)?.filter(|_| own);
            let trust = trust.map_or_else(String::new, |p| format!("-k --pinnedpubkey \"{p}\" "));
            println!("{link}\n");
            println!("Open it in a browser, or send a file or a folder with a command:\n");
            println!("  curl {trust}-T FILE \"{link}\"");
            println!("  tar cf - FOLDER | curl {trust}-T - \"{link}\"");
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

async fn save_storage(app: &App, name: &str, config: &StorageConfig, replace: bool) -> Result<()> {
    let store = app.build_store(config)?;
    storage::probe(&*store).await.context("the storage does not work")?;
    let vault = app.vault().ok();
    app.db.tx(|c| storage::save(c, vault.as_deref(), name, config, replace))?;
    println!("storage {name} {}", if replace { "changed" } else { "added" });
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
    let (backups, bad_backups) = pbs::check(app, disk, &objects, read).await?;
    bad += bad_backups;
    let count = chunks.len() + backups;
    let extra = (objects.len() + bad).saturating_sub(count);
    println!("{count} chunks, {bad} bad, {extra} unreferenced objects");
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
                tracing::warn!("cannot read changed settings: {e:#}");
            }
        }
    });
    let keeper = app.clone();
    tokio::spawn(async move {
        loop {
            keeper.pause(|s| s.maintenance_interval_secs).await;
            if let Err(e) = chunks::maintenance(&keeper).await {
                tracing::error!("maintenance failed: {e:#}");
            }
        }
    });
    let saver = app.clone();
    tokio::spawn(async move {
        loop {
            saver.pause(|s| s.backup_interval_secs).await;
            if !saver.settings().backup || !saver.has_keystore() || saver.is_locked() {
                continue;
            }
            match backup::run(&saver, false).await {
                Ok(true) => tracing::info!("the metadata was backed up"),
                Ok(false) => {}
                Err(e) => tracing::error!("{e:#}"),
            }
        }
    });
    tokio::spawn(storage::spool::run(app.clone()));
    let control = control::serve(app.clone());
    tokio::spawn(async move {
        if let Err(e) = control.await {
            tracing::error!("{e:#}");
        }
    });
    if app.is_locked() {
        tracing::warn!("the server is locked; run: dyskova-server keys unlock");
    }
    let sampler = app.clone();
    tokio::spawn(async move { sampler.sample_traffic().await });
    let mut panel = tokio::spawn(web::run(app.clone(), stop.clone()));
    let proxmox = tokio::spawn(pbs::run(app.clone(), stop.clone()));
    let mut transfer = tokio::spawn(transfer::run(app, stop.clone()));

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        result = &mut transfer => return result?,
        result = &mut panel => return result?,
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    tracing::info!("shutting down");
    stop.cancel();
    let (transfer, panel, proxmox) = tokio::join!(transfer, panel, proxmox);
    proxmox?;
    transfer??;
    panel?
}
