//! Update and rollback of the installed binary (#126). Data lives in the state folder, apart from the binary, so neither
//! touches it. The binary being replaced is kept beside the new one as `<name>.replaced-<time>`; only the newest such copy is
//! kept (one a running daemon still uses cannot be removed and is left for later). Windows lets a running binary be renamed,
//! which is what makes updating in place possible.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn stamp() -> String {
    let t = time::OffsetDateTime::now_utc();
    format!(
        "{:04}{:02}{:02}{:02}{:02}{:02}",
        t.year(),
        t.month() as u8,
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

/// A path beside `exe` named `<name>.<tag>-<time>` that does not exist yet. Within the same second the name gains `-001`,
/// `-002`, ... (which still sorts after the bare one), so a rename never overwrites an earlier copy (#624).
fn aside(exe: &Path, tag: &str) -> Result<PathBuf> {
    let name = exe.file_name().context("binary name")?.to_string_lossy();
    let base = format!("{name}.{tag}-{}", stamp());
    let first = exe.with_file_name(&base);
    // symlink_metadata: a dangling link counts as taken, so a rename never lands through one.
    let taken = |p: &Path| std::fs::symlink_metadata(p).is_ok();
    if !taken(&first) {
        return Ok(first);
    }
    (1..1000)
        .map(|n| exe.with_file_name(format!("{base}-{n:03}")))
        .find(|p| !taken(p))
        .context("too many leftover copies of the binary beside it")
}

/// The replaced copies beside `exe`, newest first (the time in their name sorts them).
fn replaced(exe: &Path) -> Result<Vec<PathBuf>> {
    copies(exe, "replaced")
}

/// The `<name>.<tag>-*` files beside `exe`, newest first.
fn copies(exe: &Path, tag: &str) -> Result<Vec<PathBuf>> {
    let name = exe
        .file_name()
        .context("binary name")?
        .to_string_lossy()
        .into_owned();
    let prefix = format!("{name}.{tag}-");
    let mut found: Vec<PathBuf> = std::fs::read_dir(exe.parent().context("binary folder")?)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(&prefix))
        })
        .collect();
    found.sort();
    found.reverse();
    Ok(found)
}

/// Keep only the newest replaced copy (the one `rollback` uses) and drop every `.rolled-back-*` file: those are binaries a
/// past `rollback` set aside, nothing reads them again (#625). The running binary has neither name. A file still in use
/// cannot be removed and stays until a later update.
fn prune(exe: &Path) -> Result<()> {
    let stale = replaced(exe)?
        .into_iter()
        .skip(1)
        .chain(copies(exe, "rolled-back")?);
    for old in stale {
        let _ = std::fs::remove_file(old);
    }
    Ok(())
}

fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut attempts = 0u8;
    loop {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e)
                if cfg!(windows)
                    && e.kind() == std::io::ErrorKind::PermissionDenied
                    && attempts < 5 =>
            {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => return Err(e),
        }
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(ca), Ok(cb)) if ca == cb)
}

fn probe_footnote_version(from: &Path) -> Result<String> {
    let out = std::process::Command::new(from)
        .arg("--version")
        .output()
        .with_context(|| format!("cannot run {}", from.display()))?;
    let version = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || !version.starts_with("footnote ") {
        bail!("{} is not a Footnote binary that runs", from.display());
    }
    Ok(version)
}

fn copy_staged(from: &Path, exe: &Path) -> Result<PathBuf> {
    footnote_core::no_links(from)?;
    let staged = aside(exe, "staged")?;
    footnote_core::no_links(&staged)?;
    let mut src = std::fs::File::open(from).with_context(|| format!("open {}", from.display()))?;
    let mut dst = footnote_core::state::create_private_file_new(&staged)?;
    std::io::copy(&mut src, &mut dst).context("stage the new binary")?;
    dst.sync_all()?;
    drop(dst);
    // Owner-only and executable: the source's loose mode bits (group/world write) are never copied onto the new binary.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(staged)
}

/// Replace the running binary with `from`, after checking that `from` is a Footnote binary that runs.
pub fn update(from: &Path) -> Result<Value> {
    let exe = std::env::current_exe()?;
    update_exe(from, &exe, probe_footnote_version)
}

fn update_exe(
    from: &Path,
    exe: &Path,
    probe: impl FnOnce(&Path) -> Result<String>,
) -> Result<Value> {
    footnote_core::no_links(from)?;
    footnote_core::no_links(exe)?;
    ensure!(
        !same_path(from, exe),
        "refusing to update {} from itself",
        exe.display()
    );
    // Stage first, then probe the staged private copy: the probe runs exactly the bytes that will be installed.
    let staged = copy_staged(from, exe)?;
    let version = match probe(&staged) {
        Ok(v) => v,
        Err(e) => {
            let _ = std::fs::remove_file(&staged);
            return Err(e);
        }
    };
    let warning = lacks_llama(&staged).then_some(
        "the new binary cannot load GGUF models (built without `--features llama`), and Memory is configured with a GGUF model: recall will rank by keyword only and new memories get no vectors. Install a release build, or build with `--features llama` (CONTRIBUTING.md), then `footnote plugins install gguf-runtime --yes`"
    );
    let keep = match aside(exe, "replaced") {
        Ok(k) => k,
        Err(e) => {
            let _ = std::fs::remove_file(&staged);
            return Err(e);
        }
    };
    if let Err(e) = rename_with_retry(exe, &keep) {
        let _ = std::fs::remove_file(&staged);
        return Err(e).context("set the current binary aside");
    }
    if let Err(e) = rename_with_retry(&staged, exe) {
        let _ = std::fs::remove_file(&staged);
        if let Err(rb) = rename_with_retry(&keep, exe) {
            bail!(
                "move the new binary into place ({e:#}); rollback also failed ({rb:#}) — previous binary is at {}",
                keep.display()
            );
        }
        return Err(e).context("move the new binary into place");
    }
    prune(exe)?;
    let plugins_refresh = crate::state::state_dir().map_or(Value::Null, |state| {
        crate::plugins::refresh_note(&state, version.trim_start_matches("footnote "))
    });
    Ok(
        json!({"updated": exe, "version": version, "previous": keep, "warning": warning, "plugins_refresh": plugins_refresh, "note": "`footnote rollback` puts the previous binary back; data in the state folder is not touched"}),
    )
}

/// #515: Memory is configured with a GGUF model and `from` says (in `models list`) it has no llama.cpp. A binary too old to
/// say gives no warning.
fn lacks_llama(from: &Path) -> bool {
    let Ok(state) = crate::state::state_dir() else {
        return false;
    };
    let models: Vec<PathBuf> = footnote_core::config::product_settings(&state, "memory")
        .ok()
        .and_then(|s| serde_json::from_value(s["models"].clone()).ok())
        .unwrap_or_default();
    if !models.iter().any(|m| m.join("model.gguf").exists()) {
        return false;
    }
    let Ok(out) = std::process::Command::new(from)
        .args(["models", "list"])
        .output()
    else {
        return false;
    };
    serde_json::from_slice::<Value>(&out.stdout).is_ok_and(|v| v["llama"] == json!(false))
}

/// GitLab Releases API: the newest release of `johanproust/footnote` (project path URL-encoded, no Accept header needed).
const LATEST: &str =
    "https://gitlab.com/api/v4/projects/johanproust%2Ffootnote/releases/permalink/latest";

/// The release's downloadable files: GitLab keeps them under `assets.links` (GitHub had a flat `assets` array).
pub(crate) fn asset_links(release: &Value) -> Option<&Vec<Value>> {
    release["assets"]["links"].as_array()
}

/// Where an asset is fetched from: `direct_asset_url` (the stable, redirect-free link), else the link's own `url`.
pub(crate) fn asset_url(asset: &Value) -> Option<&str> {
    asset["direct_asset_url"]
        .as_str()
        .or_else(|| asset["url"].as_str())
}

/// `0.1.0-alpha.3` as comparable parts: the numbers, then the pre-release (none sorts after any pre-release).
fn parse(v: &str) -> (Vec<u64>, Option<Vec<String>>) {
    let v = v.trim().trim_start_matches('v');
    let v = v.split_once('+').map_or(v, |(c, _)| c); // build metadata never counts
    let (core, pre) = v.split_once('-').map_or((v, None), |(c, p)| (c, Some(p)));
    let nums = core.split('.').map(|n| n.parse().unwrap_or(0)).collect();
    (
        nums,
        pre.map(|p| p.split('.').map(str::to_string).collect()),
    )
}

/// Whether `latest` is a later version than `current` (semantic versioning, pre-releases included).
fn newer(latest: &str, current: &str) -> bool {
    let (mut ln, lp) = parse(latest);
    let (mut cn, cp) = parse(current);
    let len = ln.len().max(cn.len());
    ln.resize(len, 0); // `1.2` and `1.2.0` are the same version
    cn.resize(len, 0);
    if ln != cn {
        return ln > cn;
    }
    match (lp, cp) {
        (None, Some(_)) => true,
        (Some(_), None) | (None, None) => false,
        (Some(l), Some(c)) => {
            for (a, b) in l.iter().zip(&c) {
                let ord = match (a.parse::<u64>(), b.parse::<u64>()) {
                    (Ok(x), Ok(y)) => x.cmp(&y),
                    _ => a.cmp(b),
                };
                if ord != std::cmp::Ordering::Equal {
                    return ord.is_gt();
                }
            }
            l.len() > c.len()
        }
    }
}

/// The latest release and its Windows installer asset.
fn latest() -> Result<(String, Value, Option<Value>)> {
    latest_from(LATEST)
}

fn latest_from(url: &str) -> Result<(String, Value, Option<Value>)> {
    let release: Value = serde_json::from_str(&crate::models::get_text(url, "footnote-update")?)
        .context("GitLab's release answer")?;
    let tag = release["tag_name"]
        .as_str()
        .context("the release has no tag")?
        .to_string();
    let asset = asset_links(&release).and_then(|a| {
        a.iter()
            .find(|x| {
                x["name"]
                    .as_str()
                    .is_some_and(|n| n.starts_with("Footnote-Setup-") && n.ends_with("-x64.exe"))
            })
            .cloned()
    });
    Ok((tag.trim_start_matches('v').to_string(), release, asset))
}

/// The version an update is measured against: the engine's own, or the launcher's when the `footnote-launcher.exe`
/// beside it is older. An engine updated on its own (`footnote update --from`, a release zip) leaves the launcher behind,
/// and the launcher's update button then said "up to date" for good (23 Nov 2026: launcher 0.2.0 beside engine 0.5.0).
/// The installer replaces both.
fn installed() -> String {
    effective_installed(env!("CARGO_PKG_VERSION"), launcher_version().as_deref())
}

fn effective_installed(engine: &str, launcher: Option<&str>) -> String {
    match launcher {
        Some(l) if newer(engine, l) => l.to_string(),
        _ => engine.to_string(),
    }
}

/// The product version of the launcher installed beside this engine, from its Windows version resource.
#[cfg(windows)]
#[allow(unsafe_code)]
fn launcher_version() -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
    };
    let exe = std::env::current_exe()
        .ok()?
        .with_file_name("footnote-launcher.exe");
    if !exe.is_file() {
        return None;
    }
    let wide: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    let root = [u16::from(b'\\'), 0];
    // SAFETY: `wide` and `root` are NUL-terminated, `buf` is as long as the size Windows asked for, and the fixed-info
    // pointer is read only after Windows returned it with at least `VS_FIXEDFILEINFO`'s length.
    unsafe {
        let size = GetFileVersionInfoSizeW(wide.as_ptr(), std::ptr::null_mut());
        if size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        if GetFileVersionInfoW(wide.as_ptr(), 0, size, buf.as_mut_ptr().cast()) == 0 {
            return None;
        }
        let mut info: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut len = 0u32;
        if VerQueryValueW(
            buf.as_ptr().cast(),
            root.as_ptr(),
            &raw mut info,
            &raw mut len,
        ) == 0
            || info.is_null()
            || (len as usize) < std::mem::size_of::<VS_FIXEDFILEINFO>()
        {
            return None;
        }
        let fixed = info.cast::<VS_FIXEDFILEINFO>().read_unaligned();
        Some(format!(
            "{}.{}.{}",
            fixed.dwProductVersionMS >> 16,
            fixed.dwProductVersionMS & 0xffff,
            fixed.dwProductVersionLS >> 16
        ))
    }
}

#[cfg(not(windows))]
fn launcher_version() -> Option<String> {
    None
}

/// `footnote update --check`: this version, the latest release, and whether it is newer.
pub fn check() -> Result<Value> {
    let current = installed();
    let current = current.as_str();
    let (version, release, asset) = latest()?;
    Ok(json!({
        "installed": current, "latest": version, "newer": newer(&version, current),
        "engine": env!("CARGO_PKG_VERSION"), "launcher": launcher_version(),
        "published_at": release["released_at"], "page": release["_links"]["self"], "notes": release["description"],
        // GitLab release links carry no size, so `bytes` is null (the download job reports its own progress).
        "installer": asset.as_ref().map(|a| a["name"].clone()), "bytes": asset.as_ref().map(|a| a["size"].clone()),
    }))
}

/// `footnote update --download`: fetch the latest Windows installer into `<state>/updates` and check it against the
/// release's `.sha256` file and its `.sig` signature by a pinned release key (#560). Nothing runs here; the launcher starts
/// the installer and closes itself.
pub fn download() -> Result<Value> {
    let state = crate::state::state_dir()?;
    let mut out = download_with(
        &state,
        LATEST,
        &installed(),
        crate::signing::PINNED_RELEASE_KEYS,
        crate::signing::REVOKED_RELEASE_KEY_IDS,
    )?;
    // Installed plugins follow the engine: say which ones the new version will refresh (#388).
    if out["up_to_date"] != true
        && let Some(version) = out["version"].as_str()
    {
        out["plugins_refresh"] = crate::plugins::refresh_note(&state, version);
    }
    Ok(out)
}

/// The link named `name` among the release's assets, and where to fetch it.
fn named_link<'a>(release: &'a Value, name: &str) -> Option<&'a str> {
    asset_links(release)?
        .iter()
        .find(|x| x["name"].as_str() == Some(name))
        .and_then(asset_url)
}

pub(crate) fn download_with(
    state: &Path,
    release_api_url: &str,
    current: &str,
    pinned_keys: &[&str],
    revoked_ids: &[&str],
) -> Result<Value> {
    use crate::signing::{fetch_small_text, valid_download_url, verify_detached};
    let (version, release, asset) = latest_from(release_api_url)?;
    if !newer(&version, current) {
        return Ok(json!({"up_to_date": true, "installed": current, "latest": version}));
    }
    let asset = asset.context("this release has no Windows installer")?;
    let name = asset["name"].as_str().unwrap_or_default().to_string();
    ensure!(
        !name.contains(['/', '\\']) && !name.contains(".."),
        "unexpected installer name {name}"
    );
    let url = asset_url(&asset).context("installer address")?;
    let sum_url = named_link(&release, &format!("{name}.sha256"))
        .context("this release publishes no checksum for its installer")?;
    let sig_url = named_link(&release, &format!("{name}.sig"))
        .with_context(|| format!("this release publishes no signature ({name}.sig)"))?;
    for u in [url, sum_url, sig_url] {
        ensure!(
            valid_download_url(u),
            "refused update address {u}: updates come over HTTPS only"
        );
    }
    let expected = crate::models::parse_checksum(&fetch_small_text(sum_url, "footnote-update")?)?;
    let sig_text = fetch_small_text(sig_url, "footnote-update")?;
    // Refuse a release whose signature does not cover this checksum before downloading anything large.
    let early = verify_detached(
        &sig_text,
        &name,
        &version,
        &expected,
        pinned_keys,
        revoked_ids,
    )
    .context("the installer's signature is not valid; nothing was downloaded")?;
    let floor_file = state.join("update-signature-floor");
    if let Some(ts) = early.timestamp {
        let floor = std::fs::read_to_string(&floor_file)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        ensure!(
            ts >= floor,
            "the release signature is older than one already accepted; refusing a rollback"
        );
    }
    let dir = state.join("updates");
    crate::state::ensure_private_dir(&dir)?;
    footnote_core::no_links(&dir)?;
    let to = dir.join(&name);
    let part = dir.join(format!("{name}.part"));
    let max_bytes = asset["size"]
        .as_u64()
        .filter(|&s| s > 0)
        .map(|s| s.saturating_add(s / 10 + 1024 * 1024))
        .unwrap_or(512 * 1024 * 1024);
    // Already fetched (the launcher downloads first, then installs when the user restarts): reuse it only if it still
    // matches both the checksum and the signature; otherwise it is removed and fetched again.
    let fetched = crate::models::fetch_verified(
        &crate::models::VerifiedDownload {
            state,
            job_kind: "update.download",
            label: &name,
            url,
            dest: &to,
            part: &part,
            max_bytes,
            expected: Some(&expected),
            remove_stale: true,
        },
        |_| {
            "the installer's SHA-256 does not match the release's checksum; nothing was kept".into()
        },
        |_, got| {
            verify_detached(&sig_text, &name, &version, got, pinned_keys, revoked_ids)
                .context("the installer's signature is not valid; nothing was kept")
        },
    )?;
    let (got, verified) = (fetched.sha256, fetched.checked);
    if let Some(ts) = verified.timestamp {
        // Best effort: the floor only ever moves forward.
        let _ = crate::atomic::write_bytes_atomic(&floor_file, ts.to_string().as_bytes());
    }
    footnote_core::no_links(&to)?;
    // Older downloads are not needed once a newer one is verified (even on cache hit).
    for old in std::fs::read_dir(&dir)?.flatten() {
        if old.path() != to {
            let _ = std::fs::remove_file(old.path());
        }
    }
    if fetched.cached {
        return Ok(json!({
            "installer": to, "version": version, "sha256": got, "cached": true,
            "signature_key_id": verified.key_id,
        }));
    }
    Ok(json!({
        "installer": to, "version": version, "sha256": got,
        "signature_key_id": verified.key_id,
    }))
}

/// Put the newest replaced binary back in place; the current one is set aside as a replaced copy too.
pub fn rollback() -> Result<Value> {
    let exe = std::env::current_exe()?;
    rollback_exe(&exe)
}

fn rollback_exe(exe: &Path) -> Result<Value> {
    footnote_core::no_links(exe)?;
    let previous = replaced(exe)?
        .into_iter()
        .next()
        .context("no previous binary to roll back to (none was kept by `footnote update`)")?;
    footnote_core::no_links(&previous)?;
    let current = aside(exe, "rolled-back")?;
    rename_with_retry(exe, &current).context("set the current binary aside")?;
    if let Err(e) = rename_with_retry(&previous, exe) {
        if let Err(rb) = rename_with_retry(&current, exe) {
            bail!(
                "move the previous binary into place ({e:#}); rollback also failed ({rb:#}) — previous binary is at {}",
                current.display()
            );
        }
        return Err(e).context("move the previous binary into place");
    }
    Ok(json!({"restored": exe, "from": previous, "set_aside": current}))
}

#[cfg(test)]
mod tests {
    #[test]
    fn versions_compare_with_pre_releases() {
        use super::{effective_installed, newer};
        // A launcher left behind by an engine-only update makes the update count as not installed yet.
        assert_eq!(effective_installed("0.5.0", Some("0.2.0")), "0.2.0");
        assert_eq!(effective_installed("0.5.0", Some("0.5.0")), "0.5.0");
        assert_eq!(effective_installed("0.5.0", Some("0.6.0")), "0.5.0");
        assert_eq!(effective_installed("0.5.0", None), "0.5.0");
        assert!(newer("0.1.0-alpha.3", "0.1.0-alpha.2"));
        assert!(newer("v0.1.0-alpha.10", "0.1.0-alpha.9"));
        assert!(newer("0.1.0", "0.1.0-alpha.3"));
        assert!(newer("0.2.0-alpha.1", "0.1.9"));
        assert!(!newer("0.1.0-alpha.3", "0.1.0-alpha.3"));
        assert!(!newer("0.1.0-alpha.2", "0.1.0-alpha.3"));
        assert!(!newer("0.1.0-alpha.3", "0.1.0"));
    }

    #[test]
    fn versions_compare_padded_and_without_build_metadata() {
        use super::newer;
        assert!(!newer("v1.2.0", "1.2"));
        assert!(!newer("1.2", "1.2.0"));
        assert!(newer("1.2.1", "1.2"));
        assert!(!newer("1.0.0+b", "1.0.0"));
        assert!(!newer("1.0.0+b2", "1.0.0+b1"));
        assert!(newer("1.0.1+b", "1.0.0"));
        assert!(newer("1.0.0", "1.0.0-alpha.1+x"));
    }

    #[test]
    fn a_second_copy_in_the_same_second_never_overwrites_the_first() {
        let t = tempfile::tempdir().unwrap();
        let exe = t.path().join("footnote.exe");
        let mut made = Vec::new();
        for i in 0..3 {
            let p = super::aside(&exe, "replaced").unwrap();
            assert!(!p.exists());
            std::fs::write(&p, format!("copy {i}")).unwrap();
            made.push(p);
        }
        for (i, p) in made.iter().enumerate() {
            assert_eq!(std::fs::read_to_string(p).unwrap(), format!("copy {i}"));
        }
        // Newest first, even when the stamp repeats.
        let found = super::replaced(&exe).unwrap();
        assert_eq!(found, made.iter().rev().cloned().collect::<Vec<_>>());
    }

    #[test]
    fn pruning_drops_old_rolled_back_binaries_and_keeps_the_rollback_copy() {
        let t = tempfile::tempdir().unwrap();
        let exe = t.path().join("footnote.exe");
        let put = |n: &str| {
            let p = t.path().join(n);
            std::fs::write(&p, n).unwrap();
            p
        };
        put("footnote.exe");
        let old = put("footnote.exe.replaced-20260101000000");
        let keep = put("footnote.exe.replaced-20260102000000");
        let rb1 = put("footnote.exe.rolled-back-20260101000000");
        let rb2 = put("footnote.exe.rolled-back-20260102000000");
        let other = put("footnote.exe.part");
        super::prune(&exe).unwrap();
        assert!(exe.exists() && keep.exists() && other.exists());
        assert!(!old.exists() && !rb1.exists() && !rb2.exists());
    }

    #[test]
    fn gitlab_release_shape_is_read() {
        let release = serde_json::json!({
            "tag_name": "v0.2.0", "description": "notes", "released_at": "2026-11-01T00:00:00Z",
            "assets": {"links": [
                {"name": "a.exe", "url": "https://x/u", "direct_asset_url": "https://x/direct"},
                {"name": "b.sha256", "url": "https://x/only-url"},
            ]}
        });
        let links = super::asset_links(&release).unwrap();
        assert_eq!(super::asset_url(&links[0]), Some("https://x/direct"));
        assert_eq!(super::asset_url(&links[1]), Some("https://x/only-url"));
        assert!(super::asset_links(&serde_json::json!({"assets": {}})).is_none());
    }

    use crate::signing::sign_detached;
    use crate::signing::testkit::{Server, id_of, keypair};

    const NAME: &str = "Footnote-Setup-9.9.9-x64.exe";
    const GENUINE: &[u8] = b"genuine installer bytes";

    /// Serve a release of `NAME` at 9.9.9 whose installer is `installer`, whose `.sha256` matches it, and whose `.sig`
    /// (if any) is `sig`. Asset links point at `link_base` unless it is `None` (then at the server itself).
    fn release(installer: &[u8], sig: Option<String>, link_base: Option<&str>) -> Server {
        let sum = footnote_core::hash(installer);
        let routes = move |base: &str| {
            let mut links = vec![
                serde_json::json!({"name": NAME, "direct_asset_url": format!("{base}/exe")}),
                serde_json::json!({"name": format!("{NAME}.sha256"), "direct_asset_url": format!("{base}/sha")}),
            ];
            if sig.is_some() {
                links.push(serde_json::json!({"name": format!("{NAME}.sig"), "direct_asset_url": format!("{base}/sig")}));
            }
            let rel = serde_json::json!({"tag_name": "v9.9.9", "assets": {"links": links}});
            vec![
                ("/release".to_string(), rel.to_string().into_bytes()),
                ("/sha".to_string(), format!("{sum}  {NAME}\n").into_bytes()),
                ("/exe".to_string(), installer.to_vec()),
                (
                    "/sig".to_string(),
                    sig.clone().unwrap_or_default().into_bytes(),
                ),
            ]
        };
        Server::start(|own: &str| routes(link_base.unwrap_or(own)))
    }

    fn signed(pkcs8: &[u8], bytes: &[u8], asset: &str, version: &str) -> String {
        sign_detached(pkcs8, asset, version, &footnote_core::hash(bytes)).unwrap()
    }

    fn run(
        server: &Server,
        state: &std::path::Path,
        public: &str,
        revoked: &[&str],
    ) -> anyhow::Result<serde_json::Value> {
        super::download_with(
            state,
            &format!("{}/release", server.base),
            "0.1.0",
            &[public],
            revoked,
        )
    }

    fn updates_is_clean(state: &std::path::Path) -> bool {
        let dir = state.join("updates");
        !dir.exists() || std::fs::read_dir(dir).unwrap().next().is_none()
    }

    #[test]
    fn a_signed_installer_downloads_then_is_reused_from_cache() {
        let (pkcs8, public) = keypair();
        let t = tempfile::tempdir().unwrap();
        let server = release(GENUINE, Some(signed(&pkcs8, GENUINE, NAME, "9.9.9")), None);
        let out = run(&server, t.path(), &public, &[]).unwrap();
        assert_eq!(out["signature_key_id"], id_of(&public));
        assert_eq!(
            std::fs::read(t.path().join("updates").join(NAME)).unwrap(),
            GENUINE
        );
        let again = run(&server, t.path(), &public, &[]).unwrap();
        assert_eq!(again["cached"], true);
        assert_eq!(again["signature_key_id"], out["signature_key_id"]);
        assert_eq!(server.hits().iter().filter(|p| *p == "/exe").count(), 1);
    }

    #[test]
    fn a_tampered_installer_with_a_matching_checksum_is_refused() {
        let (pkcs8, public) = keypair();
        let (other, _) = keypair();
        let tampered = b"tampered installer bytes";
        let cases = [
            ("no signature", None),
            (
                "signature of the genuine file",
                Some(signed(&pkcs8, GENUINE, NAME, "9.9.9")),
            ),
            (
                "signature by an unpinned key",
                Some(signed(&other, tampered, NAME, "9.9.9")),
            ),
            (
                "signature replayed from another version",
                Some(signed(&pkcs8, tampered, NAME, "9.9.8")),
            ),
            (
                "signature replayed from another file",
                Some(signed(&pkcs8, tampered, "ggml-vulkan.dll", "9.9.9")),
            ),
            ("garbage", Some("footnote-sig-v1\n".to_string())),
        ];
        for (case, sig) in cases {
            let t = tempfile::tempdir().unwrap();
            let server = release(tampered, sig, None);
            let err = run(&server, t.path(), &public, &[]).unwrap_err();
            assert!(updates_is_clean(t.path()), "{case}: something was kept");
            assert!(
                !server.hits().contains(&"/exe".to_string()),
                "{case}: the installer was downloaded"
            );
            assert!(format!("{err:#}").contains("signature"), "{case}: {err:#}");
        }
    }

    #[test]
    fn a_revoked_key_is_refused() {
        let (pkcs8, public) = keypair();
        let t = tempfile::tempdir().unwrap();
        let server = release(GENUINE, Some(signed(&pkcs8, GENUINE, NAME, "9.9.9")), None);
        let kid = id_of(&public);
        let err = run(&server, t.path(), &public, &[&kid]).unwrap_err();
        assert!(format!("{err:#}").contains("revoked"), "{err:#}");
        assert!(updates_is_clean(t.path()));
    }

    #[test]
    fn a_cached_installer_that_no_longer_matches_is_replaced() {
        let (pkcs8, public) = keypair();
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("updates");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(NAME), b"swapped on disk").unwrap();
        let server = release(GENUINE, Some(signed(&pkcs8, GENUINE, NAME, "9.9.9")), None);
        let out = run(&server, t.path(), &public, &[]).unwrap();
        assert_ne!(out["cached"], true);
        assert_eq!(std::fs::read(dir.join(NAME)).unwrap(), GENUINE);
    }

    /// Serve a release of `NAME` with an explicit checksum file, signature and installer route (`None`: a 404).
    fn release_with(sum: String, sig: String, installer: Option<&'static [u8]>) -> Server {
        Server::start(move |base: &str| {
            let links = vec![
                serde_json::json!({"name": NAME, "direct_asset_url": format!("{base}/exe")}),
                serde_json::json!({"name": format!("{NAME}.sha256"), "direct_asset_url": format!("{base}/sha")}),
                serde_json::json!({"name": format!("{NAME}.sig"), "direct_asset_url": format!("{base}/sig")}),
            ];
            let rel = serde_json::json!({"tag_name": "v9.9.9", "assets": {"links": links}});
            let mut routes = vec![
                ("/release".to_string(), rel.to_string().into_bytes()),
                ("/sha".to_string(), sum.into_bytes()),
                ("/sig".to_string(), sig.into_bytes()),
            ];
            if let Some(bytes) = installer {
                routes.push(("/exe".to_string(), bytes.to_vec()));
            }
            routes
        })
    }

    #[test]
    fn a_failed_or_mismatching_download_leaves_no_part_file() {
        let (pkcs8, public) = keypair();
        let sum = format!("{}  {NAME}\n", footnote_core::hash(GENUINE));
        let sig = signed(&pkcs8, GENUINE, NAME, "9.9.9");
        let cases: [(&str, Option<&'static [u8]>, &str); 2] = [
            ("mismatching", Some(b"other bytes"), "does not match"),
            ("failed", None, "download"),
        ];
        for (case, installer, says) in cases {
            let t = tempfile::tempdir().unwrap();
            let dir = t.path().join("updates");
            std::fs::create_dir_all(&dir).unwrap();
            let part = dir.join(format!("{NAME}.part"));
            std::fs::write(&part, b"stale partial bytes").unwrap();
            let server = release_with(sum.clone(), sig.clone(), installer);
            let err = run(&server, t.path(), &public, &[]).unwrap_err();
            assert!(format!("{err:#}").contains(says), "{case}: {err:#}");
            assert!(
                server.hits().contains(&"/exe".to_string()),
                "{case}: the installer was not requested"
            );
            assert!(!part.exists(), "{case}: the .part file was left behind");
            assert!(updates_is_clean(t.path()), "{case}: something was kept");
        }
    }

    #[test]
    fn a_non_hex_checksum_is_refused_before_downloading() {
        let (pkcs8, public) = keypair();
        let t = tempfile::tempdir().unwrap();
        let server = release_with(
            format!("{}  {NAME}\n", "z".repeat(64)),
            signed(&pkcs8, GENUINE, NAME, "9.9.9"),
            Some(GENUINE),
        );
        let err = run(&server, t.path(), &public, &[]).unwrap_err();
        assert!(
            format!("{err:#}").contains("unreadable checksum file"),
            "{err:#}"
        );
        assert!(!server.hits().contains(&"/exe".to_string()));
        assert!(updates_is_clean(t.path()));
    }

    #[test]
    fn non_https_addresses_are_refused_before_any_request() {
        let t = tempfile::tempdir().unwrap();
        for bad in ["http://example.com/release", "file:///C:/release.json"] {
            let err = super::download_with(t.path(), bad, "0.1.0", &[], &[]).unwrap_err();
            assert!(format!("{err:#}").contains("HTTPS"), "{err:#}");
        }
        let (pkcs8, public) = keypair();
        for base in ["http://example.com", "file:///C:"] {
            let server = release(
                GENUINE,
                Some(signed(&pkcs8, GENUINE, NAME, "9.9.9")),
                Some(base),
            );
            let err = run(&server, t.path(), &public, &[]).unwrap_err();
            assert!(format!("{err:#}").contains("HTTPS"), "{err:#}");
            assert_eq!(
                server.hits(),
                vec!["/release".to_string()],
                "only the release was read"
            );
        }
        assert!(updates_is_clean(t.path()));
    }

    #[test]
    fn cache_hit_prunes_stale_files_in_updates_dir() {
        let (pkcs8, public) = keypair();
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("updates");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(NAME), GENUINE).unwrap();
        let stale = dir.join("old-installer.exe");
        std::fs::write(&stale, b"stale").unwrap();
        let server = release(GENUINE, Some(signed(&pkcs8, GENUINE, NAME, "9.9.9")), None);
        let out = run(&server, t.path(), &public, &[]).unwrap();
        assert_eq!(out["cached"], true);
        assert!(
            !stale.exists(),
            "stale file in updates dir must be pruned even on cache hit"
        );
    }

    #[test]
    fn update_exe_rejects_self_before_probing_and_rolls_back() {
        let t = tempfile::tempdir().unwrap();
        let exe = t.path().join("footnote.exe");
        std::fs::write(&exe, b"old-binary").unwrap();
        let probed = std::cell::Cell::new(false);
        let err = super::update_exe(&exe, &exe, |_| {
            probed.set(true);
            Ok("footnote 9.9.9".to_string())
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("itself"), "{err:#}");
        assert!(!probed.get(), "probe must not run when from == exe");

        let new_bin = t.path().join("new.exe");
        std::fs::write(&new_bin, b"new-binary").unwrap();
        let out = super::update_exe(&new_bin, &exe, |_| Ok("footnote 9.9.9".to_string())).unwrap();
        assert_eq!(out["version"], "footnote 9.9.9");
        assert_eq!(std::fs::read(&exe).unwrap(), b"new-binary");

        let rb = super::rollback_exe(&exe).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"old-binary");
        assert!(std::path::Path::new(rb["set_aside"].as_str().unwrap()).is_file());
    }
}
