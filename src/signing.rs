//! Detached Ed25519 signatures for release files (#560): the Windows installer and the GPU add-on.
//!
//! A `.sha256` published beside a file only catches a broken download: whoever can edit the release can replace both. The
//! release pipeline therefore also publishes `<file>.sig`, signed with a key kept outside the repository, and the binary
//! checks it against the public keys pinned below before a downloaded file is put in place.
//!
//! The signature file is ASCII, six lines, each ending in `\n`, in this exact order:
//!
//! ```text
//! footnote-sig-v1
//! key_id=<16 lowercase hex: the first 8 bytes of the public key's SHA-256>
//! asset=<file name>
//! version=<release version, no leading v>
//! sha256=<64 lowercase hex>
//! sig=<128 lowercase hex: Ed25519 over the first five lines, each with its '\n'>
//! ```
//!
//! `scripts/sign_release.py` writes it in CI; a golden vector in both test suites keeps the two sides in step.
use anyhow::{Context, Result, bail, ensure};
use footnote_core::hex_lower;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};

/// Raw 32-byte Ed25519 public keys (hex) whose signatures are accepted for releases. Rotation: add the new key here, ship a
/// release signed with the old key, then sign with the new one (docs/VERSIONING.md).
pub const PINNED_RELEASE_KEYS: &[&str] =
    &["4a08bd33adfabb61a2965677d0bf6fdd1ad6419a1643683b79acd028800d4e41"];

/// Public keys trusted at runtime for release signatures. In debug builds only, local subprocess tests that override the
/// release endpoint (`FOOTNOTE_GPU_RELEASE_URL`) may also supply an ephemeral 64-hex key via `FOOTNOTE_TEST_RELEASE_PUBKEY`.
pub fn runtime_pinned_keys() -> Vec<String> {
    #[cfg(not(debug_assertions))]
    {
        PINNED_RELEASE_KEYS
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    }
    #[cfg(debug_assertions)]
    {
        let mut keys: Vec<String> = PINNED_RELEASE_KEYS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        if std::env::var_os("FOOTNOTE_GPU_RELEASE_URL").is_some_and(|v| !v.is_empty())
            && let Ok(extra) = std::env::var("FOOTNOTE_TEST_RELEASE_PUBKEY")
        {
            let extra = extra.trim().to_ascii_lowercase();
            if is_lower_hex(&extra, 64) {
                keys.push(extra);
            }
        }
        keys
    }
}

/// Key ids (see `key_id`) refused even when their key is still pinned, for a key known to be compromised.
pub const REVOKED_RELEASE_KEY_IDS: &[&str] = &[];

/// Largest `.sha256` or `.sig` file read from a release.
pub const MAX_TEXT_METADATA_BYTES: u64 = 4096;

const FORMAT: &str = "footnote-sig-v1";
/// Same as v1 plus a signed `timestamp=` (Unix seconds) line after `version=`, so a verifier can refuse a future-dated or
/// older-than-seen signature (#766). v1 stays accepted so existing releases keep verifying.
const FORMAT_V2: &str = "footnote-sig-v2";
/// How far ahead of this machine's clock a signed timestamp may be.
pub const MAX_TIMESTAMP_SKEW_SECS: u64 = 24 * 3600;

/// What a signature check established.
#[derive(Debug, Clone)]
pub struct VerifiedSignature {
    pub key_id: String,
    /// Signed Unix time of the release; None for a v1 signature.
    pub timestamp: Option<u64>,
}

/// A key's id: the first 8 bytes of the SHA-256 of the raw public key, in lowercase hex (as in `bundle.rs`).
pub fn key_id(public: &[u8]) -> String {
    hex_lower(&footnote_core::Sha256::digest(public)[..8])
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// A plain file name: printable ASCII, no path separators, no `..`, no `=` (it would blur the `key=value` lines).
fn check_asset(asset: &str) -> Result<()> {
    ensure!(
        !asset.is_empty()
            && asset.len() <= 255
            && asset.bytes().all(|b| b.is_ascii_graphic())
            && !asset.contains(['/', '\\', '='])
            && asset != "."
            && !asset.contains(".."),
        "unexpected release file name {asset:?}"
    );
    Ok(())
}

/// The version without surrounding spaces or a leading `v`; only `[0-9A-Za-z.+-]` is allowed.
fn normalize_version(version: &str) -> Result<&str> {
    let v = version.trim();
    let v = v.strip_prefix('v').unwrap_or(v);
    ensure!(
        !v.is_empty()
            && v.len() <= 64
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+')),
        "unexpected release version {version:?}"
    );
    Ok(v)
}

/// The signed bytes: the first five lines, each ending in `\n`.
fn payload(key_id: &str, asset: &str, version: &str, sha256: &str) -> String {
    format!("{FORMAT}\nkey_id={key_id}\nasset={asset}\nversion={version}\nsha256={sha256}\n")
}

fn payload_v2(key_id: &str, asset: &str, version: &str, timestamp: u64, sha256: &str) -> String {
    format!(
        "{FORMAT_V2}\nkey_id={key_id}\nasset={asset}\nversion={version}\ntimestamp={timestamp}\nsha256={sha256}\n"
    )
}

/// Like `sign_detached` but writes the v2 envelope with a signed `timestamp`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn sign_detached_v2(
    pkcs8_der: &[u8],
    asset: &str,
    version: &str,
    timestamp: u64,
    sha256: &str,
) -> Result<String> {
    check_asset(asset)?;
    let version = normalize_version(version)?;
    ensure!(
        is_lower_hex(sha256, 64),
        "the SHA-256 must be 64 lowercase hex characters"
    );
    let pair = Ed25519KeyPair::from_pkcs8_maybe_unchecked(pkcs8_der)
        .map_err(|e| anyhow::anyhow!("not an Ed25519 PKCS#8 private key: {e}"))?;
    let signed = payload_v2(
        &key_id(pair.public_key().as_ref()),
        asset,
        version,
        timestamp,
        sha256,
    );
    let sig = pair.sign(signed.as_bytes());
    Ok(format!("{signed}sig={}\n", hex_lower(sig.as_ref())))
}

/// Sign `asset` at `version` whose SHA-256 is `sha256`. `pkcs8_der` may be PKCS#8 v1 (RFC 8410, 48 bytes, as OpenSSL
/// writes) or v2 (with the public key, as `ring` writes). Used by tests; CI signs with `scripts/sign_release.py`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn sign_detached(pkcs8_der: &[u8], asset: &str, version: &str, sha256: &str) -> Result<String> {
    check_asset(asset)?;
    let version = normalize_version(version)?;
    ensure!(
        is_lower_hex(sha256, 64),
        "the SHA-256 must be 64 lowercase hex characters"
    );
    let pair = Ed25519KeyPair::from_pkcs8_maybe_unchecked(pkcs8_der)
        .map_err(|e| anyhow::anyhow!("not an Ed25519 PKCS#8 private key: {e}"))?;
    let signed = payload(&key_id(pair.public_key().as_ref()), asset, version, sha256);
    let sig = pair.sign(signed.as_bytes());
    Ok(format!("{signed}sig={}\n", hex_lower(sig.as_ref())))
}

/// One `name=value` line, the name checked.
fn field<'a>(line: &'a str, name: &str) -> Result<&'a str> {
    line.strip_prefix(name)
        .and_then(|rest| rest.strip_prefix('='))
        .with_context(|| format!("malformed release signature: expected the {name}= line"))
}

/// Check `sig_text` for `expected_asset` at `expected_version` whose bytes hash to `actual_sha256`: the format must be
/// exact, the names, version and hash must match, the key must be pinned and not revoked, and the Ed25519 signature must
/// verify.
pub fn verify_detached(
    sig_text: &str,
    expected_asset: &str,
    expected_version: &str,
    actual_sha256: &str,
    pinned: &[&str],
    revoked: &[&str],
) -> Result<VerifiedSignature> {
    ensure!(
        sig_text.len() as u64 <= MAX_TEXT_METADATA_BYTES,
        "release signature is too large"
    );
    ensure!(
        sig_text.is_ascii() && !sig_text.contains('\r'),
        "malformed release signature: not plain ASCII with LF line endings"
    );
    let body = sig_text
        .strip_suffix('\n')
        .context("malformed release signature: the last line has no line ending")?;
    let lines: Vec<&str> = body.split('\n').collect();
    let v2 = lines[0] == FORMAT_V2;
    ensure!(
        v2 || lines[0] == FORMAT,
        "unsupported release signature format {:?}",
        lines[0]
    );
    let want = if v2 { 7 } else { 6 };
    ensure!(
        lines.len() == want,
        "malformed release signature: expected {want} lines, found {}",
        lines.len()
    );
    let kid = field(lines[1], "key_id")?;
    let asset = field(lines[2], "asset")?;
    let version = field(lines[3], "version")?;
    // v2 carries one more signed line (timestamp) before sha256.
    let (timestamp, rest) = if v2 {
        let raw = field(lines[4], "timestamp")?;
        ensure!(
            !raw.is_empty()
                && raw.len() <= 12
                && raw.bytes().all(|b| b.is_ascii_digit())
                && (raw == "0" || !raw.starts_with('0')),
            "malformed release signature: bad timestamp"
        );
        (Some(raw.parse::<u64>()?), 5)
    } else {
        (None, 4)
    };
    let sha256 = field(lines[rest], "sha256")?;
    let sig = field(lines[rest + 1], "sig")?;
    ensure!(
        is_lower_hex(kid, 16),
        "malformed release signature: bad key_id"
    );
    check_asset(asset)?;
    ensure!(
        normalize_version(version).ok() == Some(version),
        "malformed release signature: bad version"
    );
    ensure!(
        is_lower_hex(sha256, 64),
        "malformed release signature: bad sha256"
    );
    ensure!(
        is_lower_hex(sig, 128),
        "malformed release signature: bad sig"
    );

    ensure!(
        asset == expected_asset,
        "the signature is for {asset}, not {expected_asset}"
    );
    let expected_version = normalize_version(expected_version)?;
    ensure!(
        version == expected_version,
        "the signature is for version {version}, not {expected_version}"
    );
    ensure!(
        sha256 == actual_sha256,
        "the signature is for a file with a different SHA-256"
    );
    ensure!(
        !revoked.contains(&kid),
        "release signing key {kid} is revoked"
    );
    let key = pinned
        .iter()
        .filter_map(|k| unhex(k))
        .find(|k| key_id(k) == kid)
        .with_context(|| format!("release signing key {kid} is not a pinned key"))?;
    let sig = unhex(sig).context("malformed release signature: bad sig")?;
    let signed = match timestamp {
        Some(ts) => payload_v2(kid, asset, version, ts, sha256),
        None => payload(kid, asset, version, sha256),
    };
    if UnparsedPublicKey::new(&ED25519, &key)
        .verify(signed.as_bytes(), &sig)
        .is_err()
    {
        bail!("the release signature does not verify against pinned key {kid}");
    }
    if let Some(ts) = timestamp {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        ensure!(
            ts <= now.saturating_add(MAX_TIMESTAMP_SKEW_SECS),
            "the release signature is dated in the future"
        );
    }
    Ok(VerifiedSignature {
        key_id: kid.to_string(),
        timestamp,
    })
}

/// An `https://` URL with a host.
pub fn is_strict_https_url(url: &str) -> bool {
    url::Url::parse(url)
        .is_ok_and(|u| u.scheme() == "https" && u.host_str().is_some_and(|h| !h.is_empty()))
}

/// Where release files may come from: HTTPS only. Debug builds also allow plain HTTP to this machine, for local tests.
pub fn valid_download_url(url: &str) -> bool {
    if is_strict_https_url(url) {
        return true;
    }
    #[cfg(debug_assertions)]
    if let Ok(u) = url::Url::parse(url)
        && u.scheme() == "http"
        && matches!(u.host_str(), Some("127.0.0.1" | "localhost"))
    {
        return true;
    }
    false
}

/// Read a small text file (`.sha256`, `.sig`) from a release: the address is checked before any request, a redirect may not
/// leave HTTPS, and more than `MAX_TEXT_METADATA_BYTES` is refused.
pub fn fetch_small_text(url: &str, user_agent: &str) -> Result<String> {
    fetch_text_with_limit(url, user_agent, MAX_TEXT_METADATA_BYTES)
}

/// Read bounded UTF-8 metadata text (e.g. `.sha256`, `.sig`, or signed `plugins-manifest.json`) from a release: the
/// address is checked before any request, a redirect may not leave HTTPS, and more than `max_bytes` is refused.
pub fn fetch_text_with_limit(url: &str, user_agent: &str, max_bytes: u64) -> Result<String> {
    use std::io::Read as _;
    use ureq::ResponseExt as _;
    ensure!(
        valid_download_url(url),
        "refused to fetch {url}: release files must come over HTTPS only"
    );
    let response = crate::models::agent()
        .get(url)
        .header("User-Agent", user_agent)
        .call()
        .with_context(|| format!("read {url}"))?;
    ensure!(
        response.status().is_success(),
        "read {url}: HTTP {}",
        response.status()
    );
    let landed = response.get_uri().to_string();
    ensure!(
        valid_download_url(&landed),
        "read {url}: redirected to {landed}, which is not HTTPS"
    );
    let mut bytes = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {url}"))?;
    ensure!(
        bytes.len() as u64 <= max_bytes,
        "read {url}: more than {max_bytes} bytes"
    );
    String::from_utf8(bytes).with_context(|| format!("read {url}: not UTF-8 text"))
}

/// Test helpers shared with `update.rs` and `gpu.rs`: throwaway keys only.
#[cfg(test)]
pub(crate) mod testkit {
    use ring::signature::{Ed25519KeyPair, KeyPair};

    /// A fresh key: its PKCS#8 bytes and its public key in hex.
    pub fn keypair() -> (Vec<u8>, String) {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
            .unwrap()
            .as_ref()
            .to_vec();
        let public = footnote_core::hex_lower(
            Ed25519KeyPair::from_pkcs8(&pkcs8)
                .unwrap()
                .public_key()
                .as_ref(),
        );
        (pkcs8, public)
    }

    /// The key id of a public key given in hex.
    pub fn id_of(public_hex: &str) -> String {
        super::key_id(&super::unhex(public_hex).unwrap())
    }

    /// A loopback HTTP server answering `routes` (path, body; anything else is a 404) until `stop` is called. Every
    /// requested path is recorded, so a test can tell which requests were made.
    pub struct Server {
        pub base: String,
        pub hits: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Server {
        /// `routes` gets the server's base address, so served documents can link back to it.
        pub fn start(routes: impl FnOnce(&str) -> Vec<(String, Vec<u8>)>) -> Self {
            use std::io::{Read, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let routes = routes(&base);
            let hits = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = hits.clone();
            let handle = std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    if path == "/__stop" {
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                        break;
                    }
                    seen.lock().unwrap().push(path.clone());
                    let (status, body) = routes
                        .iter()
                        .find(|(p, _)| *p == path)
                        .map_or(("404 Not Found", &b""[..]), |(_, b)| {
                            ("200 OK", b.as_slice())
                        });
                    let header = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(body);
                }
            });
            Self {
                base,
                hits,
                handle: Some(handle),
            }
        }

        pub fn hits(&self) -> Vec<String> {
            self.hits.lock().unwrap().clone()
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = crate::models::agent()
                .get(&format!("{}/__stop", self.base))
                .call();
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 8032 section 7.1 test 1 seed, wrapped as RFC 8410 PKCS#8 v1. Public test data, not a release key.
    const GOLDEN_SEED: &str = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
    const GOLDEN_PUBLIC: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    /// Shared with `scripts/test_sign_release.py`, which makes the same file with OpenSSL.
    const GOLDEN_SIG: &str = include_str!("../scripts/testdata/golden.sig");

    fn golden_pkcs8() -> Vec<u8> {
        unhex(&format!("302e020100300506032b657004220420{GOLDEN_SEED}")).unwrap()
    }

    fn signed(asset: &str, version: &str, sha: &str) -> (String, String) {
        let (pkcs8, public) = testkit::keypair();
        (sign_detached(&pkcs8, asset, version, sha).unwrap(), public)
    }

    #[test]
    fn golden_vector_matches_openssl() {
        let ours = sign_detached(
            &golden_pkcs8(),
            "Footnote-Setup-1.2.3-x64.exe",
            "v1.2.3",
            EMPTY_SHA256,
        )
        .unwrap();
        assert_eq!(ours, GOLDEN_SIG);
        let ok = verify_detached(
            GOLDEN_SIG,
            "Footnote-Setup-1.2.3-x64.exe",
            "1.2.3",
            EMPTY_SHA256,
            &[GOLDEN_PUBLIC],
            &[],
        )
        .unwrap();
        assert_eq!(ok.key_id, key_id(&unhex(GOLDEN_PUBLIC).unwrap()));
    }

    #[test]
    fn pinned_key_id_matches_the_release_key() {
        assert_eq!(
            key_id(&unhex(PINNED_RELEASE_KEYS[0]).unwrap()),
            "1e95948987e88ef7"
        );
    }

    #[test]
    fn v2_keys_sign_and_verify() {
        let sha = "ab".repeat(32);
        let (sig, public) = signed("a.exe", "0.9.0", &sha);
        let ok = verify_detached(&sig, "a.exe", "v0.9.0", &sha, &[&public], &[]).unwrap();
        assert_eq!(ok.key_id, key_id(&unhex(&public).unwrap()));
    }

    #[test]
    fn replays_tampering_and_unknown_or_revoked_keys_are_refused() {
        let sha = "ab".repeat(32);
        let (sig, public) = signed("a.exe", "0.9.0", &sha);
        let pinned = [public.as_str()];
        let check = |text: &str, asset: &str, version: &str, sha: &str| {
            verify_detached(text, asset, version, sha, &pinned, &[])
        };
        assert!(check(&sig, "b.exe", "0.9.0", &sha).is_err(), "other asset");
        assert!(
            check(&sig, "a.exe", "0.9.1", &sha).is_err(),
            "other version"
        );
        assert!(
            check(&sig, "a.exe", "0.9.0", &"cd".repeat(32)).is_err(),
            "other file"
        );
        let (other_sig, _) = signed("a.exe", "0.9.0", &sha);
        assert!(
            check(&other_sig, "a.exe", "0.9.0", &sha).is_err(),
            "unpinned key"
        );
        let kid = key_id(&unhex(&public).unwrap());
        let err = verify_detached(&sig, "a.exe", "0.9.0", &sha, &pinned, &[&kid])
            .unwrap_err()
            .to_string();
        assert!(err.contains("revoked"), "{err}");
        // A changed signed field breaks the signature even when the caller expects the new value.
        let forged = sig.replace("version=0.9.0", "version=0.9.9");
        let err = check(&forged, "a.exe", "0.9.9", &sha)
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not verify"), "{err}");
    }

    #[test]
    fn the_format_is_strict() {
        let sha = "ab".repeat(32);
        let (sig, public) = signed("a.exe", "0.9.0", &sha);
        let check = |text: &str| verify_detached(text, "a.exe", "0.9.0", &sha, &[&public], &[]);
        assert!(check(&sig).is_ok());
        let lines: Vec<&str> = sig.lines().collect();
        let join = |l: &[&str]| l.iter().map(|x| format!("{x}\n")).collect::<String>();
        let mut swapped = lines.clone();
        swapped.swap(2, 3);
        let mut duplicated = lines.clone();
        duplicated.insert(2, lines[2]);
        for bad in [
            sig.replace('\n', "\r\n"),
            sig.trim_end().to_string(),
            format!("{sig}\n"),
            format!("{sig}extra=1\n"),
            join(&lines[..5]),
            join(&swapped),
            join(&duplicated),
            sig.replace(&sha, &sha.to_uppercase()),
            sig.replacen("footnote-sig-v1", "footnote-sig-v2", 1),
            sig.replace("key_id=", "key_id ="),
        ] {
            assert!(check(&bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn v2_signatures_carry_a_signed_timestamp_and_refuse_the_future() {
        let (pkcs8, public) = testkit::keypair();
        let sha = "ab".repeat(32);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let check = |text: &str| verify_detached(text, "a.exe", "0.9.0", &sha, &[&public], &[]);
        let ok = sign_detached_v2(&pkcs8, "a.exe", "0.9.0", now, &sha).unwrap();
        assert_eq!(check(&ok).unwrap().timestamp, Some(now));
        // The timestamp is signed: editing it breaks the signature.
        let edited = ok.replace(
            &format!("timestamp={now}"),
            &format!("timestamp={}", now - 1),
        );
        assert!(
            check(&edited)
                .unwrap_err()
                .to_string()
                .contains("does not verify")
        );
        let future = sign_detached_v2(
            &pkcs8,
            "a.exe",
            "0.9.0",
            now + MAX_TIMESTAMP_SKEW_SECS + 3600,
            &sha,
        )
        .unwrap();
        assert!(check(&future).unwrap_err().to_string().contains("future"));
        let padded = ok.replace(&format!("timestamp={now}"), &format!("timestamp=0{now}"));
        assert!(check(&padded).is_err());
    }

    #[test]
    fn signing_refuses_unsafe_names_and_hashes() {
        let (pkcs8, _) = testkit::keypair();
        let sha = "ab".repeat(32);
        for asset in ["../a.exe", "a/b", "a\\b", "a b", "a=b", "", "a\n", "."] {
            assert!(
                sign_detached(&pkcs8, asset, "1.0.0", &sha).is_err(),
                "{asset:?}"
            );
        }
        assert!(sign_detached(&pkcs8, "a.exe", " ", &sha).is_err());
        assert!(sign_detached(&pkcs8, "a.exe", "1.0 0", &sha).is_err());
        assert!(sign_detached(&pkcs8, "a.exe", "1.0.0", &sha.to_uppercase()).is_err());
        assert!(sign_detached(&pkcs8, "a.exe", "1.0.0", "abc").is_err());
    }

    #[test]
    fn only_https_urls_are_strict() {
        assert!(is_strict_https_url("https://gitlab.com/x"));
        assert!(!is_strict_https_url("http://example.com/x"));
        assert!(!is_strict_https_url("http://127.0.0.1:8080/x"));
        assert!(!is_strict_https_url("file:///C:/x"));
        assert!(!is_strict_https_url("not a url"));
        assert!(!valid_download_url("http://example.com/x"));
        assert!(!valid_download_url("file:///C:/x"));
        assert!(!valid_download_url("http://127.0.0.1.example.com/x"));
        assert_eq!(
            valid_download_url("http://127.0.0.1:8080/x"),
            cfg!(debug_assertions)
        );
    }

    #[test]
    fn fetch_refuses_a_non_https_address_before_any_request() {
        let err = fetch_small_text("http://example.com/a.sig", "t")
            .unwrap_err()
            .to_string();
        assert!(err.contains("HTTPS"), "{err}");
    }
}
