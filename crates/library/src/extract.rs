//! Text extraction for Library: Office formats (`.docx`, `.pptx`, `.xlsx`, `.xls`, `.ods`) are extracted natively in
//! pure Rust; digital `.pdf` files extract via dynamically loaded PDFium inside a killable `footnote pdf-extract`
//! child process (never in the host process, #495) when available and no page needs OCR (ADR 0004, #109); scanned/image-heavy `.pdf` files, `.pdf` when PDFium is absent, and raster images delegate
//! to the bundled Python helper (`tools/extract.py`) on one document snapshot and read its pages back as JSON.
//! The interpreter is `FOOTNOTE_PYTHON` or the `.venv` beside the binary or checkout.
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{OnceLock, mpsc},
    time::Duration,
};
use wait_timeout::ChildExt;

#[derive(Debug, Serialize, Deserialize)]
pub struct Page {
    pub page: i64,
    pub text: String,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Extraction {
    pub status: String,
    pub extractor: String,
    pub pages: Vec<Page>,
}

pub const MAX_PAGES: usize = 100;
pub const MAX_CHARS: usize = 1_000_000;
pub const MAX_UTF8_BYTES: usize = 4_000_000;
pub const CHUNKER_TAG: &str = "chunker-v2";
const SUPPORTED_EXTENSIONS: &[&str] = &[
    "md", "txt", "pdf", "docx", "pptx", "xlsx", "xls", "ods", "png", "jpg", "jpeg", "webp", "tiff",
    "bmp",
];

#[must_use]
pub fn is_supported_ext(ext: &str) -> bool {
    SUPPORTED_EXTENSIONS
        .iter()
        .any(|known| ext.eq_ignore_ascii_case(known))
}

/// How a file extension is extracted. The one place that classifies extensions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `.md` / `.txt`: decoded in process ([`extract_text`]).
    Text,
    /// `.docx`, `.pptx`, `.xlsx`, `.xls`, `.ods`: native Rust ([`crate::office`]).
    Office,
    /// `.pdf`: PDFium child process, helper fallback ([`crate::pdf`]).
    Pdf,
    /// Everything else (raster images): the Python helper.
    Helper,
}

impl Kind {
    #[must_use]
    pub fn of(ext: &str) -> Self {
        match ext.to_ascii_lowercase().as_str() {
            "md" | "txt" => Self::Text,
            "docx" | "pptx" | "xlsx" | "xls" | "ods" => Self::Office,
            "pdf" => Self::Pdf,
            _ => Self::Helper,
        }
    }
}

/// True for the extensions [`extract_text`] handles (`.md`, `.txt`).
#[must_use]
pub fn is_utf8_text_ext(ext: &str) -> bool {
    Kind::of(ext) == Kind::Text
}

/// Decodes a `.md`/`.txt` file: a UTF-8 or UTF-16 BOM decides, else valid UTF-8, else windows-1252.
fn decode_text(bytes: &[u8]) -> String {
    if let Some((encoding, _)) = encoding_rs::Encoding::for_bom(bytes) {
        return encoding.decode_with_bom_removal(bytes).0.into_owned();
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => encoding_rs::WINDOWS_1252.decode(bytes).0.into_owned(),
    }
}

/// Extracts a `.md`/`.txt` file in process. Decoded text over the shared limits yields status `failed` with no
/// pages; `.md` is cleaned for search. The extractor stays [`crate::UTF8_EXTRACTOR`] so stored rows stay current.
#[must_use]
pub fn extract_text(bytes: &[u8], ext: &str) -> Extraction {
    let mut page = Page {
        page: 0,
        text: decode_text(bytes),
    };
    let within_limits =
        |page: &Page| Extraction::validate_pages(std::slice::from_ref(page), "").is_ok();
    if within_limits(&page) {
        let clean_markdown = ext.eq_ignore_ascii_case("md");
        if clean_markdown {
            page.text = crate::clean::search_markdown(&page.text);
        }
        // Markdown cleanup adds a newline to an unterminated final line.
        if !clean_markdown || within_limits(&page) {
            return Extraction {
                status: status_of(std::slice::from_ref(&page)).into(),
                extractor: crate::UTF8_EXTRACTOR.into(),
                pages: vec![page],
            };
        }
    }
    Extraction {
        status: "failed".into(),
        extractor: crate::UTF8_EXTRACTOR.into(),
        pages: vec![],
    }
}

const HELPER: &str = include_str!("../../../tools/extract.py");
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_OUTPUT_BYTES: usize = 8_000_000;
const WARM_MAX_DOCS: usize = 32;

const WARM_DRIVER: &str = r#"
import json, sys
from pathlib import Path

ns = {'__name__': 'footnote_extract'}
exec(sys.argv[1], ns)
extract_fn = ns['extract']

for raw_line in sys.stdin:
    raw_line = raw_line.strip()
    if not raw_line:
        continue
    path = json.loads(raw_line)
    try:
        value = extract_fn(Path(path))
    except Exception as exc:
        value = {'status': 'failed', 'error': type(exc).__name__, 'extractor': 'local-extractor-v1', 'pages': []}
    sys.stdout.write(json.dumps(value, ensure_ascii=True) + '\n')
    sys.stdout.flush()
"#;

thread_local! {
    static WARM_WORKER: RefCell<Option<Option<WarmWorker>>> = const { RefCell::new(None) };
}

pub(crate) struct WarmOcrScope;

impl WarmOcrScope {
    pub(crate) fn enter() -> Self {
        WARM_WORKER.with(|cell| {
            *cell.borrow_mut() = Some(None);
        });
        Self
    }
}

impl Drop for WarmOcrScope {
    fn drop(&mut self) {
        WARM_WORKER.with(|cell| {
            if let Some(Some(worker)) = cell.borrow_mut().take() {
                drop(worker);
            }
        });
    }
}

struct WarmWorker {
    child: Child,
    request_tx: mpsc::Sender<String>,
    stdout_rx: mpsc::Receiver<std::io::Result<String>>,
    docs_processed: usize,
}

impl WarmWorker {
    fn spawn(python: &Path) -> Result<Self> {
        Self::spawn_with_helper(python, HELPER)
    }

    fn spawn_with_helper(python: &Path, helper: &str) -> Result<Self> {
        let mut cmd = Command::new(python);
        cmd.args(["-I", "-c", WARM_DRIVER, helper])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        footnote_core::helper_env(&mut cmd);
        let mut child = cmd.spawn().context("spawning warm OCR worker")?;
        let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            bail!("missing warm worker pipes");
        };

        let (request_tx, request_rx) = mpsc::channel::<String>();
        let (response_tx, stdout_rx) = mpsc::sync_channel(1);
        // Both pipe operations are covered by the caller's timeout.
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(path) = request_rx.recv() {
                let result = (|| {
                    writeln!(stdin, "{path}")?;
                    stdin.flush()?;
                    let mut line = String::new();
                    let read = (&mut reader)
                        .take((MAX_OUTPUT_BYTES + 1) as u64)
                        .read_line(&mut line)?;
                    if read == 0 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "warm OCR worker exited",
                        ));
                    }
                    if line.len() > MAX_OUTPUT_BYTES {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "extractor exceeded output limit",
                        ));
                    }
                    Ok(line)
                })();
                let failed = result.is_err();
                if response_tx.send(result).is_err() || failed {
                    break;
                }
            }
        });

        Ok(Self {
            child,
            request_tx,
            stdout_rx,
            docs_processed: 0,
        })
    }

    fn extract_path(&mut self, source: &Path, timeout: Duration) -> Result<Extraction> {
        let path_str = source.to_str().context("non-UTF-8 snapshot path")?;
        let encoded_path = serde_json::to_string(path_str)?;
        self.request_tx
            .send(encoded_path)
            .context("sending path to warm OCR worker")
            .context(TransientExtraction)?;

        let line = match self.stdout_rx.recv_timeout(timeout) {
            Ok(Ok(line)) => line,
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::InvalidData => {
                return Err(e).context("invalid warm OCR worker output");
            }
            Ok(Err(e)) => return Err(e).context(TransientExtraction),
            Err(mpsc::RecvTimeoutError::Timeout) => bail!("extractor timed out"),
            Err(e @ mpsc::RecvTimeoutError::Disconnected) => {
                return Err(e).context(TransientExtraction);
            }
        };
        self.docs_processed += 1;
        let result: Extraction = serde_json::from_str(&line).context(TransientExtraction)?;
        reject_missing_import(&line)?;
        finalize_extraction(result)
    }
}

impl Drop for WarmWorker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn status_of(pages: &[Page]) -> &'static str {
    if pages.iter().any(|page| !page.text.trim().is_empty()) {
        "indexed"
    } else {
        "empty"
    }
}

impl Extraction {
    pub(crate) fn from_pages(pages: Vec<Page>, extractor: &str) -> Result<Self> {
        Self::validate_pages(&pages, "extracted text limit exceeded")?;
        Ok(Self {
            status: status_of(&pages).into(),
            extractor: format!("{extractor};{CHUNKER_TAG}"),
            pages,
        })
    }

    pub(crate) fn validate_pages(pages: &[Page], error: &str) -> Result<()> {
        if pages.len() > MAX_PAGES {
            bail!("{error}");
        }
        let total_bytes: usize = pages.iter().map(|p| p.text.len()).sum();
        if total_bytes > MAX_UTF8_BYTES
            || (total_bytes > MAX_CHARS
                && pages.iter().map(|p| p.text.chars().count()).sum::<usize>() > MAX_CHARS)
        {
            bail!("{error}");
        }
        Ok(())
    }
}

/// Returns trusted venv roots near the configured interpreter or executable.
/// Symlinked roots are excluded before either interpreter or PDFium lookup.
pub(crate) fn trusted_venv_roots(
    footnote_python: Option<&Path>,
    exe_path: Option<&Path>,
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(py) = footnote_python
        && let Some(root) = py.parent().and_then(Path::parent)
        && !root.as_os_str().is_empty()
    {
        roots.push(root.to_path_buf());
    }
    if let Some(exe) = exe_path
        && let Some(bin) = exe.parent().filter(|p| !p.as_os_str().is_empty())
    {
        let mut project_roots = vec![bin.to_path_buf()];
        for ancestor in bin.ancestors() {
            if ancestor.file_name().is_some_and(|name| name == "target")
                && let Some(repo) = ancestor.parent().filter(|p| !p.as_os_str().is_empty())
            {
                project_roots.push(repo.to_path_buf());
                break;
            }
        }
        roots.extend(project_roots.into_iter().map(|root| root.join(".venv")));
    }
    roots.retain(|root| footnote_core::no_links(root).is_ok());
    roots.dedup();
    roots
}

pub(crate) fn python_path_for(exe: &Path) -> Result<PathBuf> {
    let roots = trusted_venv_roots(None, Some(exe));
    let root = roots
        .iter()
        .find(|root| {
            !root
                .ancestors()
                .any(|ancestor| ancestor.file_name() == Some(std::ffi::OsStr::new("target")))
        })
        .or_else(|| roots.first())
        .context("no trusted virtual environment near the Footnote executable")?;
    let (directory, name) = if cfg!(windows) {
        ("Scripts", "python.exe")
    } else {
        ("bin", "python")
    };
    let directory = root.join(directory);
    // Unix venvs commonly link the python executable itself to the system interpreter.
    footnote_core::no_links(&directory)?;
    Ok(directory.join(name))
}

fn python_interpreter() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("FOOTNOTE_PYTHON") {
        return Ok(PathBuf::from(path));
    }
    python_path_for(&std::env::current_exe()?)
}

pub(crate) fn helper_hash() -> &'static str {
    static HASH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    HASH.get_or_init(|| footnote_core::hash(HELPER.as_bytes()))
}

fn finalize_extraction(mut result: Extraction) -> Result<Extraction> {
    Extraction::validate_pages(&result.pages, "extractor response exceeded limits")?;
    result
        .extractor
        .push_str(&format!(";helper-sha256={}", helper_hash()));
    result.extractor.push(';');
    result.extractor.push_str(CHUNKER_TAG);
    Ok(result)
}

fn extract_one_shot(python: &Path, dir: &Path, source: &Path) -> Result<Extraction> {
    let output = dir.join("output.json");
    let mut cmd = Command::new(python);
    cmd.args(["-I", "-c", HELPER])
        .arg(source)
        .stdout(fs::File::create(&output).context(TransientExtraction)?)
        .stderr(Stdio::null())
        .stdin(Stdio::null());
    // Untrusted documents are parsed here: never hand the agent's credentials on.
    footnote_core::helper_env(&mut cmd);
    let mut child = cmd.spawn().context(TransientExtraction)?;
    let Some(status) = child.wait_timeout(EXTRACT_TIMEOUT)? else {
        child.kill()?;
        child.wait()?;
        bail!("extractor timed out");
    };
    if !status.success() || fs::metadata(&output)?.len() > MAX_OUTPUT_BYTES as u64 {
        bail!("extractor failed or exceeded output limit");
    }
    let raw = fs::read(output)?;
    let result: Extraction = serde_json::from_slice(&raw)?;
    reject_missing_import(&String::from_utf8_lossy(&raw))?;
    finalize_extraction(result)
}

/// A helper that failed on a missing Python module judged the environment, not the document.
fn reject_missing_import(raw: &str) -> Result<()> {
    let missing = serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|v| v.get("error")?.as_str().map(str::to_owned))
        .is_some_and(|e| {
            matches!(
                e.as_str(),
                "ImportError" | "ModuleNotFoundError" | "PackageNotFoundError"
            )
        });
    if missing {
        return Err(anyhow::anyhow!("extractor dependency missing").context(TransientExtraction));
    }
    Ok(())
}

fn try_extract_warm(python: &Path, source: &Path, timeout: Duration) -> Option<Result<Extraction>> {
    WARM_WORKER.with(|cell| {
        let mut slot = cell.borrow_mut();
        let worker_opt = slot.as_mut()?;
        if worker_opt.is_none() {
            match WarmWorker::spawn(python) {
                Ok(w) => *worker_opt = Some(w),
                Err(_) => return None, // Try the one-shot helper if the warm worker could not start.
            }
        }
        let worker = worker_opt.as_mut()?;
        let res = worker.extract_path(source, timeout);
        if res.is_err() || worker.docs_processed >= WARM_MAX_DOCS {
            // Drop kills and waits on the child so the next document respawns a clean worker.
            *worker_opt = None;
        }
        match res {
            Err(ref err) if is_transient(err) => None,
            res => Some(res),
        }
    })
}

/// Marks an unavailable extractor or a broken helper connection. Test with [`is_transient`].
#[derive(Debug)]
pub(crate) struct TransientExtraction;

impl std::fmt::Display for TransientExtraction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("extractor unavailable")
    }
}

/// True when `err` came from the extractor environment, so the file's content was not judged.
pub fn is_transient(err: &anyhow::Error) -> bool {
    err.downcast_ref::<TransientExtraction>().is_some()
}

static SELF_PDF_EXTRACTOR: OnceLock<PathBuf> = OnceLock::new();

/// Registers the `footnote` executable that runs `pdf-extract` children. Without it (library unit tests) PDFium is
/// never loaded in this process: PDFs go straight to the Python helper.
pub fn register_self_pdf_extractor(exe: PathBuf) {
    let _ = SELF_PDF_EXTRACTOR.set(exe);
}

/// What `footnote pdf-extract <file>` prints on stdout.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum PdfEnvelope {
    Extracted { extraction: Extraction },
    NeedsOcr,
    Unavailable,
    Error { error: String },
}

/// Body of the `pdf-extract` child: parses one snapshot with PDFium and returns the compact JSON envelope.
#[must_use]
pub fn pdf_child_envelope(path: &Path) -> Vec<u8> {
    let envelope = (|| -> Result<PdfEnvelope> {
        footnote_core::no_links(path)?;
        let bytes = footnote_core::bounded_read(path)?;
        Ok(match crate::pdf::try_extract_pdf(&bytes)? {
            crate::pdf::PdfOutcome::Extracted(extraction) => PdfEnvelope::Extracted { extraction },
            crate::pdf::PdfOutcome::NeedsOcr => PdfEnvelope::NeedsOcr,
            crate::pdf::PdfOutcome::Unavailable => PdfEnvelope::Unavailable,
        })
    })()
    .unwrap_or_else(|e| PdfEnvelope::Error {
        error: format!("{e:#}"),
    });
    serde_json::to_vec(&envelope).unwrap_or_default()
}

/// Runs a prepared child with a deadline and an output cap, then parses its envelope. Timeout, crash, oversized or
/// malformed output are plain (non-transient) errors: the file is judged, the parent keeps running.
fn run_pdf_child(
    mut cmd: Command,
    output: &Path,
    timeout: Duration,
    max_output: u64,
) -> Result<PdfEnvelope> {
    cmd.stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(fs::File::create(output).context(TransientExtraction)?);
    let mut child = cmd
        .spawn()
        .context("spawning PDF extractor")
        .map_err(|e| e.context(TransientExtraction))?;
    let Some(status) = child.wait_timeout(timeout)? else {
        child.kill()?;
        child.wait()?;
        bail!("PDF extractor timed out");
    };
    if !status.success() {
        bail!("PDF extractor crashed or failed ({status})");
    }
    if fs::metadata(output)?.len() > max_output {
        bail!("PDF extractor exceeded output limit");
    }
    serde_json::from_slice(&fs::read(output)?).context("malformed PDF extractor output")
}

fn extract_pdf_isolated_at(
    exe: &Path,
    dir: &Path,
    source: &Path,
) -> Result<crate::pdf::PdfOutcome> {
    let mut cmd = Command::new(exe);
    cmd.arg("pdf-extract").arg(source);
    // Untrusted bytes: no agent credentials, only the variables PDFium discovery reads.
    footnote_core::helper_env(&mut cmd);
    for key in [
        "FOOTNOTE_STATE_DIR",
        "FOOTNOTE_PYTHON",
        "FOOTNOTE_PDFIUM_PATH",
    ] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    #[cfg(debug_assertions)]
    if let Some(value) = std::env::var_os("FOOTNOTE_POLICY_FILE") {
        cmd.env("FOOTNOTE_POLICY_FILE", value);
    }
    let envelope = run_pdf_child(
        cmd,
        &dir.join("output.json"),
        EXTRACT_TIMEOUT,
        MAX_OUTPUT_BYTES as u64,
    )?;
    Ok(match envelope {
        PdfEnvelope::Extracted { extraction } => {
            Extraction::validate_pages(
                &extraction.pages,
                "PDF extractor response exceeded limits",
            )?;
            crate::pdf::PdfOutcome::Extracted(extraction)
        }
        PdfEnvelope::NeedsOcr => crate::pdf::PdfOutcome::NeedsOcr,
        PdfEnvelope::Unavailable => crate::pdf::PdfOutcome::Unavailable,
        PdfEnvelope::Error { error } => bail!("{error}"),
    })
}

fn extract_pdf_with_fallback(
    bytes: &[u8],
    run_pdf: impl FnOnce(&Path, &Path) -> Result<crate::pdf::PdfOutcome>,
    run_helper: impl FnOnce(&Path, &Path) -> Result<Extraction>,
) -> Result<Extraction> {
    let scratch = footnote_core::scratch_dir().context(TransientExtraction)?;
    let dir = tempfile::tempdir_in(scratch).context(TransientExtraction)?;
    let source = dir.path().join("snapshot.pdf");
    fs::write(&source, bytes).context(TransientExtraction)?;
    if let crate::pdf::PdfOutcome::Extracted(extraction) = run_pdf(dir.path(), &source)? {
        return Ok(extraction);
    }
    run_helper(dir.path(), &source)
}

pub fn extract(bytes: &[u8], ext: &str) -> Result<Extraction> {
    match Kind::of(ext) {
        Kind::Text => return Ok(extract_text(bytes, ext)),
        Kind::Office => return crate::office::extract_office(bytes, ext),
        Kind::Pdf => {
            if let Some(exe) = SELF_PDF_EXTRACTOR.get() {
                return extract_pdf_with_fallback(
                    bytes,
                    |dir, source| extract_pdf_isolated_at(exe, dir, source),
                    |dir, source| {
                        let python = python_interpreter().context(TransientExtraction)?;
                        extract_with_python(&python, dir, source, EXTRACT_TIMEOUT)
                    },
                );
            }
        }
        Kind::Helper => {}
    }
    extract_with_helper(bytes, ext)
}

fn extract_with_helper(bytes: &[u8], ext: &str) -> Result<Extraction> {
    let scratch = footnote_core::scratch_dir().context(TransientExtraction)?;
    let dir = tempfile::tempdir_in(scratch).context(TransientExtraction)?;
    let source = dir.path().join(format!("snapshot.{ext}"));
    fs::write(&source, bytes).context(TransientExtraction)?;
    let python = python_interpreter().context(TransientExtraction)?;
    extract_with_python(&python, dir.path(), &source, EXTRACT_TIMEOUT)
}

fn extract_with_python(
    python: &Path,
    dir: &Path,
    source: &Path,
    timeout: Duration,
) -> Result<Extraction> {
    try_extract_warm(python, source, timeout)
        .unwrap_or_else(|| extract_one_shot(python, dir, source))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_python_module_is_transient_but_a_bad_document_is_not() {
        // PackageNotFoundError: importlib.metadata.version() on a dependency that is not installed.
        for error in ["ImportError", "ModuleNotFoundError", "PackageNotFoundError"] {
            let raw =
                format!(r#"{{"status":"failed","error":"{error}","extractor":"x","pages":[]}}"#);
            let err = reject_missing_import(&raw).unwrap_err();
            assert!(is_transient(&err), "{error}");
        }
        let raw = r#"{"status":"failed","error":"ValueError","extractor":"x","pages":[]}"#;
        assert!(reject_missing_import(raw).is_ok());
    }

    #[test]
    fn warm_ocr_scope_toggles_thread_local_and_cleans_up() {
        assert!(WARM_WORKER.with(|c| c.borrow().is_none()));
        {
            let _scope = WarmOcrScope::enter();
            assert!(WARM_WORKER.with(|c| matches!(*c.borrow(), Some(None))));
        }
        assert!(WARM_WORKER.with(|c| c.borrow().is_none()));
    }

    #[test]
    fn warm_worker_processes_local_ocr_fixture() {
        let Ok(python) = python_interpreter() else {
            return;
        };
        if !python.is_file() {
            return;
        }
        let fixture = tempfile::NamedTempFile::new().unwrap();
        let next_fixture = tempfile::NamedTempFile::new().unwrap();
        fs::write(fixture.path(), "first fixture").unwrap();
        fs::write(next_fixture.path(), "second fixture").unwrap();
        let helper = r#"
from pathlib import Path
model = None
loads = 0
def extract(path):
    global model, loads
    if model is None:
        model = object()
        loads += 1
    return {'status': 'indexed', 'extractor': 'fixture-ocr-v1',
            'pages': [{'page': 1, 'text': Path(path).read_text() + ':' + str(loads)}]}
"#;
        let mut worker = WarmWorker::spawn_with_helper(&python, helper).unwrap();
        let extraction = worker
            .extract_path(fixture.path(), EXTRACT_TIMEOUT)
            .unwrap();
        assert_eq!(extraction.pages[0].text, "first fixture:1");
        let next = worker
            .extract_path(next_fixture.path(), EXTRACT_TIMEOUT)
            .unwrap();
        assert_eq!(next.pages[0].text, "second fixture:1");
        assert!(extraction.extractor.contains("fixture-ocr-v1"));
    }

    #[test]
    fn warm_worker_deadline_covers_a_stalled_helper() {
        let Ok(python) = python_interpreter() else {
            return;
        };
        if !python.is_file() {
            return;
        }
        let helper = "import time\ndef extract(path):\n    time.sleep(60)\n";
        let err = run_warm_fixture(&python, helper, Duration::from_millis(100)).unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err:#}");
        assert!(!is_transient(&err));
    }

    fn run_warm_fixture(python: &Path, helper: &str, timeout: Duration) -> Result<Extraction> {
        let dir = tempfile::tempdir().unwrap();
        let _scope = WarmOcrScope::enter();
        let worker = WarmWorker::spawn_with_helper(python, helper).unwrap();
        WARM_WORKER.with(|slot| *slot.borrow_mut() = Some(Some(worker)));
        // A one-shot retry would create output.json before trying to start Python.
        let result = extract_with_python(python, dir.path(), Path::new("fixture.png"), timeout);
        assert!(!dir.path().join("output.json").exists());
        result
    }

    #[test]
    fn warm_helper_clean_failure_is_returned_without_retry() {
        let Ok(python) = python_interpreter() else {
            return;
        };
        if !python.is_file() {
            return;
        }
        let helper = "def extract(path):\n    return {'status': 'failed', 'extractor': 'fixture', 'pages': []}\n";
        let extraction = run_warm_fixture(&python, helper, EXTRACT_TIMEOUT).unwrap();
        assert_eq!(extraction.status, "failed");
    }

    #[test]
    fn warm_helper_cap_rejection_is_terminal() {
        let Ok(python) = python_interpreter() else {
            return;
        };
        if !python.is_file() {
            return;
        }
        let helper = format!(
            "def extract(path):\n    return {{'status': 'empty', 'extractor': 'fixture', 'pages': [{{'page': 1, 'text': ''}}] * {}}}\n",
            MAX_PAGES + 1
        );
        let err = run_warm_fixture(&python, &helper, EXTRACT_TIMEOUT).unwrap_err();
        assert!(
            err.to_string().contains("response exceeded limits"),
            "{err:#}"
        );
        assert!(!is_transient(&err));
    }

    #[test]
    fn one_shot_spawn_failure_is_transient() {
        let dir = tempfile::tempdir().unwrap();
        let err = extract_one_shot(
            &dir.path().join("missing-python"),
            dir.path(),
            Path::new("fixture.png"),
        )
        .unwrap_err();
        assert!(is_transient(&err));
    }

    #[test]
    fn markdown_limit_counts_the_newline_added_by_cleanup() {
        let text = vec![b'x'; MAX_CHARS];
        assert_eq!(extract_text(&text, "md").status, "failed");
        assert_eq!(extract_text(&text, "txt").status, "indexed");
        let md = extract_text(&text[..MAX_CHARS - 1], "md");
        assert_eq!(md.pages[0].text.chars().count(), MAX_CHARS);
        assert!(md.pages[0].text.ends_with('\n'));
    }

    /// Re-invoked as a child by the isolation tests below; inert in a normal run.
    #[test]
    fn pdf_child_fixture() {
        match std::env::var("FOOTNOTE_TEST_PDF_CHILD").as_deref() {
            Ok("stall") => std::thread::sleep(Duration::from_secs(60)),
            Ok("crash") => std::process::exit(3),
            Ok("flood") => std::io::stdout().lock().write_all(&[b' '; 4096]).unwrap(),
            _ => {}
        }
    }

    fn fixture_child(mode: &str) -> Command {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "extract::tests::pdf_child_fixture",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("FOOTNOTE_TEST_PDF_CHILD", mode);
        cmd
    }

    fn run_fixture(mode: &str, timeout: Duration, cap: u64) -> anyhow::Error {
        let dir = tempfile::tempdir().unwrap();
        run_pdf_child(
            fixture_child(mode),
            &dir.path().join("out.json"),
            timeout,
            cap,
        )
        .unwrap_err()
    }

    #[test]
    fn stalled_pdf_child_is_killed_on_timeout_with_a_non_transient_error() {
        let started = std::time::Instant::now();
        let err = run_fixture("stall", Duration::from_millis(500), 1 << 20);
        assert!(started.elapsed() < Duration::from_secs(30));
        assert!(err.to_string().contains("timed out"), "{err:#}");
        assert!(!is_transient(&err));
    }

    #[test]
    fn crashing_pdf_child_leaves_the_parent_alive_with_a_non_transient_error() {
        let err = run_fixture("crash", Duration::from_secs(60), 1 << 20);
        assert!(err.to_string().contains("crashed"), "{err:#}");
        assert!(!is_transient(&err));
    }

    #[test]
    fn pdf_child_output_over_the_cap_is_rejected() {
        let err = run_fixture("flood", Duration::from_secs(60), 1024);
        assert!(err.to_string().contains("output limit"), "{err:#}");
        assert!(!is_transient(&err));
    }

    #[test]
    fn pdf_envelope_round_trips_through_json() {
        let ex = Extraction::from_pages(
            vec![Page {
                page: 1,
                text: "hello".into(),
            }],
            "t",
        )
        .unwrap();
        let json = serde_json::to_vec(&PdfEnvelope::Extracted { extraction: ex }).unwrap();
        let PdfEnvelope::Extracted { extraction } = serde_json::from_slice(&json).unwrap() else {
            panic!("wrong variant");
        };
        assert_eq!(extraction.pages[0].text, "hello");
        assert!(serde_json::from_slice::<PdfEnvelope>(br#"{"outcome":"needs_ocr"}"#).is_ok());
    }

    #[test]
    fn supported_extensions_cover_current_library_formats_case_insensitively() {
        for ext in [
            "md", "txt", "pdf", "docx", "pptx", "xlsx", "xls", "ods", "png", "jpg", "jpeg", "webp",
            "tiff", "bmp",
        ] {
            assert!(is_supported_ext(ext));
            assert!(is_supported_ext(&ext.to_ascii_uppercase()));
        }
        assert!(!is_supported_ext("csv"));
    }

    #[test]
    fn kind_classifies_every_supported_extension_case_insensitively() {
        for (ext, kind) in [
            ("md", Kind::Text),
            ("TXT", Kind::Text),
            ("docx", Kind::Office),
            ("Xlsx", Kind::Office),
            ("ods", Kind::Office),
            ("PDF", Kind::Pdf),
            ("png", Kind::Helper),
            ("exe", Kind::Helper),
        ] {
            assert_eq!(Kind::of(ext), kind, "{ext}");
        }
        assert!(is_utf8_text_ext("MD") && !is_utf8_text_ext("pdf"));
    }

    #[test]
    fn shared_extraction_limits_distinguish_characters_and_utf8_bytes() {
        let accepted = Extraction::from_pages(
            vec![Page {
                page: 1,
                text: "é".repeat(MAX_CHARS),
            }],
            "test",
        )
        .unwrap();
        assert_eq!(accepted.status, "indexed");
        assert!(accepted.pages[0].text.len() <= MAX_UTF8_BYTES);

        let rejected = vec![Page {
            page: 1,
            text: "é".repeat(MAX_CHARS + 1),
        }];
        assert!(Extraction::validate_pages(&rejected, "test limit exceeded").is_err());
    }

    #[test]
    fn interpreter_discovery_finds_checkout_venv_from_cargo_test_binary() {
        let dir = tempfile::tempdir().unwrap();
        let root = if cfg!(target_os = "macos") {
            fs::canonicalize(dir.path()).unwrap()
        } else {
            dir.path().to_path_buf()
        };
        let exe = root
            .join("target")
            .join("debug")
            .join("deps")
            .join("footnote_test");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::create_dir_all(root.join(".venv")).unwrap();
        let interpreter = if cfg!(windows) {
            "Scripts/python.exe"
        } else {
            "bin/python"
        };
        assert_eq!(
            python_path_for(&exe).unwrap(),
            root.join(".venv").join(interpreter)
        );
    }

    #[test]
    fn pdf_fallback_reuses_single_snapshot_path() {
        let calls = std::cell::Cell::new(0usize);
        let pdf_path = std::cell::RefCell::new(Option::<PathBuf>::None);
        let helper_path = std::cell::RefCell::new(Option::<PathBuf>::None);
        let expected = Extraction::from_pages(
            vec![Page {
                page: 1,
                text: "ocr text".into(),
            }],
            "helper",
        )
        .unwrap();
        let result = extract_pdf_with_fallback(
            b"%PDF-1.4\n",
            |_dir, source| {
                calls.set(calls.get() + 1);
                *pdf_path.borrow_mut() = Some(source.to_path_buf());
                Ok(crate::pdf::PdfOutcome::NeedsOcr)
            },
            |_dir, source| {
                calls.set(calls.get() + 1);
                *helper_path.borrow_mut() = Some(source.to_path_buf());
                Ok(Extraction::from_pages(
                    vec![Page {
                        page: 1,
                        text: "ocr text".into(),
                    }],
                    "helper",
                )
                .unwrap())
            },
        )
        .unwrap();
        assert_eq!(calls.get(), 2);
        assert_eq!(pdf_path.borrow().as_ref(), helper_path.borrow().as_ref());
        assert_eq!(result.pages[0].text, expected.pages[0].text);
    }
}
