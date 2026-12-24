//! One-time pairing codes.
//!
//! A code carries a random secret and the first 16 bytes of the SHA-256
//! fingerprint of the server certificate. The client checks the fingerprint
//! during the TLS handshake, so the secret is never sent to an impostor.

use thiserror::Error;

pub const SECRET_LEN: usize = 10;
pub const PIN_LEN: usize = 16;
const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CodeError {
    #[error("the code has the wrong length")]
    Length,
    #[error("the code contains an invalid character")]
    Character,
    #[error("the code has a typing error")]
    Checksum,
}

/// Encodes bytes as groups of five characters, avoiding look-alike letters.
/// Two checksum bytes are appended so typing errors are found locally.
pub fn encode_groups(data: &[u8]) -> String {
    let mut raw = data.to_vec();
    raw.extend_from_slice(&blake3::hash(data).as_bytes()[..2]);
    let mut out = String::new();
    let (mut acc, mut bits, mut count) = (0u32, 0u32, 0usize);
    let mut push = |value: u32, out: &mut String| {
        if count > 0 && count.is_multiple_of(5) {
            out.push('-');
        }
        out.push(ALPHABET[(value & 31) as usize] as char);
        count += 1;
    };
    for byte in raw {
        acc = (acc << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            push(acc >> bits, &mut out);
        }
        acc &= (1 << bits) - 1;
    }
    if bits > 0 {
        push(acc << (5 - bits), &mut out);
    }
    out
}

/// Reverses [`encode_groups`] for data of exactly `len` bytes.
pub fn decode_groups(text: &str, len: usize) -> Result<Vec<u8>, CodeError> {
    let (mut acc, mut bits) = (0u32, 0u32);
    let mut raw = Vec::with_capacity(len + 2);
    for c in text.chars().filter(|c| !c.is_whitespace() && *c != '-') {
        let c = c.to_ascii_uppercase();
        let value =
            ALPHABET.iter().position(|a| *a as char == c).ok_or(CodeError::Character)? as u32;
        acc = (acc << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            raw.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    if raw.len() != len + 2 {
        return Err(CodeError::Length);
    }
    let check = raw.split_off(len);
    if blake3::hash(&raw).as_bytes()[..2] != check[..] {
        return Err(CodeError::Checksum);
    }
    Ok(raw)
}

#[derive(Clone)]
pub struct PairingCode {
    pub secret: [u8; SECRET_LEN],
    pub pin: [u8; PIN_LEN],
}

impl PairingCode {
    pub fn generate(cert_fingerprint: &[u8; 32]) -> Self {
        let mut pin = [0u8; PIN_LEN];
        pin.copy_from_slice(&cert_fingerprint[..PIN_LEN]);
        Self { secret: crate::random_bytes(), pin }
    }

    pub fn encode(&self) -> String {
        encode_groups(&[&self.secret[..], &self.pin[..]].concat())
    }

    pub fn decode(text: &str) -> Result<Self, CodeError> {
        let raw = decode_groups(text, SECRET_LEN + PIN_LEN)?;
        let mut code = Self { secret: [0; SECRET_LEN], pin: [0; PIN_LEN] };
        code.secret.copy_from_slice(&raw[..SECRET_LEN]);
        code.pin.copy_from_slice(&raw[SECRET_LEN..]);
        Ok(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_roundtrip_ignores_case_and_spacing() {
        let code = PairingCode::generate(&[7; 32]);
        let text = code.encode();
        let sloppy = text.to_lowercase().replace('-', " ");
        let back = PairingCode::decode(&sloppy).unwrap();
        assert_eq!((back.secret, back.pin), (code.secret, code.pin));
    }

    #[test]
    fn typing_errors_are_detected() {
        let text = PairingCode::generate(&[9; 32]).encode();
        let first = text.chars().next().unwrap();
        let other = if first == 'A' { 'B' } else { 'A' };
        let broken = format!("{other}{}", &text[1..]);
        assert!(matches!(PairingCode::decode(&broken), Err(CodeError::Checksum)));
        assert!(matches!(PairingCode::decode("ABC"), Err(CodeError::Length)));
        assert!(matches!(PairingCode::decode("0!"), Err(CodeError::Character)));
    }

    #[test]
    fn groups_roundtrip_for_every_length() {
        for len in 0..70 {
            let data: Vec<u8> = (0..len as u8).map(|b| b.wrapping_mul(37)).collect();
            assert_eq!(decode_groups(&encode_groups(&data), len).unwrap(), data);
        }
    }
}
