//! Users, devices and pairing codes.

use anyhow::{Context, Result, bail};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use dyskova_common::ids::{ChunkHash, Id};
use dyskova_common::pairing::PairingCode;
use dyskova_common::{now_secs, random_bytes};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use totp_rs::{Builder, Totp};

pub const PAIRING_VALID_SECS: i64 = 15 * 60;
pub const MIN_PASSWORD: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Admin,
    User,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::User => "user",
        }
    }
}

fn hasher() -> Argon2<'static> {
    // 64 MiB, 3 passes: above the OWASP minimum, about 100 ms on small servers.
    let params = Params::new(64 * 1024, 3, 1, None).expect("static parameters are valid");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

pub fn check_password_rules(password: &str) -> Result<()> {
    if password.chars().count() < MIN_PASSWORD {
        bail!("the password needs at least {MIN_PASSWORD} characters");
    }
    if password.len() > 1024 {
        bail!("the password is too long");
    }
    Ok(())
}

pub fn hash_password(password: &str) -> Result<String> {
    let salt = SaltString::encode_b64(&random_bytes::<16>())
        .map_err(|e| anyhow::anyhow!("salt encoding failed: {e}"))?;
    Ok(hasher()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!("password hashing failed: {e}"))?
        .to_string())
}

pub fn verify_password(hash: &str, password: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|h| hasher().verify_password(password.as_bytes(), &h).is_ok())
}

pub fn check_user_name(name: &str) -> Result<()> {
    let valid = |c: char| c.is_alphanumeric() || "-_.@".contains(c);
    if name.is_empty() || name.len() > 64 || !name.chars().all(valid) {
        bail!("a user name has 1 to 64 letters, digits or - _ . @");
    }
    Ok(())
}

pub fn create_user(c: &Connection, name: &str, pw_hash: &str, role: Role) -> Result<Id> {
    check_user_name(name)?;
    let id = Id::random();
    c.execute(
        "INSERT INTO users (id, name, pw_hash, role, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![id.0, name, pw_hash, role.as_str(), now_secs()],
    )
    .context("a user with this name already exists")?;
    Ok(id)
}

pub fn user_by_name(c: &Connection, name: &str) -> Result<Id> {
    c.query_row("SELECT id FROM users WHERE name = ?1", [name], |r| r.get(0).map(Id))
        .optional()?
        .with_context(|| format!("user {name:?} does not exist"))
}

pub fn count_users(c: &Connection) -> Result<i64> {
    Ok(c.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))?)
}

/// Everything about a user that signing in needs.
#[derive(Clone, Debug)]
pub struct Account {
    pub id: Id,
    pub name: String,
    pub pw_hash: String,
    pub role: Role,
    pub disabled: bool,
    pub totp_secret: Option<Vec<u8>>,
    pub totp_step: i64,
}

pub fn account(c: &Connection, id: Id) -> Result<Option<Account>> {
    Ok(c.prepare_cached(
        "SELECT name, pw_hash, role, disabled, totp_secret, totp_step FROM users WHERE id = ?1",
    )?
    .query_row([id.0], |r| {
        Ok(Account {
            id,
            name: r.get(0)?,
            pw_hash: r.get(1)?,
            role: if r.get::<_, String>(2)? == "admin" { Role::Admin } else { Role::User },
            disabled: r.get(3)?,
            totp_secret: r.get(4)?,
            totp_step: r.get(5)?,
        })
    })
    .optional()?)
}

fn totp(secret: &[u8], user: &str, server: &str) -> Result<Totp> {
    Builder::new()
        .with_secret(secret.to_vec())
        .with_account_name(user.replace(':', " "))
        .with_issuer(Some(server.replace(':', " ")))
        .build()
        .map_err(|e| anyhow::anyhow!("invalid second factor: {e}"))
}

/// Address that authenticator apps read from a QR code.
pub fn totp_url(secret: &[u8], user: &str, server: &str) -> Result<String> {
    Ok(totp(secret, user, server)?.to_url()?)
}

/// Checks a code of an authenticator app and returns its time step. A step may
/// be used once, so a code that somebody watched is worthless.
pub fn check_totp(secret: &[u8], code: &str, last_step: i64) -> Result<Option<i64>> {
    let code: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    let step = totp(secret, "user", "server")?.check(&code, now_secs() as u64);
    Ok(step.map(|s| s as i64).filter(|s| *s > last_step))
}

/// Fails when no enabled administrator would be left.
pub fn check_admin_left(c: &Connection) -> Result<()> {
    let left: i64 =
        c.query_row("SELECT COUNT(*) FROM users WHERE role = 'admin' AND disabled = 0", [], |r| {
            r.get(0)
        })?;
    if left == 0 {
        bail!("the last administrator cannot be removed");
    }
    Ok(())
}

pub fn set_password(c: &Connection, id: Id, pw_hash: &str) -> Result<()> {
    c.execute("UPDATE users SET pw_hash = ?2 WHERE id = ?1", params![id.0, pw_hash])?;
    Ok(())
}

pub fn set_totp(c: &Connection, id: Id, secret: Option<&[u8]>, step: i64) -> Result<()> {
    c.execute(
        "UPDATE users SET totp_secret = ?2, totp_step = ?3 WHERE id = ?1",
        params![id.0, secret, step],
    )?;
    Ok(())
}

fn digest(secret: &[u8]) -> [u8; 32] {
    ChunkHash::of(secret).0
}

/// Creates a code that pairs one device with `user`.
pub fn new_pairing_code(c: &Connection, user: Id, cert_fingerprint: &[u8; 32]) -> Result<String> {
    let code = PairingCode::generate(cert_fingerprint);
    c.execute("DELETE FROM pair_codes WHERE expires_at <= ?1", [now_secs()])?;
    c.execute(
        "INSERT INTO pair_codes (secret_hash, user_id, expires_at) VALUES (?1, ?2, ?3)",
        params![digest(&code.secret), user.0, now_secs() + PAIRING_VALID_SECS],
    )?;
    Ok(code.encode())
}

/// Consumes a pairing code and registers the device.
pub fn pair_device(
    c: &Connection,
    secret: &[u8],
    name: &str,
    platform: &str,
) -> Result<Option<(Id, [u8; 32])>> {
    let user: Option<[u8; 16]> = c
        .query_row(
            "DELETE FROM pair_codes WHERE secret_hash = ?1 AND expires_at > ?2 RETURNING user_id",
            params![digest(secret), now_secs()],
            |r| r.get(0),
        )
        .optional()?;
    let Some(user) = user else { return Ok(None) };
    let clean = |text: &str| -> String {
        let text: String = text.chars().filter(|c| !c.is_control()).take(64).collect();
        if text.trim().is_empty() { "device".into() } else { text.trim().to_owned() }
    };
    let (id, token) = (Id::random(), random_bytes::<32>());
    c.execute(
        "INSERT INTO devices (id, user_id, name, platform, token_hash, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![id.0, user, clean(name), clean(platform), digest(&token), now_secs()],
    )?;
    Ok(Some((id, token)))
}

#[derive(Clone, Debug)]
pub struct Device {
    pub id: Id,
    pub user: Id,
    pub name: String,
}

/// Looks up a device that is allowed to connect.
pub fn active_device(c: &Connection, id: Id) -> Result<Option<(Device, [u8; 32])>> {
    Ok(c.prepare_cached(
        "SELECT d.user_id, d.name, d.token_hash FROM devices d JOIN users u ON u.id = d.user_id
         WHERE d.id = ?1 AND d.revoked = 0 AND u.disabled = 0",
    )?
    .query_row([id.0], |r| {
        Ok((Device { id, user: Id(r.get(0)?), name: r.get(1)? }, r.get::<_, [u8; 32]>(2)?))
    })
    .optional()?)
}

pub fn authenticate_device(c: &Connection, id: Id, token: &[u8; 32]) -> Result<Option<Device>> {
    use subtle::ConstantTimeEq;
    Ok(active_device(c, id)?
        .filter(|(_, hash)| hash.ct_eq(&digest(token)).into())
        .map(|(device, _)| device))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    #[test]
    fn passwords_are_hashed_with_argon2id() {
        let hash = hash_password("correct horse").unwrap();
        assert!(hash.starts_with("$argon2id$v=19$m=65536,t=3,p=1$"));
        assert!(verify_password(&hash, "correct horse"));
        assert!(!verify_password(&hash, "wrong horse"));
        assert!(!verify_password("garbage", "x"));
        assert!(check_password_rules("short").is_err());
    }

    #[test]
    fn a_second_factor_code_works_once() {
        let secret = random_bytes::<20>();
        let code = totp(&secret, "ann", "x").unwrap().generate(now_secs() as u64).to_string();
        let step = check_totp(&secret, &code, 0).unwrap().unwrap();
        assert!(check_totp(&secret, &code, step).unwrap().is_none(), "replayed");
        assert!(check_totp(&random_bytes::<20>(), &code, 0).unwrap().is_none());
        assert!(check_totp(&secret, "", 0).unwrap().is_none());
        assert!(totp_url(&secret, "ann", "My server").unwrap().starts_with("otpauth://totp/"));
    }

    #[test]
    fn pairing_codes_work_once_and_expire() {
        let db = Db::in_memory();
        db.tx(|c| {
            let user = create_user(c, "ann", "x", Role::User)?;
            assert!(create_user(c, "ANN", "x", Role::User).is_err());
            let code = PairingCode::decode(&new_pairing_code(c, user, &[1; 32])?)?;
            let (id, token) = pair_device(c, &code.secret, "pc\n", "linux")?.unwrap();
            assert!(pair_device(c, &code.secret, "pc", "linux")?.is_none());
            assert_eq!(authenticate_device(c, id, &token)?.unwrap().name, "pc");
            assert!(authenticate_device(c, id, &[0; 32])?.is_none());
            c.execute("UPDATE devices SET revoked = 1", [])?;
            assert!(authenticate_device(c, id, &token)?.is_none());

            let late = PairingCode::decode(&new_pairing_code(c, user, &[1; 32])?)?;
            c.execute("UPDATE pair_codes SET expires_at = 1", [])?;
            assert!(pair_device(c, &late.secret, "pc", "linux")?.is_none());
            Ok(())
        })
        .unwrap();
    }
}
