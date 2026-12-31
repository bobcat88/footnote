//! Release download, manifest verification, atomic multi-file swapping, and offline installation.

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::path::{Path, PathBuf};

use super::receipt::{
    Installed, ReceiptFile, check_pinned, plugin_dir, read_small_file, record_hash, record_install,
    remove_hash,
};
use super::spec::{
    InstallKind, MANIFEST_FORMAT, MANIFEST_NAME, MAX_MANIFEST_BYTES, MAX_RECEIPT_BYTES, PluginSpec,
    USER_AGENT, safe_name,
};
use super::{Ctx, change_lock, ensure_allowed, policy_rule};

/// The release addresses of one plugin file: the file, its `.sha256` and its `.sig`.
struct AssetLinks {
    name: &'static str,
    file: String,
    sha256: String,
    sig: String,
    /// The size GitLab gives, when it gives one.
    size: Option<u64>,
}

/// The release files of a plugin, and the release's signed plugin manifest.
struct ReleaseFiles {
    /// The main file first, then the companions.
    assets: Vec<AssetLinks>,
    /// The addresses of `plugins-manifest.json` and its `.sig`; `None` for a release published before the manifest.
    manifest: Option<(String, String)>,
}

/// `plugins-manifest.json` as `scripts/plugins_manifest.py` writes it.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct Manifest {
    pub(super) format: u32,
    pub(super) version: String,
    plugins: Vec<ManifestEntry>,
    /// Set in the package of a selectable GGUF runtime provider (#1256); releases have none.
    #[serde(default)]
    pub(super) provider: Option<ProviderMeta>,
}

impl Manifest {
    /// Whether `asset` is the only file the manifest lists for this plugin and platform.
    pub(super) fn lists_only(&self, id: &str, platform: &str, asset: &str) -> bool {
        let mut listed = self
            .plugins
            .iter()
            .filter(|e| e.id == id && e.platform == platform)
            .peekable();
        listed.peek().is_some() && listed.all(|e| e.asset == asset)
    }
}

/// Who a selectable GGUF runtime provider is. The manifest's signature covers it.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct ProviderMeta {
    pub(super) id: String,
    pub(super) name: String,
    #[serde(default)]
    pub(super) license_notice: Option<LicenseNotice>,
    /// Benchmark receipt, shown as it is and never executed.
    #[serde(default)]
    pub(super) benchmark: Option<Value>,
}

/// A license notice file of a provider package.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct LicenseNotice {
    pub(super) file: String,
    pub(super) sha256: String,
}

/// Source from which a plugin release's files and manifest are fetched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ReleaseSource {
    Api(String),
    DirectBase(String),
}

fn default_release_sources(release_api_url: &str) -> Vec<ReleaseSource> {
    let mut sources = vec![ReleaseSource::Api(release_api_url.to_string())];
    if let Some(gh_api) = crate::update::github_mirror_api_url(release_api_url) {
        sources.push(ReleaseSource::Api(gh_api));
    }
    if let Some(gh_dl) = crate::update::github_direct_download_base(release_api_url) {
        sources.push(ReleaseSource::DirectBase(gh_dl));
    }
    sources
}

enum AttemptError {
    Transport(anyhow::Error),
    Fatal(anyhow::Error),
}

/// Shared release metadata, failed API cache, and verified manifest cache across a multi-plugin upgrade batch.
#[derive(Default)]
pub(super) struct ReleaseCache {
    releases: std::collections::HashMap<String, Value>,
    failed_apis: std::collections::HashMap<String, String>,
    manifests: std::collections::HashMap<(String, String, String), Manifest>,
}

/// One plugin file of a release.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct ManifestEntry {
    id: String,
    platform: String,
    asset: String,
    version: String,
    abi_version: u32,
    pub(super) size: u64,
    sha256: String,
}

fn map_fetch_err(err: anyhow::Error) -> AttemptError {
    if crate::update::is_transport_fetch_err(&err) {
        AttemptError::Transport(err)
    } else {
        AttemptError::Fatal(err)
    }
}

fn release_files_cached(
    release_api_url: &str,
    spec: &PluginSpec,
    cache: &mut ReleaseCache,
    manifest_required: &mut bool,
) -> std::result::Result<ReleaseFiles, AttemptError> {
    let version = &spec.version;
    if let Some(prev) = cache.failed_apis.get(release_api_url) {
        return Err(AttemptError::Transport(anyhow::anyhow!("{prev}")));
    }
    if !cache.releases.contains_key(release_api_url) {
        let raw = match crate::models::get_text(release_api_url, USER_AGENT).with_context(|| {
            format!(
                "could not read release v{version} from {release_api_url} (the release or its {} may not be published yet)",
                spec.name
            )
        }) {
            Ok(raw) => raw,
            Err(err) => {
                if crate::update::is_transport_fetch_err(&err) {
                    cache
                        .failed_apis
                        .insert(release_api_url.to_string(), format!("{err:#}"));
                    return Err(AttemptError::Transport(err));
                }
                return Err(AttemptError::Fatal(err));
            }
        };
        let release: Value =
            match serde_json::from_str(&raw).context("release metadata is not valid JSON") {
                Ok(v) => v,
                Err(err) => {
                    cache
                        .failed_apis
                        .insert(release_api_url.to_string(), format!("{err:#}"));
                    return Err(AttemptError::Transport(err));
                }
            };
        cache.releases.insert(release_api_url.to_string(), release);
    }
    let release = &cache.releases[release_api_url];
    release_files_from(release, spec, manifest_required)
}

fn direct_release_files(
    base_url: &str,
    spec: &PluginSpec,
) -> std::result::Result<ReleaseFiles, AttemptError> {
    let base = base_url.trim_end_matches('/');
    let checked = |url: String, of: &str| -> std::result::Result<String, AttemptError> {
        if !crate::signing::valid_download_url(&url) {
            return Err(AttemptError::Fatal(anyhow::anyhow!(
                "unexpected download URL scheme for {of}: plugins come over HTTPS only"
            )));
        }
        Ok(url)
    };
    let mut assets = Vec::new();
    for name in spec.files() {
        assets.push(AssetLinks {
            name,
            file: checked(format!("{base}/{name}"), name)?,
            sha256: checked(format!("{base}/{name}.sha256"), name)?,
            sig: checked(format!("{base}/{name}.sig"), name)?,
            size: None,
        });
    }
    let manifest = Some((
        checked(format!("{base}/{MANIFEST_NAME}"), MANIFEST_NAME)?,
        checked(format!("{base}/{MANIFEST_NAME}.sig"), MANIFEST_NAME)?,
    ));
    Ok(ReleaseFiles { assets, manifest })
}

fn release_files_from(
    release: &Value,
    spec: &PluginSpec,
    manifest_required: &mut bool,
) -> std::result::Result<ReleaseFiles, AttemptError> {
    let version = &spec.version;
    let assets = crate::update::asset_links(release)
        .with_context(|| format!("release v{version} has no published assets yet"))
        .map_err(AttemptError::Transport)?;
    let find = |wanted: &str| assets.iter().find(|a| a["name"].as_str() == Some(wanted));
    if find(MANIFEST_NAME).is_some() || find(&format!("{MANIFEST_NAME}.sig")).is_some() {
        *manifest_required = true;
    }
    let url = |asset: &Value, of: &str, what: &str| -> std::result::Result<String, AttemptError> {
        let url = crate::update::asset_url(asset)
            .with_context(|| format!("{of} {what} URL missing"))
            .map_err(AttemptError::Transport)?;
        if !crate::signing::valid_download_url(url) {
            return Err(AttemptError::Fatal(anyhow::anyhow!(
                "unexpected download URL scheme for {of}: plugins come over HTTPS only"
            )));
        }
        Ok(url.to_string())
    };
    let mut links = Vec::new();
    for name in spec.files() {
        let file = find(name)
            .with_context(|| format!("release v{version} does not publish {name} yet"))
            .map_err(AttemptError::Transport)?;
        let sha = find(&format!("{name}.sha256"))
            .with_context(|| format!("release v{version} publishes no checksum ({name}.sha256)"))
            .map_err(AttemptError::Transport)?;
        let sig = find(&format!("{name}.sig"))
            .with_context(|| format!("release v{version} publishes no signature ({name}.sig)"))
            .map_err(AttemptError::Transport)?;
        links.push((name, file, sha, sig));
    }
    let manifest = match (find(MANIFEST_NAME), find(&format!("{MANIFEST_NAME}.sig"))) {
        (None, None) => None,
        (Some(m), Some(s)) => Some((
            url(m, MANIFEST_NAME, "download")?,
            url(s, MANIFEST_NAME, "signature")?,
        )),
        (Some(_), None) => {
            return Err(AttemptError::Fatal(anyhow::anyhow!(
                "release v{version} publishes {MANIFEST_NAME} without its signature ({MANIFEST_NAME}.sig); nothing was downloaded"
            )));
        }
        (None, Some(_)) => {
            return Err(AttemptError::Fatal(anyhow::anyhow!(
                "release v{version} publishes {MANIFEST_NAME}.sig without {MANIFEST_NAME}; nothing was downloaded"
            )));
        }
    };
    // Every address is checked before any of them is requested.
    let assets = links
        .into_iter()
        .map(|(name, file, sha, sig)| {
            Ok(AssetLinks {
                name,
                file: url(file, name, "download")?,
                sha256: url(sha, name, "checksum")?,
                sig: url(sig, name, "signature")?,
                size: file["size"].as_u64().filter(|&s| s > 0),
            })
        })
        .collect::<std::result::Result<Vec<_>, AttemptError>>()?;
    Ok(ReleaseFiles { assets, manifest })
}

/// The release checksum of `name`; the main file's must be the SHA-256 pinned in the engine, when one is.
fn fetch_checksum(
    url: &str,
    spec: &PluginSpec,
    name: &str,
) -> std::result::Result<String, AttemptError> {
    let raw = crate::signing::fetch_small_text(url, USER_AGENT).map_err(map_fetch_err)?;
    let expected = crate::models::parse_checksum(&raw)
        .with_context(|| format!("unreadable SHA-256 checksum for {name}"))
        .map_err(AttemptError::Fatal)?;
    if let Some(pinned) = spec.pinned_sha256.filter(|_| name == spec.asset_name)
        && expected != pinned
    {
        return Err(AttemptError::Fatal(anyhow::anyhow!(
            "the release checksum of {name} ({expected}) is not the SHA-256 pinned in this engine ({pinned}); nothing was downloaded"
        )));
    }
    Ok(expected)
}

fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Fetch the release's `plugins-manifest.json` and its `.sig`, check the signature before reading any field, then its format
/// and version, caching verified manifests per `(manifest_url, sig_url, version)` in a batch.
fn verified_manifest_cached(
    (manifest_url, sig_url): &(String, String),
    spec: &PluginSpec,
    ctx: &Ctx,
    cache: &mut ReleaseCache,
) -> std::result::Result<Manifest, AttemptError> {
    let key = (manifest_url.clone(), sig_url.clone(), spec.version.clone());
    if let Some(cached) = cache.manifests.get(&key) {
        return Ok(cached.clone());
    }
    let raw = crate::signing::fetch_text_with_limit(manifest_url, USER_AGENT, MAX_MANIFEST_BYTES)
        .map_err(map_fetch_err)?;
    let sig = crate::signing::fetch_small_text(sig_url, USER_AGENT).map_err(map_fetch_err)?;
    let manifest_sha = footnote_core::hash(raw.as_bytes());
    ctx.verify_asset(&sig, MANIFEST_NAME, &spec.version, &manifest_sha)
        .with_context(|| format!("the signature of {MANIFEST_NAME} is not valid"))
        .map_err(AttemptError::Fatal)?;
    let manifest: Manifest = serde_json::from_str(&raw)
        .with_context(|| format!("{MANIFEST_NAME} is not valid"))
        .map_err(AttemptError::Fatal)?;
    if manifest.format != MANIFEST_FORMAT {
        return Err(AttemptError::Fatal(anyhow::anyhow!(
            "{MANIFEST_NAME} has format {}; this engine reads format {MANIFEST_FORMAT}",
            manifest.format
        )));
    }
    if manifest.version != spec.version {
        return Err(AttemptError::Fatal(anyhow::anyhow!(
            "{MANIFEST_NAME} is for version {}, not {}",
            manifest.version,
            spec.version
        )));
    }
    cache.manifests.insert(key, manifest.clone());
    Ok(manifest)
}

/// `spec`'s entry for release file `asset` in a verified manifest: there once, and in agreement with `spec` and with the signed
/// checksum `expected`. A single-file plugin has one entry; a plugin with companions has one per file.
pub(super) fn manifest_entry(
    manifest: &Manifest,
    spec: &PluginSpec,
    asset: &str,
    expected: &str,
) -> Result<ManifestEntry> {
    let (id, platform) = (spec.id, spec.platform);
    let listed: Vec<&ManifestEntry> = manifest
        .plugins
        .iter()
        .filter(|e| e.id == id && e.platform == platform)
        .collect();
    ensure!(
        !listed.is_empty(),
        "{MANIFEST_NAME} lists no {id} for {platform}"
    );
    let entry = if spec.companions.is_empty() {
        ensure!(
            listed.len() == 1,
            "{MANIFEST_NAME} lists {id} for {platform} more than once"
        );
        listed[0]
    } else {
        let named: Vec<&ManifestEntry> = listed
            .iter()
            .copied()
            .filter(|e| e.asset == asset)
            .collect();
        ensure!(
            named.len() <= 1,
            "{MANIFEST_NAME} lists {asset} of {id} for {platform} more than once"
        );
        *named
            .first()
            .with_context(|| format!("{MANIFEST_NAME} lists no {asset} of {id} for {platform}"))?
    };
    ensure!(
        safe_name(&entry.id) && safe_name(&entry.asset),
        "{MANIFEST_NAME} names an unexpected plugin or file for {id}"
    );
    ensure!(
        entry.asset == asset,
        "{MANIFEST_NAME} names {} for {id}, not {asset}",
        entry.asset
    );
    ensure!(
        entry.version == spec.version,
        "{MANIFEST_NAME} lists {id} at version {}, not {}",
        entry.version,
        spec.version
    );
    ensure!(
        entry.abi_version == spec.abi_version,
        "{MANIFEST_NAME} lists {id} for ABI {}; this engine needs ABI {}",
        entry.abi_version,
        spec.abi_version
    );
    ensure!(entry.size > 0, "{MANIFEST_NAME} lists {id} with no size");
    ensure!(
        is_sha256(&entry.sha256),
        "{MANIFEST_NAME} lists {id} with an unreadable SHA-256"
    );
    ensure!(
        entry.sha256 == expected,
        "{MANIFEST_NAME} lists {id} with SHA-256 {}, but the release checksum is {expected}",
        entry.sha256
    );
    Ok(entry.clone())
}

/// One release file whose checksum, signature and manifest entry were checked before any download.
struct CheckedAsset<'a> {
    links: &'a AssetLinks,
    expected: String,
    sig_text: String,
    entry: Option<ManifestEntry>,
}

/// Download `spec` from its release at `release_api_url`, verify it and place it (see the module comment).
pub(crate) fn install_release(
    state: &Path,
    spec: &PluginSpec,
    release_api_url: &str,
    ctx: &Ctx,
) -> Result<Installed> {
    let mut cache = ReleaseCache::default();
    install_release_cached(state, spec, release_api_url, ctx, &mut cache)
}

pub(super) fn install_release_cached(
    state: &Path,
    spec: &PluginSpec,
    release_api_url: &str,
    ctx: &Ctx,
    cache: &mut ReleaseCache,
) -> Result<Installed> {
    let sources = default_release_sources(release_api_url);
    install_release_with_sources(state, spec, &sources, ctx, cache)
}

pub(super) fn install_release_with_sources(
    state: &Path,
    spec: &PluginSpec,
    sources: &[ReleaseSource],
    ctx: &Ctx,
    cache: &mut ReleaseCache,
) -> Result<Installed> {
    install_release_with_sources_and(
        state,
        spec,
        sources,
        ctx,
        cache,
        crate::gpu::workers_running,
    )
}

fn install_release_with_sources_and(
    state: &Path,
    spec: &PluginSpec,
    sources: &[ReleaseSource],
    ctx: &Ctx,
    cache: &mut ReleaseCache,
    mut workers_running: impl FnMut(&Path) -> bool,
) -> Result<Installed> {
    spec.validate()?;
    ensure_allowed(spec, policy_rule(spec, ctx.policy_file.clone())?.as_ref())?;
    let _lock = change_lock(state, spec)?;
    ensure_idle_for_swap_with(state, spec, &mut workers_running)?;
    let staged = stage_from_sources(state, spec, sources, ctx, cache)?;
    swap_staged(state, spec, staged, &mut workers_running)
}

/// Fetch, check and stage `spec` from the first source that serves it; nothing installed is touched. The caller holds the
/// change lock.
fn stage_from_sources(
    state: &Path,
    spec: &PluginSpec,
    sources: &[ReleaseSource],
    ctx: &Ctx,
    cache: &mut ReleaseCache,
) -> Result<StagedInstall> {
    let mut errors = Vec::new();
    let mut manifest_required = false;
    for source in sources {
        match stage_from_source(state, spec, source, ctx, cache, &mut manifest_required) {
            Ok(done) => return Ok(done),
            Err(AttemptError::Fatal(err)) => return Err(err),
            Err(AttemptError::Transport(err)) => errors.push(format!("{err:#}")),
        }
    }
    if errors.len() == 1 {
        bail!("{}", errors.remove(0));
    }
    bail!(
        "could not install {} v{} from any release source: {}",
        spec.id,
        spec.version,
        errors.join(" | ")
    );
}

fn remove_staged(dir: &Path, checked: &[CheckedAsset<'_>]) {
    for c in checked {
        let _ = std::fs::remove_file(dir.join(format!("{}.staged", c.links.name)));
    }
}

/// A release fetched, checked and staged beside the installed files, not yet placed.
pub(super) struct StagedInstall {
    /// `(name, destination, staged copy, fetch)`, the main file first; no staged copy when the placed file already passes.
    prepared: Vec<(
        &'static str,
        PathBuf,
        Option<PathBuf>,
        crate::models::Fetched<crate::signing::VerifiedSignature>,
    )>,
    source: String,
    manifest_verified: bool,
}

impl StagedInstall {
    fn discard(&self) {
        for (_, _, staged, _) in &self.prepared {
            if let Some(staged) = staged {
                let _ = std::fs::remove_file(staged);
            }
        }
    }

    fn ensure_unchanged(&self) -> Result<()> {
        for (name, dest, staged, fetched) in &self.prepared {
            let file = staged.as_ref().unwrap_or(dest);
            ensure!(
                crate::models::sha256_file(file)? == fetched.sha256,
                "{name} changed while it was waiting to be installed; nothing was installed"
            );
        }
        Ok(())
    }
}

/// Download, check and stage `spec` without placing it, so that workers can be stopped only once everything is here. The
/// change lock is released on return; [`install_staged`] takes it again and re-checks the staged files.
pub(super) fn stage_release(
    state: &Path,
    spec: &PluginSpec,
    release_api_url: &str,
    ctx: &Ctx,
    cache: &mut ReleaseCache,
) -> Result<StagedInstall> {
    spec.validate()?;
    ensure_allowed(spec, policy_rule(spec, ctx.policy_file.clone())?.as_ref())?;
    let _lock = change_lock(state, spec)?;
    let sources = default_release_sources(release_api_url);
    stage_from_sources(state, spec, &sources, ctx, cache)
}

/// Place what [`stage_release`] staged.
pub(super) fn install_staged(
    state: &Path,
    spec: &PluginSpec,
    staged: StagedInstall,
    ctx: &Ctx,
) -> Result<Installed> {
    ensure_allowed(spec, policy_rule(spec, ctx.policy_file.clone())?.as_ref())?;
    let _lock = change_lock(state, spec)?;
    if let Err(err) = staged.ensure_unchanged() {
        staged.discard();
        return Err(err);
    }
    swap_staged(state, spec, staged, crate::gpu::workers_running)
}

fn stage_from_source(
    state: &Path,
    spec: &PluginSpec,
    source: &ReleaseSource,
    ctx: &Ctx,
    cache: &mut ReleaseCache,
    manifest_required: &mut bool,
) -> std::result::Result<StagedInstall, AttemptError> {
    use crate::signing::fetch_small_text;
    let files = match source {
        ReleaseSource::Api(url) => release_files_cached(url, spec, cache, manifest_required)?,
        ReleaseSource::DirectBase(base) => direct_release_files(base, spec)?,
    };
    if files.manifest.is_some() {
        *manifest_required = true;
    } else if *manifest_required {
        return Err(AttemptError::Fatal(anyhow::anyhow!(
            "fallback release source omitted {MANIFEST_NAME} and {MANIFEST_NAME}.sig after an earlier source advertised a manifest; refusing downgrade"
        )));
    }
    // Refuse a release whose signature does not cover a file's checksum before downloading anything.
    let mut checked = Vec::with_capacity(files.assets.len());
    for links in &files.assets {
        let name = links.name;
        let expected = fetch_checksum(&links.sha256, spec, name)?;
        let sig_text = fetch_small_text(&links.sig, USER_AGENT).map_err(map_fetch_err)?;
        ctx.verify_asset(&sig_text, name, &spec.version, &expected)
            .with_context(|| {
                format!("the signature of {name} is not valid; nothing was downloaded")
            })
            .map_err(AttemptError::Fatal)?;
        checked.push(CheckedAsset {
            links,
            expected,
            sig_text,
            entry: None,
        });
    }
    // `fetch_checksum` already held the main file's checksum to a SHA-256 pinned in the engine.
    if let Some(m) = &files.manifest {
        let manifest = verified_manifest_cached(m, spec, ctx, cache).map_err(|e| match e {
            AttemptError::Transport(err) => {
                AttemptError::Transport(err.context("nothing was downloaded"))
            }
            AttemptError::Fatal(err) => AttemptError::Fatal(err.context("nothing was downloaded")),
        })?;
        for c in &mut checked {
            c.entry = Some(
                manifest_entry(&manifest, spec, c.links.name, &c.expected)
                    .context("nothing was downloaded")
                    .map_err(AttemptError::Fatal)?,
            );
        }
    }
    let manifest_verified = files.manifest.is_some();

    let to = spec.binary_path(state);
    let dir = to
        .parent()
        .context("plugin directory")
        .map_err(AttemptError::Fatal)?;
    crate::state::ensure_private_dir(dir).map_err(AttemptError::Fatal)?;
    // Verify and stage every file before swapping any file into the active plugin directory.
    let mut prepared = Vec::with_capacity(checked.len());
    let integrity_failed = std::cell::Cell::new(false);
    let stage_res = (|| -> Result<()> {
        for c in &checked {
            let name = c.links.name;
            let dest = spec.file_path(state, name);
            let staged = dir.join(format!("{name}.staged"));
            let part = dir.join(format!("{name}.part"));
            let _ = std::fs::remove_file(&staged);
            let max_bytes = match &c.entry {
                Some(entry) => entry.size,
                None => c.links.size.map_or(512 * 1024 * 1024, |s| {
                    s.saturating_add(s / 10 + 1024 * 1024)
                }),
            };
            let expected = c.expected.as_str();
            let verify_file = |file: &Path, got: &str| {
                if let Some(entry) = &c.entry {
                    let size = std::fs::metadata(file)
                        .map_err(|e| crate::update::fatal_err(e.into()))?
                        .len();
                    if size != entry.size {
                        integrity_failed.set(true);
                        bail!(
                            "{name} is {size} bytes but {MANIFEST_NAME} lists {} bytes; nothing was kept",
                            entry.size
                        );
                    }
                }
                if name == spec.asset_name
                    && let Err(err) = check_pinned(spec, got)
                {
                    integrity_failed.set(true);
                    return Err(err);
                }
                let res = ctx
                    .verify_asset(&c.sig_text, name, &spec.version, got)
                    .with_context(|| {
                        format!("the signature of {name} is not valid; nothing was kept")
                    });
                if res.is_err() {
                    integrity_failed.set(true);
                }
                res
            };
            // Reuse an already-placed file only if it still passes every check; otherwise stage into `.staged`.
            footnote_core::no_links(&dest).map_err(crate::update::fatal_err)?;
            if std::fs::symlink_metadata(&dest).is_ok_and(|m| m.is_file()) {
                let got = crate::models::sha256_file(&dest).map_err(crate::update::fatal_err)?;
                if got == expected
                    && let Ok(checked_sig) = verify_file(&dest, &got)
                {
                    prepared.push((
                        name,
                        dest,
                        None,
                        crate::models::Fetched {
                            sha256: got,
                            checked: checked_sig,
                            cached: true,
                        },
                    ));
                    continue;
                }
            }
            let fetched = crate::models::fetch_verified(
                &crate::models::VerifiedDownload {
                    state,
                    job_kind: spec.job_kind,
                    label: name,
                    url: &c.links.file,
                    dest: &staged,
                    part: &part,
                    max_bytes,
                    expected: Some(expected),
                    remove_stale: false,
                },
                |got| {
                    integrity_failed.set(true);
                    format!(
                        "the SHA-256 of {name} ({got}) does not match the release checksum ({expected}); nothing was kept"
                    )
                },
                verify_file,
            )?;
            prepared.push((name, dest, Some(staged), fetched));
        }
        Ok(())
    })();
    if let Err(err) = stage_res {
        // Every `.staged` copy goes, the one being fetched when the error came included.
        remove_staged(dir, &checked);
        if integrity_failed.get() || !crate::update::is_transport_fetch_err(&err) {
            return Err(AttemptError::Fatal(err));
        }
        return Err(AttemptError::Transport(err));
    }

    Ok(StagedInstall {
        prepared,
        source: files.assets[0].file.clone(),
        manifest_verified,
    })
}

/// Swap the staged files into place and record them. The caller holds the change lock.
fn swap_staged(
    state: &Path,
    spec: &PluginSpec,
    staged: StagedInstall,
    mut workers_running: impl FnMut(&Path) -> bool,
) -> Result<Installed> {
    // Re-check immediately before swapping: a daemon or worker may have started during the
    // download/staging window (#826). Clean up staged copies before refusing.
    if let Err(err) = ensure_idle_for_swap_with(state, spec, &mut workers_running) {
        staged.discard();
        return Err(err);
    }
    let StagedInstall {
        prepared,
        source,
        manifest_verified,
    } = staged;
    let swaps: Vec<(PathBuf, PathBuf)> = prepared
        .iter()
        .filter_map(|(_, dest, staged, _)| staged.clone().map(|s| (s, dest.clone())))
        .collect();
    let hash_files: Vec<(PathBuf, String)> = prepared
        .iter()
        .map(|(_, dest, _, fetched)| (dest.clone(), fetched.sha256.clone()))
        .collect();
    let checked_len = prepared.len();
    let to = spec.binary_path(state);
    commit_install(
        state,
        spec,
        &swaps,
        &hash_files,
        || {
            let mut placed = prepared.into_iter();
            let (_, _, _, main) = placed.next().context("a plugin has at least one file")?;
            let companions = placed
                .map(|(name, dest, _, f)| receipt_file(name, &dest, f.sha256))
                .collect::<Result<Vec<_>>>()?;
            let cached = main.cached && checked_len == 1;
            Ok(Installed {
                path: to.clone(),
                sha256: main.sha256,
                cached,
                signature_key_id: Some(main.checked.key_id),
                source,
                manifest_verified,
                files: companions,
            })
        },
        record_hash,
        record_install,
    )
}

/// Refuse to swap a multi-file plugin that is already placed while a Footnote daemon or worker may hold its files: half of
/// them replaced under a running process is a broken install.
fn ensure_idle_for_swap(state: &Path, spec: &PluginSpec) -> Result<()> {
    ensure_idle_for_swap_with(state, spec, crate::gpu::workers_running)
}

pub(super) fn ensure_idle_for_swap_with(
    state: &Path,
    spec: &PluginSpec,
    mut workers_running: impl FnMut(&Path) -> bool,
) -> Result<()> {
    let files = spec.files();
    if files.len() > 1
        && files.iter().any(|n| spec.file_path(state, n).exists())
        && workers_running(state)
    {
        bail!(
            "a Footnote daemon or worker is running and may hold the files of {}; stop it and try again",
            spec.id
        );
    }
    Ok(())
}

/// Active swap transaction holding `.bak` backups until commit or rollback.
pub(super) struct PlacedSwap {
    /// `(destination, backup)` in placement order; `backup` is `Some` when an existing file was moved aside.
    done: Vec<(PathBuf, Option<PathBuf>)>,
}

impl PlacedSwap {
    /// Rename each staged file onto its destination, keeping `.bak` backups alive until `commit` or `rollback`.
    /// When placing any file fails, already-placed files are rolled back (surfacing any rollback error)
    /// and all staged copies are removed.
    pub(super) fn place(files: &[(PathBuf, PathBuf)]) -> Result<Self> {
        let mut done: Vec<(PathBuf, Option<PathBuf>)> = Vec::with_capacity(files.len());
        let placed = (|| -> Result<()> {
            for (staged, dest) in files {
                footnote_core::no_links(dest)?;
                let mut backup = dest.as_os_str().to_owned();
                backup.push(".bak");
                let backup = PathBuf::from(backup);
                let had = match std::fs::symlink_metadata(dest) {
                    Ok(_) => true,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                    Err(e) => {
                        return Err(e)
                            .with_context(|| format!("could not inspect {}", dest.display()));
                    }
                };
                if had {
                    let _ = std::fs::remove_file(&backup);
                    std::fs::rename(dest, &backup).with_context(|| {
                        format!(
                            "could not replace {} (stop any process using it and try again)",
                            dest.display()
                        )
                    })?;
                }
                done.push((dest.clone(), had.then_some(backup)));
                std::fs::rename(staged, dest).with_context(|| {
                    format!(
                        "could not place {} (stop any process using it and try again)",
                        dest.display()
                    )
                })?;
            }
            Ok(())
        })();
        match placed {
            Ok(()) => Ok(Self { done }),
            Err(err) => {
                let rb = Self { done }.rollback();
                for (staged, _) in files {
                    let _ = std::fs::remove_file(staged);
                }
                match rb {
                    Ok(()) => Err(err),
                    Err(rb_err) => Err(anyhow::anyhow!("{err:#}; {rb_err:#}")),
                }
            }
        }
    }

    /// Remove all `.bak` backups after the install transaction has succeeded (best effort).
    pub(super) fn commit(self) {
        for (_, backup) in self.done {
            if let Some(b) = backup {
                let _ = std::fs::remove_file(b);
            }
        }
    }

    /// Restore every placed destination from `.bak` (or remove newly placed files), reporting any failures.
    pub(super) fn rollback(self) -> Result<()> {
        let mut failures = Vec::new();
        for (dest, backup) in self.done.into_iter().rev() {
            if let Some(b) = backup {
                if let Err(e) = std::fs::rename(&b, &dest) {
                    failures.push(format!(
                        "restore {} from {}: {e}",
                        dest.display(),
                        b.display()
                    ));
                }
            } else if let Err(e) = std::fs::remove_file(&dest)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                failures.push(format!("remove {}: {e}", dest.display()));
            }
        }
        if !failures.is_empty() {
            bail!("rollback failed: {}", failures.join("; "));
        }
        Ok(())
    }
}

/// Rename each staged file onto its destination, in order. The file each one replaces is kept aside until all are placed; when
/// one fails, every file already placed goes back and every staged copy is removed, so the plugin is never half swapped.
#[cfg(test)]
pub(super) fn place_all(files: &[(PathBuf, PathBuf)]) -> Result<()> {
    PlacedSwap::place(files)?.commit();
    Ok(())
}

/// Snapshot an existing regular `.sha256` sidecar beside `dest` before a swap overwrites it.
fn snapshot_sidecar(dest: &Path) -> Result<Option<Vec<u8>>> {
    let sidecar = footnote_core::plugin_verify::hash_sidecar_path(dest);
    footnote_core::no_links(&sidecar)?;
    match std::fs::symlink_metadata(&sidecar) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", sidecar.display())),
        Ok(meta) if meta.is_file() => read_small_file(&sidecar, MAX_RECEIPT_BYTES).map(Some),
        Ok(_) => Ok(None),
    }
}

/// Restore one `.sha256` sidecar to its pre-swap state (`Some(bytes)` rewritten atomically, `None` removed).
fn restore_sidecar(dest: &Path, saved: Option<&[u8]>) -> Result<()> {
    let sidecar = footnote_core::plugin_verify::hash_sidecar_path(dest);
    match saved {
        Some(bytes) => footnote_core::state::write_atomic_private(&sidecar, bytes)
            .with_context(|| format!("restore {}", sidecar.display())),
        None => match std::fs::remove_file(&sidecar) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("remove {}", sidecar.display())),
        },
    }
}

/// Run the transactional swap -> sidecars -> receipt -> commit -> remove-strays sequence.
///
/// On any failure after `PlacedSwap::place`, restores every touched `.sha256` sidecar and rolls back
/// all swapped binaries, attaching any rollback error to the returned error.
pub(super) fn commit_install(
    state: &Path,
    spec: &PluginSpec,
    swaps: &[(PathBuf, PathBuf)],
    files: &[(PathBuf, String)],
    build_done: impl FnOnce() -> Result<Installed>,
    write_hash: impl Fn(&Path, &str) -> Result<()>,
    write_receipt: impl FnOnce(&Path, &PluginSpec, &Installed) -> Result<()>,
) -> Result<Installed> {
    let snapshots: Vec<(PathBuf, Option<Vec<u8>>)> = files
        .iter()
        .map(|(dest, _)| Ok((dest.clone(), snapshot_sidecar(dest)?)))
        .collect::<Result<Vec<_>>>()?;
    let swap = PlacedSwap::place(swaps)?;
    let mut touched: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
    let res = (|| -> Result<Installed> {
        for ((dest, sha256), (_, saved)) in files.iter().zip(&snapshots) {
            write_hash(dest, sha256)?;
            touched.push((dest.clone(), saved.clone()));
        }
        let done = build_done()?;
        write_receipt(state, spec, &done)?;
        Ok(done)
    })();
    match res {
        Ok(done) => {
            swap.commit();
            remove_strays(state, spec);
            Ok(done)
        }
        Err(err) => {
            let mut rollback_errors = Vec::new();
            for (dest, saved) in touched.into_iter().rev() {
                if let Err(rb_err) = restore_sidecar(&dest, saved.as_deref()) {
                    rollback_errors.push(format!("{rb_err:#}"));
                }
            }
            if let Err(rb_err) = swap.rollback() {
                rollback_errors.push(format!("{rb_err:#}"));
            }
            if rollback_errors.is_empty() {
                Err(err)
            } else {
                Err(anyhow::anyhow!(
                    "{err:#}; rollback failed: {}",
                    rollback_errors.join("; ")
                ))
            }
        }
    }
}

pub(super) fn receipt_file(name: &str, path: &Path, sha256: String) -> Result<ReceiptFile> {
    Ok(ReceiptFile {
        name: name.to_string(),
        sha256,
        size_bytes: std::fs::metadata(path)?.len(),
    })
}

fn is_shared_lib_name(name: &str) -> bool {
    // Clean up stray `.so`/`.so.*` and `.dll` libraries on every host, not just the host's own suffix.
    footnote_core::plugin_verify::is_shared_lib_name(name, std::env::consts::DLL_SUFFIX, true)
        || footnote_core::plugin_verify::is_shared_lib_name(name, ".dll", false)
}

/// Remove shared libraries a plugin's folder holds besides its own files (a CPU module chosen for another processor, #458): the
/// GGUF runtime refuses a folder with a library its receipt does not list. Only for plugins with their own folder.
pub(super) fn remove_strays(state: &Path, spec: &PluginSpec) {
    if spec.install_kind != InstallKind::PluginDir {
        return;
    }
    let files = spec.files();
    let dir = plugin_dir(state, spec.id);
    if footnote_core::no_links(&dir).is_err() {
        return;
    }
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // Windows file names ignore case: `Companion.DLL` is the plugin's own `companion.dll`.
        let own = files.iter().any(|f| {
            if cfg!(windows) {
                f.eq_ignore_ascii_case(&name)
            } else {
                *f == name
            }
        });
        if is_shared_lib_name(&name) && !own {
            let path = dir.join(&name);
            if std::fs::remove_file(&path).is_ok() {
                remove_hash(&path);
            }
        }
    }
}

// --- Install from a file (offline) ----------------------------------------------------------------------------------------

pub(super) fn sibling_sig(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(".sig");
    PathBuf::from(name)
}

/// The signature text at `path`; `None` when it is absent and was not asked for by name.
fn read_sig(path: &Path, named: bool) -> Result<Option<String>> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !named => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read signature {}", path.display())),
        Ok(_) => {
            let bytes = read_small_file(path, crate::signing::MAX_TEXT_METADATA_BYTES)?;
            String::from_utf8(bytes)
                .map(Some)
                .with_context(|| format!("signature {} is not text", path.display()))
        }
    }
}

/// Copy `from` into a new private file at `to`.
pub(super) fn copy_private(from: &Path, to: &Path) -> Result<()> {
    let mut out = footnote_core::state::create_private_file_new(to)?;
    crate::update::copy_regular(from, &mut out, crate::update::MAX_COPY_BYTES)?;
    out.sync_all()?;
    Ok(())
}

/// One local file checked for an offline install: its source, SHA-256 and signing key.
pub(super) struct LocalFile {
    pub(super) name: &'static str,
    pub(super) from: PathBuf,
    pub(super) sha256: String,
    pub(super) key_id: Option<String>,
}

/// Check local file `from` as release file `name` of `spec`: a regular file, the pin (main file), and a valid signature (`sig`
/// or `<file>.sig`). Only a main file whose SHA-256 is pinned in the engine may come without a signature.
pub(super) fn check_local(
    spec: &PluginSpec,
    name: &'static str,
    from: &Path,
    sig: Option<&Path>,
    ctx: &Ctx,
) -> Result<LocalFile> {
    footnote_core::no_links(from)?;
    ensure!(
        std::fs::symlink_metadata(from)
            .with_context(|| format!("read {}", from.display()))?
            .is_file(),
        "{} is not a regular file",
        from.display()
    );
    let got = crate::models::sha256_file(from)?;
    let main = name == spec.asset_name;
    if main {
        check_pinned(spec, &got)?;
    }
    let sig_path = sig.map_or_else(|| sibling_sig(from), Path::to_path_buf);
    let key_id = match read_sig(&sig_path, sig.is_some())? {
        Some(text) => Some(
            ctx.verify_asset(&text, name, &spec.version, &got)
                .with_context(|| {
                    format!(
                        "the signature of {name} ({}) is not valid; nothing was installed",
                        sig_path.display()
                    )
                })?
                .key_id,
        ),
        None => {
            ensure!(
                main && spec.pinned_sha256.is_some(),
                "no signature for {}: put {name}.sig beside it or pass --sig; nothing was installed",
                from.display()
            );
            None
        }
    };
    Ok(LocalFile {
        name,
        from: from.to_path_buf(),
        sha256: got,
        key_id,
    })
}

/// Install `spec` from a local file without any network request. The file needs a valid signature (`sig`, or `<file>.sig`
/// beside it); a plugin whose SHA-256 is pinned in the engine may come without one. A signature that is there is always
/// checked. A plugin's other files are taken from the same folder, each with its `.sig` beside it.
pub(crate) fn install_file(
    state: &Path,
    spec: &PluginSpec,
    from: &Path,
    sig: Option<&Path>,
    ctx: &Ctx,
) -> Result<Installed> {
    spec.validate()?;
    ensure_allowed(spec, policy_rule(spec, ctx.policy_file.clone())?.as_ref())?;
    let _lock = change_lock(state, spec)?;
    ensure_idle_for_swap(state, spec)?;
    // Every file is checked before the first one is placed.
    let mut local = vec![check_local(spec, spec.asset_name, from, sig, ctx)?];
    let folder = from.parent().unwrap_or_else(|| Path::new("."));
    for name in spec.companions {
        local.push(check_local(spec, name, &folder.join(name), None, ctx)?);
    }

    let to = spec.binary_path(state);
    let dir = to.parent().context("plugin directory")?;
    crate::state::ensure_private_dir(dir)?;
    // Stage and verify every `.part` copy before renaming any file into the active directory.
    let mut staged = Vec::with_capacity(local.len());
    let stage_res = (|| -> Result<()> {
        for f in &local {
            let dest = spec.file_path(state, f.name);
            let part = dir.join(format!("{}.part", f.name));
            let _ = std::fs::remove_file(&part);
            copy_private(&f.from, &part)?;
            // The copy is what gets placed: check it is still the file whose hash and signature were checked.
            ensure!(
                crate::models::sha256_file(&part)? == f.sha256,
                "{} changed while it was being installed; nothing was kept",
                f.from.display()
            );
            staged.push((f, part, dest));
        }
        Ok(())
    })();
    if let Err(err) = stage_res {
        for f in &local {
            let _ = std::fs::remove_file(dir.join(format!("{}.part", f.name)));
        }
        return Err(err);
    }
    if let Err(err) = ensure_idle_for_swap(state, spec) {
        for f in &local {
            let _ = std::fs::remove_file(dir.join(format!("{}.part", f.name)));
        }
        return Err(err);
    }
    let swaps: Vec<(PathBuf, PathBuf)> = staged
        .iter()
        .map(|(_, part, dest)| (part.clone(), dest.clone()))
        .collect();
    let hash_files: Vec<(PathBuf, String)> = staged
        .iter()
        .map(|(f, _, dest)| (dest.clone(), f.sha256.clone()))
        .collect();
    drop(staged);
    let source = format!("file:{}", std::path::absolute(from)?.display());
    commit_install(
        state,
        spec,
        &swaps,
        &hash_files,
        || {
            let mut local = local.into_iter();
            let main = local.next().context("a plugin has at least one file")?;
            let files = local
                .map(|f| receipt_file(f.name, &spec.file_path(state, f.name), f.sha256))
                .collect::<Result<Vec<_>>>()?;
            Ok(Installed {
                path: to,
                sha256: main.sha256,
                cached: false,
                signature_key_id: main.key_id,
                source,
                manifest_verified: false,
                files,
            })
        },
        record_hash,
        record_install,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::receipt::read_receipt;
    use crate::plugins::spec::{ABI_VERSION, InstallKind, PluginSpec, current_platform};
    use crate::signing::sign_detached;
    use crate::signing::testkit::{Server, keypair};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn worker_appearing_between_stage_and_swap_refuses_before_place_and_cleans_staged() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let (pkcs8, public) = keypair();
        let ctx = Ctx {
            policy_file: Some(dir.path().join("policy.json")),
            pinned: vec![public],
            revoked: Vec::new(),
        };
        let make_spec = |version: &str| PluginSpec {
            id: "test-multi",
            name: "Test multi-file plugin",
            purpose: "test",
            trigger: "test",
            platform: current_platform(),
            version: version.to_string(),
            abi_version: ABI_VERSION,
            asset_name: "test-plugin.bin",
            companions: &["companion.bin"],
            estimated_bytes: 16,
            install_kind: InstallKind::PluginDir,
            release_base_url: "https://example.invalid",
            job_kind: "test.download",
            pinned_sha256: None,
        };

        // Install v1 cleanly so upgrading v1 -> v2 triggers the multi-file swap guard.
        let v1_spec = make_spec("1.0.0");
        let v1_dir = dir.path().join("v1");
        std::fs::create_dir_all(&v1_dir).unwrap();
        let v1_main = v1_dir.join(v1_spec.asset_name);
        let v1_comp = v1_dir.join("companion.bin");
        std::fs::write(&v1_main, b"v1-main").unwrap();
        std::fs::write(&v1_comp, b"v1-comp").unwrap();
        std::fs::write(
            sibling_sig(&v1_main),
            sign_detached(
                &pkcs8,
                v1_spec.asset_name,
                "1.0.0",
                &footnote_core::hash(b"v1-main"),
            )
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            sibling_sig(&v1_comp),
            sign_detached(
                &pkcs8,
                "companion.bin",
                "1.0.0",
                &footnote_core::hash(b"v1-comp"),
            )
            .unwrap(),
        )
        .unwrap();
        install_file(&state, &v1_spec, &v1_main, None, &ctx).unwrap();

        // Prepare a valid signed v2 release for both files.
        let v2_spec = make_spec("2.0.0");
        let v2_main_bytes = b"v2-main".to_vec();
        let v2_comp_bytes = b"v2-comp".to_vec();
        let main_sum = footnote_core::hash(&v2_main_bytes);
        let comp_sum = footnote_core::hash(&v2_comp_bytes);
        let main_sig = sign_detached(&pkcs8, v2_spec.asset_name, "2.0.0", &main_sum).unwrap();
        let comp_sig = sign_detached(&pkcs8, "companion.bin", "2.0.0", &comp_sum).unwrap();
        let server = Server::start(move |base: &str| {
            let rel = json!({"tag_name": "v2.0.0", "assets": {"links": [
                {"name": "test-plugin.bin", "direct_asset_url": format!("{base}/main")},
                {"name": "test-plugin.bin.sha256", "direct_asset_url": format!("{base}/main.sha")},
                {"name": "test-plugin.bin.sig", "direct_asset_url": format!("{base}/main.sig")},
                {"name": "companion.bin", "direct_asset_url": format!("{base}/comp")},
                {"name": "companion.bin.sha256", "direct_asset_url": format!("{base}/comp.sha")},
                {"name": "companion.bin.sig", "direct_asset_url": format!("{base}/comp.sig")},
            ]}});
            vec![
                ("/release".to_string(), rel.to_string().into_bytes()),
                ("/main".to_string(), v2_main_bytes.clone()),
                (
                    "/main.sha".to_string(),
                    format!("{main_sum}  test-plugin.bin\n").into_bytes(),
                ),
                ("/main.sig".to_string(), main_sig.clone().into_bytes()),
                ("/comp".to_string(), v2_comp_bytes.clone()),
                (
                    "/comp.sha".to_string(),
                    format!("{comp_sum}  companion.bin\n").into_bytes(),
                ),
                ("/comp.sig".to_string(), comp_sig.clone().into_bytes()),
            ]
        });

        let plugin_folder = plugin_dir(&state, v2_spec.id);
        let main_staged = plugin_folder.join("test-plugin.bin.staged");
        let comp_staged = plugin_folder.join("companion.bin.staged");
        let checks = AtomicUsize::new(0);
        let mut cache = ReleaseCache::default();
        let sources = vec![
            ReleaseSource::Api(format!("{}/release", server.base)),
            ReleaseSource::Api("http://127.0.0.1:1/must-not-be-tried".to_string()),
        ];

        let err =
            install_release_with_sources_and(&state, &v2_spec, &sources, &ctx, &mut cache, |_| {
                let n = checks.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Initial pre-download check: idle, nothing staged yet.
                    assert!(!main_staged.exists());
                    assert!(!comp_staged.exists());
                    false
                } else {
                    // Pre-swap re-check inside `install_from_source`: both files are staged,
                    // and a worker has appeared in the meantime.
                    assert!(
                        main_staged.is_file() && comp_staged.is_file(),
                        "expected staged files to exist at pre-swap re-check"
                    );
                    true
                }
            })
            .unwrap_err();

        let msg = format!("{err:#}");
        assert!(
            msg.contains("a Footnote daemon or worker is running"),
            "{msg}"
        );
        assert_eq!(checks.load(Ordering::SeqCst), 2);
        let hits = server.hits();
        assert!(hits.contains(&"/main".to_string()), "{hits:?}");
        assert!(hits.contains(&"/comp".to_string()), "{hits:?}");
        // Active plugin files and receipt must remain at v1 (swap never ran).
        assert_eq!(
            std::fs::read(v2_spec.file_path(&state, "test-plugin.bin")).unwrap(),
            b"v1-main"
        );
        assert_eq!(
            std::fs::read(v2_spec.file_path(&state, "companion.bin")).unwrap(),
            b"v1-comp"
        );
        assert_eq!(
            read_receipt(&state, v2_spec.id).unwrap().unwrap().version,
            "1.0.0"
        );
        // Every staged/temp file must have been cleaned up on refusal.
        for leftover in [
            "test-plugin.bin.staged",
            "companion.bin.staged",
            "test-plugin.bin.part",
            "companion.bin.part",
            "test-plugin.bin.bak",
            "companion.bin.bak",
        ] {
            assert!(
                !plugin_folder.join(leftover).exists(),
                "leftover temp file not cleaned: {leftover}"
            );
        }
    }
}
