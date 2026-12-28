//! In-process digital PDF text extraction via dynamically loaded PDFium (ADR 0004, #109).
//!
//! Compiles only the thin pure-Rust `pdfium-render` dynamic FFI wrapper into `footnote`.
//! At runtime, discovers an already-installed PDFium shared library (`pdfium.dll` /
//! `libpdfium.so` / `libpdfium.dylib`) in this order:
//!   1. `FOOTNOTE_PDFIUM_PATH` (explicit file or directory override; empty string disables)
//!   2. `<state>/plugins/pdfium/` (signed `#388` plugin, verified against policy, receipt, and SHA-256)
//!   3. `<state>/modules/pdfium/`
//!   4. `.venv/.../pypdfium2_raw/` (near `FOOTNOTE_PYTHON`, executable, or checkout root)
//!   5. System library search path (non-Windows hosts)
//!
//! When dynamic PDFium is unavailable or any page triggers OCR escalation (scans,
//! low-text watermarked scans, or raster images covering >= 25% of page area), the caller
//! transparently delegates to `tools/extract.py` (`pypdfium2` + `rapidocr-onnxruntime`).
//! Encrypted, malformed, or over-limit PDFs fail closed immediately with zero panics.

#[deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]
mod precheck;
#[cfg(test)]
mod tests;

use self::precheck::{PrecheckOutcome, check_form_xobject_expansion_budget};
use crate::extract::{self, Extraction, Page};
use anyhow::{Context, Result, bail};
use pdfium_render::prelude::*;
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::SystemTime,
};

pub const PDF_EXTRACTOR: &str = "native-pdfium-v1";
/// Plugin id for the optional signed PDFium shared-library plugin (#388, #650).
pub const PDFIUM_PLUGIN_ID: &str = "pdfium";
/// Plugin ABI version expected by this engine's `pdfium-render` loader.
pub const PDFIUM_ABI_VERSION: u32 = 1;
pub const MAX_PAGES: usize = extract::MAX_PAGES;
pub const MAX_CHARS: usize = extract::MAX_CHARS;
const MAX_UTF8_BYTES: usize = extract::MAX_UTF8_BYTES;
pub const OCR_MIN_TEXT_CHARS: usize = 80;
pub const OCR_IMAGE_AREA_RATIO: f64 = 0.25;
const MAX_FORM_DEPTH: usize = 16;
const MAX_PAGE_OBJECT_VISITS: usize = 10_000;

/// Outcome of attempting in-process PDFium extraction.
#[derive(Debug)]
pub enum PdfOutcome {
    /// Digital PDF extracted completely in-process with zero OCR needed.
    Extracted(Extraction),
    /// Dynamic PDFium shared library was not found on this machine.
    Unavailable,
    /// At least one page needs OCR escalation via `tools/extract.py`.
    NeedsOcr,
    /// Precheck could not inspect every stream or object stream; fall back to `tools/extract.py`.
    Undecided,
}

#[must_use]
pub fn is_pdf_ext(ext: &str) -> bool {
    crate::extract::Kind::of(ext) == crate::extract::Kind::Pdf
}

/// Returns `true` if the dynamic PDFium library is loaded and ready in this process.
#[must_use]
pub fn is_available() -> bool {
    pdfium().is_some()
}

/// Process-wide PDFium singleton. `pdfium-render` stores its C bindings in a process-wide
/// `OnceCell`, so dynamic binding happens once per process. Policy is re-checked on every call
/// so a `Forbid` rule added after load applies immediately (#685).
fn pdfium() -> Option<&'static Pdfium> {
    if footnote_core::plugin_verify::check_plugin_policy(PDFIUM_PLUGIN_ID).is_err() {
        return None;
    }
    static PDFIUM: OnceLock<Option<Pdfium>> = OnceLock::new();
    PDFIUM.get_or_init(load_pdfium).as_ref()
}

fn load_pdfium() -> Option<Pdfium> {
    let lib_name = Pdfium::pdfium_platform_library_name();
    let lib_name_str = lib_name.as_os_str();
    let policy_file = footnote_core::config::policy_path();
    let state = footnote_core::state::state_dir().ok();
    let exe = std::env::current_exe().ok();
    let python = std::env::var_os("FOOTNOTE_PYTHON").map(PathBuf::from);
    let env_override = std::env::var_os("FOOTNOTE_PDFIUM_PATH");

    load_pdfium_with(
        policy_file,
        env_override.as_deref(),
        state.as_deref(),
        exe.as_deref(),
        python.as_deref(),
        lib_name_str,
        cfg!(any(debug_assertions, test)),
        try_bind_path,
        || try_system_pdfium(|| Pdfium::bind_to_system_library().ok().map(Pdfium::new)),
    )
}

#[allow(clippy::too_many_arguments)]
fn load_pdfium_with<T>(
    policy_file: Option<PathBuf>,
    env_override: Option<&OsStr>,
    state: Option<&Path>,
    exe: Option<&Path>,
    python: Option<&Path>,
    lib_name: &OsStr,
    allow_unverified_override: bool,
    mut bind_path: impl FnMut(&Path) -> Option<T>,
    bind_system: impl FnOnce() -> Option<T>,
) -> Option<T> {
    // Company policy is checked first: a `Forbid` or unreadable policy fails closed and NEVER
    // falls through to `FOOTNOTE_PDFIUM_PATH`, `.venv`, or system `pdfium` (#685).
    if let Err(why) =
        footnote_core::plugin_verify::check_plugin_policy_at(policy_file.clone(), PDFIUM_PLUGIN_ID)
    {
        eprintln!("footnote: not loading pdfium: {why}");
        return None;
    }

    // 1. Explicit override via FOOTNOTE_PDFIUM_PATH.
    // An empty value explicitly disables the native loader (used by fallback tests).
    if let Some(raw) = env_override {
        return match resolve_pdfium_override_at(
            state,
            raw,
            lib_name,
            policy_file,
            allow_unverified_override,
        ) {
            Ok(Some(target)) => bind_path(&target),
            Ok(None) => None,
            Err(why) => {
                eprintln!("footnote: refusing FOOTNOTE_PDFIUM_PATH: {why}");
                None
            }
        };
    }

    // 2..4. Ordered local discovery: <plugins>/pdfium/ -> <state>/modules/pdfium/ -> .venv/.../pypdfium2_raw/.
    let candidates = discovery_candidates(state, exe, python, lib_name);
    let plugin_candidate = state.map(|s| {
        footnote_core::state::plugins_dir(s)
            .join(PDFIUM_PLUGIN_ID)
            .join(lib_name)
    });
    for path in candidates {
        if plugin_candidate.as_deref() == Some(path.as_path())
            && let Some(state_dir) = state
            && let Err(err) = verify_plugin_pdfium_cached_at(state_dir, &path, policy_file.clone())
        {
            if err.is_policy_refusal() {
                eprintln!(
                    "footnote: not loading pdfium plugin at {}: {err}",
                    path.display()
                );
                return None;
            }
            if std::fs::symlink_metadata(&path).is_ok() {
                eprintln!(
                    "footnote: not loading pdfium plugin at {}: {err}",
                    path.display()
                );
            }
            continue;
        }
        if let Some(instance) = bind_path(&path) {
            return Some(instance);
        }
    }

    bind_system()
}

/// Resolve and validate `FOOTNOTE_PDFIUM_PATH`: empty disables; non-empty enforces company policy,
/// `no_links`, regular-file metadata, and in release builds full receipt + SHA-256 verification (#685).
fn resolve_pdfium_override_at(
    state: Option<&Path>,
    raw: &OsStr,
    lib_name: &OsStr,
    policy_file: Option<PathBuf>,
    allow_unverified_override: bool,
) -> std::result::Result<Option<PathBuf>, String> {
    if raw.is_empty() {
        return Ok(None);
    }
    footnote_core::plugin_verify::check_plugin_policy_at(policy_file.clone(), PDFIUM_PLUGIN_ID)
        .map_err(|e| e.to_string())?;
    let raw_path = Path::new(raw);
    footnote_core::no_links(raw_path).map_err(|e| format!("{e:#}"))?;
    let target = resolve_override_path(raw_path, lib_name);
    checked_regular_file(&target).map_err(|e| format!("{e:#}"))?;
    if !allow_unverified_override {
        let state_dir = state.ok_or_else(|| {
            "cannot verify FOOTNOTE_PDFIUM_PATH without a Footnote state directory".to_string()
        })?;
        verify_plugin_pdfium_at(state_dir, &target, policy_file)?;
    }
    Ok(Some(target))
}

fn try_system_pdfium(bind: impl FnOnce() -> Option<Pdfium>) -> Option<Pdfium> {
    // The default Windows DLL search includes the process working directory.
    if cfg!(windows) {
        return None;
    }
    bind()
}

#[cfg(all(test, windows))]
#[test]
fn windows_skips_the_unscoped_pdfium_fallback() {
    assert!(try_system_pdfium(|| panic!("unscoped PDFium lookup")).is_none());
}

fn resolve_override_path(raw: &Path, lib_name: &OsStr) -> PathBuf {
    if !footnote_core::is_link(raw) && raw.is_dir() {
        raw.join(lib_name)
    } else {
        raw.to_path_buf()
    }
}

/// Metadata of `path` when it is a regular file reached without crossing a symlink or junction.
fn checked_regular_file(path: &Path) -> Result<fs::Metadata> {
    let meta = footnote_core::no_links_leaf_meta(path)
        .with_context(|| format!("{} failed symlink check", path.display()))?
        .with_context(|| format!("{} is missing", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    Ok(meta)
}

fn is_safe_library_path(path: &Path) -> bool {
    checked_regular_file(path).is_ok()
}

#[derive(Hash, PartialEq, Eq)]
struct PdfiumVerifyKey {
    state: PathBuf,
    lib_path: PathBuf,
    lib_len: u64,
    lib_mtime: SystemTime,
    receipt_bytes: Vec<u8>,
}

fn pdfium_verify_cache() -> &'static Mutex<HashSet<PdfiumVerifyKey>> {
    static CACHE: OnceLock<Mutex<HashSet<PdfiumVerifyKey>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashSet::new()))
}

#[cfg(test)]
thread_local! {
    static PDFIUM_VERIFY_CACHE_MISSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn pdfium_verify_cache_misses() -> usize {
    PDFIUM_VERIFY_CACHE_MISSES.with(std::cell::Cell::get)
}

/// Verify `<state>/plugins/pdfium/<lib>` against company policy, its `installed.json` receipt
/// (id, ABI, engine version, platform), symlink safety, and its recorded SHA-256 without writing.
/// Policy and symlink checks run on every call; the expensive library SHA-256 is cached once per
/// process keyed on library size/mtime and the exact receipt bytes.
fn verify_plugin_pdfium_cached_at(
    state: &Path,
    lib_path: &Path,
    policy_file: Option<PathBuf>,
) -> std::result::Result<(), footnote_core::plugin_verify::VerifyPluginError> {
    use footnote_core::plugin_verify::{VerifyPluginError, check_plugin_policy_at};
    check_plugin_policy_at(policy_file.clone(), PDFIUM_PLUGIN_ID)
        .map_err(VerifyPluginError::Policy)?;
    let meta = checked_regular_file(lib_path).map_err(VerifyPluginError::Other)?;
    let receipt_path = footnote_core::plugin_verify::receipt_path(state, PDFIUM_PLUGIN_ID);
    const MAX_RECEIPT_BYTES: u64 = 65_536;
    let receipt_bytes = checked_regular_file(&receipt_path)
        .ok()
        .filter(|m| m.len() <= MAX_RECEIPT_BYTES)
        .and_then(|_| std::fs::read(&receipt_path).ok());
    let cache_key = meta
        .modified()
        .ok()
        .zip(receipt_bytes)
        .map(|(lib_mtime, receipt_bytes)| PdfiumVerifyKey {
            state: state.to_path_buf(),
            lib_path: lib_path.to_path_buf(),
            lib_len: meta.len(),
            lib_mtime,
            receipt_bytes,
        });
    if let Some(key) = &cache_key
        && pdfium_verify_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(key)
    {
        return Ok(());
    }
    #[cfg(test)]
    PDFIUM_VERIFY_CACHE_MISSES.with(|c| c.set(c.get().saturating_add(1)));
    footnote_core::plugin_verify::verify_single_file_plugin_at(
        state,
        PDFIUM_PLUGIN_ID,
        PDFIUM_ABI_VERSION,
        env!("CARGO_PKG_VERSION"),
        lib_path,
        policy_file,
    )?;
    if let Some(key) = cache_key {
        let mut cache = pdfium_verify_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if cache.len() >= 16 {
            cache.clear();
        }
        cache.insert(key);
    }
    Ok(())
}

/// Verify `<state>/plugins/pdfium/<lib>` against company policy, its `installed.json` receipt
/// (id, ABI, engine version, platform), symlink safety, and its recorded SHA-256 without writing.
fn verify_plugin_pdfium_at(
    state: &Path,
    lib_path: &Path,
    policy_file: Option<PathBuf>,
) -> std::result::Result<(), String> {
    verify_plugin_pdfium_cached_at(state, lib_path, policy_file).map_err(|e| e.to_string())
}

fn try_bind_path(path: &Path) -> Option<Pdfium> {
    if !is_safe_library_path(path) {
        return None;
    }
    let absolute = std::path::absolute(path).ok()?;
    #[cfg(windows)]
    let _preloaded = footnote_core::plugin_verify::preload_library_restricted(&absolute).ok()?;
    #[cfg(not(windows))]
    footnote_core::plugin_verify::restrict_dll_search().ok()?;
    Pdfium::bind_to_library(absolute).ok().map(Pdfium::new)
}

/// Build the ordered list of local PDFium shared-library candidate paths from trusted roots only:
/// `<state>/modules/pdfium/` first, then `.venv/.../pypdfium2_raw/` derived from
/// `FOOTNOTE_PYTHON` and the running binary's location / cargo target checkout root.
/// Arbitrary working directories (`cwd` and `cwd.ancestors()`) are never searched, and paths
/// containing symlinked or reparse-point segments are skipped.
fn discovery_candidates(
    state_dir: Option<&Path>,
    exe_path: Option<&Path>,
    footnote_python: Option<&Path>,
    lib_name: &OsStr,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if footnote_core::no_links(&p).is_ok() && !out.contains(&p) {
            out.push(p);
        }
    };

    // Priority 2: <plugins>/pdfium/<libname> (signed #388 plugin; honors FOOTNOTE_PLUGINS_DIR / FOOTNOTE_RUNTIME_DIR)
    // Priority 3: <state>/modules/pdfium/<libname> (manual/legacy module path on writable state)
    if let Some(state) = state_dir {
        push_unique(
            footnote_core::state::plugins_dir(state)
                .join(PDFIUM_PLUGIN_ID)
                .join(lib_name),
        );
        push_unique(state.join("modules").join("pdfium").join(lib_name));
    }

    // Priority 3: .venv/.../pypdfium2_raw/<libname>
    let venv_roots = extract::trusted_venv_roots(footnote_python, exe_path);

    for venv in venv_roots {
        if footnote_core::no_links(&venv).is_err() {
            continue;
        }
        // Windows venv layout: <venv>/Lib/site-packages/pypdfium2_raw/<libname>
        push_unique(
            venv.join("Lib")
                .join("site-packages")
                .join("pypdfium2_raw")
                .join(lib_name),
        );
        // Unix venv layout: <venv>/lib/python3.X/site-packages/pypdfium2_raw/<libname>
        let lib_dir = venv.join("lib");
        if footnote_core::no_links(&lib_dir).is_ok()
            && let Ok(entries) = fs::read_dir(&lib_dir)
        {
            let mut py_dirs: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(OsStr::to_str)
                        .is_some_and(|name| name.starts_with("python"))
                        && footnote_core::no_links(p).is_ok()
                })
                .collect();
            py_dirs.sort();
            for py_dir in py_dirs {
                push_unique(
                    py_dir
                        .join("site-packages")
                        .join("pypdfium2_raw")
                        .join(lib_name),
                );
            }
        }
        // Flat site-packages fallback: <venv>/lib/site-packages/pypdfium2_raw/<libname>
        push_unique(
            lib_dir
                .join("site-packages")
                .join("pypdfium2_raw")
                .join(lib_name),
        );
    }

    out
}

/// Normalize PDFium's `\r\n` and bare `\r` line endings to `\n`.
#[must_use]
pub(crate) fn normalize_newlines(s: &str) -> String {
    if !s.contains('\r') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

/// Decide whether a PDF page must be escalated to `tools/extract.py` (`rapidocr-onnxruntime`).
///
/// Mirrors `tools/extract.py::page_needs_ocr`:
/// - Pages with zero extractable text escalate when visual objects are present (scans or
///   vector-outlined text), while completely blank pages do not waste OCR time.
/// - Pages with images escalate ONLY when `text.trim().chars().count() < 80` (catches
///   watermarked scans like 23-char overlays) OR any image covers `>= 25%` of page area
///   (catches embedded raster diagrams), avoiding false 19-26 s OCR on digital academic
///   papers with small figures or logos.
#[cfg(test)]
#[must_use]
fn page_needs_ocr(
    text: &str,
    has_images: bool,
    max_image_area_ratio: f64,
    has_non_text_objects: bool,
) -> bool {
    PageObjectStats {
        has_images,
        max_image_area_ratio,
        has_non_text_objects,
    }
    .needs_ocr(text.trim().chars().count())
}

#[derive(Default)]
struct PageObjectStats {
    has_images: bool,
    max_image_area_ratio: f64,
    has_non_text_objects: bool,
}

impl PageObjectStats {
    /// True once the page is certain to need OCR whatever objects remain.
    ///
    /// Monotone in the object facts: once it returns `true`, finding more objects
    /// cannot turn it back to `false`. The object scan relies on that to stop early.
    #[must_use]
    fn needs_ocr(&self, trimmed_chars: usize) -> bool {
        if trimmed_chars == 0 {
            return self.has_images || self.has_non_text_objects;
        }
        self.has_images
            && (trimmed_chars < OCR_MIN_TEXT_CHARS
                || self.max_image_area_ratio >= OCR_IMAGE_AREA_RATIO)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VisitOutcome {
    Continue,
    NeedsOcr,
    BudgetExceeded,
}

impl VisitOutcome {
    #[must_use]
    fn escalates_to_ocr(self) -> bool {
        matches!(self, Self::NeedsOcr | Self::BudgetExceeded)
    }
}

/// Scan the page objects, stopping as soon as the OCR decision is settled or a
/// visit/depth cap is reached (#879).
///
/// The flags and the ratio only ever grow and `ocr_decision` is monotone in
/// them, so the first time it turns `true` the final answer is `true` too.
/// Exhausting `MAX_PAGE_OBJECT_VISITS` or `MAX_FORM_DEPTH` halts FFI traversal
/// immediately and escalates to OCR so uninspected objects are never silently skipped.
fn inspect_page_objects(
    page: &PdfPage<'_>,
    page_area: f64,
    trimmed_chars: usize,
) -> Result<VisitOutcome> {
    let mut stats = PageObjectStats::default();
    let mut remaining_visits = MAX_PAGE_OBJECT_VISITS;
    let objects = page.objects();
    visit_objects(objects.as_range().map(|idx| objects.get(idx)), |obj| {
        visit_object(
            obj,
            1.0,
            page_area,
            0,
            trimmed_chars,
            &mut remaining_visits,
            &mut stats,
        )
    })
}

fn consume_page_object_visit(remaining_visits: &mut usize) -> bool {
    let Some(next) = remaining_visits.checked_sub(1) else {
        return false;
    };
    *remaining_visits = next;
    true
}

fn check_form_depth_budget(depth: usize) -> VisitOutcome {
    if depth >= MAX_FORM_DEPTH {
        VisitOutcome::BudgetExceeded
    } else {
        VisitOutcome::Continue
    }
}

fn visit_objects<T>(
    objects: impl Iterator<Item = std::result::Result<T, PdfiumError>>,
    mut visit: impl FnMut(&T) -> Result<VisitOutcome>,
) -> Result<VisitOutcome> {
    for obj in objects {
        let outcome = visit(&obj.context("loading PDF page object")?)?;
        if outcome != VisitOutcome::Continue {
            return Ok(outcome);
        }
    }
    Ok(VisitOutcome::Continue)
}

/// Returns `VisitOutcome::NeedsOcr` once the page is settled as needing OCR, or
/// `VisitOutcome::BudgetExceeded` when the visit or Form XObject depth cap is hit.
fn visit_object(
    obj: &PdfPageObject<'_>,
    area_scale: f64,
    page_area: f64,
    depth: usize,
    trimmed_chars: usize,
    remaining_visits: &mut usize,
    stats: &mut PageObjectStats,
) -> Result<VisitOutcome> {
    if !consume_page_object_visit(remaining_visits) {
        return Ok(VisitOutcome::BudgetExceeded);
    }
    match obj {
        PdfPageObject::Image(img) => {
            stats.has_images = true;
            stats.has_non_text_objects = true;
            if stats.needs_ocr(trimmed_chars) {
                return Ok(VisitOutcome::NeedsOcr);
            }
            let bounds = img.bounds().context("reading PDF image bounds")?;
            let w = f64::from(bounds.width().value).abs();
            let h = f64::from(bounds.height().value).abs();
            let ratio = (w * h * area_scale) / page_area; // lint-ignore: parser-arithmetic - IEEE-754 f64 checked with is_finite() below
            if !ratio.is_finite() {
                bail!("invalid PDF image area");
            }
            stats.max_image_area_ratio = stats.max_image_area_ratio.max(ratio);
            Ok(if stats.needs_ocr(trimmed_chars) {
                VisitOutcome::NeedsOcr
            } else {
                VisitOutcome::Continue
            })
        }
        PdfPageObject::XObjectForm(form) => {
            if check_form_depth_budget(depth) == VisitOutcome::BudgetExceeded {
                return Ok(VisitOutcome::BudgetExceeded);
            }
            if *remaining_visits == 0 && !form.as_range().is_empty() {
                return Ok(VisitOutcome::BudgetExceeded);
            }
            let child_scale = form
                .matrix()
                .ok()
                .map(|m| {
                    let det = (f64::from(m.a()) * f64::from(m.d()) // lint-ignore: parser-arithmetic - IEEE-754 f64 matrix determinant
                        - f64::from(m.b()) * f64::from(m.c())) // lint-ignore: parser-arithmetic - IEEE-754 f64 matrix determinant
                    .abs();
                    if det > 0.0 {
                        area_scale * det // lint-ignore: parser-arithmetic - IEEE-754 f64 scale checked downstream with is_finite()
                    } else {
                        area_scale
                    }
                })
                .unwrap_or(area_scale);
            visit_objects(form.as_range().map(|idx| form.get(idx)), |child| {
                visit_object(
                    child,
                    child_scale,
                    page_area,
                    depth.saturating_add(1),
                    trimmed_chars,
                    remaining_visits,
                    stats,
                )
            })
        }
        PdfPageObject::Text(_) => Ok(VisitOutcome::Continue),
        _ => {
            stats.has_non_text_objects = true;
            Ok(if stats.needs_ocr(trimmed_chars) {
                VisitOutcome::NeedsOcr
            } else {
                VisitOutcome::Continue
            })
        }
    }
}

/// Extract all text from a PDFium page without triggering `pdfium-render`'s rotated-page bug.
///
/// In `pdfium-render 0.9.6`, `PdfPageText::all()` delegates to `inside_rect(page.page_size())`.
/// `page.page_size()` returns rotated visual dimensions (`FPDF_GetPageWidthF` x
/// `FPDF_GetPageHeightF`, e.g. `792x612` for a portrait `612x792` page with `/Rotate 90`),
/// while `FPDFText_GetBoundedText` evaluates coordinates in the unrotated PDF canvas space
/// (`[0, 0, 612, 792]`), clipping any text above `y = 612` (ADR 0004).
///
/// Querying `inside_rect` over an unbounded canvas rectangle (`[-1e9, 1e9]^2`) matches
/// `pypdfium2`'s `get_text_range()` across `/Rotate 90`/`180`/`270`, negative MediaBox
/// origins, and Form XObjects while preserving full UTF-16 surrogate-pair Unicode support,
/// with a `chars()` fallback if `FPDFText_GetBoundedText` ever returns empty on a non-empty
/// text page.
fn extract_page_text(page: &PdfPage<'_>, remaining_chars: usize) -> Result<String> {
    let text_page = page.text().context("loading PDF text page")?;
    if text_page.len() <= 0 {
        return Ok(String::new());
    }
    // Bail before `inside_rect` allocates a string for a text-bomb page (#495).
    if usize::try_from(text_page.len()).map_or(true, |n| n > remaining_chars) {
        bail!("extracted PDF text limit exceeded");
    }
    let unbounded = PdfRect::new(
        PdfPoints::new(-1.0e9),
        PdfPoints::new(-1.0e9),
        PdfPoints::new(1.0e9),
        PdfPoints::new(1.0e9),
    );
    let raw = text_page.inside_rect(unbounded);
    let raw = if raw.is_empty() {
        text_page
            .chars()
            .iter()
            .filter_map(|c| c.unicode_char())
            .collect()
    } else {
        raw
    };
    Ok(normalize_newlines(&raw))
}

fn checked_page_area(width: f32, height: f32) -> Result<f64> {
    let area = (f64::from(width) * f64::from(height)).abs(); // lint-ignore: parser-arithmetic - IEEE-754 f64 checked with is_finite() below
    if !area.is_finite() || area == 0.0 {
        bail!("invalid PDF page area");
    }
    Ok(area)
}

fn load_pdf_page<'a>(pages: &PdfPages<'a>, idx: PdfPageIndex) -> Result<PdfPage<'a>> {
    pages
        .get(idx)
        .with_context(|| format!("loading PDF page {}", idx.saturating_add(1)))
}

/// Attempt to extract a digital PDF in-process via dynamically loaded PDFium.
///
/// - Returns `Ok(PdfOutcome::Unavailable)` when no dynamic PDFium library is installed.
/// - Returns `Ok(PdfOutcome::NeedsOcr)` when any page triggers the OCR escalation rule.
/// - Returns `Err(...)` (fail-closed, zero panics) on password-encrypted, malformed,
///   corrupted, >100-page, or >1,000,000-char PDFs.
pub fn try_extract_pdf(bytes: &[u8]) -> Result<PdfOutcome> {
    let Some(pdfium) = pdfium() else {
        return Ok(PdfOutcome::Unavailable);
    };
    extract_with_pdfium(pdfium, bytes)
}

fn extract_with_pdfium(pdfium: &Pdfium, bytes: &[u8]) -> Result<PdfOutcome> {
    if check_form_xobject_expansion_budget(bytes)? == PrecheckOutcome::Undecided {
        return Ok(PdfOutcome::Undecided);
    }
    let doc = pdfium
        .load_pdf_from_byte_slice(bytes, None)
        .map_err(|err| match err {
            PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::PasswordError) => {
                anyhow::anyhow!("encrypted PDF requires a password (PasswordError)")
            }
            PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::FormatError) => {
                anyhow::anyhow!("malformed or unreadable PDF (FormatError)")
            }
            PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::SecurityError) => {
                anyhow::anyhow!("unsupported PDF security handler (SecurityError)")
            }
            other => anyhow::anyhow!("PDFium failed to open PDF: {other}"),
        })?;

    let pdf_pages = doc.pages();
    let page_count = pdf_pages.len();
    let page_capacity = usize::try_from(page_count)
        .map_err(|_| anyhow::anyhow!("PDF reported negative page count"))?;
    if page_capacity > MAX_PAGES {
        bail!("PDF page limit exceeded ({page_count} > {MAX_PAGES})");
    }

    let mut pages = Vec::with_capacity(page_capacity);
    let mut total_chars: usize = 0;
    let mut total_bytes: usize = 0;

    for idx in 0..page_count {
        let page = load_pdf_page(pdf_pages, idx)?;
        let text = extract_page_text(&page, MAX_CHARS.saturating_sub(total_chars))?;
        let page_area = checked_page_area(page.width().value, page.height().value)?;
        let trimmed_chars = text.trim().chars().count();
        let visit_outcome = inspect_page_objects(&page, page_area, trimmed_chars)?;
        if visit_outcome.escalates_to_ocr() {
            return Ok(PdfOutcome::NeedsOcr);
        }

        total_chars = total_chars.saturating_add(text.chars().count());
        total_bytes = total_bytes.saturating_add(text.len());
        if total_chars > MAX_CHARS || total_bytes > MAX_UTF8_BYTES {
            bail!("extracted PDF text limit exceeded");
        }

        pages.push(Page {
            page: i64::from(idx).saturating_add(1),
            text,
        });
    }

    let extraction = Extraction::from_pages(pages, PDF_EXTRACTOR)?;
    Ok(PdfOutcome::Extracted(extraction))
}

#[cfg(test)]
mod override_tests {
    use super::*;

    #[test]
    fn pdfium_discovery_and_verify_honor_plugins_override_and_refuse_links() {
        const CHILD: &str = "FOOTNOTE_PDFIUM_OVERRIDE_CHILD";
        let lib_name = OsStr::new("pdfium.testlib");
        if let Ok(mode) = std::env::var(CHILD) {
            let tmp = tempfile::tempdir().unwrap();
            let empty_state = tmp.path().join("empty-state");
            fs::create_dir_all(&empty_state).unwrap();
            let missing_policy = Some(tmp.path().join("no-policy.json"));
            let mut bound = Vec::new();
            let got = load_pdfium_with(
                missing_policy,
                None,
                Some(&empty_state),
                None,
                None,
                lib_name,
                false,
                |p| {
                    bound.push(p.to_path_buf());
                    p.is_file().then(|| p.to_path_buf())
                },
                || None,
            );
            match mode.as_str() {
                "valid" => {
                    let expected = footnote_core::state::plugins_dir(&empty_state)
                        .join(PDFIUM_PLUGIN_ID)
                        .join(lib_name);
                    assert_eq!(got, Some(expected));
                    let candidates = discovery_candidates(Some(&empty_state), None, None, lib_name);
                    assert!(
                        candidates
                            .contains(&empty_state.join("modules").join("pdfium").join(lib_name)),
                        "modules/pdfium must remain on writable state"
                    );
                }
                "refused" => {
                    assert_eq!(got, None, "linked or tampered override must not bind");
                }
                other => panic!("unexpected child mode: {other}"),
            }
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let plugins = tmp.path().join("shared-plugins");
        let pdf_dir = plugins.join(PDFIUM_PLUGIN_ID);
        fs::create_dir_all(&pdf_dir).unwrap();
        let lib = pdf_dir.join(lib_name);
        let payload = b"fake-pdfium-lib";
        fs::write(&lib, payload).unwrap();
        let receipt = serde_json::json!({
            "id": PDFIUM_PLUGIN_ID,
            "version": env!("CARGO_PKG_VERSION"),
            "abi_version": PDFIUM_ABI_VERSION,
            "platform": footnote_core::plugin_verify::current_platform(),
            "sha256": footnote_core::hash(payload),
        });
        fs::write(pdf_dir.join("installed.json"), receipt.to_string()).unwrap();

        let run_child = |mode: &str, dir: &Path| {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "pdf::override_tests::pdfium_discovery_and_verify_honor_plugins_override_and_refuse_links",
                    "--nocapture",
                ])
                .env(CHILD, mode)
                .env("FOOTNOTE_PLUGINS_DIR", dir)
                .env_remove("FOOTNOTE_RUNTIME_DIR")
                .env_remove("FOOTNOTE_MODELS_DIR")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "mode={mode} failed\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        };

        run_child("valid", &plugins);

        let link_plugins = tmp.path().join("link-plugins");
        #[cfg(windows)]
        {
            let ok = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link_plugins)
                .arg(&plugins)
                .output()
                .is_ok_and(|o| o.status.success());
            assert!(ok, "mklink /J failed");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&plugins, &link_plugins).unwrap();
        }
        run_child("refused", &link_plugins);

        fs::write(&lib, b"tampered-pdfium-lib").unwrap();
        run_child("refused", &plugins);
    }
}
