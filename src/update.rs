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

/// The replaced copies beside `exe`, newest first (the time in their name sorts them).
fn replaced(exe: &Path) -> Result<Vec<PathBuf>> {
    let name = exe
        .file_name()
        .context("binary name")?
        .to_string_lossy()
        .into_owned();
    let prefix = format!("{name}.replaced-");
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

/// Replace the running binary with `from`, after checking that `from` is a Footnote binary that runs.
pub fn update(from: &Path) -> Result<Value> {
    let exe = std::env::current_exe()?;
    let out = std::process::Command::new(from)
        .arg("--version")
        .output()
        .with_context(|| format!("cannot run {}", from.display()))?;
    let version = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || !version.starts_with("footnote ") {
        bail!("{} is not a Footnote binary that runs", from.display());
    }
    let warning = lacks_llama(from).then_some(
        "the new binary has no llama.cpp, and Memory is configured with a GGUF model: recall will rank by keyword only and new memories get no vectors. Install a release build, or build with `--features llama` (CONTRIBUTING.md)"
    );
    let keep = exe.with_file_name(format!(
        "{}.replaced-{}",
        exe.file_name().context("binary name")?.to_string_lossy(),
        stamp()
    ));
    std::fs::rename(&exe, &keep).context("set the current binary aside")?;
    if let Err(e) = std::fs::copy(from, &exe) {
        let _ = std::fs::rename(&keep, &exe); // put the old one back
        return Err(e).context("copy the new binary into place");
    }
    // Keep only the newest replaced copy; one still in use stays until a later update.
    for old in replaced(&exe)?.into_iter().skip(1) {
        let _ = std::fs::remove_file(old);
    }
    Ok(
        json!({"updated": exe, "version": version, "previous": keep, "warning": warning, "note": "`footnote rollback` puts the previous binary back; data in the state folder is not touched"}),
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
    let (core, pre) = v.split_once('-').map_or((v, None), |(c, p)| (c, Some(p)));
    let nums = core.split('.').map(|n| n.parse().unwrap_or(0)).collect();
    (
        nums,
        pre.map(|p| p.split('.').map(str::to_string).collect()),
    )
}

/// Whether `latest` is a later version than `current` (semantic versioning, pre-releases included).
fn newer(latest: &str, current: &str) -> bool {
    let (ln, lp) = parse(latest);
    let (cn, cp) = parse(current);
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

fn get_text(url: &str) -> Result<String> {
    let mut r = crate::models::agent()
        .get(url)
        .header("User-Agent", "footnote-update")
        .call()
        .with_context(|| format!("read {url}"))?;
    Ok(r.body_mut().read_to_string()?)
}

/// The latest release and its Windows installer asset.
fn latest() -> Result<(String, Value, Option<Value>)> {
    let release: Value =
        serde_json::from_str(&get_text(LATEST)?).context("GitLab's release answer")?;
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
/// release's own `.sha256` file. Nothing runs here; the launcher starts the installer and closes itself.
pub fn download() -> Result<Value> {
    let current = installed();
    let current = current.as_str();
    let (version, release, asset) = latest()?;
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
    let sum_url = asset_links(&release)
        .and_then(|a| {
            a.iter()
                .find(|x| x["name"].as_str() == Some(&format!("{name}.sha256")))
        })
        .and_then(asset_url)
        .context("this release publishes no checksum for its installer")?;
    let expected = get_text(sum_url)?
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_lowercase();
    ensure!(expected.len() == 64, "unreadable checksum file");
    let dir = crate::state::state_dir()?.join("updates");
    crate::state::ensure_private_dir(&dir)?;
    let to = dir.join(&name);
    // Already fetched and verified (the launcher downloads first, then installs when the user restarts): reuse it.
    if to.is_file() && crate::models::sha256_file(&to).is_ok_and(|got| got == expected) {
        return Ok(
            json!({"installer": to, "version": version, "sha256": expected, "cached": true}),
        );
    }
    let part = dir.join(format!("{name}.part"));
    let mut job = footnote_core::jobs::Job::start(
        &crate::state::state_dir()?,
        "update.download",
        &name,
        "bytes",
    )?;
    let max_bytes = asset["size"]
        .as_u64()
        .filter(|&s| s > 0)
        .map(|s| s.saturating_add(s / 10 + 1024 * 1024))
        .unwrap_or(512 * 1024 * 1024);
    let fetched = crate::models::download(url, &part, max_bytes, &mut job);
    job.finish(&fetched);
    if fetched.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    fetched?;
    let got = crate::models::sha256_file(&part)?;
    if got != expected {
        let _ = std::fs::remove_file(&part);
        bail!("the installer's SHA-256 does not match the release's checksum; nothing was kept");
    }
    std::fs::rename(&part, &to)?;
    // Older downloads are not needed once a newer one is verified.
    for old in std::fs::read_dir(&dir)?.flatten() {
        if old.path() != to {
            let _ = std::fs::remove_file(old.path());
        }
    }
    Ok(json!({"installer": to, "version": version, "sha256": got}))
}

/// Put the newest replaced binary back in place; the current one is set aside as a replaced copy too.
pub fn rollback() -> Result<Value> {
    let exe = std::env::current_exe()?;
    let previous = replaced(&exe)?
        .into_iter()
        .next()
        .context("no previous binary to roll back to (none was kept by `footnote update`)")?;
    let current = exe.with_file_name(format!(
        "{}.rolled-back-{}",
        exe.file_name().context("binary name")?.to_string_lossy(),
        stamp()
    ));
    std::fs::rename(&exe, &current).context("set the current binary aside")?;
    if let Err(e) = std::fs::rename(&previous, &exe) {
        let _ = std::fs::rename(&current, &exe);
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
}
