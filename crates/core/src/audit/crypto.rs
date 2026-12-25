//! MAC and hash primitives of the audit chain, over canonical (key-sorted) JSON.
use crate::Sha256;
use anyhow::{Context, Result, bail};
use serde_json::Value;

/// HMAC-SHA256 (RFC 2104) over `ring`, which hashes keys longer than the 64-byte block first.
#[must_use]
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> String {
    crate::hex_lower(ring::hmac::sign(&hmac_key(key), data).as_ref())
}

/// Compact JSON encoding. Maps are key-sorted by default in `serde_json`.
#[cfg(test)]
pub(super) fn canonical(value: &Value) -> String {
    value.to_string()
}

/// SHA-256 of `canonical(value)`, streamed: same bytes, no intermediate `String`.
pub(super) fn canonical_hash(value: &Value) -> Result<String> {
    let mut hasher = Sha256::new();
    serde_json::to_writer(&mut hasher, value).context("serialize audit value")?;
    Ok(crate::hex_lower(&hasher.finalize()))
}

/// The chain link of an encoded entry: SHA-256 of `"{prev}|{encoded}"`.
pub(super) fn chain_hash(prev: &str, encoded: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prev);
    hasher.update(b"|");
    hasher.update(encoded);
    crate::hex_lower(&hasher.finalize())
}

/// The chain link: SHA-256 of `"{prev}|{canonical(entry)}"`.
pub(super) fn entry_hash(prev: &str, entry: &Value) -> Result<String> {
    let buf = serde_json::to_vec(entry).context("serialize audit entry")?;
    Ok(chain_hash(prev, &buf))
}

pub(super) fn hmac_key(key: &[u8]) -> ring::hmac::Key {
    ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key)
}

pub(super) const FULL_ENTRY_MAC_VERSION: u64 = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MacVersion {
    Legacy,
    FullEntry,
}

pub(super) fn mac_version(entry: &Value) -> Result<MacVersion> {
    match entry.get("mac_version") {
        None => Ok(MacVersion::Legacy),
        Some(version) if version.as_u64() == Some(FULL_ENTRY_MAC_VERSION) => {
            Ok(MacVersion::FullEntry)
        }
        Some(_) => bail!("unsupported audit MAC version"),
    }
}

/// The v2 MAC of an encoded entry body.
pub(super) fn mac_of_encoded(key: &ring::hmac::Key, encoded: &[u8]) -> String {
    let mut ctx = ring::hmac::Context::with_key(key);
    ctx.update(b"footnote.audit.v2\0");
    ctx.update(encoded);
    crate::hex_lower(ctx.sign().as_ref())
}

/// The entry body includes `prev` and `mac_version` and excludes `mac` and `hash`. Maps are key-sorted (`serde_json`
/// without `preserve_order`), so encoding is canonical.
pub(super) fn full_entry_mac(key: &ring::hmac::Key, body: &Value) -> Result<String> {
    let buf = serde_json::to_vec(body).context("serialize audit entry for MAC")?;
    Ok(mac_of_encoded(key, &buf))
}

/// Add `"name":"<hex>"` to an encoded object, before the key `anchor` (given as `,"key":`) that sorts after `name`.
/// Quotes inside string values are escaped, so `anchor` can only match a key.
pub(super) fn insert_field(
    encoded: &mut Vec<u8>,
    anchor: &str,
    name: &str,
    hex: &str,
) -> Result<()> {
    let at = encoded
        .windows(anchor.len())
        .position(|w| w == anchor.as_bytes())
        .context("audit entry layout")?;
    encoded.splice(at..at, format!(",\"{name}\":\"{hex}\"").into_bytes());
    Ok(())
}

/// `body` excludes `hash`, and its version and chain fields have been checked.
pub(super) fn verify_entry_mac(
    key: &ring::hmac::Key,
    version: MacVersion,
    mut body: Value,
) -> bool {
    let Some(declared) = body.as_object_mut().and_then(|entry| entry.remove("mac")) else {
        return false;
    };
    let Some(declared) = declared.as_str() else {
        return false;
    };
    let expected = match version {
        MacVersion::Legacy => {
            let seq = &body["seq"];
            let result_sha = body["result_sha256"].as_str().unwrap_or("");
            let prev = body["prev"].as_str().unwrap_or("");
            let tag = ring::hmac::sign(key, format!("{seq}|{result_sha}|{prev}").as_bytes());
            crate::hex_lower(tag.as_ref())
        }
        // Fails closed: an entry that cannot be serialized does not verify.
        MacVersion::FullEntry => match full_entry_mac(key, &body) {
            Ok(mac) => mac,
            Err(_) => return false,
        },
    };
    constant_time_eq::constant_time_eq(declared.as_bytes(), expected.as_bytes())
}
