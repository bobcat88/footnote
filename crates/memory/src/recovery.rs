//! Versioned recovery material shared by copyable text and QR encoding.
//!
//! This is not connected to a UI or key store. The caller must protect the returned secret.
use crate::recovery_qr;
use anyhow::{Result, bail};
use footnote_core::Sha256;
use zeroize::Zeroizing;

const PREFIX: &str = "footnote-recovery-v1";
const DOMAIN: &[u8] = b"footnote-recovery-v1 checksum\0";
const HEX: &[u8; 16] = b"0123456789abcdef";

/// Generate a key using OS entropy. No key is written to persistent storage.
pub fn generate() -> Result<Zeroizing<[u8; 32]>> {
    let mut key = Zeroizing::new([0_u8; 32]);
    getrandom::fill(&mut *key).map_err(|e| anyhow::anyhow!("OS entropy unavailable: {e}"))?;
    Ok(key)
}

fn checksum(key: &[u8; 32]) -> [u8; 8] {
    let mut hash = Sha256::new();
    hash.update(DOMAIN);
    hash.update(key);
    let digest = hash.finalize();
    let mut out = [0_u8; 8];
    out.copy_from_slice(&digest[..8]);
    out
}

/// The returned string is secret; its checksum detects errors, not tampering.
pub fn encode(key: &[u8; 32]) -> Zeroizing<String> {
    let mut out = Zeroizing::new(String::with_capacity(PREFIX.len() + 82));
    out.push_str(PREFIX);
    out.push(':');
    push_hex(&mut out, key);
    out.push(':');
    push_hex(&mut out, &checksum(key));
    out
}

/// Lowercase hex without `fmt`, so no formatting machinery handles key bytes and nothing can fail.
fn push_hex(out: &mut String, bytes: &[u8]) {
    for &byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
}

/// Return a square matrix of 0 (light) and 1 (dark) modules. The matrix is the secret.
/// The eventual renderer must add a four-module quiet zone and protect the displayed image.
/// Every intermediate buffer is wiped by the in-repo encoder (ADR 0016).
pub fn qr(key: &[u8; 32]) -> Result<(usize, Zeroizing<Vec<u8>>)> {
    let payload = encode(key);
    recovery_qr::encode(payload.as_bytes())
}

fn hex_pair(a: u8, b: u8) -> Option<u8> {
    fn digit(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            _ => None,
        }
    }
    Some(digit(a)? * 16 + digit(b)?)
}

/// Decode only the canonical v1 format. Error messages never contain input material.
pub fn decode(input: &str) -> Result<Zeroizing<[u8; 32]>> {
    let mut parts = input.split(':');
    let (Some(prefix), Some(hex), Some(check), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        bail!("invalid recovery key format");
    };
    if prefix != PREFIX || hex.len() != 64 || check.len() != 16 {
        bail!("invalid recovery key format or version");
    }
    let mut key = Zeroizing::new([0_u8; 32]);
    for (dest, pair) in key.iter_mut().zip(hex.as_bytes().as_chunks::<2>().0) {
        *dest = hex_pair(pair[0], pair[1])
            .ok_or_else(|| anyhow::anyhow!("invalid recovery key encoding"))?;
    }
    let mut given = [0_u8; 8];
    for (dest, pair) in given.iter_mut().zip(check.as_bytes().as_chunks::<2>().0) {
        *dest = hex_pair(pair[0], pair[1])
            .ok_or_else(|| anyhow::anyhow!("invalid recovery key encoding"))?;
    }
    if !constant_time_eq::constant_time_eq(&given, &checksum(&key)) {
        bail!("recovery key checksum does not match");
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_rejects_a_checksum_wrong_in_any_position() {
        let valid = encode(&[0x23; 32]);
        assert_eq!(*decode(&valid).unwrap(), [0x23; 32]);
        for at in valid.len() - 16..valid.len() {
            let mut bad = valid.to_string();
            let other = if &bad[at..=at] == "0" { "1" } else { "0" };
            bad.replace_range(at..=at, other);
            let err = decode(&bad).expect_err("changed checksum accepted");
            assert_eq!(err.to_string(), "recovery key checksum does not match");
        }
    }
}
