//! Client configuration, stored as `client.toml` in the data folder.

use anyhow::{Context, Result, bail};
use dyskova_common::ids::Id;
use dyskova_common::tls::CipherSuite;
use dyskova_common::transport::TransportKind;
use dyskova_common::tunnel::AccessToken;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Everything needed to talk to the paired server.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    pub address: String,
    #[serde(with = "hex_array")]
    pub fingerprint: [u8; 32],
    #[serde(serialize_with = "id_to_text", deserialize_with = "id_from_text")]
    pub device: Id,
    #[serde(with = "hex_array")]
    pub token: [u8; 32],
    pub device_name: String,
    #[serde(default)]
    pub transport: TransportKind,
    #[serde(default = "all_suites")]
    pub cipher_suites: Vec<CipherSuite>,
    /// Lets this device through Cloudflare Access.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<AccessToken>,
}

impl ServerConfig {
    /// Whether only the way to the server differs, and not the server or this device.
    pub fn same_device(&self, other: &Self) -> bool {
        (self.device, self.token, self.fingerprint, &self.device_name)
            == (other.device, other.token, other.fingerprint, &other.device_name)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MountConfig {
    #[serde(serialize_with = "id_to_text", deserialize_with = "id_from_text")]
    pub disk: Id,
    pub name: String,
    pub mountpoint: PathBuf,
    pub cache_limit: u64,
    /// Let other users of this computer open the files.
    #[serde(default)]
    pub allow_other: bool,
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// Bytes per second, 0 means unlimited.
    pub upload_limit: u64,
    pub download_limit: u64,
    /// How long a write waits for uploads to free the cache before it fails
    /// with "no space left on device".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub write_stall_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<ServerConfig>,
    #[serde(rename = "mount", skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<MountConfig>,
}

fn all_suites() -> Vec<CipherSuite> {
    CipherSuite::ALL.to_vec()
}

fn id_to_text<S: Serializer>(id: &Id, s: S) -> Result<S::Ok, S::Error> {
    s.collect_str(id)
}

fn id_from_text<'de, D: Deserializer<'de>>(d: D) -> Result<Id, D::Error> {
    String::deserialize(d)?.parse().map_err(serde::de::Error::custom)
}

mod hex_array {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(v: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hex::encode(v))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        let mut out = [0u8; 32];
        hex::decode_to_slice(String::deserialize(d)?, &mut out).map_err(D::Error::custom)?;
        Ok(out)
    }
}

impl Config {
    pub fn path(dir: &Path) -> PathBuf {
        dir.join("client.toml")
    }

    pub fn load(dir: &Path) -> Result<Self> {
        let path = Self::path(dir);
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                toml::from_str(&text).with_context(|| format!("{} is invalid", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    /// Replaces the file atomically. It contains the device token, so only the
    /// owner may read it.
    pub fn save(&self, dir: &Path) -> Result<()> {
        create_data_dir(dir)?;
        let tmp = dir.join("client.toml.new");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&tmp).map_err(|e| {
            anyhow::Error::from(e).context(format!("cannot write to data folder {}", dir.display()))
        })?;
        file.write_all(toml::to_string_pretty(self)?.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, Self::path(dir))?;
        Ok(())
    }

    pub fn server(&self) -> Result<&ServerConfig> {
        self.server.as_ref().context("this device is not paired yet; run `dyskova pair` first")
    }

    pub fn add_mount(&mut self, mount: MountConfig) -> Result<()> {
        if !mount.mountpoint.is_absolute() {
            bail!("the mount point must be an absolute path");
        }
        if self.mounts.iter().any(|m| m.mountpoint == mount.mountpoint) {
            bail!("another disk already uses this mount point");
        }
        if self.mounts.iter().any(|m| m.disk == mount.disk) {
            bail!("this disk is already mounted");
        }
        self.mounts.push(mount);
        Ok(())
    }
}

pub fn create_data_dir(dir: &Path) -> Result<()> {
    #[cfg(windows)]
    crate::windows::create_private_dir(dir)?;
    #[cfg(not(windows))]
    std::fs::create_dir_all(dir)
        .with_context(|| format!("cannot create data folder {}", dir.display()))?;
    Ok(())
}

/// Default data folder. On Linux the one created for the service if there is one, on Windows
/// one of the account, because every account has its own folder with files.
pub fn default_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default().join("Dyskova")
    }
    #[cfg(not(windows))]
    {
        let user = std::env::var("USER").unwrap_or_else(|_| "root".into());
        let service = Path::new("/var/lib/dyskova-client").join(user);
        if service.exists() {
            return service;
        }
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/share")))
            .unwrap_or_else(|| "/var/lib".into())
            .join("dyskova")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Config::load(dir.path()).unwrap().server().is_err());
        let mut config = Config {
            server: Some(ServerConfig {
                address: "host:7443".into(),
                fingerprint: [1; 32],
                device: Id::random(),
                token: [2; 32],
                device_name: "pc".into(),
                transport: TransportKind::Tcp,
                cipher_suites: vec![CipherSuite::ChaCha20Poly1305],
                access: Some(AccessToken { id: "id".into(), secret: "secret".into() }),
            }),
            ..Default::default()
        };
        let mount = MountConfig {
            disk: Id::random(),
            name: "d".into(),
            mountpoint: if cfg!(windows) { r"C:\x".into() } else { "/mnt/x".into() },
            cache_limit: 1,
            allow_other: false,
        };
        config.add_mount(mount.clone()).unwrap();
        assert!(config.add_mount(mount).is_err());
        config.save(dir.path()).unwrap();
        assert!(Config::load(dir.path()).unwrap() == config);
    }
}
