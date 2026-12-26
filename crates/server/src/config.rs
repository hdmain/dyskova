//! Bootstrap configuration file and runtime settings.

use crate::vault::Cipher;
use anyhow::{Context, Result, bail};
use dyskova_common::DEFAULT_TRANSFER_PORT;
use dyskova_common::tls::CipherSuite;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};

/// Values needed before the database can be opened. Everything else lives in
/// [`Settings`] and can be changed while the server is running.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub data_dir: PathBuf,
    pub transfer_listen: SocketAddr,
    pub web_listen: SocketAddr,
    pub server_name: String,
    /// Certificate chain and key (PEM) for the web panel. Without them the
    /// panel uses the self-signed certificate of the server.
    pub web_cert: Option<PathBuf>,
    pub web_key: Option<PathBuf>,
    /// Proxies that may tell the address of a visitor (`CF-Connecting-IP`), such as
    /// cloudflared on this computer.
    pub trusted_proxies: Vec<IpAddr>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            data_dir: "/var/lib/dyskova".into(),
            transfer_listen: ([0u16; 8], DEFAULT_TRANSFER_PORT).into(),
            web_listen: ([0u16; 8], 8443).into(),
            server_name: "Dyskova".into(),
            web_cert: None,
            web_key: None,
            trusted_proxies: vec![Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()],
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                toml::from_str(&text).with_context(|| format!("{} is invalid", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }
}

/// Settings stored in the database and editable at runtime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Settings {
    pub quic: bool,
    pub tcp: bool,
    /// Devices and Proxmox may also connect through the port of the web panel, which is the
    /// only way through a Cloudflare Tunnel.
    pub web: bool,
    pub cipher_suites: Vec<CipherSuite>,
    /// Bytes per second, 0 means unlimited.
    pub upload_limit: u64,
    pub download_limit: u64,
    /// Bytes on the disk of the server for data that waits for its way to a provider.
    /// 0 sends everything directly.
    pub upload_cache: u64,
    pub trash_days: u32,
    /// How long unreferenced chunks are kept before they are deleted.
    pub gc_grace_secs: u64,
    pub maintenance_interval_secs: u64,
    /// How new objects are encrypted in crypt storages.
    pub encryption: Cipher,
    /// Encrypted copies of the metadata are kept in the storages of the disks.
    pub backup: bool,
    pub backup_interval_secs: u64,
    /// Newest copies to keep, besides one for each of the last seven days.
    pub backup_keep: u32,
    /// Lets Proxmox store its backups on the disks, as on a Proxmox Backup Server.
    pub pbs: bool,
    /// Its TCP port, on the same address as the web panel.
    pub pbs_port: u16,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            quic: true,
            tcp: true,
            web: true,
            cipher_suites: CipherSuite::ALL.to_vec(),
            upload_limit: 0,
            download_limit: 0,
            upload_cache: 10 << 30,
            trash_days: 30,
            gc_grace_secs: 24 * 3600,
            maintenance_interval_secs: 3600,
            encryption: Cipher::default(),
            backup: true,
            backup_interval_secs: 900,
            backup_keep: 10,
            pbs: false,
            pbs_port: 8007,
        }
    }
}

impl Settings {
    pub fn validate(&self) -> Result<()> {
        if !self.quic && !self.tcp && !self.web {
            bail!("enable at least one transport");
        }
        if self.cipher_suites.is_empty() {
            bail!("enable at least one cipher suite");
        }
        for (i, suite) in self.cipher_suites.iter().enumerate() {
            if self.cipher_suites[..i].contains(suite) {
                bail!("a cipher suite is listed twice");
            }
        }
        if !(1..=3650).contains(&self.trash_days) {
            bail!("trash_days must be between 1 and 3650");
        }
        if !(1..=86_400).contains(&self.maintenance_interval_secs) {
            bail!("maintenance_interval_secs must be between 1 and 86400");
        }
        if !(1..=86_400).contains(&self.backup_interval_secs) {
            bail!("backup_interval_secs must be between 1 and 86400");
        }
        if !(2..=1000).contains(&self.backup_keep) {
            bail!("backup_keep must be between 2 and 1000");
        }
        // The service has no right to use lower ones.
        if self.pbs_port < 1024 {
            bail!("pbs_port must be between 1024 and 65535");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_keys_and_bad_values_are_refused() {
        assert!(toml::from_str::<Config>("data_dri = '/x'").is_err());
        assert!(toml::from_str::<Config>("web_listen = '127.0.0.1:1'").is_ok());
        assert!(Settings::default().validate().is_ok());
        assert!(
            Settings { quic: false, tcp: false, web: false, ..Default::default() }
                .validate()
                .is_err()
        );
        assert!(Settings { cipher_suites: vec![], ..Default::default() }.validate().is_err());
    }
}
