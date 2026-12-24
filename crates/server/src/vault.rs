//! The master key: how it is protected on disk and what it encrypts.
//!
//! The master key is random. `keystore.json` holds two wrapped copies of it, one
//! for the encryption password (Argon2id) and one for the recovery key. Objects
//! never use the master key directly: each one has its own key derived from a
//! fresh random salt, so a key and nonce pair cannot occur twice.

use aes_gcm::Aes256Gcm;
use aes_siv::siv::Aes256Siv;
use anyhow::{Context, Result, bail};
use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::XChaCha20Poly1305;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use data_encoding::BASE32_DNSSEC;
use dyskova_common::pairing::{decode_groups, encode_groups};
use dyskova_common::random_bytes;
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

const MAGIC: &[u8; 4] = b"DYS1";
const SALT: usize = 32;
const HEADER: usize = MAGIC.len() + 1 + SALT;
/// Bytes added to every encrypted object.
pub const OVERHEAD: usize = HEADER + 16;
/// The wrapped key is also stored at the provider, so guessing the password
/// offline must be expensive: 128 MiB and 4 passes.
const KDF_MEMORY_KIB: u32 = 128 * 1024;
const KDF_PASSES: u32 = 4;
pub const MIN_PASSWORD: usize = 12;

type Key = Zeroizing<[u8; 32]>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Cipher {
    #[default]
    #[serde(rename = "xchacha20-poly1305")]
    XChaCha20Poly1305,
    #[serde(rename = "aes-256-gcm")]
    Aes256Gcm,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Kdf {
    algorithm: String,
    salt: String,
    memory_kib: u32,
    passes: u32,
    lanes: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Wrapped {
    nonce: String,
    key: String,
}

/// Contents of `keystore.json`. It is useless without the password or the
/// recovery key and is copied next to every metadata backup.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Keystore {
    version: u32,
    /// Identifies the master key.
    pub id: String,
    kdf: Kdf,
    password: Wrapped,
    recovery: Wrapped,
}

/// What a person can unlock the keystore with.
pub enum Secret {
    Password(Zeroizing<String>),
    Recovery(Zeroizing<String>),
}

impl Secret {
    pub fn new(text: String, recovery: bool) -> Self {
        if recovery { Self::Recovery(text.into()) } else { Self::Password(text.into()) }
    }
}

fn argon(password: &str, kdf: &Kdf) -> Result<Key> {
    // The file may come from a storage provider, so do not trust its numbers.
    if kdf.algorithm != "argon2id"
        || !(8..=1024 * 1024).contains(&kdf.memory_kib)
        || !(1..=64).contains(&kdf.passes)
        || !(1..=16).contains(&kdf.lanes)
    {
        bail!("the keystore uses unsupported parameters");
    }
    let params = Params::new(kdf.memory_kib, kdf.passes, kdf.lanes, Some(32))
        .map_err(|e| anyhow::anyhow!("invalid Argon2 parameters: {e}"))?;
    let mut key = Key::default();
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), &hex::decode(&kdf.salt)?, &mut *key)
        .map_err(|e| anyhow::anyhow!("key derivation failed: {e}"))?;
    Ok(key)
}

fn recovery_wrap_key(recovery: &[u8], id: &str) -> Key {
    let mut key = Key::default();
    Hkdf::<Sha256>::new(Some(id.as_bytes()), recovery)
        .expand(b"dyskova recovery key 1", &mut *key)
        .expect("32 bytes is a valid length");
    key
}

fn wrap(key: &Key, id: &str, purpose: &str, master: &Key) -> Result<Wrapped> {
    let nonce = random_bytes::<24>();
    let aad = format!("dyskova keystore 1 {id} {purpose}");
    let sealed = XChaCha20Poly1305::new((&**key).into())
        .encrypt(&nonce.into(), Payload { msg: &master[..], aad: aad.as_bytes() })
        .map_err(|_| anyhow::anyhow!("encrypting the master key failed"))?;
    Ok(Wrapped { nonce: hex::encode(nonce), key: hex::encode(sealed) })
}

fn unwrap(key: &Key, id: &str, purpose: &str, wrapped: &Wrapped) -> Result<Option<Key>> {
    let mut nonce = [0u8; 24];
    hex::decode_to_slice(&wrapped.nonce, &mut nonce).context("the keystore is damaged")?;
    let sealed = hex::decode(&wrapped.key).context("the keystore is damaged")?;
    let aad = format!("dyskova keystore 1 {id} {purpose}");
    let Ok(open) = XChaCha20Poly1305::new((&**key).into())
        .decrypt(&nonce.into(), Payload { msg: &sealed, aad: aad.as_bytes() })
    else {
        return Ok(None);
    };
    let open = Zeroizing::new(open);
    let mut master = Key::default();
    if open.len() != master.len() {
        bail!("the keystore is damaged");
    }
    master.copy_from_slice(&open);
    Ok(Some(master))
}

fn new_kdf() -> Kdf {
    Kdf {
        algorithm: "argon2id".into(),
        salt: hex::encode(random_bytes::<16>()),
        memory_kib: KDF_MEMORY_KIB,
        passes: KDF_PASSES,
        lanes: 1,
    }
}

pub fn check_password_rules(password: &str) -> Result<()> {
    if password.chars().count() < MIN_PASSWORD {
        bail!("the encryption password needs at least {MIN_PASSWORD} characters");
    }
    if password.len() > 1024 {
        bail!("the encryption password is too long");
    }
    Ok(())
}

impl Keystore {
    /// Creates a new master key. Returns the recovery key, which is not stored
    /// anywhere and cannot be shown again.
    pub fn create(password: &str) -> Result<(Self, Vault, Zeroizing<String>)> {
        check_password_rules(password)?;
        let master = Key::new(random_bytes());
        let recovery = Key::new(random_bytes());
        let id = hex::encode(random_bytes::<16>());
        let kdf = new_kdf();
        let store = Self {
            version: 1,
            password: wrap(&argon(password, &kdf)?, &id, "password", &master)?,
            recovery: wrap(&recovery_wrap_key(&*recovery, &id), &id, "recovery", &master)?,
            kdf,
            id,
        };
        Ok((store, Vault::new(master), encode_groups(&*recovery).into()))
    }

    pub fn unlock(&self, secret: &Secret) -> Result<Vault> {
        if self.version != 1 {
            bail!("the keystore was created by a newer version of Dyskova");
        }
        let (master, what) = match secret {
            Secret::Password(p) => {
                let key = argon(p, &self.kdf)?;
                (unwrap(&key, &self.id, "password", &self.password)?, "password")
            }
            Secret::Recovery(text) => {
                let raw = Zeroizing::new(
                    decode_groups(text, 32)
                        .map_err(|e| anyhow::anyhow!("the recovery key is not valid: {e}"))?,
                );
                let key = recovery_wrap_key(&raw, &self.id);
                (unwrap(&key, &self.id, "recovery", &self.recovery)?, "recovery key")
            }
        };
        master.map(Vault::new).with_context(|| format!("wrong {what}"))
    }

    /// Protects the same master key with a new password.
    pub fn change_password(&mut self, vault: &Vault, password: &str) -> Result<()> {
        check_password_rules(password)?;
        let kdf = new_kdf();
        self.password = wrap(&argon(password, &kdf)?, &self.id, "password", &vault.master)?;
        self.kdf = kdf;
        Ok(())
    }

    pub fn path(dir: &Path) -> PathBuf {
        dir.join("keystore.json")
    }

    pub fn load(dir: &Path) -> Result<Option<Self>> {
        match std::fs::read(Self::path(dir)) {
            Ok(raw) => Ok(Some(serde_json::from_slice(&raw).context("keystore.json is damaged")?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).context("cannot read keystore.json"),
        }
    }

    pub fn to_json(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec_pretty(self)?)
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        crate::app::write_private(&Self::path(dir), &self.to_json()?)
    }
}

/// File with the plain master key, so the server starts without a person.
pub fn auto_unlock_path(dir: &Path) -> PathBuf {
    dir.join("unlock.key")
}

/// The unlocked master key.
pub struct Vault {
    master: Key,
    names: Zeroizing<[u8; 64]>,
}

impl std::fmt::Debug for Vault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Vault")
    }
}

impl Vault {
    fn new(master: Key) -> Self {
        let mut names = Zeroizing::new([0u8; 64]);
        Hkdf::<Sha256>::new(None, &*master)
            .expand(b"dyskova names 1", &mut *names)
            .expect("64 bytes is a valid length");
        Self { master, names }
    }

    /// Reads the key file for automatic start, if there is one.
    pub fn load_auto(dir: &Path) -> Result<Option<Self>> {
        let raw = match std::fs::read(auto_unlock_path(dir)) {
            Ok(raw) => Zeroizing::new(raw),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).context("cannot read unlock.key"),
        };
        let mut master = Key::default();
        if raw.len() != master.len() {
            bail!("unlock.key is damaged");
        }
        master.copy_from_slice(&raw);
        Ok(Some(Self::new(master)))
    }

    pub fn save_auto(&self, dir: &Path) -> Result<()> {
        crate::app::write_private(&auto_unlock_path(dir), &*self.master)
    }

    /// Key and nonce for one object.
    fn object_key(&self, salt: &[u8], cipher: u8) -> (Key, [u8; 24]) {
        let mut out = Zeroizing::new([0u8; 56]);
        Hkdf::<Sha256>::new(Some(salt), &*self.master)
            .expand(&[b"dyskova object 1 ".as_slice(), &[cipher]].concat(), &mut *out)
            .expect("56 bytes is a valid length");
        let (mut key, mut nonce) = (Key::default(), [0u8; 24]);
        key.copy_from_slice(&out[..32]);
        nonce.copy_from_slice(&out[32..]);
        (key, nonce)
    }

    /// Encrypts an object. `name` is authenticated, so a provider cannot swap
    /// two objects without being noticed.
    pub fn seal(&self, cipher: Cipher, name: &str, data: &[u8]) -> Result<Vec<u8>> {
        let id = match cipher {
            Cipher::XChaCha20Poly1305 => 1u8,
            Cipher::Aes256Gcm => 2,
        };
        let mut out = Vec::with_capacity(data.len() + OVERHEAD);
        out.extend_from_slice(MAGIC);
        out.push(id);
        out.extend_from_slice(&random_bytes::<SALT>());
        let (key, nonce) = self.object_key(&out[HEADER - SALT..], id);
        let aad = [&out[..], name.as_bytes()].concat();
        let payload = Payload { msg: data, aad: &aad };
        let sealed = match cipher {
            Cipher::XChaCha20Poly1305 => {
                XChaCha20Poly1305::new((&*key).into()).encrypt(&nonce.into(), payload)
            }
            Cipher::Aes256Gcm => {
                let mut short = [0u8; 12];
                short.copy_from_slice(&nonce[..12]);
                Aes256Gcm::new((&*key).into()).encrypt(&short.into(), payload)
            }
        }
        .map_err(|_| anyhow::anyhow!("encryption failed"))?;
        out.extend_from_slice(&sealed);
        Ok(out)
    }

    pub fn open(&self, name: &str, sealed: &[u8]) -> Result<Vec<u8>> {
        if sealed.len() < OVERHEAD || &sealed[..4] != MAGIC {
            bail!("the object is not encrypted by Dyskova");
        }
        let (header, body) = sealed.split_at(HEADER);
        let (key, nonce) = self.object_key(&header[HEADER - SALT..], header[4]);
        let aad = [header, name.as_bytes()].concat();
        let payload = Payload { msg: body, aad: &aad };
        match header[4] {
            1 => XChaCha20Poly1305::new((&*key).into()).decrypt(&nonce.into(), payload),
            2 => {
                let mut short = [0u8; 12];
                short.copy_from_slice(&nonce[..12]);
                Aes256Gcm::new((&*key).into()).decrypt(&short.into(), payload)
            }
            other => bail!("unknown encryption method {other}"),
        }
        .map_err(|_| anyhow::anyhow!("decryption failed: wrong key or damaged data"))
    }

    /// Encrypts one level of an object name. The same name in the same folder
    /// always gives the same result, otherwise objects could not be found.
    pub fn seal_name(&self, folder: &str, name: &str) -> Result<String> {
        let sealed = self
            .cipher_names()
            .encrypt([folder.as_bytes()], name.as_bytes())
            .map_err(|_| anyhow::anyhow!("encrypting a name failed"))?;
        Ok(BASE32_DNSSEC.encode(&sealed))
    }

    pub fn open_name(&self, folder: &str, name: &str) -> Result<String> {
        let sealed = BASE32_DNSSEC.decode(name.as_bytes()).context("not an encrypted name")?;
        let open = self
            .cipher_names()
            .decrypt([folder.as_bytes()], &sealed)
            .map_err(|_| anyhow::anyhow!("a name cannot be decrypted: wrong key"))?;
        String::from_utf8(open).context("a decrypted name is not valid text")
    }

    fn cipher_names(&self) -> Aes256Siv {
        Aes256Siv::new((&*self.names).into())
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn vault(seed: u8) -> Vault {
        Vault::new(Key::new([seed; 32]))
    }

    #[test]
    fn password_and_recovery_key_open_the_same_vault() {
        let (mut store, vault, recovery) = Keystore::create("a long password").unwrap();
        let sealed = vault.seal(Cipher::default(), "x", b"secret").unwrap();
        let try_with = |store: &Keystore, text: &str, recovery| {
            store.unlock(&Secret::new(text.to_owned(), recovery))
        };
        let opened = try_with(&store, "a long password", false).unwrap();
        assert_eq!(opened.open("x", &sealed).unwrap(), b"secret");
        let opened = try_with(&store, &recovery.to_lowercase(), true).unwrap();
        assert_eq!(opened.open("x", &sealed).unwrap(), b"secret");
        let e = try_with(&store, "a wrong password", false).unwrap_err();
        assert_eq!(e.to_string(), "wrong password");
        let other = encode_groups(&[1; 32]);
        assert!(try_with(&store, &other, true).is_err());

        store.change_password(&vault, "another password").unwrap();
        assert!(try_with(&store, "a long password", false).is_err());
        assert!(try_with(&store, "another password", false).is_ok());
        assert!(try_with(&store, &recovery, true).is_ok());
        assert!(Keystore::create("short").is_err());
    }

    #[test]
    fn the_keystore_contains_no_secret_and_resists_changes() {
        let (store, vault, recovery) = Keystore::create("a long password").unwrap();
        let json = String::from_utf8(store.to_json().unwrap()).unwrap();
        assert!(!json.contains(&hex::encode(*vault.master)));
        assert!(!json.contains("a long password") && !json.contains(recovery.as_str()));
        let mut hostile = store.clone();
        hostile.kdf.memory_kib = u32::MAX;
        assert!(hostile.unlock(&Secret::new("a long password".into(), false)).is_err());
        let mut swapped = store.clone();
        std::mem::swap(&mut swapped.password, &mut swapped.recovery);
        assert!(swapped.unlock(&Secret::new("a long password".into(), false)).is_err());
    }

    #[test]
    fn objects_are_authenticated_and_never_repeat() {
        let (vault, other) = (vault(1), vault(2));
        for cipher in [Cipher::XChaCha20Poly1305, Cipher::Aes256Gcm] {
            let a = vault.seal(cipher, "name", b"data").unwrap();
            let b = vault.seal(cipher, "name", b"data").unwrap();
            assert_ne!(a, b, "the same data must not give the same object");
            assert_ne!(a[5..HEADER], b[5..HEADER]);
            assert_eq!(a.len(), 4 + OVERHEAD);
            assert_eq!(vault.open("name", &a).unwrap(), b"data");
            assert!(vault.open("other", &a).is_err(), "swapped objects are noticed");
            assert!(other.open("name", &a).is_err(), "a wrong key is noticed");
            for i in 0..a.len() {
                let mut bad = a.clone();
                bad[i] ^= 1;
                assert!(vault.open("name", &bad).is_err(), "changed byte {i} is noticed");
            }
        }
        assert!(vault.open("name", b"plain").is_err());
    }

    #[test]
    fn names_are_hidden_but_stable() {
        let vault = vault(1);
        let name = "f".repeat(64);
        let sealed = vault.seal_name("data", &name).unwrap();
        assert_eq!(sealed, vault.seal_name("data", &name).unwrap());
        assert_ne!(sealed, vault.seal_name("elsewhere", &name).unwrap());
        assert!(sealed.len() <= 200 && sealed == sealed.to_lowercase());
        assert_eq!(vault.open_name("data", &sealed).unwrap(), name);
        assert!(vault.open_name("elsewhere", &sealed).is_err());
        assert!(super::tests::vault(2).open_name("data", &sealed).is_err());
    }
}
