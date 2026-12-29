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

/// The replaced copies beside `exe`, newest first.
fn replaced(exe: &Path) -> Result<Vec<PathBuf>> {
    copies(exe, "replaced")
}

/// The `<name>.<tag>-*` files beside `exe`, newest first: by modified time, then by the time in the name. Installers
/// before #1132 stamped local time, which can put an older copy's name ahead of a newer one's; the file time cannot lie.
fn copies(exe: &Path, tag: &str) -> Result<Vec<PathBuf>> {
    let name = exe
        .file_name()
        .context("binary name")?
        .to_string_lossy()
        .into_owned();
    let prefix = format!("{name}.{tag}-");
    let mut found: Vec<(std::time::SystemTime, PathBuf)> =
        std::fs::read_dir(exe.parent().context("binary folder")?)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with(&prefix))
            })
            .map(|p| {
                let modified = std::fs::symlink_metadata(&p)
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                (modified, p)
            })
            .collect();
    found.sort();
    found.reverse();
    Ok(found.into_iter().map(|(_, p)| p).collect())
}

const STAGED_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Keep only the newest replaced copy (the one `rollback` uses), drop every `.rolled-back-*` file (binaries a past
/// `rollback` set aside, nothing reads them again, #625), and drop `.staged-*` leftovers older than one day. The running
/// binary has none of these names. A file still in use cannot be removed and stays until a later update.
fn prune(exe: &Path) -> Result<()> {
    let now = std::time::SystemTime::now();
    let stale_staged = copies(exe, "staged")?.into_iter().filter(|p| {
        std::fs::symlink_metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age > STAGED_MAX_AGE)
    });
    let stale = replaced(exe)?
        .into_iter()
        .skip(1)
        .chain(copies(exe, "rolled-back")?)
        .chain(stale_staged);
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
                    && footnote_core::state::is_windows_sharing_or_lock_error(&e)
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
    let mut attempts = 0u8;
    let out = loop {
        match std::process::Command::new(from).arg("--version").output() {
            Ok(out) => break out,
            Err(e)
                if cfg!(windows)
                    && footnote_core::state::is_windows_sharing_or_lock_error(&e)
                    && attempts < 5 =>
            {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => return Err(e).with_context(|| format!("cannot run {}", from.display())),
        }
    };
    let version = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || !version.starts_with("footnote ") {
        bail!("{} is not a Footnote binary that runs", from.display());
    }
    Ok(version)
}

/// The most a Footnote program or plugin file copied from disk may hold.
pub(crate) const MAX_COPY_BYTES: u64 = 1 << 30;

/// Copy the regular file at `from` (never through a link) into `to`, refusing one that holds more than `max` bytes.
pub(crate) fn copy_regular(from: &Path, to: &mut std::fs::File, max: u64) -> Result<u64> {
    use std::io::Read as _;
    let src = footnote_core::state::open_regular_read(from)?;
    let copied = std::io::copy(&mut src.take(max.saturating_add(1)), to)?;
    ensure!(
        copied <= max,
        "{} is larger than {max} bytes",
        from.display()
    );
    Ok(copied)
}

fn copy_staged(from: &Path, exe: &Path) -> Result<PathBuf> {
    footnote_core::no_links(from)?;
    let staged = aside(exe, "staged")?;
    footnote_core::no_links(&staged)?;
    let dst = footnote_core::state::create_private_file_new(&staged)?;
    if let Err(e) = write_staged_file(from, &staged, dst) {
        let _ = std::fs::remove_file(&staged);
        return Err(e);
    }
    Ok(staged)
}

fn write_staged_file(from: &Path, staged: &Path, mut dst: std::fs::File) -> Result<()> {
    copy_regular(from, &mut dst, MAX_COPY_BYTES).context("stage the new binary")?;
    dst.sync_all().context("sync the staged binary")?;
    drop(dst);
    // Owner-only and executable: the source's loose mode bits (group/world write) are never copied onto the new binary.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(staged, std::fs::Permissions::from_mode(0o700))
            .context("set permissions on the staged binary")?;
    }
    #[cfg(not(unix))]
    let _ = staged;
    Ok(())
}

/// Replace the running binary with `from`, after checking that `from` is a Footnote binary that runs.
pub fn update(from: &Path, refresh_plugins: bool) -> Result<Value> {
    let exe = std::env::current_exe()?;
    update_exe(from, &exe, probe_footnote_version, |placed, new_version| {
        refresh_plugins_after_swap(placed, new_version, refresh_plugins)
    })
}

fn refresh_plugins_after_swap(exe: &Path, new_version: &str, auto_refresh: bool) -> Value {
    let Ok(state) = crate::state::state_dir() else {
        return Value::Null;
    };
    let note = crate::plugins::refresh_note(&state, new_version);
    if note.is_null() || !auto_refresh {
        return note;
    }
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["update", "--refresh-plugins"])
        .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    match cmd.output() {
        Ok(out) if out.status.success() => serde_json::from_slice::<Value>(&out.stdout)
            .unwrap_or_else(|e| {
                json!({
                    "error": format!("could not parse plugin refresh output: {e}"),
                    "note": note["note"],
                })
            }),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            json!({
                "error": if stderr.is_empty() {
                    format!("plugin refresh exited with {}", out.status)
                } else {
                    stderr
                },
                "note": note["note"],
            })
        }
        Err(e) => json!({
            "error": format!("could not start plugin refresh: {e}"),
            "note": note["note"],
        }),
    }
}

fn update_exe(
    from: &Path,
    exe: &Path,
    probe: impl FnOnce(&Path) -> Result<String>,
    refresh: impl FnOnce(&Path, &str) -> Value,
) -> Result<Value> {
    update_exe_with_prune(from, exe, probe, prune, refresh)
}

fn update_exe_with_prune(
    from: &Path,
    exe: &Path,
    probe: impl FnOnce(&Path) -> Result<String>,
    prune_fn: impl FnOnce(&Path) -> Result<()>,
    refresh: impl FnOnce(&Path, &str) -> Value,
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
    if let Err(e) = prune_fn(exe) {
        eprintln!("warning: could not prune old binary copies: {e:#}");
    }
    let plugins_refresh = refresh(exe, version.trim_start_matches("footnote "));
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

/// GitLab Releases API base for `johanproust/footnote`.
pub(crate) const GITLAB_RELEASES_API_BASE: &str =
    "https://gitlab.com/api/v4/projects/johanproust%2Ffootnote/releases";
/// GitLab Releases API: the newest release of `johanproust/footnote` (project path URL-encoded, no Accept header needed).
const LATEST: &str =
    "https://gitlab.com/api/v4/projects/johanproust%2Ffootnote/releases/permalink/latest";
/// Read-only GitHub mirror API endpoints used only when GitLab is unreachable or rate-limited.
const GITHUB_LATEST: &str = "https://api.github.com/repos/bobcat88/footnote/releases/latest";
pub(crate) const GITHUB_RELEASES_API_BASE: &str =
    "https://api.github.com/repos/bobcat88/footnote/releases/tags";
pub(crate) const GITHUB_DOWNLOAD_BASE: &str =
    "https://github.com/bobcat88/footnote/releases/download";

/// Map an official GitLab release API URL to its read-only GitHub mirror API URL.
/// Custom or loopback test URLs return `None` so tests never touch external hosts.
pub(crate) fn github_mirror_api_url(release_api_url: &str) -> Option<String> {
    if release_api_url == LATEST {
        return Some(GITHUB_LATEST.to_string());
    }
    let tag = release_api_url
        .strip_prefix(GITLAB_RELEASES_API_BASE)?
        .strip_prefix('/')?;
    if tag.is_empty() || tag.contains('/') || tag == "permalink" {
        return None;
    }
    Some(format!("{GITHUB_RELEASES_API_BASE}/{tag}"))
}

/// Map an official tagged GitLab release API URL (`.../releases/vX.Y.Z`) to its direct GitHub
/// release download base (`https://github.com/bobcat88/footnote/releases/download/vX.Y.Z`).
/// Bypasses `api.github.com` rate limits while keeping full `.sha256`, `.sig`, and manifest checks.
pub(crate) fn github_direct_download_base(release_api_url: &str) -> Option<String> {
    let tag = release_api_url
        .strip_prefix(GITLAB_RELEASES_API_BASE)?
        .strip_prefix('/')?;
    if !tag.starts_with('v') || tag.contains('/') {
        return None;
    }
    Some(format!("{GITHUB_DOWNLOAD_BASE}/{tag}"))
}

/// Marks an error as non-transport (HTTPS policy, size cap, integrity, or local FS) so mirror fallback fails closed.
#[derive(Debug)]
pub(crate) struct NonRetryableError(pub(crate) anyhow::Error);

impl std::fmt::Display for NonRetryableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for NonRetryableError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

pub(crate) fn fatal_err(err: anyhow::Error) -> anyhow::Error {
    anyhow::Error::new(NonRetryableError(err))
}

/// Whether a fetch/staging error is a transport or availability failure eligible for mirror fallback
/// (never HTTPS policy, redirect downgrade, size cap, UTF-8, or typed local/fatal errors).
pub(crate) fn is_transport_fetch_err(err: &anyhow::Error) -> bool {
    if err.chain().any(|cause| {
        cause.is::<NonRetryableError>()
            || matches!(
                cause.downcast_ref::<ureq::Error>(),
                Some(ureq::Error::RequireHttpsOnly(_) | ureq::Error::TlsRequired)
            )
    }) {
        return false;
    }
    let msg = format!("{err:#}").to_ascii_lowercase();
    !(msg.contains("release files must come over https only")
        || msg.contains("configured for https only")
        || msg.contains("tls required")
        || msg.contains("redirected to ")
        || msg.contains("more than ")
        || msg.contains("exceeding cap of")
        || msg.contains("exceeded cap of")
        || msg.contains("not utf-8 text")
        || msg.contains("symlinks/reparse points are not allowed"))
}

/// The release's downloadable files: GitLab keeps them under `assets.links`, GitHub under `assets`.
pub(crate) fn asset_links(release: &Value) -> Option<&Vec<Value>> {
    release["assets"]["links"]
        .as_array()
        .or_else(|| release["assets"].as_array())
}

/// Where an asset is fetched from: GitLab `direct_asset_url`, GitHub `browser_download_url`, else `url`.
pub(crate) fn asset_url(asset: &Value) -> Option<&str> {
    asset["direct_asset_url"]
        .as_str()
        .or_else(|| asset["browser_download_url"].as_str())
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

/// The latest release and its Windows installer asset (falling back to the read-only GitHub mirror).
fn latest() -> Result<(String, Value, Option<Value>)> {
    latest_with_fallback(LATEST, Some(GITHUB_LATEST))
}

fn latest_with_fallback(
    primary_url: &str,
    fallback_url: Option<&str>,
) -> Result<(String, Value, Option<Value>)> {
    match latest_from(primary_url) {
        Ok(found) => Ok(found),
        Err(primary_err) => {
            if !is_transport_fetch_err(&primary_err) {
                return Err(primary_err);
            }
            let Some(fb) = fallback_url else {
                return Err(primary_err);
            };
            latest_from(fb).map_err(|fb_err| {
                anyhow::anyhow!(
                    "could not read latest release from GitLab ({primary_err:#}) or GitHub mirror ({fb_err:#})"
                )
            })
        }
    }
}

fn latest_from(url: &str) -> Result<(String, Value, Option<Value>)> {
    let release: Value = serde_json::from_str(&crate::models::get_text(url, "footnote-update")?)
        .context("release metadata answer")?;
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
        "published_at": release.get("released_at").filter(|v| !v.is_null()).or_else(|| release.get("published_at")),
        "page": release["_links"].get("self").filter(|v| !v.is_null()).or_else(|| release.get("html_url")),
        "notes": release.get("description").filter(|v| !v.is_null()).or_else(|| release.get("body")),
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

enum AttemptError {
    Transport(anyhow::Error),
    Fatal(anyhow::Error),
}

pub(crate) fn download_with(
    state: &Path,
    release_api_url: &str,
    current: &str,
    pinned_keys: &[&str],
    revoked_ids: &[&str],
) -> Result<Value> {
    let fallback = github_mirror_api_url(release_api_url);
    download_with_fallback(
        state,
        release_api_url,
        fallback.as_deref(),
        current,
        env!("CARGO_PKG_VERSION"),
        pinned_keys,
        revoked_ids,
    )
}

fn download_with_fallback(
    state: &Path,
    primary_url: &str,
    fallback_url: Option<&str>,
    current: &str,
    engine: &str,
    pinned_keys: &[&str],
    revoked_ids: &[&str],
) -> Result<Value> {
    let mut seen = AttemptSeen::default();
    match download_attempt(
        state,
        primary_url,
        current,
        engine,
        pinned_keys,
        revoked_ids,
        &mut seen,
    ) {
        Ok(out) => Ok(out),
        Err(AttemptError::Fatal(err)) => Err(err),
        Err(AttemptError::Transport(primary_err)) => {
            let Some(fb) = fallback_url else {
                return Err(primary_err);
            };
            let primary_offered_newer = seen.version.is_some();
            match download_attempt(
                state,
                fb,
                current,
                engine,
                pinned_keys,
                revoked_ids,
                &mut seen,
            ) {
                Ok(out) if primary_offered_newer && out["up_to_date"] == true => Err(primary_err),
                Ok(out) => Ok(out),
                Err(AttemptError::Fatal(err)) => Err(err),
                Err(AttemptError::Transport(fb_err)) => bail!(
                    "update download failed from GitLab ({primary_err:#}); GitHub mirror ({fb_err:#})"
                ),
            }
        }
    }
}

#[derive(Default)]
struct AttemptSeen {
    /// The newest signature timestamp verified so far: a mirror may not offer less than the primary already proved exists.
    floor: u64,
    /// The version offered by an attempt that passed the `newer` check: if the primary proved a newer release exists and
    /// failed, a lagging mirror answering `up_to_date` must not hide the primary's error (#1230).
    version: Option<String>,
}

/// A timestamp is at most 20 digits; anything longer than this is not a floor file.
const MAX_FLOOR_BYTES: u64 = 64;

fn read_signature_floor(floor_file: &Path) -> Result<u64> {
    use std::io::Read as _;
    footnote_core::no_links(floor_file)
        .context("the update signature floor file path is unsafe; refusing update")?;
    const UNREADABLE: &str = "cannot read the update signature floor file; refusing update";
    match std::fs::symlink_metadata(floor_file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e).context(UNREADABLE),
        Ok(_) => {}
    }
    let mut raw = String::new();
    footnote_core::state::open_regular_read(floor_file)
        .context(UNREADABLE)?
        .take(MAX_FLOOR_BYTES + 1)
        .read_to_string(&mut raw)
        .context(UNREADABLE)?;
    ensure!(
        raw.len() as u64 <= MAX_FLOOR_BYTES,
        "the update signature floor file is corrupt; refusing update"
    );
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()),
        "the update signature floor file is corrupt; refusing update"
    );
    trimmed
        .parse::<u64>()
        .context("the update signature floor file is corrupt; refusing update")
}

fn check_signature_floor(ts: Option<u64>, floor: u64) -> Result<()> {
    match ts {
        Some(ts) if ts < floor => {
            bail!("the release signature is older than one already accepted; refusing a rollback")
        }
        None if floor > 0 => bail!(
            "the release signature lacks a timestamp (v1) after a signature floor was established; refusing a rollback"
        ),
        _ => Ok(()),
    }
}

fn lock_signature_floor(floor_file: &Path) -> Result<footnote_core::state::FileUnlockGuard> {
    let mut lock_name = floor_file.as_os_str().to_os_string();
    lock_name.push(".lock");
    let lock_path = std::path::PathBuf::from(lock_name);
    let lock = footnote_core::state::open_lock_file(&lock_path)
        .context("cannot open the update signature floor lock; refusing update")?;
    lock.lock()
        .context("cannot lock the update signature floor; refusing update")?;
    Ok(footnote_core::state::FileUnlockGuard(lock))
}

/// Check `ts` against `floor_file` (plus `seen_floor`) and advance it while the caller holds the floor lock.
/// Rejects older timestamps and untimestamped signatures once a nonzero floor exists.
fn advance_signature_floor_locked(
    floor_file: &Path,
    ts: Option<u64>,
    seen_floor: u64,
) -> Result<u64> {
    let file_current = read_signature_floor(floor_file)?;
    let current = file_current.max(seen_floor);
    check_signature_floor(ts, current)?;
    let next = ts.unwrap_or(0).max(current);
    if next > file_current {
        crate::atomic::write_bytes_atomic(floor_file, next.to_string().as_bytes())
            .context("cannot persist the update signature floor; refusing update")?;
    }
    Ok(next)
}

/// Advance `floor_file` monotonically under a sidecar lock so concurrent updates cannot roll the floor backward.
#[cfg(test)]
fn advance_signature_floor(floor_file: &Path, ts: Option<u64>) -> Result<u64> {
    let _guard = lock_signature_floor(floor_file)?;
    advance_signature_floor_locked(floor_file, ts, 0)
}

struct RemoveOnDrop(Option<std::path::PathBuf>);

impl RemoveOnDrop {
    fn path(&self) -> Result<&Path> {
        self.0
            .as_deref()
            .context("staged installer path already disarmed")
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Orphan `.part` / `.staged` downloads older than this are removed under the floor lock.
const ORPHAN_TEMP_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Verify the signature floor, advance it, publish `staged` to `to` (or re-verify cache hit), and clean up old
/// installers — all under the signature floor lock so losing attempts never clobber or delete a winner's file.
fn publish_verified_installer(
    dir: &Path,
    floor_file: &Path,
    to: &Path,
    staged: Option<&mut RemoveOnDrop>,
    expected_sha256: &str,
    ts: Option<u64>,
    seen_floor: u64,
) -> Result<u64> {
    let _floor_guard = lock_signature_floor(floor_file)?;
    let next_floor = advance_signature_floor_locked(floor_file, ts, seen_floor)?;
    footnote_core::no_links(to)?;
    if let Some(staged_guard) = staged {
        footnote_core::state::rename_retrying(
            staged_guard.path()?,
            to,
            std::time::Duration::from_millis(250),
        )
        .with_context(|| {
            format!(
                "could not place {} (stop any process using it and try again)",
                to.display()
            )
        })?;
        staged_guard.disarm();
    } else {
        let still_valid = std::fs::symlink_metadata(to).is_ok_and(|m| m.is_file())
            && crate::models::sha256_file(to).is_ok_and(|h| h == expected_sha256);
        ensure!(
            still_valid,
            "cached installer {} changed during verification",
            to.display()
        );
    }
    // Older downloads are not needed once a newer one is verified (even on cache hit).
    // Preserve fresh in-flight temp files belonging to concurrent attempts, but reap stale orphans.
    for old in std::fs::read_dir(dir)?.flatten() {
        let p = old.path();
        if p == to {
            continue;
        }
        let fname = old.file_name();
        let fname = fname.to_string_lossy();
        if fname.ends_with(".part") || fname.ends_with(".staged") {
            let is_orphan = old
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > ORPHAN_TEMP_MAX_AGE);
            if !is_orphan {
                continue;
            }
        }
        let _ = std::fs::remove_file(p);
    }
    Ok(next_floor)
}

fn download_attempt(
    state: &Path,
    release_api_url: &str,
    current: &str,
    engine: &str,
    pinned_keys: &[&str],
    revoked_ids: &[&str],
    seen: &mut AttemptSeen,
) -> std::result::Result<Value, AttemptError> {
    use crate::signing::{fetch_small_text, valid_download_url, verify_detached};
    let (version, release, asset) = latest_from(release_api_url).map_err(|e| {
        if is_transport_fetch_err(&e) {
            AttemptError::Transport(e)
        } else {
            AttemptError::Fatal(e)
        }
    })?;
    if !newer(&version, current) {
        return Ok(json!({"up_to_date": true, "installed": current, "latest": version}));
    }
    seen.version = Some(version.clone());
    // current is the lower of engine and launcher (for the prompt); never install below the running engine (#1131).
    if newer(engine, &version) {
        return Err(AttemptError::Fatal(anyhow::anyhow!(
            "refusing a downgrade: release {version} is older than the installed engine {engine}"
        )));
    }
    let asset = asset
        .context("this release has no Windows installer")
        .map_err(AttemptError::Transport)?;
    let name = asset["name"].as_str().unwrap_or_default().to_string();
    if name.contains(['/', '\\']) || name.contains("..") {
        return Err(AttemptError::Fatal(anyhow::anyhow!(
            "unexpected installer name {name}"
        )));
    }
    let url = asset_url(&asset)
        .context("installer address")
        .map_err(AttemptError::Transport)?;
    let sum_url = named_link(&release, &format!("{name}.sha256"))
        .context("this release publishes no checksum for its installer")
        .map_err(AttemptError::Transport)?;
    let sig_url = named_link(&release, &format!("{name}.sig"))
        .with_context(|| format!("this release publishes no signature ({name}.sig)"))
        .map_err(AttemptError::Transport)?;
    for u in [url, sum_url, sig_url] {
        if !valid_download_url(u) {
            return Err(AttemptError::Fatal(anyhow::anyhow!(
                "refused update address {u}: updates come over HTTPS only"
            )));
        }
    }
    let map_fetch_err = |e: anyhow::Error| {
        if is_transport_fetch_err(&e) {
            AttemptError::Transport(e)
        } else {
            AttemptError::Fatal(e)
        }
    };
    let expected = crate::models::parse_checksum(
        &fetch_small_text(sum_url, "footnote-update").map_err(map_fetch_err)?,
    )
    .map_err(AttemptError::Fatal)?;
    let sig_text = fetch_small_text(sig_url, "footnote-update").map_err(map_fetch_err)?;
    // Refuse a release whose signature does not cover this checksum before downloading anything large.
    let early = verify_detached(
        &sig_text,
        &name,
        &version,
        &expected,
        pinned_keys,
        revoked_ids,
    )
    .context("the installer's signature is not valid; nothing was downloaded")
    .map_err(AttemptError::Fatal)?;
    let floor_file = state.join("update-signature-floor");
    let floor = read_signature_floor(&floor_file)
        .map_err(AttemptError::Fatal)?
        .max(seen.floor);
    check_signature_floor(early.timestamp, floor).map_err(AttemptError::Fatal)?;
    seen.floor = early.timestamp.unwrap_or(0).max(floor);
    let dir = state.join("updates");
    crate::state::ensure_private_dir(&dir).map_err(AttemptError::Fatal)?;
    footnote_core::no_links(&dir).map_err(AttemptError::Fatal)?;
    let to = dir.join(&name);
    footnote_core::no_links(&to).map_err(AttemptError::Fatal)?;
    // Already fetched (the launcher downloads first, then installs when the user restarts): reuse it only if it still
    // matches both the checksum and the signature; otherwise download to unique per-attempt temp paths so concurrent
    // attempts never clobber each other or delete a winner's published installer.
    let cached_hit = if std::fs::symlink_metadata(&to).is_ok_and(|m| m.is_file()) {
        let got = crate::models::sha256_file(&to).map_err(AttemptError::Fatal)?;
        if got == expected {
            verify_detached(&sig_text, &name, &version, &got, pinned_keys, revoked_ids)
                .ok()
                .map(|verified| (got, verified))
        } else {
            None
        }
    } else {
        None
    };
    let (got, verified, cached, mut staged_guard) = if let Some((got, verified)) = cached_hit {
        (got, verified, true, None)
    } else {
        static ATTEMPT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = ATTEMPT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nonce = format!("{}.{seq}", std::process::id());
        let staged = dir.join(format!("{name}.{nonce}.staged"));
        let part = dir.join(format!("{name}.{nonce}.part"));
        let legacy_part = dir.join(format!("{name}.part"));
        let max_bytes = asset["size"]
            .as_u64()
            .filter(|&s| s > 0)
            .map(|s| s.saturating_add(s / 10 + 1024 * 1024))
            .unwrap_or(512 * 1024 * 1024);
        let staged_guard = RemoveOnDrop(Some(staged.clone()));
        let integrity_failed = std::cell::Cell::new(false);
        let fetched = crate::models::fetch_verified(
            &crate::models::VerifiedDownload {
                state,
                job_kind: "update.download",
                label: &name,
                url,
                dest: &staged,
                part: &part,
                max_bytes,
                expected: Some(&expected),
                remove_stale: true,
            },
            |_| {
                integrity_failed.set(true);
                "the installer's SHA-256 does not match the release's checksum; nothing was kept"
                    .into()
            },
            |_, got| {
                let res =
                    verify_detached(&sig_text, &name, &version, got, pinned_keys, revoked_ids)
                        .context("the installer's signature is not valid; nothing was kept");
                if res.is_err() {
                    integrity_failed.set(true);
                }
                res
            },
        );
        let _ = std::fs::remove_file(&legacy_part);
        let fetched = fetched.map_err(|e| {
            if integrity_failed.get() || !is_transport_fetch_err(&e) {
                AttemptError::Fatal(e)
            } else {
                AttemptError::Transport(e)
            }
        })?;
        // Keep `staged_guard` armed until `publish_verified_installer` renames it into `to`.
        let _ = staged_guard.path();
        (fetched.sha256, fetched.checked, false, Some(staged_guard))
    };
    seen.floor = publish_verified_installer(
        &dir,
        &floor_file,
        &to,
        staged_guard.as_mut(),
        &got,
        verified.timestamp,
        seen.floor,
    )
    .map_err(AttemptError::Fatal)?;
    if cached {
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

    /// #1132: an installer from before the UTC fix named its copy in local time, one hour ahead of a later `update` copy.
    fn legacy_layout(
        t: &std::path::Path,
    ) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let put = |n: &str, age_secs: u64| {
            let p = t.join(n);
            std::fs::write(&p, n).unwrap();
            let when = std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs);
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(when)
                .unwrap();
            p
        };
        let exe = put("footnote.exe", 0);
        let installer = put("footnote.exe.replaced-20260101110000", 7200);
        let update = put("footnote.exe.replaced-20260101100000", 60);
        (exe, installer, update)
    }

    #[test]
    fn a_legacy_local_time_copy_does_not_outrank_a_newer_update_copy() {
        let t = tempfile::tempdir().unwrap();
        let (exe, installer, update) = legacy_layout(t.path());
        assert_eq!(
            super::replaced(&exe).unwrap(),
            vec![update.clone(), installer.clone()]
        );
        super::prune(&exe).unwrap();
        assert!(update.exists() && !installer.exists());
    }

    #[test]
    fn rollback_restores_the_newer_update_copy_not_the_legacy_named_one() {
        let t = tempfile::tempdir().unwrap();
        let (exe, installer, update) = legacy_layout(t.path());
        let out = super::rollback_exe(&exe).unwrap();
        assert_eq!(out["from"], serde_json::json!(update));
        assert_eq!(
            std::fs::read_to_string(&exe).unwrap(),
            "footnote.exe.replaced-20260101100000"
        );
        assert!(installer.exists());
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
    fn pruning_drops_old_staged_files_and_keeps_fresh_ones() {
        let t = tempfile::tempdir().unwrap();
        let exe = t.path().join("footnote.exe");
        let put_aged = |n: &str, age_secs: u64| {
            let p = t.path().join(n);
            std::fs::write(&p, n).unwrap();
            let when = std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs);
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(when)
                .unwrap();
            p
        };
        put_aged("footnote.exe", 0);
        let old_staged = put_aged("footnote.exe.staged-20260101000000", 25 * 60 * 60);
        let fresh_staged = put_aged("footnote.exe.staged-20260102000000", 60 * 60);
        super::prune(&exe).unwrap();
        assert!(
            !old_staged.exists(),
            "staged file older than 1 day should be pruned"
        );
        assert!(fresh_staged.exists(), "fresh staged file should stay");
    }

    #[test]
    fn post_swap_prune_error_does_not_fail_update_or_skip_plugin_refresh() {
        let t = tempfile::tempdir().unwrap();
        let exe = t.path().join("footnote.exe");
        let from = t.path().join("new-footnote.exe");
        std::fs::write(&exe, b"old binary").unwrap();
        std::fs::write(&from, b"new binary").unwrap();
        let mut refreshed = false;
        let out = super::update_exe_with_prune(
            &from,
            &exe,
            |_| Ok("footnote 9.9.9".to_string()),
            |_| anyhow::bail!("simulated prune failure"),
            |placed, version| {
                refreshed = true;
                assert_eq!(placed, exe);
                assert_eq!(version, "9.9.9");
                serde_json::json!({"ok": true})
            },
        )
        .unwrap();
        assert!(
            refreshed,
            "plugin refresh must run even if post-swap prune fails"
        );
        assert_eq!(std::fs::read(&exe).unwrap(), b"new binary");
        assert_eq!(out["version"], "footnote 9.9.9");
        assert_eq!(out["plugins_refresh"], serde_json::json!({"ok": true}));
    }

    #[test]
    fn copy_staged_removes_staged_file_on_error() {
        let t = tempfile::tempdir().unwrap();
        let exe = t.path().join("footnote.exe");
        let missing = t.path().join("missing.exe");
        assert!(super::copy_staged(&missing, &exe).is_err());
        assert!(
            super::copies(&exe, "staged").unwrap().is_empty(),
            "no .staged-* file should remain after copy_staged fails"
        );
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
        let err = super::update_exe(
            &exe,
            &exe,
            |_| {
                probed.set(true);
                Ok("footnote 9.9.9".to_string())
            },
            |_, _| serde_json::Value::Null,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("itself"), "{err:#}");
        assert!(!probed.get(), "probe must not run when from == exe");

        let new_bin = t.path().join("new.exe");
        std::fs::write(&new_bin, b"new-binary").unwrap();
        let refreshed = std::cell::RefCell::new(None);
        let out = super::update_exe(
            &new_bin,
            &exe,
            |_| Ok("footnote 9.9.9".to_string()),
            |placed, ver| {
                *refreshed.borrow_mut() = Some((placed.to_path_buf(), ver.to_string()));
                serde_json::json!({"upgraded": [{"id": "gguf-runtime"}]})
            },
        )
        .unwrap();
        assert_eq!(out["version"], "footnote 9.9.9");
        assert_eq!(
            refreshed.into_inner(),
            Some((exe.clone(), "9.9.9".to_string()))
        );
        assert_eq!(out["plugins_refresh"]["upgraded"][0]["id"], "gguf-runtime");
        assert_eq!(std::fs::read(&exe).unwrap(), b"new-binary");

        let rb = super::rollback_exe(&exe).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"old-binary");
        assert!(std::path::Path::new(rb["set_aside"].as_str().unwrap()).is_file());
    }

    #[test]
    fn github_release_shape_is_read() {
        let release = serde_json::json!({
            "tag_name": "v0.33.0",
            "body": "notes",
            "published_at": "2026-12-21T00:00:00Z",
            "html_url": "https://github.com/bobcat88/footnote/releases/tag/v0.33.0",
            "assets": [
                {"name": "a.exe", "browser_download_url": "https://github.com/x/a.exe", "size": 123}
            ]
        });
        let links = super::asset_links(&release).unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(
            super::asset_url(&links[0]),
            Some("https://github.com/x/a.exe")
        );
    }

    #[test]
    fn github_mirror_url_mapping_only_matches_official_gitlab_urls() {
        assert_eq!(
            super::github_mirror_api_url(super::LATEST).as_deref(),
            Some(super::GITHUB_LATEST)
        );
        assert_eq!(
            super::github_mirror_api_url(&format!("{}/v0.33.0", super::GITLAB_RELEASES_API_BASE))
                .as_deref(),
            Some("https://api.github.com/repos/bobcat88/footnote/releases/tags/v0.33.0")
        );
        assert_eq!(
            super::github_direct_download_base(&format!(
                "{}/v0.33.0",
                super::GITLAB_RELEASES_API_BASE
            ))
            .as_deref(),
            Some("https://github.com/bobcat88/footnote/releases/download/v0.33.0")
        );
        for other in [
            "http://127.0.0.1:8080/release",
            "https://example.com/releases/v0.33.0",
            &format!("{}/permalink", super::GITLAB_RELEASES_API_BASE),
            &format!("{}/v0.33.0/extra", super::GITLAB_RELEASES_API_BASE),
        ] {
            assert_eq!(super::github_mirror_api_url(other), None, "{other}");
            assert_eq!(super::github_direct_download_base(other), None, "{other}");
        }
    }

    #[test]
    fn latest_with_fallback_uses_github_mirror_on_primary_failure() {
        let primary = Server::start(|_| vec![]);
        let mirror = Server::start(|base| {
            let rel = serde_json::json!({
                "tag_name": "v9.9.9",
                "assets": [{
                    "name": NAME,
                    "browser_download_url": format!("{base}/exe"),
                    "size": GENUINE.len(),
                }]
            });
            vec![("/release".to_string(), rel.to_string().into_bytes())]
        });
        let (ver, _rel, asset) = super::latest_with_fallback(
            &format!("{}/release", primary.base),
            Some(&format!("{}/release", mirror.base)),
        )
        .unwrap();
        assert_eq!(ver, "9.9.9");
        assert_eq!(asset.unwrap()["name"], NAME);
        assert_eq!(primary.hits(), vec!["/release"]);
        assert_eq!(mirror.hits(), vec!["/release"]);
    }

    #[test]
    fn download_with_fallback_falls_back_on_transport_error_and_refuses_on_bad_signature() {
        let (pkcs8, public) = keypair();
        let sum = format!("{}  {NAME}\n", footnote_core::hash(GENUINE));
        let valid_sig = signed(&pkcs8, GENUINE, NAME, "9.9.9");

        // 1. Primary 404 -> valid GitHub-shape mirror succeeds.
        let t1 = tempfile::tempdir().unwrap();
        let primary_down = Server::start(|_| vec![]);
        let mirror_sum = sum.clone();
        let mirror_sig = valid_sig.clone();
        let mirror_ok = Server::start(move |base| {
            let rel = serde_json::json!({
                "tag_name": "v9.9.9",
                "assets": [
                    {"name": NAME, "browser_download_url": format!("{base}/exe"), "size": GENUINE.len()},
                    {"name": format!("{NAME}.sha256"), "browser_download_url": format!("{base}/sha")},
                    {"name": format!("{NAME}.sig"), "browser_download_url": format!("{base}/sig")},
                ]
            });
            vec![
                ("/release".to_string(), rel.to_string().into_bytes()),
                ("/sha".to_string(), mirror_sum.into_bytes()),
                ("/sig".to_string(), mirror_sig.into_bytes()),
                ("/exe".to_string(), GENUINE.to_vec()),
            ]
        });
        let out = super::download_with_fallback(
            t1.path(),
            &format!("{}/release", primary_down.base),
            Some(&format!("{}/release", mirror_ok.base)),
            "0.1.0",
            "0.1.0",
            &[public.as_str()],
            &[],
        )
        .unwrap();
        assert_eq!(out["version"], "9.9.9");
        assert_eq!(primary_down.hits(), vec!["/release"]);
        assert!(mirror_ok.hits().contains(&"/exe".to_string()));

        // 2. Primary serves tampered signature -> fails closed, mirror gets ZERO hits.
        let t2 = tempfile::tempdir().unwrap();
        let bad_sig = valid_sig.replacen("sig=", "sig=00", 1);
        let tampered_primary = release(GENUINE, Some(bad_sig), None);
        let untouched_mirror = Server::start(|_| vec![]);
        let err = super::download_with_fallback(
            t2.path(),
            &format!("{}/release", tampered_primary.base),
            Some(&format!("{}/release", untouched_mirror.base)),
            "0.1.0",
            "0.1.0",
            &[public.as_str()],
            &[],
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("signature is not valid"),
            "{err:#}"
        );
        assert!(
            untouched_mirror.hits().is_empty(),
            "mirror must not be called after invalid signature: {:?}",
            untouched_mirror.hits()
        );
    }

    #[test]
    fn a_signed_release_older_than_the_engine_is_refused_even_when_current_is_lower() {
        let (pkcs8, public) = keypair();
        let server = release(GENUINE, Some(signed(&pkcs8, GENUINE, NAME, "9.9.9")), None);
        let url = format!("{}/release", server.base);
        // The launcher is old (current 0.1.0) but the engine is 10.0.0: a validly signed 9.9.9 is a downgrade.
        let t = tempfile::tempdir().unwrap();
        let err = super::download_with_fallback(
            t.path(),
            &url,
            None,
            "0.1.0",
            "10.0.0",
            &[public.as_str()],
            &[],
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("downgrade"), "{err:#}");
        assert!(updates_is_clean(t.path()));
        assert!(!server.hits().contains(&"/exe".to_string()));
        // A signed release newer than the engine is still accepted.
        let t = tempfile::tempdir().unwrap();
        let out = super::download_with_fallback(
            t.path(),
            &url,
            None,
            "0.1.0",
            "9.9.8",
            &[public.as_str()],
            &[],
        )
        .unwrap();
        assert_eq!(out["version"], "9.9.9");
    }

    fn signed_v2(pkcs8: &[u8], bytes: &[u8], asset: &str, version: &str, timestamp: u64) -> String {
        crate::signing::sign_detached_v2(
            pkcs8,
            asset,
            version,
            timestamp,
            &footnote_core::hash(bytes),
        )
        .unwrap()
    }

    fn now_secs() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    #[test]
    fn v2_signature_establishes_floor_and_blocks_older_v2_and_v1_downgrade() {
        let (pkcs8, public) = keypair();
        let t = tempfile::tempdir().unwrap();
        let floor_file = t.path().join("update-signature-floor");

        // 1. With no floor file yet, v1 signature is still accepted.
        let v1_sig = signed(&pkcs8, GENUINE, NAME, "9.9.9");
        let v1_server = release(GENUINE, Some(v1_sig.clone()), None);
        let out = run(&v1_server, t.path(), &public, &[]).unwrap();
        assert_eq!(out["version"], "9.9.9");
        assert!(!floor_file.exists());

        // 2. A v2 signature establishes a nonzero floor.
        let ts_high = now_secs() - 60;
        assert!(ts_high > 0);
        let v2_high = signed_v2(&pkcs8, GENUINE, NAME, "9.9.9", ts_high);
        let v2_high_server = release(GENUINE, Some(v2_high), None);
        let out = run(&v2_high_server, t.path(), &public, &[]).unwrap();
        assert_eq!(out["version"], "9.9.9");
        assert_eq!(
            std::fs::read_to_string(&floor_file).unwrap(),
            ts_high.to_string()
        );

        // 3. A newer v2 signature advances the floor atomically.
        let ts_newer = ts_high + 10;
        let v2_newer = signed_v2(&pkcs8, GENUINE, NAME, "9.9.9", ts_newer);
        let v2_newer_server = release(GENUINE, Some(v2_newer), None);
        let out = run(&v2_newer_server, t.path(), &public, &[]).unwrap();
        assert_eq!(out["version"], "9.9.9");
        assert_eq!(
            std::fs::read_to_string(&floor_file).unwrap(),
            ts_newer.to_string()
        );

        // Clear cached installer so refusal checks prove nothing is fetched or kept.
        let _ = std::fs::remove_dir_all(t.path().join("updates"));

        // 4. An older v2 signature is refused as Fatal (mirror untouched, /exe not fetched).
        let v2_old = signed_v2(&pkcs8, GENUINE, NAME, "9.9.9", ts_high);
        let v2_old_server = release(GENUINE, Some(v2_old), None);
        let untouched_mirror = Server::start(|_| vec![]);
        let err = super::download_with_fallback(
            t.path(),
            &format!("{}/release", v2_old_server.base),
            Some(&format!("{}/release", untouched_mirror.base)),
            "0.1.0",
            "0.1.0",
            &[public.as_str()],
            &[],
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("older than"), "{err:#}");
        assert!(!v2_old_server.hits().contains(&"/exe".to_string()));
        assert!(untouched_mirror.hits().is_empty());
        assert!(updates_is_clean(t.path()));
        assert_eq!(
            std::fs::read_to_string(&floor_file).unwrap(),
            ts_newer.to_string()
        );

        // 5. A v1 signature is refused as Fatal once floor > 0 (mirror untouched, /exe not fetched).
        let v1_downgrade_server = release(GENUINE, Some(v1_sig), None);
        let err = super::download_with_fallback(
            t.path(),
            &format!("{}/release", v1_downgrade_server.base),
            Some(&format!("{}/release", untouched_mirror.base)),
            "0.1.0",
            "0.1.0",
            &[public.as_str()],
            &[],
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("rollback"), "{err:#}");
        assert!(!v1_downgrade_server.hits().contains(&"/exe".to_string()));
        assert!(untouched_mirror.hits().is_empty());
        assert!(updates_is_clean(t.path()));
        assert_eq!(
            std::fs::read_to_string(&floor_file).unwrap(),
            ts_newer.to_string()
        );
    }

    #[test]
    fn floor_from_a_failed_primary_binds_the_mirror_attempt() {
        let (pkcs8, public) = keypair();
        let ts = now_secs() - 60;
        // The primary's v2 signature verifies, then its installer download fails in transport (404).
        let sum = format!("{}  {NAME}\n", footnote_core::hash(GENUINE));
        let sig = signed_v2(&pkcs8, GENUINE, NAME, "9.9.9", ts);
        let primary = Server::start(move |base| {
            let rel = serde_json::json!({
                "tag_name": "v9.9.9",
                "assets": {"links": [
                    {"name": NAME, "direct_asset_url": format!("{base}/missing")},
                    {"name": format!("{NAME}.sha256"), "direct_asset_url": format!("{base}/sha")},
                    {"name": format!("{NAME}.sig"), "direct_asset_url": format!("{base}/sig")},
                ]}
            });
            vec![
                ("/release".to_string(), rel.to_string().into_bytes()),
                ("/sha".to_string(), sum.into_bytes()),
                ("/sig".to_string(), sig.into_bytes()),
            ]
        });
        for (mirror_sig, refusal) in [
            (
                signed_v2(&pkcs8, GENUINE, NAME, "9.9.9", ts - 10),
                "older than",
            ),
            (signed(&pkcs8, GENUINE, NAME, "9.9.9"), "lacks a timestamp"),
        ] {
            let t = tempfile::tempdir().unwrap();
            let mirror = release(GENUINE, Some(mirror_sig), None);
            let err = super::download_with_fallback(
                t.path(),
                &format!("{}/release", primary.base),
                Some(&format!("{}/release", mirror.base)),
                "0.1.0",
                "0.1.0",
                &[public.as_str()],
                &[],
            )
            .unwrap_err();
            assert!(format!("{err:#}").contains(refusal), "{err:#}");
            assert!(!mirror.hits().contains(&"/exe".to_string()));
            assert!(updates_is_clean(t.path()));
        }
    }

    #[test]
    fn corrupt_or_linked_signature_floor_fails_closed_as_fatal() {
        let (pkcs8, public) = keypair();
        let ts = now_secs() - 60;
        let v2_sig = signed_v2(&pkcs8, GENUINE, NAME, "9.9.9", ts);
        let v1_sig = signed(&pkcs8, GENUINE, NAME, "9.9.9");
        let bad_contents: [(&str, &[u8]); 6] = [
            ("non-utf8", &[0xff, 0xfe]),
            ("empty", b""),
            ("non-numeric", b"not-a-number\n"),
            ("negative", b"-1\n"),
            ("overflow", b"99999999999999999999999999\n"),
            ("plus-prefix", b"+123\n"),
        ];

        for (sig_label, sig) in [("v2", &v2_sig), ("v1", &v1_sig)] {
            for (case, bytes) in bad_contents {
                let t = tempfile::tempdir().unwrap();
                let floor_file = t.path().join("update-signature-floor");
                std::fs::write(&floor_file, bytes).unwrap();
                let server = release(GENUINE, Some(sig.clone()), None);
                let untouched_mirror = Server::start(|_| vec![]);
                let err = super::download_with_fallback(
                    t.path(),
                    &format!("{}/release", server.base),
                    Some(&format!("{}/release", untouched_mirror.base)),
                    "0.1.0",
                    "0.1.0",
                    &[public.as_str()],
                    &[],
                )
                .unwrap_err();
                assert!(
                    format!("{err:#}").contains("floor"),
                    "{sig_label}/{case}: {err:#}"
                );
                assert!(
                    !server.hits().contains(&"/exe".to_string()),
                    "{sig_label}/{case}: /exe was fetched"
                );
                assert!(
                    untouched_mirror.hits().is_empty(),
                    "{sig_label}/{case}: mirror must not be called on Fatal"
                );
                assert!(updates_is_clean(t.path()), "{sig_label}/{case}");
            }
        }

        // Symlinked (or on Windows without Developer Mode, junctioned) floor file fails closed.
        let t = tempfile::tempdir().unwrap();
        let floor_file = t.path().join("update-signature-floor");
        let target = t.path().join("outside-floor");
        std::fs::write(&target, b"0").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &floor_file).unwrap();
        #[cfg(windows)]
        match std::os::windows::fs::symlink_file(&target, &floor_file) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(1314) => {
                let dir = t.path().join("outside-floor-dir");
                std::fs::create_dir(&dir).unwrap();
                let linked = std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&floor_file)
                    .arg(&dir)
                    .output()
                    .unwrap();
                assert!(linked.status.success(), "mklink /J failed: {linked:?}");
            }
            Err(e) => panic!("create symlink: {e}"),
        }
        let server = release(GENUINE, Some(v2_sig), None);
        let untouched_mirror = Server::start(|_| vec![]);
        let err = super::download_with_fallback(
            t.path(),
            &format!("{}/release", server.base),
            Some(&format!("{}/release", untouched_mirror.base)),
            "0.1.0",
            "0.1.0",
            &[public.as_str()],
            &[],
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("floor"), "{err:#}");
        assert!(!server.hits().contains(&"/exe".to_string()));
        assert!(untouched_mirror.hits().is_empty());
        assert!(updates_is_clean(t.path()));
    }

    /// Loopback HTTP server returning custom raw responses (status line + headers + body).
    fn raw_http_server(
        handler: impl Fn(&str) -> (String, Vec<(String, String)>, Vec<u8>) + Send + 'static,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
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
                let (status, headers, body) = handler(&path);
                let mut head = format!("HTTP/1.1 {status}\r\n");
                for (k, v) in headers {
                    head.push_str(&format!("{k}: {v}\r\n"));
                }
                head.push_str("Connection: close\r\n\r\n");
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        (base, hits, handle)
    }

    fn stop_raw_server(base: &str, handle: std::thread::JoinHandle<()>) {
        let _ = crate::models::agent().get(&format!("{base}/__stop")).call();
        let _ = handle.join();
    }

    #[test]
    fn is_transport_fetch_err_rejects_downgrade_cap_utf8_and_link_errors() {
        let fatal_cases: Vec<anyhow::Error> = vec![
            anyhow::Error::new(ureq::Error::RequireHttpsOnly("http://example.com/a".into()))
                .context("read https://gitlab.example/a"),
            anyhow::Error::new(ureq::Error::TlsRequired).context("read https://gitlab.example/b"),
            anyhow::anyhow!("configured for https only: http://example.com/c"),
            anyhow::anyhow!("TLS required, but transport is unsecured"),
            anyhow::anyhow!("read https://a: redirected to http://b, which is not HTTPS"),
            anyhow::anyhow!("download https://a announced 200 bytes, exceeding cap of 100 bytes"),
            anyhow::anyhow!("download https://a exceeded cap of 100 bytes (received 101 bytes)"),
            anyhow::anyhow!("read https://a: more than 4096 bytes"),
            anyhow::anyhow!("read https://a: not UTF-8 text"),
            anyhow::anyhow!("symlinks/reparse points are not allowed"),
            super::fatal_err(anyhow::anyhow!("disk full")).context("stage"),
        ];
        for err in fatal_cases {
            assert!(
                !super::is_transport_fetch_err(&err),
                "expected non-transport error, got transport=true for: {err:#}"
            );
        }
        let transport_cases = [
            anyhow::anyhow!("read https://a: HTTP 429 Too Many Requests"),
            anyhow::anyhow!("read https://a: HTTP 503 Service Unavailable"),
            anyhow::anyhow!("read https://a: timeout: recv response"),
            anyhow::anyhow!("read https://a: dns failed: host not found"),
        ];
        for err in transport_cases {
            assert!(
                super::is_transport_fetch_err(&err),
                "expected transport error for: {err:#}"
            );
        }
    }

    #[test]
    fn latest_with_fallback_refuses_non_transport_primary_error() {
        let mirror = Server::start(|base| {
            let rel = serde_json::json!({
                "tag_name": "v9.9.9",
                "assets": [{
                    "name": NAME,
                    "browser_download_url": format!("{base}/exe"),
                    "size": GENUINE.len(),
                }]
            });
            vec![("/release".to_string(), rel.to_string().into_bytes())]
        });
        let mirror_url = format!("{}/release", mirror.base);

        // 1. Non-HTTPS primary URL.
        assert!(
            super::latest_with_fallback("http://example.com/release", Some(&mirror_url)).is_err()
        );
        assert!(mirror.hits().is_empty(), "non-HTTPS URL hit mirror");

        // 2. Oversize LATEST response (> 1 MiB).
        let big = Server::start(|_| vec![("/release".to_string(), vec![b'a'; 1024 * 1024 + 16])]);
        assert!(
            super::latest_with_fallback(&format!("{}/release", big.base), Some(&mirror_url))
                .is_err()
        );
        assert!(mirror.hits().is_empty(), "oversize LATEST hit mirror");

        // 3. Invalid UTF-8 LATEST response.
        let bad_utf8 = Server::start(|_| vec![("/release".to_string(), vec![0xff, 0xfe, 0xfd])]);
        assert!(
            super::latest_with_fallback(&format!("{}/release", bad_utf8.base), Some(&mirror_url))
                .is_err()
        );
        assert!(mirror.hits().is_empty(), "invalid UTF-8 LATEST hit mirror");
    }

    #[test]
    fn download_with_fallback_refuses_redirect_downgrade_and_oversize_without_mirror() {
        let (pkcs8, public) = keypair();
        let sum = format!("{}  {NAME}\n", footnote_core::hash(GENUINE));
        let valid_sig = signed(&pkcs8, GENUINE, NAME, "9.9.9");
        let mirror = Server::start(|_| vec![]);
        let mirror_url = format!("{}/release", mirror.base);

        // 1. /exe redirects to http://example.com/evil.exe (RequireHttpsOnly).
        let t1 = tempfile::tempdir().unwrap();
        let (p1_base, p1_hits, p1_handle) = raw_http_server(|path| {
            if path == "/exe" {
                (
                    "302 Found".into(),
                    vec![
                        ("Location".into(), "http://example.com/evil.exe".into()),
                        ("Content-Length".into(), "0".into()),
                    ],
                    vec![],
                )
            } else {
                (
                    "404 Not Found".into(),
                    vec![("Content-Length".into(), "0".into())],
                    vec![],
                )
            }
        });
        // Use a dedicated release server pointing /exe at p1_base/exe.
        let exe_redir_url = format!("{p1_base}/exe");
        let rel1_sum = sum.clone();
        let rel1_sig = valid_sig.clone();
        let rel1 = Server::start(move |base| {
            let rel = serde_json::json!({
                "tag_name": "v9.9.9",
                "assets": {"links": [
                    {"name": NAME, "direct_asset_url": exe_redir_url},
                    {"name": format!("{NAME}.sha256"), "direct_asset_url": format!("{base}/sha")},
                    {"name": format!("{NAME}.sig"), "direct_asset_url": format!("{base}/sig")},
                ]}
            });
            vec![
                ("/release".to_string(), rel.to_string().into_bytes()),
                ("/sha".to_string(), rel1_sum.into_bytes()),
                ("/sig".to_string(), rel1_sig.into_bytes()),
            ]
        });
        let err = super::download_with_fallback(
            t1.path(),
            &format!("{}/release", rel1.base),
            Some(&mirror_url),
            "0.1.0",
            "0.1.0",
            &[public.as_str()],
            &[],
        )
        .unwrap_err();
        assert!(p1_hits.lock().unwrap().contains(&"/exe".to_string()));
        stop_raw_server(&p1_base, p1_handle);
        assert!(
            format!("{err:#}").contains("configured for https only"),
            "{err:#}"
        );
        assert!(
            mirror.hits().is_empty(),
            "redirect downgrade must not fall back to mirror: {:?}",
            mirror.hits()
        );
        assert!(updates_is_clean(t1.path()));

        // 2. /exe announces Content-Length exceeding cap (announced ... exceeding cap of).
        let t2 = tempfile::tempdir().unwrap();
        let (big_base, big_hits, big_handle) = raw_http_server(|path| {
            if path == "/exe" {
                (
                    "200 OK".into(),
                    vec![("Content-Length".into(), "2000000".into())],
                    vec![],
                )
            } else {
                (
                    "404 Not Found".into(),
                    vec![("Content-Length".into(), "0".into())],
                    vec![],
                )
            }
        });
        let big_exe_url = format!("{big_base}/exe");
        let rel2_sum = sum;
        let rel2_sig = valid_sig;
        let rel2 = Server::start(move |base| {
            let rel = serde_json::json!({
                "tag_name": "v9.9.9",
                "assets": {"links": [
                    {"name": NAME, "direct_asset_url": big_exe_url, "size": 10},
                    {"name": format!("{NAME}.sha256"), "direct_asset_url": format!("{base}/sha")},
                    {"name": format!("{NAME}.sig"), "direct_asset_url": format!("{base}/sig")},
                ]}
            });
            vec![
                ("/release".to_string(), rel.to_string().into_bytes()),
                ("/sha".to_string(), rel2_sum.into_bytes()),
                ("/sig".to_string(), rel2_sig.into_bytes()),
            ]
        });
        let err = super::download_with_fallback(
            t2.path(),
            &format!("{}/release", rel2.base),
            Some(&mirror_url),
            "0.1.0",
            "0.1.0",
            &[public.as_str()],
            &[],
        )
        .unwrap_err();
        assert!(big_hits.lock().unwrap().contains(&"/exe".to_string()));
        stop_raw_server(&big_base, big_handle);
        assert!(format!("{err:#}").contains("exceeding cap of"), "{err:#}");
        assert!(
            mirror.hits().is_empty(),
            "oversize body must not fall back to mirror: {:?}",
            mirror.hits()
        );
        assert!(updates_is_clean(t2.path()));
    }

    #[test]
    fn lagging_mirror_cannot_mask_primary_missing_assets() {
        let (_, public) = keypair();
        let mirror = Server::start(|_| {
            let rel = serde_json::json!({"tag_name": "v0.1.0", "assets": {"links": []}});
            vec![("/release".to_string(), rel.to_string().into_bytes())]
        });
        let mirror_url = format!("{}/release", mirror.base);

        // Missing installer, missing checksum, and missing signature on a newer primary.
        let cases: [(&str, serde_json::Value, &str); 3] = [
            (
                "missing installer",
                serde_json::json!({"tag_name": "v9.9.9", "assets": {"links": []}}),
                "no Windows installer",
            ),
            (
                "missing checksum",
                serde_json::json!({"tag_name": "v9.9.9", "assets": {"links": [
                    {"name": NAME, "direct_asset_url": "https://example.com/exe"},
                ]}}),
                "no checksum",
            ),
            (
                "missing signature",
                serde_json::json!({"tag_name": "v9.9.9", "assets": {"links": [
                    {"name": NAME, "direct_asset_url": "https://example.com/exe"},
                    {"name": format!("{NAME}.sha256"), "direct_asset_url": "https://example.com/sha"},
                ]}}),
                "no signature",
            ),
        ];

        for (label, rel, expected_err) in cases {
            let t = tempfile::tempdir().unwrap();
            let primary = Server::start(move |_| {
                vec![("/release".to_string(), rel.to_string().into_bytes())]
            });
            let err = super::download_with_fallback(
                t.path(),
                &format!("{}/release", primary.base),
                Some(&mirror_url),
                "0.1.0",
                "0.1.0",
                &[public.as_str()],
                &[],
            )
            .unwrap_err();
            assert!(
                format!("{err:#}").contains(expected_err),
                "{label}: expected error containing {expected_err:?}, got: {err:#}"
            );
            assert!(updates_is_clean(t.path()), "{label}");
        }
    }

    #[test]
    fn lagging_mirror_cannot_mask_primary_failed_download() {
        let (pkcs8, public) = keypair();
        let sum = format!("{}  {NAME}\n", footnote_core::hash(GENUINE));
        let sig = signed(&pkcs8, GENUINE, NAME, "9.9.9");
        let primary = release_with(sum, sig, None);
        let mirror = Server::start(|_| {
            let rel = serde_json::json!({"tag_name": "v0.1.0", "assets": {"links": []}});
            vec![("/release".to_string(), rel.to_string().into_bytes())]
        });
        let t = tempfile::tempdir().unwrap();
        let err = super::download_with_fallback(
            t.path(),
            &format!("{}/release", primary.base),
            Some(&format!("{}/release", mirror.base)),
            "0.1.0",
            "0.1.0",
            &[public.as_str()],
            &[],
        )
        .unwrap_err();
        assert!(
            primary.hits().contains(&"/exe".to_string()),
            "primary /exe should have been attempted"
        );
        assert!(
            format!("{err:#}").contains("download"),
            "expected primary download error, got: {err:#}"
        );
        assert!(updates_is_clean(t.path()));
    }

    #[test]
    fn unreachable_primary_still_accepts_up_to_date_mirror() {
        let (_, public) = keypair();
        let primary = Server::start(|_| vec![]);
        let mirror = Server::start(|_| {
            let rel = serde_json::json!({"tag_name": "v0.1.0", "assets": {"links": []}});
            vec![("/release".to_string(), rel.to_string().into_bytes())]
        });
        let t = tempfile::tempdir().unwrap();
        let out = super::download_with_fallback(
            t.path(),
            &format!("{}/release", primary.base),
            Some(&format!("{}/release", mirror.base)),
            "0.1.0",
            "0.1.0",
            &[public.as_str()],
            &[],
        )
        .unwrap();
        assert_eq!(out["up_to_date"], true);
        assert_eq!(out["installed"], "0.1.0");
        assert_eq!(out["latest"], "0.1.0");
        assert!(updates_is_clean(t.path()));
    }

    #[test]
    fn advance_signature_floor_is_monotonic_and_rejects_rollback_or_missing_ts() {
        let t = tempfile::tempdir().unwrap();
        let floor_file = t.path().join("update-signature-floor");

        // Missing timestamp is accepted only while no floor exists.
        assert_eq!(
            super::advance_signature_floor(&floor_file, None).unwrap(),
            0
        );
        assert_eq!(
            super::advance_signature_floor(&floor_file, Some(100)).unwrap(),
            100
        );
        assert_eq!(std::fs::read_to_string(&floor_file).unwrap(), "100");
        // (a) Lower ts rejected when floor is already higher.
        let err = super::advance_signature_floor(&floor_file, Some(50)).unwrap_err();
        assert!(format!("{err:#}").contains("older than"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&floor_file).unwrap(), "100");
        // (b) Missing ts rejected when floor > 0.
        let err = super::advance_signature_floor(&floor_file, None).unwrap_err();
        assert!(format!("{err:#}").contains("lacks a timestamp"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&floor_file).unwrap(), "100");
        assert_eq!(
            super::advance_signature_floor(&floor_file, Some(200)).unwrap(),
            200
        );
        assert_eq!(std::fs::read_to_string(&floor_file).unwrap(), "200");

        let bad_dir = t.path().join("missing-parent");
        let err = super::advance_signature_floor(&bad_dir.join("floor"), Some(300)).unwrap_err();
        assert!(format!("{err:#}").contains("floor"), "{err:#}");
    }

    #[test]
    fn losing_publish_attempt_never_deletes_winners_installer() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("updates");
        std::fs::create_dir_all(&dir).unwrap();
        let floor_file = t.path().join("update-signature-floor");

        // Winner B publishes winner.exe at ts=200.
        let winner_to = dir.join("winner.exe");
        let winner_bytes = b"winner-200";
        let winner_sha = footnote_core::hash(winner_bytes);
        let winner_staged_path = dir.join("winner.exe.1.0.staged");
        std::fs::write(&winner_staged_path, winner_bytes).unwrap();
        let mut winner_staged = super::RemoveOnDrop(Some(winner_staged_path.clone()));
        assert_eq!(
            super::publish_verified_installer(
                &dir,
                &floor_file,
                &winner_to,
                Some(&mut winner_staged),
                &winner_sha,
                Some(200),
                0,
            )
            .unwrap(),
            200
        );
        assert_eq!(std::fs::read(&winner_to).unwrap(), winner_bytes);
        assert!(!winner_staged_path.exists());

        // Loser A (older ts=150) finishes downloading with a different filename and tries to publish.
        let loser_to = dir.join("loser.exe");
        let loser_bytes = b"loser-150";
        let loser_sha = footnote_core::hash(loser_bytes);
        let loser_staged_path = dir.join("loser.exe.1.1.staged");
        std::fs::write(&loser_staged_path, loser_bytes).unwrap();
        let mut loser_staged = super::RemoveOnDrop(Some(loser_staged_path.clone()));
        let err = super::publish_verified_installer(
            &dir,
            &floor_file,
            &loser_to,
            Some(&mut loser_staged),
            &loser_sha,
            Some(150),
            100,
        )
        .unwrap_err();
        drop(loser_staged);
        assert!(format!("{err:#}").contains("older than"), "{err:#}");
        assert!(!loser_staged_path.exists(), "loser staged file cleaned up");
        assert!(!loser_to.exists(), "loser installer not published");
        assert_eq!(std::fs::read(&winner_to).unwrap(), winner_bytes);
        assert_eq!(std::fs::read_to_string(&floor_file).unwrap(), "200");

        // Loser C (untimestamped v1) finishes after floor=200 targeting winner.exe itself.
        let v1_staged_path = dir.join("winner.exe.1.2.staged");
        std::fs::write(&v1_staged_path, b"v1-downgrade").unwrap();
        let mut v1_staged = super::RemoveOnDrop(Some(v1_staged_path.clone()));
        let err = super::publish_verified_installer(
            &dir,
            &floor_file,
            &winner_to,
            Some(&mut v1_staged),
            &footnote_core::hash(b"v1-downgrade"),
            None,
            0,
        )
        .unwrap_err();
        drop(v1_staged);
        assert!(format!("{err:#}").contains("lacks a timestamp"), "{err:#}");
        assert!(!v1_staged_path.exists(), "v1 staged file cleaned up");
        assert_eq!(std::fs::read(&winner_to).unwrap(), winner_bytes);
        assert_eq!(std::fs::read_to_string(&floor_file).unwrap(), "200");

        // A winning attempt also preserves fresh in-flight .part / .staged files, while reaping stale orphans.
        let inflight_part = dir.join("other.exe.2.0.part");
        let inflight_staged = dir.join("other.exe.2.0.staged");
        let orphan_part = dir.join("crashed.exe.1.0.part");
        let orphan_staged = dir.join("crashed.exe.1.0.staged");
        let stale_old = dir.join("old.exe");
        std::fs::write(&inflight_part, b"part").unwrap();
        std::fs::write(&inflight_staged, b"staged").unwrap();
        std::fs::write(&orphan_part, b"orphan-part").unwrap();
        std::fs::write(&orphan_staged, b"orphan-staged").unwrap();
        std::fs::write(&stale_old, b"old").unwrap();
        let expired = std::time::SystemTime::now()
            - (super::ORPHAN_TEMP_MAX_AGE + std::time::Duration::from_secs(60));
        for orphan in [&orphan_part, &orphan_staged] {
            std::fs::File::options()
                .write(true)
                .open(orphan)
                .unwrap()
                .set_modified(expired)
                .unwrap();
        }
        let next_staged_path = dir.join("winner2.exe.3.0.staged");
        std::fs::write(&next_staged_path, b"winner-250").unwrap();
        let mut next_staged = super::RemoveOnDrop(Some(next_staged_path));
        assert_eq!(
            super::publish_verified_installer(
                &dir,
                &floor_file,
                &dir.join("winner2.exe"),
                Some(&mut next_staged),
                &footnote_core::hash(b"winner-250"),
                Some(250),
                200,
            )
            .unwrap(),
            250
        );
        assert!(!winner_to.exists(), "previous published installer removed");
        assert!(!stale_old.exists(), "stale installer removed");
        assert!(!orphan_part.exists(), "orphan .part removed");
        assert!(!orphan_staged.exists(), "orphan .staged removed");
        assert!(inflight_part.exists(), "in-flight .part preserved");
        assert!(inflight_staged.exists(), "in-flight .staged preserved");
    }
}
