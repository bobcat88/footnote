//! `footnote docs bundle|install|keygen|licence`: prebuilt documentation indexes (#309).
//!
//! A bundle is one file: `FNBUNDLE1\n`, a u32 big-endian manifest length, the manifest JSON, a 64-byte ed25519 signature over
//! exactly those manifest bytes, then the SQLite database. The manifest holds the database's sha256, so the signature covers
//! the data too. There are no archive entries, so there is no entry name that could climb out of the cache; the only names
//! are the manifest's library and version, which must already be in their plain cache form. A bundle is installed only when
//! the signature verifies against a pinned key (or one the user adds with `--trust-key`) and the sha256 matches.
//! Signing: the private key is never in the repository; `docs keygen <file>` makes one and `docs bundle --key <file>` signs.
use crate::{docs, find};
use anyhow::{Context, Result, ensure};
use footnote_core::hex_lower;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const MAGIC: &[u8] = b"FNBUNDLE1\n";
const SIG_DOMAIN: &[u8] = b"footnote-bundle-v1\0";
const MAX_MANIFEST: usize = 64 * 1024;
/// Largest signing key file read (a hex-encoded Ed25519 PKCS#8 key is under 200 bytes).
const MAX_SIGNING_KEY_BYTES: u64 = 1024;
/// Largest bundle a URL install will download (shortcut: one fixed cap; raise it when a real bundle needs it).
const MAX_DOWNLOAD: u64 = 1 << 30;
/// Footnote's release verification keys (hex, ed25519), current first; add the next key here before it signs anything.
/// The matching private keys are kept outside the repository.
const PINNED_KEYS: &[&str] = &["faae7862a8bf81d3b21a739e26039e00335399abc6ad3794473ee4b110ec17fd"];
/// Key ids (see `key_id`) whose bundles are refused even when the key is pinned or passed with `--trust-key`.
const REVOKED_KEY_IDS: &[&str] = &[];

#[derive(Serialize, Deserialize)]
struct Manifest {
    /// Id of the signing key (`key_id`), inside the signed bytes, so install knows which pinned key to check.
    key_id: String,
    library: String,
    site_url: String,
    version: String,
    indexed_unix: u64,
    pages: u64,
    licence: String,
    redistributable: bool,
    db_sha256: String,
    /// Identity of the embedding model(s) the vectors were made with; empty for a keyword-only index.
    embedding_model: String,
}

/// The source licence recorded beside a cache entry (`<version>.licence.json`).
#[derive(Serialize, Deserialize)]
struct Licence {
    name: String,
    redistributable: bool,
    url: String,
}

fn unhex(s: &str) -> Result<Vec<u8>> {
    let s = s.trim();
    ensure!(
        s.len().is_multiple_of(2) && s.is_ascii(),
        "not a hex string"
    );
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(Into::into))
        .collect()
}

/// A key's id: the first 8 bytes of the sha256 of its public key, in hex.
fn key_id(public: &[u8]) -> String {
    hex_lower(&footnote_core::Sha256::digest(public)[..8])
}

fn signing_payload(mj: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(SIG_DOMAIN.len() + mj.len());
    out.extend_from_slice(SIG_DOMAIN);
    out.extend_from_slice(mj);
    out
}

/// Check the manifest signature against the pinned and user-trusted keys: the manifest's `key_id` picks the key, a revoked id is refused.
fn verify(
    mj: &[u8],
    sig: &[u8],
    pinned: &[&str],
    revoked: &[&str],
    trust: &[String],
) -> Result<()> {
    let id = serde_json::from_slice::<Value>(mj)
        .ok()
        .and_then(|v| v["key_id"].as_str().map(String::from))
        .unwrap_or_default();
    ensure!(
        !revoked.contains(&id.as_str()),
        "signing key {id} is revoked: bundle rejected"
    );
    let key = pinned
        .iter()
        .copied()
        .chain(trust.iter().map(String::as_str))
        .filter_map(|k| unhex(k).ok())
        .find(|k| key_id(k) == id)
        .with_context(|| {
            format!(
                "signature key id {id:?} is unknown (no pinned or trusted key): bundle rejected"
            )
        })?;
    UnparsedPublicKey::new(&ED25519, key)
        .verify(&signing_payload(mj), sig)
        .map_err(|_| {
            anyhow::anyhow!("signature does not verify against a trusted key: bundle rejected")
        })
}

/// True when the vectors in a bundle were made with a model this machine has not selected (manifest ids are comma-joined).
fn models_differ(manifest: &str, machine: &[String]) -> bool {
    let mut a: Vec<&str> = manifest.split(',').filter(|x| !x.is_empty()).collect();
    let mut b: Vec<&str> = machine.iter().map(String::as_str).collect();
    a.sort_unstable();
    b.sort_unstable();
    !a.is_empty() && a != b
}

/// A new signing key written to `file` (hex PKCS#8, never overwrites); returns the public half to pin or `--trust-key`.
pub fn keygen(file: &Path) -> Result<Value> {
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
        .map_err(|_| anyhow::anyhow!("no randomness"))?;
    let encoded = zeroize::Zeroizing::new(hex_lower(pkcs8.as_ref()));
    let mut f = footnote_core::state::create_private_file_new(file)?;
    if let Err(err) = f.write_all(encoded.as_bytes()) {
        drop(f);
        let _ = std::fs::remove_file(file);
        return Err(err.into());
    }
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(
        json!({"private_key_file": file, "public_key": hex_lower(pair.public_key().as_ref()), "key_id": key_id(pair.public_key().as_ref()),
        "note": "keep the private key file out of any repository"}),
    )
}

/// Load a signing key from `key`, refusing symlinks/reparse points and oversized files.
fn load_signing_key(key: &Path) -> Result<Ed25519KeyPair> {
    footnote_core::no_links(key)?;
    let file = footnote_core::state::open_regular_read(key)?;
    let mut raw = zeroize::Zeroizing::new(String::new());
    file.take(MAX_SIGNING_KEY_BYTES + 1)
        .read_to_string(&mut raw)
        .with_context(|| format!("read signing key {}", key.display()))?;
    ensure!(
        raw.len() as u64 <= MAX_SIGNING_KEY_BYTES,
        "signing key {} exceeds {MAX_SIGNING_KEY_BYTES} bytes",
        key.display()
    );
    let pkcs8 = zeroize::Zeroizing::new(unhex(&raw)?);
    Ed25519KeyPair::from_pkcs8(&pkcs8)
        .map_err(|_| anyhow::anyhow!("{} is not a signing key from `docs keygen`", key.display()))
}

/// Record a library version's source licence beside its cache entry; `bundle` refuses without it.
pub fn licence(
    state: &Path,
    library: &str,
    version: Option<&str>,
    name: &str,
    redistributable: bool,
    url: &str,
) -> Result<Value> {
    let (_, _, db) = docs::find_entry(state, library, version)?;
    ensure!(!name.trim().is_empty(), "the licence name is empty");
    let rec = Licence {
        name: name.trim().into(),
        redistributable,
        url: url.trim().into(),
    };
    crate::atomic::write_bytes_atomic(
        &docs::licence_sidecar(&db),
        &serde_json::to_vec_pretty(&rec)?,
    )?;
    Ok(json!({"library": library, "licence": rec.name, "redistributable": redistributable}))
}

/// Build a signed bundle of an installed cache entry.
pub fn bundle(
    state: &Path,
    library: &str,
    version: Option<&str>,
    key: &Path,
    out: Option<&Path>,
) -> Result<Value> {
    let (site, version, db) = docs::find_entry(state, library, version)?;
    let _lock = crate::docs::lock_entry(&db)?;
    let lic: Licence = footnote_core::bounded_read(&docs::licence_sidecar(&db))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(|l: &Licence| !l.name.trim().is_empty())
        .with_context(|| {
            format!("no licence recorded for {site} {version}; run `footnote docs licence` first")
        })?;
    ensure!(
        lic.redistributable,
        "{site} {version} is under {:?}, which does not allow redistribution: no bundle",
        lic.name
    );
    let pair = load_signing_key(key)?;
    let out = out
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(format!("{site}-{version}.fnbundle")));
    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    footnote_core::no_links(&out)?;
    footnote_core::no_links(parent)?;
    // A consistent copy (no WAL) in a unique temp directory, so concurrent exports never collide
    // and unrelated `<stem>.db.part` files are never touched.
    let snap_dir = tempfile::Builder::new()
        .prefix(".bundle-snap-")
        .tempdir_in(parent)?;
    let snap = snap_dir.path().join("snapshot.db");
    let c = crate::app::open(&db, false)?;
    c.execute("VACUUM INTO ?1", [snap.to_string_lossy().as_ref()])?;
    let pages: i64 = c.query_row(
        "SELECT count(*) FROM sources WHERE status='indexed'",
        [],
        |r| r.get(0),
    )?;
    let model: String = c
        .query_row(
            "SELECT group_concat(identity) FROM embedding_models",
            [],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .unwrap_or_default();
    drop(c);
    let indexed = std::fs::metadata(&db)?
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let m = Manifest {
        key_id: key_id(pair.public_key().as_ref()),
        library: site.clone(),
        site_url: lic.url,
        version: version.clone(),
        indexed_unix: indexed,
        pages: pages as u64,
        licence: lic.name,
        redistributable: true,
        db_sha256: crate::models::sha256_file(&snap)?,
        embedding_model: model,
    };
    let mj = serde_json::to_vec_pretty(&m)?;
    ensure!(
        mj.len() <= MAX_MANIFEST,
        "manifest too large ({} bytes, max {MAX_MANIFEST})",
        mj.len()
    );
    let sig = pair.sign(&signing_payload(&mj));
    let mut snap_file = std::fs::File::open(&snap)?;
    write_bundle_atomic(&out, parent, &mj, sig.as_ref(), &mut snap_file)?;
    drop(snap_file);
    drop(snap_dir);
    Ok(
        json!({"bundle": out, "library": site, "version": version, "pages": pages, "sha256": m.db_sha256}),
    )
}

/// Stage a signed bundle in a unique temp file in `parent`, sync it, and atomically persist it onto `out`.
fn write_bundle_atomic(
    out: &Path,
    parent: &Path,
    mj: &[u8],
    sig: &[u8],
    payload: &mut dyn Read,
) -> Result<()> {
    ensure!(
        mj.len() <= MAX_MANIFEST,
        "manifest too large ({} bytes, max {MAX_MANIFEST})",
        mj.len()
    );
    let mj_len = u32::try_from(mj.len()).context("manifest length does not fit in u32")?;
    let mut staged = tempfile::Builder::new()
        .prefix(".bundle-out-")
        .suffix(".part")
        .tempfile_in(parent)?;
    let write_res = (|| -> Result<()> {
        staged.write_all(MAGIC)?;
        staged.write_all(&mj_len.to_be_bytes())?;
        staged.write_all(mj)?;
        staged.write_all(sig)?;
        std::io::copy(payload, &mut staged)?;
        staged.flush()?;
        staged.as_file().sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        drop(staged);
        return Err(e);
    }
    footnote_core::no_links(out)?;
    crate::atomic::persist_temp(staged, out).map_err(|e| {
        match e.downcast::<tempfile::PersistError>() {
            Ok(failed) => {
                anyhow::Error::from(failed.error).context(format!("replace {}", out.display()))
            }
            Err(e) => e,
        }
    })
}

/// Install a bundle from a file or an https URL. Nothing reaches the cache until every check has passed.
pub fn install(state: &Path, source: &str, trust: &[String]) -> Result<Value> {
    if !source.starts_with("https://") {
        ensure!(!source.contains("://"), "only https URLs or local files");
        return install_file(state, Path::new(source), trust);
    }
    footnote_core::no_links(state)?;
    crate::state::ensure_private_dir(state)?;
    let root = state.join("docs");
    footnote_core::no_links(&root)?;
    crate::state::ensure_private_dir(&root)?;
    let tmp = tempfile::Builder::new()
        .prefix(".bundle-")
        .suffix(".part")
        .tempfile_in(&root)?
        .into_temp_path();
    fetch(source, &tmp).and_then(|_| install_file(state, &tmp, trust))
}

/// Bounded global timeout for downloading a bundle (shortcut: fixed 5-minute ceiling for up to 1 GiB bundles).
const FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
const FETCH_USER_AGENT: &str = "FootnoteDocs/0.1 (+https://gitlab.com/johanproust/footnote)";

/// Pinned HTTP client for bundle downloads: rustls + OS roots, no proxy, no auto-redirects, global timeout, SSRF blocking.
fn fetch_agent() -> ureq::Agent {
    footnote_library::http::pinned_agent(FETCH_TIMEOUT, FETCH_USER_AGENT)
}

fn fetch_with(agent: &ureq::Agent, url: &str, to: &Path, allow_loopback: bool) -> Result<()> {
    let parsed = url::Url::parse(url).with_context(|| format!("invalid bundle URL {url}"))?;
    ensure!(parsed.scheme() == "https", "only https URLs are allowed");
    let (resp, _final_url) =
        footnote_library::http::get_validated_https(agent, &parsed, allow_loopback, None).map_err(
            |e| match e {
                ureq::Error::StatusCode(403) => {
                    anyhow::anyhow!("download {url}: refused unsafe or non-https redirect")
                }
                other => anyhow::anyhow!("download {url}: {other}"),
            },
        )?;
    let status = resp.status().as_u16();
    ensure!(resp.status().is_success(), "download {url}: HTTP {status}");
    let mut body = resp.into_body();
    let mut f = std::fs::File::create(to)?;
    // One byte past the cap tells "exactly at the cap" from "too big".
    let copied = std::io::copy(&mut body.as_reader().take(MAX_DOWNLOAD + 1), &mut f);
    drop(f);
    let n = match copied {
        Ok(n) => n,
        Err(e) => {
            let _ = std::fs::remove_file(to);
            return Err(e).with_context(|| format!("download {url}"));
        }
    };
    if n > MAX_DOWNLOAD {
        let _ = std::fs::remove_file(to);
        anyhow::bail!("bundle is larger than {MAX_DOWNLOAD} bytes: refused");
    }
    Ok(())
}

/// Download a signed bundle from an https URL with SSRF, redirect-downgrade, timeout, and size guards.
fn fetch(url: &str, to: &Path) -> Result<()> {
    let agent = fetch_agent();
    fetch_with(&agent, url, to, false)
}

fn remove_db_files(db: &Path) {
    let _ = std::fs::remove_file(db);
    let _ = std::fs::remove_file(db.with_extension("install.lock"));
    for suffix in ["-wal", "-shm"] {
        let mut s = db.as_os_str().to_os_string();
        s.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(s));
    }
}

/// Hash and copy bytes from `reader` to `writer`, refusing if the stream exceeds `limit` bytes.
fn hash_copy_limited<R: Read, W: Write>(
    mut reader: R,
    mut writer: W,
    limit: u64,
) -> Result<String> {
    let mut hasher = footnote_core::Sha256::new();
    let buf_len = (limit.saturating_add(1)).clamp(1, 1 << 20) as usize;
    let mut buf = vec![0_u8; buf_len];
    let mut total: u64 = 0;
    loop {
        // Read at most one byte past `limit` so overflow is caught without copying unbounded data.
        let remaining_plus_one = (limit.saturating_add(1)).saturating_sub(total);
        let to_read = remaining_plus_one.min(buf.len() as u64) as usize;
        if to_read == 0 {
            anyhow::bail!("bundle database exceeds {limit} bytes: refused");
        }
        let n = reader.read(&mut buf[..to_read])?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > limit {
            anyhow::bail!("bundle database exceeds {limit} bytes: refused");
        }
        hasher.update(&buf[..n]);
        writer.write_all(&buf[..n])?;
    }
    Ok(hex_lower(&hasher.finalize()))
}

/// True when `v` is already its canonical `docs::safe` cache name and stays a single safe path component.
fn is_canonical_cache_name(safe_kind: &str, v: &str) -> bool {
    if v.is_empty()
        || v.starts_with('.')
        || v.ends_with('.')
        || v.contains("..")
        || v.contains(['/', '\\'])
        || v.chars().any(|c| c.is_control() || !c.is_ascii())
    {
        return false;
    }
    let mut components = Path::new(v).components();
    let single_normal = matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(part)), None) if part == std::ffi::OsStr::new(v)
    );
    single_normal && docs::safe(safe_kind, v).is_ok_and(|canon| canon == v)
}

fn install_file(state: &Path, file: &Path, trust: &[String]) -> Result<Value> {
    install_file_with_limit(state, file, trust, MAX_DOWNLOAD)
}

fn install_file_with_limit(
    state: &Path,
    file: &Path,
    trust: &[String],
    max_db_bytes: u64,
) -> Result<Value> {
    let mut f = std::fs::File::open(file).with_context(|| format!("open {}", file.display()))?;
    let mut magic = [0u8; MAGIC.len()];
    let _ = f.read_exact(&mut magic);
    ensure!(magic == MAGIC, "not a Footnote docs bundle");
    let mut len = [0u8; 4];
    f.read_exact(&mut len).context("bundle truncated")?;
    let len = u32::from_be_bytes(len) as usize;
    ensure!(len <= MAX_MANIFEST, "manifest too large");
    let mut mj = vec![0u8; len];
    f.read_exact(&mut mj).context("bundle truncated")?;
    let mut sig = [0u8; 64];
    f.read_exact(&mut sig).context("bundle truncated")?;
    verify(&mj, &sig, PINNED_KEYS, REVOKED_KEY_IDS, trust)?;
    let m: Manifest = serde_json::from_slice(&mj).context("manifest")?;
    ensure!(m.redistributable, "bundle is not marked redistributable");
    ensure!(!m.licence.trim().is_empty(), "bundle has no licence");
    for (what, safe_kind, v) in [
        ("library", "site", &m.library),
        ("version", "version", &m.version),
    ] {
        ensure!(
            is_canonical_cache_name(safe_kind, v),
            "manifest {what} {v:?} is not a plain cache name"
        );
    }
    let db = docs::cache_db_path(state, &m.library, &m.version);
    let dir = db.parent().context("bundle cache path has no parent")?;
    let _lock = crate::docs::lock_entry(&db)?;
    ensure!(
        !db.exists(),
        "{} {} is already installed",
        m.library,
        m.version
    );
    let staging = tempfile::Builder::new()
        .prefix(".bundle-")
        .tempdir_in(dir)?;
    let part = staging.path().join("corpus.db");
    // Never mix vectors from another model into this machine's search: keep the keyword index only.
    let machine: Vec<String> = crate::models::in_use(state)?
        .iter()
        .filter_map(|p| footnote_search::semantic::identity(Path::new(p)).ok())
        .map(|(id, _)| id)
        .collect();
    let stripped = models_differ(&m.embedding_model, &machine);
    {
        let mut out = std::fs::File::create(&part)?;
        let digest = hash_copy_limited(&mut f, &mut out, max_db_bytes)?;
        drop(out);
        ensure!(
            digest == m.db_sha256,
            "database hash does not match the manifest: bundle rejected"
        );
        let pages: i64 = crate::app::open(&part, false)?.query_row(
            "SELECT count(*) FROM sources WHERE status='indexed'",
            [],
            |r| r.get(0),
        )?;
        ensure!(
            pages as u64 == m.pages,
            "page count does not match the manifest"
        );
        if stripped {
            let c = crate::app::open(&part, true)?;
            c.execute_batch(
                "BEGIN IMMEDIATE; DELETE FROM embeddings; DELETE FROM embedding_models; COMMIT;",
            )?;
            docs::checkpoint_to_single_file(&c)?;
            drop(c);
        }
    }
    let licence_path = docs::licence_sidecar(&db);
    let licence = serde_json::to_vec_pretty(&Licence {
        name: m.licence.clone(),
        redistributable: true,
        url: m.site_url.clone(),
    })?;
    let licence_part = staging.path().join("licence.json");
    std::fs::write(&licence_part, &licence)?;
    let part = tempfile::TempPath::try_from_path(part)?;
    footnote_core::no_links(&licence_path)?;
    let new_licence =
        match tempfile::TempPath::try_from_path(licence_part)?.persist_noclobber(&licence_path) {
            Ok(()) => true,
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                // A retry can reuse the matching sidecar left by an interrupted install.
                footnote_core::no_links(&licence_path)?;
                ensure!(licence_path.is_file(), "bundle licence path is not a file");
                let mut existing = Vec::new();
                std::fs::File::open(&licence_path)?
                    .take(licence.len() as u64 + 1)
                    .read_to_end(&mut existing)?;
                ensure!(existing == licence, "an existing bundle licence differs");
                false
            }
            Err(e) => return Err(e.error.into()),
        };
    if let Err(e) = part.persist_noclobber(&db) {
        if new_licence {
            let _ = std::fs::remove_file(&licence_path);
        }
        return Err(e.error.into());
    }
    if let Err(e) = find::register(state, &db) {
        remove_db_files(&db);
        if new_licence {
            let _ = std::fs::remove_file(&licence_path);
        }
        return Err(e);
    }
    let mut r = json!({"installed": m.library, "version": m.version, "pages": m.pages, "licence": m.licence, "db": db});
    if stripped {
        r["embeddings"] = json!(
            "not installed: the bundle's vectors come from a different model than the ones selected here; keyword search works now, run `footnote docs embed` to rebuild them"
        );
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use footnote_core::Sha256;

    #[test]
    fn key_id_is_the_first_8_bytes_of_the_public_key_sha256() {
        let public: Vec<u8> = (0..32).collect();
        assert_eq!(key_id(&public), "630dcd2966c43366");
    }

    fn pair() -> (Ed25519KeyPair, String) {
        let p = Ed25519KeyPair::from_pkcs8(
            Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
                .unwrap()
                .as_ref(),
        )
        .unwrap();
        let h = hex_lower(p.public_key().as_ref());
        (p, h)
    }
    fn signed(p: &Ed25519KeyPair, id: &str) -> (Vec<u8>, Vec<u8>) {
        let m = serde_json::to_vec(&json!({"key_id": id})).unwrap();
        let s = p.sign(&signing_payload(&m)).as_ref().to_vec();
        (m, s)
    }

    #[test]
    fn second_pinned_key_accepted_revoked_and_unknown_rejected() {
        let (a, ah) = pair();
        let (b, bh) = pair();
        let (ida, idb) = (
            key_id(a.public_key().as_ref()),
            key_id(b.public_key().as_ref()),
        );
        let pinned = [ah.as_str(), bh.as_str()];
        let (m, s) = signed(&b, &idb);
        verify(&m, &s, &pinned, &[], &[]).unwrap();
        let e = verify(&m, &s, &pinned, &[idb.as_str()], &[])
            .unwrap_err()
            .to_string();
        assert!(e.contains("revoked"), "{e}");
        // Revocation also beats --trust-key.
        assert!(verify(&m, &s, &[], &[idb.as_str()], std::slice::from_ref(&bh)).is_err());
        let e = verify(&m, &s, &[ah.as_str()], &[], &[])
            .unwrap_err()
            .to_string();
        assert!(e.contains("unknown"), "{e}");
        // A manifest naming key a but signed by b does not verify.
        let (m, s) = signed(&b, &ida);
        let e = verify(&m, &s, &pinned, &[], &[]).unwrap_err().to_string();
        assert!(e.contains("does not verify"), "{e}");
    }

    #[test]
    fn model_mismatch_means_keyword_only() {
        let m = |x: &str| x.to_string();
        assert!(!models_differ("", &[m("a")]));
        assert!(!models_differ("a,b", &[m("b"), m("a")]));
        assert!(models_differ("a,b", &[m("a")]));
        assert!(models_differ("a", &[]));
    }

    #[test]
    fn bundle_http_client_uses_rustls_with_platform_verifier() {
        let agent = fetch_agent();
        let cfg = agent.config();
        assert_eq!(cfg.tls_config().provider(), ureq::tls::TlsProvider::Rustls);
        assert!(matches!(
            cfg.tls_config().root_certs(),
            ureq::tls::RootCerts::PlatformVerifier
        ));
        // ureq has no built-in provider here: an unset one panics on the first HTTPS connection.
        assert!(
            cfg.tls_config()
                .unversioned_rustls_crypto_provider()
                .is_some()
        );
        assert_eq!(cfg.max_redirects(), 0);
        assert!(cfg.proxy().is_none());
        assert_eq!(cfg.timeouts().global, Some(FETCH_TIMEOUT));
    }

    #[test]
    fn bundle_fetch_blocks_http_ssrf_and_stalled_servers() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("bundle.part");

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&hits);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                seen.fetch_add(1, Ordering::SeqCst);
                // Hold the socket open silently to simulate a stalled server. It outlasts the
                // agent timeout by far, so the fetch can only end through its own timeout.
                std::thread::sleep(std::time::Duration::from_secs(30));
                drop(stream);
            }
        });

        for bad in [
            format!("http://127.0.0.1:{port}/a.fnbundle"),
            format!("https://127.0.0.1:{port}/a.fnbundle"),
            format!("https://localhost:{port}/a.fnbundle"),
            "https://169.254.169.254/latest/a.fnbundle".to_string(),
            "https://10.0.0.1/a.fnbundle".to_string(),
        ] {
            assert!(
                fetch(&bad, &out).is_err(),
                "expected SSRF/scheme block for {bad}"
            );
        }
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // Stalled server must fail under the bounded timeout instead of hanging. The error must be
        // that timeout, not the server giving up. The wall-clock bound is loose (66x the timeout,
        // well under the 30 s stall) so scheduling delays under load cannot flake the test.
        let fast_agent = footnote_library::http::pinned_agent_with_loopback(
            std::time::Duration::from_millis(150),
            FETCH_USER_AGENT,
            true,
        );
        let started = std::time::Instant::now();
        let stalled = fetch_with(
            &fast_agent,
            &format!("https://127.0.0.1:{port}/stalled.fnbundle"),
            &out,
            true,
        );
        let err = stalled.expect_err("a stalled server must not yield a bundle");
        assert!(
            err.to_string().contains("timeout"),
            "expected a timeout, got: {err}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    #[test]
    fn keygen_rejects_symlink_or_junction_and_leaves_target_empty() {
        let t = tempfile::tempdir().unwrap();
        let target = t.path().join("target");
        std::fs::create_dir_all(&target).unwrap();
        let link = t.path().join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(&target)
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed: {status}");
        }
        let key_path = link.join("signing.key");
        assert!(keygen(&key_path).is_err());
        assert!(
            std::fs::read_dir(&target).unwrap().next().is_none(),
            "target directory must remain empty"
        );
    }

    #[test]
    fn keygen_creates_owner_only_key_and_refuses_overwrite() {
        let t = tempfile::tempdir().unwrap();
        let parent = t.path().join("loose-parent");
        std::fs::create_dir_all(&parent).unwrap();
        #[cfg(windows)]
        {
            let grant = std::process::Command::new("icacls")
                .arg(&parent)
                .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
                .output()
                .unwrap();
            assert!(grant.status.success(), "{grant:?}");
        }

        let key_path = parent.join("signing.key");
        keygen(&key_path).unwrap();
        assert!(key_path.is_file());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&key_path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        #[cfg(windows)]
        {
            let out = std::process::Command::new("icacls")
                .arg(&key_path)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            let listing = String::from_utf8_lossy(&out.stdout).to_lowercase();
            let user = std::env::var("USERNAME").unwrap().to_lowercase();
            assert!(
                !listing.contains("(i)"),
                "inherited ACE survived: {listing}"
            );
            assert!(
                !listing.contains("everyone"),
                "Everyone survived: {listing}"
            );
            assert!(
                listing.contains(&format!("\\{user}:")),
                "user missing: {listing}"
            );
            assert!(listing.contains("system:"), "SYSTEM missing: {listing}");
        }

        assert!(keygen(&key_path).is_err(), "keygen must refuse overwrite");
    }

    #[test]
    fn install_file_strips_foreign_vectors_and_cleans_up_on_register_failure() {
        let t = tempfile::tempdir().unwrap();
        let src_db = t.path().join("src.db");
        {
            let c = crate::app::open(&src_db, true).unwrap();
            c.execute(
                "INSERT INTO embedding_models (identity, manifest, helper_sha256, dimension) VALUES ('foreign-model', '{}', 'abc', 4)",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO embeddings (model, kind, id, signature, vector) VALUES ('foreign-model', 'chunk', 1, 'sig', '[0,0,0,0]')",
                [],
            )
            .unwrap();
            docs::checkpoint_to_single_file(&c).unwrap();
        }
        let db_bytes = std::fs::read(&src_db).unwrap();
        let mut h = Sha256::new();
        h.update(&db_bytes);
        let db_sha256 = hex_lower(&h.finalize());

        let (kp, pk_hex) = pair();
        let manifest = Manifest {
            library: "demo".into(),
            version: "1.0.0".into(),
            pages: 0,
            db_sha256,
            embedding_model: "foreign-model".into(),
            licence: "MIT".into(),
            redistributable: true,
            site_url: "https://example.com".into(),
            indexed_unix: 1,
            key_id: hex_lower(&Sha256::digest(kp.public_key().as_ref())[..8]),
        };
        let mj = serde_json::to_vec(&manifest).unwrap();
        let sig = kp.sign(&signing_payload(&mj));

        let bundle_path = t.path().join("demo.fnbundle");
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&bundle_path).unwrap();
            f.write_all(MAGIC).unwrap();
            f.write_all(&(mj.len() as u32).to_be_bytes()).unwrap();
            f.write_all(&mj).unwrap();
            f.write_all(sig.as_ref()).unwrap();
            f.write_all(&db_bytes).unwrap();
        }

        // A failed registry write must roll back both published files.
        let bad_state = t.path().join("bad_state");
        let bad_db = bad_state.join("docs").join("demo").join("1.0.0.db");
        std::fs::create_dir_all(&bad_state).unwrap();
        std::fs::write(bad_state.join("corpora.json"), "invalid json").unwrap();
        let err =
            install_file(&bad_state, &bundle_path, std::slice::from_ref(&pk_hex)).unwrap_err();
        assert!(!err.to_string().is_empty());
        assert!(
            !bad_db.exists(),
            "db must be removed on post-rename failure"
        );
        assert!(!docs::licence_sidecar(&bad_db).exists());

        std::fs::write(docs::licence_sidecar(&bad_db), "previous licence").unwrap();
        assert!(install_file(&bad_state, &bundle_path, std::slice::from_ref(&pk_hex)).is_err());
        assert_eq!(
            std::fs::read_to_string(docs::licence_sidecar(&bad_db)).unwrap(),
            "previous licence"
        );
        assert!(!bad_db.exists());

        // A retry reuses the sidecar left before the database was published.
        let good_state = t.path().join("good_state");
        let good_db = good_state.join("docs").join("demo").join("1.0.0.db");
        std::fs::create_dir_all(good_db.parent().unwrap()).unwrap();
        let licence = serde_json::to_vec_pretty(&Licence {
            name: manifest.licence,
            redistributable: manifest.redistributable,
            url: manifest.site_url,
        })
        .unwrap();
        std::fs::write(docs::licence_sidecar(&good_db), &licence).unwrap();
        let res = install_file(&good_state, &bundle_path, &[pk_hex]).unwrap();
        assert!(res.get("embeddings").is_some());
        assert!(good_db.is_file());
        assert_eq!(
            std::fs::read(docs::licence_sidecar(&good_db)).unwrap(),
            licence
        );
        assert!(good_db.parent().unwrap().read_dir().unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".bundle-")
        }));
        let c = crate::app::open(&good_db, false).unwrap();
        let emb_count: i64 = c
            .query_row("SELECT count(*) FROM embeddings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(emb_count, 0);
    }

    #[test]
    fn verify_rejects_undomain_separated_signature() {
        let (a, ah) = pair();
        let ida = key_id(a.public_key().as_ref());
        let mj = serde_json::to_vec(&json!({"key_id": ida})).unwrap();
        let raw_sig = a.sign(&mj).as_ref().to_vec();
        let err = verify(&mj, &raw_sig, &[ah.as_str()], &[], &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not verify"), "{err}");
    }

    #[test]
    fn install_file_uses_unified_docs_entry_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let src_db = tmp.path().join("src.db");
        {
            let c = crate::app::open(&src_db, true).unwrap();
            docs::checkpoint_to_single_file(&c).unwrap();
        }
        let db_bytes = std::fs::read(&src_db).unwrap();
        let db_sha256 = hex_lower(&Sha256::digest(&db_bytes));

        let (kp, pk_hex) = pair();
        let manifest = Manifest {
            library: "unified-lock-lib".into(),
            version: "1.0.0".into(),
            pages: 0,
            db_sha256,
            embedding_model: String::new(),
            licence: "MIT".into(),
            redistributable: true,
            site_url: "https://example.com".into(),
            indexed_unix: 1,
            key_id: hex_lower(&Sha256::digest(kp.public_key().as_ref())[..8]),
        };
        let mj = serde_json::to_vec(&manifest).unwrap();
        let sig = kp.sign(&signing_payload(&mj));
        let bundle_path = tmp.path().join("bundle.fnbundle");
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&bundle_path).unwrap();
            f.write_all(MAGIC).unwrap();
            f.write_all(&(mj.len() as u32).to_be_bytes()).unwrap();
            f.write_all(&mj).unwrap();
            f.write_all(sig.as_ref()).unwrap();
            f.write_all(&db_bytes).unwrap();
        }
        let db = docs::cache_db_path(&state, &manifest.library, &manifest.version);
        let _ = install_file(&state, &bundle_path, &[pk_hex]).unwrap();
        assert!(
            db.with_extension("lock").exists(),
            "install_file must use unified .lock via docs::lock_entry"
        );
        assert!(
            !db.with_extension("install.lock").exists(),
            "install_file must not create legacy .install.lock"
        );
    }

    #[test]
    fn bundle_uses_unified_docs_entry_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let db = docs::cache_db_path(&state, "bundle-lock-lib", "1.0.0");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        {
            let c = crate::app::open(&db, true).unwrap();
            docs::checkpoint_to_single_file(&c).unwrap();
        }
        let lic = Licence {
            name: "MIT".into(),
            redistributable: true,
            url: "https://example.com".into(),
        };
        std::fs::write(
            docs::licence_sidecar(&db),
            serde_json::to_vec(&lic).unwrap(),
        )
        .unwrap();
        let key_path = tmp.path().join("key.hex");
        let _ = keygen(&key_path).unwrap();
        let out_path = tmp.path().join("out.fnbundle");
        let _ = bundle(
            &state,
            "bundle-lock-lib",
            Some("1.0.0"),
            &key_path,
            Some(&out_path),
        )
        .unwrap();
        assert!(
            db.with_extension("lock").exists(),
            "bundle must acquire unified .lock via docs::lock_entry"
        );
    }

    #[test]
    fn bundle_preserves_preexisting_db_part_and_rejects_oversized_and_linked_out() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let db = docs::cache_db_path(&state, "export-guard", "1.0.0");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        {
            let c = crate::app::open(&db, true).unwrap();
            docs::checkpoint_to_single_file(&c).unwrap();
        }
        let lic = Licence {
            name: "MIT".into(),
            redistributable: true,
            url: "https://example.com".into(),
        };
        std::fs::write(
            docs::licence_sidecar(&db),
            serde_json::to_vec(&lic).unwrap(),
        )
        .unwrap();
        let key_path = tmp.path().join("key.hex");
        let _ = keygen(&key_path).unwrap();

        // (a) Pre-existing report.db.part survives export to report.fnbundle.
        let out_path = tmp.path().join("report.fnbundle");
        let unrelated = tmp.path().join("report.db.part");
        std::fs::write(&unrelated, b"keep-me").unwrap();
        let _ = bundle(
            &state,
            "export-guard",
            Some("1.0.0"),
            &key_path,
            Some(&out_path),
        )
        .unwrap();
        assert!(out_path.is_file());
        assert_eq!(std::fs::read(&unrelated).unwrap(), b"keep-me");

        // (c) Symlink / junction out rejected, target untouched.
        let target = tmp.path().join("target");
        std::fs::create_dir_all(&target).unwrap();
        let link = tmp.path().join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(&target)
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed: {status}");
        }
        let link_out = link.join("report.fnbundle");
        assert!(
            bundle(
                &state,
                "export-guard",
                Some("1.0.0"),
                &key_path,
                Some(&link_out),
            )
            .is_err()
        );
        assert!(std::fs::read_dir(&target).unwrap().next().is_none());

        // (b) Oversized manifest (> MAX_MANIFEST) rejected without writing or clobbering out.
        let big_lic = Licence {
            name: "MIT".into(),
            redistributable: true,
            url: format!("https://example.com/{}", "a".repeat(MAX_MANIFEST)),
        };
        std::fs::write(
            docs::licence_sidecar(&db),
            serde_json::to_vec(&big_lic).unwrap(),
        )
        .unwrap();
        let fresh_out = tmp.path().join("oversized.fnbundle");
        let err = bundle(
            &state,
            "export-guard",
            Some("1.0.0"),
            &key_path,
            Some(&fresh_out),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("manifest"), "{err}");
        assert!(!fresh_out.exists());

        let existing_out = tmp.path().join("existing.fnbundle");
        std::fs::write(&existing_out, b"existing").unwrap();
        assert!(
            bundle(
                &state,
                "export-guard",
                Some("1.0.0"),
                &key_path,
                Some(&existing_out),
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&existing_out).unwrap(), b"existing");
    }

    #[test]
    fn install_file_rejects_oversized_local_bundle_before_unbounded_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let src_db = tmp.path().join("src.db");
        {
            let c = crate::app::open(&src_db, true).unwrap();
            docs::checkpoint_to_single_file(&c).unwrap();
        }
        let db_bytes = std::fs::read(&src_db).unwrap();
        assert!(db_bytes.len() > 1024, "test DB must exceed 1024-byte cap");
        let db_sha256 = hex_lower(&Sha256::digest(&db_bytes));

        let (kp, pk_hex) = pair();
        let manifest = Manifest {
            library: "oversized-local".into(),
            version: "1.0.0".into(),
            pages: 0,
            db_sha256,
            embedding_model: String::new(),
            licence: "MIT".into(),
            redistributable: true,
            site_url: "https://example.com".into(),
            indexed_unix: 1,
            key_id: hex_lower(&Sha256::digest(kp.public_key().as_ref())[..8]),
        };
        let mj = serde_json::to_vec(&manifest).unwrap();
        let sig = kp.sign(&signing_payload(&mj));
        let bundle_path = tmp.path().join("oversized.fnbundle");
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&bundle_path).unwrap();
            f.write_all(MAGIC).unwrap();
            f.write_all(&(mj.len() as u32).to_be_bytes()).unwrap();
            f.write_all(&mj).unwrap();
            f.write_all(sig.as_ref()).unwrap();
            f.write_all(&db_bytes).unwrap();
        }
        let err = install_file_with_limit(&state, &bundle_path, &[pk_hex], 1024)
            .expect_err("expected oversized local bundle failure")
            .to_string();
        assert!(err.contains("exceeds 1024 bytes"), "{err}");
        let db = docs::cache_db_path(&state, &manifest.library, &manifest.version);
        assert!(!db.exists(), "oversized bundle must not install db");
        assert!(
            db.parent().unwrap().read_dir().unwrap().all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".bundle-")
            }),
            "staging temp dir must be cleaned up"
        );
    }

    #[test]
    fn write_bundle_atomic_write_error_leaves_no_partial_out_or_temp_files() {
        struct FailAfter {
            sent: usize,
            limit: usize,
        }
        impl Read for FailAfter {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.sent >= self.limit {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "simulated write/copy failure",
                    ));
                }
                let n = buf.len().min(self.limit - self.sent);
                buf[..n].fill(b'z');
                self.sent += n;
                Ok(n)
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let (kp, _) = pair();
        let mj = serde_json::to_vec(&json!({"key_id": "test"})).unwrap();
        let sig = kp.sign(&signing_payload(&mj));

        let fresh_out = tmp.path().join("partial.fnbundle");
        let mut r = FailAfter {
            sent: 0,
            limit: 128,
        };
        assert!(write_bundle_atomic(&fresh_out, tmp.path(), &mj, sig.as_ref(), &mut r).is_err());
        assert!(!fresh_out.exists(), "must not leave partial bundle");

        let existing_out = tmp.path().join("existing.fnbundle");
        std::fs::write(&existing_out, b"keep-existing-bundle").unwrap();
        let mut r = FailAfter {
            sent: 0,
            limit: 128,
        };
        assert!(write_bundle_atomic(&existing_out, tmp.path(), &mj, sig.as_ref(), &mut r).is_err());
        assert_eq!(
            std::fs::read(&existing_out).unwrap(),
            b"keep-existing-bundle"
        );

        let leftovers: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".bundle-"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
    }

    #[test]
    fn bundle_rejects_symlink_or_junction_and_oversized_signing_key() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let db = docs::cache_db_path(&state, "key-guard", "1.0.0");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        {
            let c = crate::app::open(&db, true).unwrap();
            docs::checkpoint_to_single_file(&c).unwrap();
        }
        let lic = Licence {
            name: "MIT".into(),
            redistributable: true,
            url: "https://example.com".into(),
        };
        std::fs::write(
            docs::licence_sidecar(&db),
            serde_json::to_vec(&lic).unwrap(),
        )
        .unwrap();

        let real_dir = tmp.path().join("real-keys");
        std::fs::create_dir_all(&real_dir).unwrap();
        let real_key = real_dir.join("signing.key");
        let _ = keygen(&real_key).unwrap();
        let link_dir = tmp.path().join("link-keys");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link_dir)
                .arg(&real_dir)
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed: {status}");
        }
        let out_link = tmp.path().join("from-link.fnbundle");
        assert!(
            bundle(
                &state,
                "key-guard",
                Some("1.0.0"),
                &link_dir.join("signing.key"),
                Some(&out_link),
            )
            .is_err(),
            "signing key behind symlink/junction must be rejected"
        );
        assert!(!out_link.exists());

        #[cfg(unix)]
        {
            let sym_key = tmp.path().join("sym.key");
            std::os::unix::fs::symlink(&real_key, &sym_key).unwrap();
            let out_sym = tmp.path().join("from-sym.fnbundle");
            assert!(
                bundle(&state, "key-guard", Some("1.0.0"), &sym_key, Some(&out_sym)).is_err(),
                "symlinked signing key file must be rejected"
            );
            assert!(!out_sym.exists());
        }

        let big_key = tmp.path().join("oversized.key");
        std::fs::write(&big_key, vec![b'a'; (MAX_SIGNING_KEY_BYTES + 1) as usize]).unwrap();
        let out_big = tmp.path().join("from-big.fnbundle");
        let err = bundle(&state, "key-guard", Some("1.0.0"), &big_key, Some(&out_big))
            .expect_err("oversized signing key must be rejected")
            .to_string();
        assert!(err.contains("exceeds"), "{err}");
        assert!(!out_big.exists());

        let leftovers: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".bundle-"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
    }

    #[test]
    fn hash_copy_limited_stops_at_ceiling_before_writing_overflow() {
        struct CountingRepeat {
            read: u64,
        }
        impl Read for CountingRepeat {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                buf.fill(0x5a);
                self.read += buf.len() as u64;
                Ok(buf.len())
            }
        }
        let mut src = CountingRepeat { read: 0 };
        let mut dst = Vec::new();
        let err = hash_copy_limited(&mut src, &mut dst, 4096)
            .unwrap_err()
            .to_string();
        assert!(err.contains("exceeds 4096 bytes"), "{err}");
        assert!(
            src.read <= 4097,
            "reader pulled {} bytes past 4096 cap",
            src.read
        );
        assert!(
            dst.len() <= 4096,
            "writer received {} bytes past 4096 cap",
            dst.len()
        );
        assert!(dst.is_empty(), "overflow chunk must not be written");

        // Exact cap succeeds.
        let exact = vec![0x33u8; 4096];
        let mut exact_dst = Vec::new();
        let digest = hash_copy_limited(exact.as_slice(), &mut exact_dst, 4096).unwrap();
        assert_eq!(exact_dst, exact);
        assert_eq!(digest, hex_lower(&Sha256::digest(&exact)));
    }

    #[test]
    fn bundle_and_install_round_trip_scoped_npm_sites() {
        let cases = [
            (
                "@tanstack/react-table",
                "8.20.0",
                "@tanstack+react-table-npm".to_string(),
            ),
            (
                "@Foo/bar",
                "1.2.3",
                format!("@+{}-npm", footnote_core::hash(b"@Foo/bar")),
            ),
        ];

        for (raw_site, version, expected_site) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let src_state = tmp.path().join("src");
            let dst_state = tmp.path().join("dst");
            let site = docs::safe("site", raw_site).unwrap();
            assert_eq!(site, expected_site);

            let src_db = docs::cache_db_path(&src_state, &site, version);
            std::fs::create_dir_all(src_db.parent().unwrap()).unwrap();
            {
                let c = crate::app::open(&src_db, true).unwrap();
                docs::checkpoint_to_single_file(&c).unwrap();
            }
            licence(
                &src_state,
                raw_site,
                Some(version),
                "MIT",
                true,
                "https://example.com",
            )
            .unwrap();

            let key_path = tmp.path().join("signing.key");
            let key_info = keygen(&key_path).unwrap();
            let pk_hex = key_info["public_key"].as_str().unwrap().to_string();

            let bundle_path = tmp.path().join("scoped.fnbundle");
            let built = bundle(
                &src_state,
                raw_site,
                Some(version),
                &key_path,
                Some(&bundle_path),
            )
            .unwrap();
            assert_eq!(built["library"], expected_site);
            assert_eq!(built["version"], version);

            let installed =
                install_file_with_limit(&dst_state, &bundle_path, &[pk_hex], MAX_DOWNLOAD).unwrap();
            let expected_dst_db = docs::cache_db_path(&dst_state, &expected_site, version);
            assert_eq!(installed["installed"], expected_site);
            assert_eq!(installed["version"], version);
            assert_eq!(
                PathBuf::from(installed["db"].as_str().unwrap()),
                expected_dst_db
            );
            assert!(expected_dst_db.is_file());
            assert!(docs::licence_sidecar(&expected_dst_db).is_file());

            let found = docs::find_entry(&dst_state, raw_site, Some(version)).unwrap();
            assert_eq!(found, (expected_site, version.to_string(), expected_dst_db));
        }
    }

    #[test]
    fn install_file_rejects_non_canonical_and_traversal_manifest_names() {
        let tmp = tempfile::tempdir().unwrap();
        let src_db = tmp.path().join("src.db");
        {
            let c = crate::app::open(&src_db, true).unwrap();
            docs::checkpoint_to_single_file(&c).unwrap();
        }
        let db_bytes = std::fs::read(&src_db).unwrap();
        let db_sha256 = hex_lower(&Sha256::digest(&db_bytes));
        let (kp, pk_hex) = pair();
        let kid = key_id(kp.public_key().as_ref());

        let state = tmp.path().join("state");
        std::fs::create_dir_all(&state).unwrap();

        let bad_cases = [
            ("../evil", "1.0.0"),
            ("@scope/../evil", "1.0.0"),
            ("a/b", "1.0.0"),
            ("a\\b", "1.0.0"),
            ("@tanstack/react-table", "1.0.0"),
            ("@Scope+pkg-npm", "1.0.0"),
            ("foo..bar", "1.0.0"),
            (".hidden", "1.0.0"),
            ("trailing.", "1.0.0"),
            ("bad\0name", "1.0.0"),
            ("", "1.0.0"),
            ("demo", "../evil"),
            ("demo", "1.0/2.0"),
            ("demo", "1.0\\2.0"),
            ("demo", "1..0"),
            ("demo", ".1.0"),
            ("demo", "1.0."),
            ("demo", "1.0\0"),
            ("demo", "@tanstack+react-table-npm"),
            ("demo", "1.0.0+build"),
            ("demo", ""),
        ];

        for (i, (library, version)) in bad_cases.into_iter().enumerate() {
            let manifest = Manifest {
                library: library.into(),
                version: version.into(),
                pages: 0,
                db_sha256: db_sha256.clone(),
                embedding_model: String::new(),
                licence: "MIT".into(),
                redistributable: true,
                site_url: "https://example.com".into(),
                indexed_unix: 1,
                key_id: kid.clone(),
            };
            let mj = serde_json::to_vec(&manifest).unwrap();
            let sig = kp.sign(&signing_payload(&mj));
            let bundle_path = tmp.path().join(format!("bad-{i}.fnbundle"));
            {
                let mut f = std::fs::File::create(&bundle_path).unwrap();
                f.write_all(MAGIC).unwrap();
                f.write_all(&(mj.len() as u32).to_be_bytes()).unwrap();
                f.write_all(&mj).unwrap();
                f.write_all(sig.as_ref()).unwrap();
                f.write_all(&db_bytes).unwrap();
            }

            let err = install_file_with_limit(
                &state,
                &bundle_path,
                std::slice::from_ref(&pk_hex),
                MAX_DOWNLOAD,
            )
            .expect_err(&format!(
                "expected rejection for library={library:?} version={version:?}"
            ))
            .to_string();
            assert!(
                err.contains("is not a plain cache name"),
                "unexpected error for library={library:?} version={version:?}: {err}"
            );
        }

        assert!(!tmp.path().join("evil").exists());
        assert!(!state.join("docs").exists());
    }
}
