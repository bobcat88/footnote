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
pub const CHUNKER_TAG: &str = "chunker-v3";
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
// Windows limits committed bytes (Job Object); Unix limits virtual address space (RLIMIT_AS).
#[cfg(windows)]
const PDF_MEMORY_LIMIT_BYTES: u64 = 1024 * 1024 * 1024;
#[cfg(not(windows))]
const PDF_MEMORY_LIMIT_BYTES: u64 = 2 * 1024 * 1024 * 1024;
#[cfg(windows)]
const HELPER_MEMORY_LIMIT_BYTES: u64 = 3 * 1024 * 1024 * 1024;
#[cfg(not(windows))]
const HELPER_MEMORY_LIMIT_BYTES: u64 = 6 * 1024 * 1024 * 1024;
// UTF-8 JSON for MAX_CHARS (1M) is at most 4 MB for astral Unicode or 6 MB for control escapes,
// plus small JSON envelope overhead; 8 MB bounds replies without rejecting valid Unicode docs.
const MAX_OUTPUT_BYTES: usize = 8_000_000;
const WARM_MAX_DOCS: usize = 32;

#[cfg(windows)]
struct ChildMemoryLimit(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for ChildMemoryLimit {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an owned job object handle returned by `CreateJobObjectW`.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(not(windows))]
type ChildMemoryLimit = ();

#[cfg(windows)]
fn assign_child_memory_limit(child: &Child, limit_bytes: u64) -> Option<ChildMemoryLimit> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_JOB_MEMORY,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };

    let limit = usize::try_from(limit_bytes).ok()?;
    // SAFETY: null security attributes and null name create a private anonymous job object.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return None;
    }
    // SAFETY: zeroed POD struct; only valid limit fields are written below.
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_JOB_MEMORY | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    info.JobMemoryLimit = limit;

    let size = u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()).ok();
    let ok_info = size.is_some_and(|len| {
        // SAFETY: `info` stays alive and properly aligned for the duration of this call.
        unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                len,
            ) != 0
        }
    });
    if !ok_info {
        // SAFETY: `job` is a valid owned handle and is not used after close.
        unsafe { CloseHandle(job) };
        return None;
    }

    // SAFETY: `job` is valid and `child.as_raw_handle()` is owned by `child` for this call.
    let ok_assign = unsafe { AssignProcessToJobObject(job, child.as_raw_handle()) != 0 };
    if !ok_assign {
        // SAFETY: `job` is a valid owned handle and is not used after close.
        unsafe { CloseHandle(job) };
        return None;
    }
    Some(ChildMemoryLimit(job))
}

#[cfg(not(windows))]
fn assign_child_memory_limit(_child: &Child, _limit_bytes: u64) -> Option<ChildMemoryLimit> {
    None
}

#[cfg(target_os = "linux")]
fn apply_child_memory_limit(cmd: &mut Command, limit_bytes: u64) {
    use std::os::unix::process::CommandExt;

    // SAFETY: `getrlimit` and `setrlimit` are async-signal-safe and operate on
    // stack values only; all captured values are `Copy`.
    unsafe {
        cmd.pre_exec(move || {
            let mut current = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit(libc::RLIMIT_AS, &mut current) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let max_limit = current.rlim_max;
            #[allow(clippy::unnecessary_cast)]
            let requested = if limit_bytes > max_limit as u64 {
                max_limit
            } else {
                limit_bytes as libc::rlim_t
            };
            if current.rlim_cur <= requested {
                return Ok(());
            }
            let rlim = libc::rlimit {
                rlim_cur: requested,
                rlim_max: requested,
            };
            if libc::setrlimit(libc::RLIMIT_AS, &rlim) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn apply_child_memory_limit(_cmd: &mut Command, _limit_bytes: u64) {}

const WARM_DRIVER: &str = r#"
import json, sys
from pathlib import Path

ns = {'__name__': 'footnote_extract'}
exec(sys.argv[1], ns)
extract_fn = ns['extract']
encode_json = ns.get('_encode_json') or (
    lambda value: (json.dumps(value, ensure_ascii=False) + '\n').encode('utf-8')
)

for raw_line in sys.stdin.buffer:
    raw_line = raw_line.decode('utf-8').strip()
    if not raw_line:
        continue
    path = json.loads(raw_line)
    try:
        payload = encode_json(extract_fn(Path(path)))
    except Exception as exc:
        payload = (
            json.dumps(
                {'status': 'failed', 'error': type(exc).__name__, 'extractor': 'local-extractor-v1', 'pages': []},
                ensure_ascii=False,
            )
            + '\n'
        ).encode('utf-8')
    sys.stdout.buffer.write(payload)
    sys.stdout.buffer.flush()
"#;

type WarmSlot<W> = RefCell<Option<Option<W>>>;

thread_local! {
    static WARM_WORKER: WarmSlot<WarmWorker> = const { RefCell::new(None) };
    static WARM_PDF: WarmSlot<WarmPdfWorker> = const { RefCell::new(None) };
}

/// While alive, this thread reuses one Python OCR child and one `pdf-extract` child across documents.
pub(crate) struct WarmScope;

impl WarmScope {
    pub(crate) fn enter() -> Self {
        WARM_WORKER.with(|cell| {
            *cell.borrow_mut() = Some(None);
        });
        WARM_PDF.with(|cell| {
            *cell.borrow_mut() = Some(None);
        });
        Self
    }
}

impl Drop for WarmScope {
    fn drop(&mut self) {
        WARM_WORKER.with(|cell| drop(cell.borrow_mut().take()));
        WARM_PDF.with(|cell| drop(cell.borrow_mut().take()));
    }
}

/// A child that answers each request line with one reply line, under a deadline per request.
struct LineWorker {
    child: Child,
    _memory_limit: Option<ChildMemoryLimit>,
    request_tx: mpsc::Sender<String>,
    stdout_rx: mpsc::Receiver<std::io::Result<String>>,
    docs_processed: usize,
}

impl LineWorker {
    fn spawn(mut cmd: Command, memory_limit_bytes: u64) -> Result<Self> {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        apply_child_memory_limit(&mut cmd, memory_limit_bytes);
        let mut child = cmd.spawn().context("spawning warm extractor worker")?;
        let memory_limit = assign_child_memory_limit(&child, memory_limit_bytes);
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
            while let Ok(request) = request_rx.recv() {
                let result = (|| {
                    writeln!(stdin, "{request}")?;
                    stdin.flush()?;
                    let mut line = String::new();
                    let read = (&mut reader)
                        .take((MAX_OUTPUT_BYTES + 1) as u64)
                        .read_line(&mut line)?;
                    if read == 0 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "warm extractor worker exited",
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
            _memory_limit: memory_limit,
            request_tx,
            stdout_rx,
            docs_processed: 0,
        })
    }

    /// Sends `source` and waits for the reply line. A broken pipe is transient; a timeout or an oversized reply is not.
    fn request(&mut self, source: &Path, timeout: Duration) -> Result<String> {
        let path_str = source.to_str().context("non-UTF-8 snapshot path")?;
        self.request_tx
            .send(serde_json::to_string(path_str)?)
            .context("sending path to warm extractor worker")
            .context(TransientExtraction)?;
        let line = match self.stdout_rx.recv_timeout(timeout) {
            Ok(Ok(line)) => line,
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::InvalidData => {
                return Err(e).context("invalid warm extractor worker output");
            }
            Ok(Err(e)) => return Err(e).context(TransientExtraction),
            Err(mpsc::RecvTimeoutError::Timeout) => bail!("extractor timed out"),
            Err(e @ mpsc::RecvTimeoutError::Disconnected) => {
                return Err(e).context(TransientExtraction);
            }
        };
        self.docs_processed += 1;
        Ok(line)
    }
}

impl Drop for LineWorker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct WarmWorker(LineWorker);

impl WarmWorker {
    fn spawn(python: &Path) -> Result<Self> {
        Self::spawn_with_helper(python, HELPER)
    }

    fn spawn_with_helper(python: &Path, helper: &str) -> Result<Self> {
        let mut cmd = Command::new(python);
        cmd.args(["-I", "-c", WARM_DRIVER, helper]);
        footnote_core::helper_env(&mut cmd);
        LineWorker::spawn(cmd, HELPER_MEMORY_LIMIT_BYTES).map(Self)
    }

    fn extract_path(&mut self, source: &Path, timeout: Duration) -> Result<Extraction> {
        let line = self.0.request(source, timeout)?;
        let result: Extraction = serde_json::from_str(&line).context(TransientExtraction)?;
        reject_missing_import(&line)?;
        finalize_extraction(result)
    }
}

/// One persistent `pdf-extract --serve` child: PDFium is loaded and its plugin verified once per child, not per file.
struct WarmPdfWorker(LineWorker);

impl WarmPdfWorker {
    fn request(&mut self, source: &Path, timeout: Duration) -> Result<PdfEnvelope> {
        let line = self.0.request(source, timeout)?;
        let reply: PdfReply = serde_json::from_str(&line).context(TransientExtraction)?;
        // A reply for any other snapshot means the stream is out of step: never attribute it to this file.
        if source.to_str() != Some(reply.id.as_str()) {
            return Err(anyhow::anyhow!("stale PDF extractor reply").context(TransientExtraction));
        }
        Ok(reply.envelope)
    }
}

/// Runs one document on this thread's warm worker. `None` means there is no usable worker: take the one-shot path.
/// The worker is dropped after an error or [`WARM_MAX_DOCS`] documents, so the next document gets a fresh one.
fn try_warm<W, T>(
    slot: &'static std::thread::LocalKey<WarmSlot<W>>,
    spawn: impl FnOnce() -> Result<W>,
    lines: impl Fn(&W) -> &LineWorker,
    run: impl FnOnce(&mut W) -> Result<T>,
) -> Option<Result<T>> {
    slot.with(|cell| {
        let mut slot = cell.borrow_mut();
        let worker_opt = slot.as_mut()?;
        if worker_opt.is_none() {
            // Try the one-shot path if the warm worker could not start.
            *worker_opt = Some(spawn().ok()?);
        }
        let worker = worker_opt.as_mut()?;
        let res = run(worker);
        if res.is_err() || lines(worker).docs_processed >= WARM_MAX_DOCS {
            // Drop kills and waits on the child.
            *worker_opt = None;
        }
        match res {
            Err(ref err) if is_transient(err) => None,
            res => Some(res),
        }
    })
}

/// The PDF twin of [`try_extract_warm`]. A crash or a garbled reply falls back to a fresh one-shot child, and so does
/// an error from a child that already served other files, so no verdict depends on what came before. A timeout is final.
fn try_extract_pdf_warm(
    command: impl FnOnce() -> Command,
    source: &Path,
    timeout: Duration,
) -> Option<Result<crate::pdf::PdfOutcome>> {
    try_warm(
        &WARM_PDF,
        || LineWorker::spawn(command(), PDF_MEMORY_LIMIT_BYTES).map(WarmPdfWorker),
        |w| &w.0,
        |w| match w.request(source, timeout)? {
            PdfEnvelope::Error { error } if w.0.docs_processed > 1 => {
                Err(anyhow::anyhow!(error).context(TransientExtraction))
            }
            envelope => pdf_outcome(envelope),
        },
    )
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

/// Runs a prepared child with a deadline and an output cap, and returns its stdout. Not starting is transient; timeout,
/// crash and oversized output are plain (non-transient) errors: the file is judged, the parent keeps running.
fn run_bounded_child(
    mut cmd: Command,
    output: &Path,
    timeout: Duration,
    max_output: u64,
    memory_limit_bytes: u64,
    label: &str,
) -> Result<Vec<u8>> {
    cmd.stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(fs::File::create(output).context(TransientExtraction)?);
    apply_child_memory_limit(&mut cmd, memory_limit_bytes);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning {label}"))
        .context(TransientExtraction)?;
    let _memory_limit = assign_child_memory_limit(&child, memory_limit_bytes);
    let Some(status) = child.wait_timeout(timeout)? else {
        child.kill()?;
        child.wait()?;
        bail!("{label} timed out");
    };
    if !status.success() {
        bail!("{label} crashed or failed ({status})");
    }
    if fs::metadata(output)?.len() > max_output {
        bail!("{label} exceeded output limit");
    }
    Ok(fs::read(output)?)
}

/// Writes `bytes` to `snapshot.<ext>` in a fresh scratch folder, which lives as long as the returned guard.
fn write_snapshot(bytes: &[u8], ext: &str) -> Result<(tempfile::TempDir, PathBuf)> {
    let scratch = footnote_core::scratch_dir().context(TransientExtraction)?;
    let dir = tempfile::tempdir_in(scratch).context(TransientExtraction)?;
    let source = dir.path().join(format!("snapshot.{ext}"));
    fs::write(&source, bytes).context(TransientExtraction)?;
    Ok((dir, source))
}

fn extract_one_shot(python: &Path, dir: &Path, source: &Path) -> Result<Extraction> {
    let mut cmd = Command::new(python);
    cmd.args(["-I", "-c", HELPER]).arg(source);
    // Untrusted documents are parsed here: never hand the agent's credentials on.
    footnote_core::helper_env(&mut cmd);
    let raw = run_bounded_child(
        cmd,
        &dir.join("output.json"),
        EXTRACT_TIMEOUT,
        MAX_OUTPUT_BYTES as u64,
        HELPER_MEMORY_LIMIT_BYTES,
        "extractor",
    )?;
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
    try_warm(
        &WARM_WORKER,
        || WarmWorker::spawn(python),
        |w| &w.0,
        |w| w.extract_path(source, timeout),
    )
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
    Undecided,
    Error { error: String },
}

/// One reply line of `pdf-extract --serve`: the envelope, tagged with the request it answers.
#[derive(Debug, Serialize, Deserialize)]
struct PdfReply {
    id: String,
    #[serde(flatten)]
    envelope: PdfEnvelope,
}

fn pdf_envelope(path: &Path) -> PdfEnvelope {
    (|| -> Result<PdfEnvelope> {
        footnote_core::no_links(path)?;
        let bytes = footnote_core::bounded_read(path)?;
        Ok(match crate::pdf::try_extract_pdf(&bytes)? {
            crate::pdf::PdfOutcome::Extracted(extraction) => PdfEnvelope::Extracted { extraction },
            crate::pdf::PdfOutcome::NeedsOcr => PdfEnvelope::NeedsOcr,
            crate::pdf::PdfOutcome::Unavailable => PdfEnvelope::Unavailable,
            crate::pdf::PdfOutcome::Undecided => PdfEnvelope::Undecided,
        })
    })()
    .unwrap_or_else(|e| PdfEnvelope::Error {
        error: format!("{e:#}"),
    })
}

/// Body of the `pdf-extract` child: parses one snapshot with PDFium and returns the compact JSON envelope.
#[must_use]
pub fn pdf_child_envelope(path: &Path) -> Vec<u8> {
    serde_json::to_vec(&pdf_envelope(path)).unwrap_or_default()
}

/// Body of the `pdf-extract --serve` child: one JSON-encoded snapshot path per input line, one reply line each, until
/// the input closes.
pub fn serve_pdf_extractor(input: impl BufRead, mut output: impl Write) -> std::io::Result<()> {
    for line in input.lines() {
        let id: String = serde_json::from_str(&line?)?;
        let envelope = pdf_envelope(Path::new(&id));
        let mut reply = serde_json::to_vec(&PdfReply { id, envelope })?;
        reply.push(b'\n');
        output.write_all(&reply)?;
        output.flush()?;
    }
    Ok(())
}

/// [`run_bounded_child`] for `pdf-extract`, whose stdout is one envelope; malformed output is non-transient too.
fn run_pdf_child(
    cmd: Command,
    output: &Path,
    timeout: Duration,
    max_output: u64,
) -> Result<PdfEnvelope> {
    let raw = run_bounded_child(
        cmd,
        output,
        timeout,
        max_output,
        PDF_MEMORY_LIMIT_BYTES,
        "PDF extractor",
    )?;
    serde_json::from_slice(&raw).context("malformed PDF extractor output")
}

fn pdf_child_command(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.arg("pdf-extract");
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
    cmd
}

fn pdf_outcome(envelope: PdfEnvelope) -> Result<crate::pdf::PdfOutcome> {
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
        PdfEnvelope::Undecided => crate::pdf::PdfOutcome::Undecided,
        PdfEnvelope::Error { error } => bail!("{error}"),
    })
}

fn extract_pdf_isolated_at(
    exe: &Path,
    dir: &Path,
    source: &Path,
) -> Result<crate::pdf::PdfOutcome> {
    let mut cmd = pdf_child_command(exe);
    cmd.arg(source);
    pdf_outcome(run_pdf_child(
        cmd,
        &dir.join("output.json"),
        EXTRACT_TIMEOUT,
        MAX_OUTPUT_BYTES as u64,
    )?)
}

fn extract_pdf_with_fallback(
    bytes: &[u8],
    run_pdf: impl FnOnce(&Path, &Path) -> Result<crate::pdf::PdfOutcome>,
    run_helper: impl FnOnce(&Path, &Path) -> Result<Extraction>,
) -> Result<Extraction> {
    let (dir, source) = write_snapshot(bytes, "pdf")?;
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
                    |dir, source| {
                        let serve = || {
                            let mut cmd = pdf_child_command(exe);
                            cmd.arg("--serve");
                            cmd
                        };
                        try_extract_pdf_warm(serve, source, EXTRACT_TIMEOUT)
                            .unwrap_or_else(|| extract_pdf_isolated_at(exe, dir, source))
                    },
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
    let (dir, source) = write_snapshot(bytes, ext)?;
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
        assert!(WARM_PDF.with(|c| c.borrow().is_none()));
        {
            let _scope = WarmScope::enter();
            assert!(WARM_WORKER.with(|c| matches!(*c.borrow(), Some(None))));
            assert!(WARM_PDF.with(|c| matches!(*c.borrow(), Some(None))));
        }
        assert!(WARM_WORKER.with(|c| c.borrow().is_none()));
        assert!(WARM_PDF.with(|c| c.borrow().is_none()));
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
        let _scope = WarmScope::enter();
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

    /// Stands in for `pdf-extract --serve`: the page text is the child's pid, and the path picks a fault.
    const PDF_SERVER: &str = r#"
import json, os, sys, time
for line in sys.stdin:
    path = json.loads(line)
    reply = {'id': path, 'outcome': 'extracted', 'extraction':
             {'status': 'indexed', 'extractor': 'f', 'pages': [{'page': 1, 'text': str(os.getpid())}]}}
    if path == 'crash':
        sys.exit(3)
    if path == 'stall':
        time.sleep(60)
    if path == 'stale':
        reply['id'] = 'another file'
    if path == 'error':
        reply = {'id': path, 'outcome': 'error', 'error': 'bad xref'}
    print(json.dumps(reply), flush=True)
"#;

    fn warm_pdf(python: &Path, name: &str) -> Option<Result<String>> {
        let serve = || {
            let mut cmd = Command::new(python);
            cmd.args(["-I", "-c", PDF_SERVER]);
            cmd
        };
        let timeout = if name == "stall" {
            Duration::from_millis(500)
        } else {
            EXTRACT_TIMEOUT
        };
        try_extract_pdf_warm(serve, Path::new(name), timeout).map(|outcome| {
            outcome.map(|o| match o {
                crate::pdf::PdfOutcome::Extracted(mut e) => e.pages.remove(0).text,
                other => panic!("unexpected outcome {other:?}"),
            })
        })
    }

    #[test]
    fn warm_pdf_worker_is_reused_then_replaced_after_faults_and_the_doc_limit() {
        let Ok(python) = python_interpreter() else {
            return;
        };
        if !python.is_file() {
            return;
        }
        let pid = |name: &str| warm_pdf(&python, name).unwrap().unwrap();
        assert!(warm_pdf(&python, "outside-scope").is_none());
        let _scope = WarmScope::enter();

        let first = pid("a");
        assert_eq!(pid("b"), first, "one child serves the batch");

        // A crash and a reply for another file hand the document to the one-shot path, then respawn.
        for fault in ["crash", "stale"] {
            let before = pid("ok");
            assert!(warm_pdf(&python, fault).is_none(), "{fault}");
            assert_ne!(pid("ok"), before, "{fault}");
        }

        let before = pid("ok");
        let err = warm_pdf(&python, "stall").unwrap().unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err:#}");
        assert!(!is_transient(&err));
        assert_ne!(pid("ok"), before);

        // An error after earlier files is retried one-shot; on a fresh child it is the file's verdict.
        assert!(warm_pdf(&python, "error").is_none());
        let err = warm_pdf(&python, "error").unwrap().unwrap_err();
        assert!(err.to_string().contains("bad xref"), "{err:#}");

        let first = pid("0");
        for i in 1..WARM_MAX_DOCS {
            assert_eq!(pid(&i.to_string()), first);
        }
        assert_ne!(pid("next"), first, "doc limit recycles the child");
    }

    #[test]
    fn pdf_server_answers_each_request_with_its_id() {
        let dir = tempfile::tempdir().unwrap();
        let missing = [dir.path().join("a.pdf"), dir.path().join("b.pdf")];
        let input: String = missing
            .iter()
            .map(|p| serde_json::to_string(p).unwrap() + "\n")
            .collect();
        let mut output = Vec::new();
        serve_pdf_extractor(input.as_bytes(), &mut output).unwrap();
        let replies: Vec<PdfReply> = output
            .split(|b| *b == b'\n')
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_slice(l).unwrap())
            .collect();
        assert_eq!(replies.len(), 2);
        for (reply, path) in replies.iter().zip(&missing) {
            assert_eq!(Path::new(&reply.id), path);
            assert!(matches!(reply.envelope, PdfEnvelope::Error { .. }));
        }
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

    #[test]
    fn pdf_undecided_roundtrips_and_falls_back() {
        assert!(serde_json::from_slice::<PdfEnvelope>(br#"{"outcome":"undecided"}"#).is_ok());
        assert!(matches!(
            pdf_outcome(PdfEnvelope::Undecided).unwrap(),
            crate::pdf::PdfOutcome::Undecided
        ));
        let helper_called = std::cell::Cell::new(false);
        let result = extract_pdf_with_fallback(
            b"%PDF-1.4\n",
            |_dir, _source| Ok(crate::pdf::PdfOutcome::Undecided),
            |_dir, _source| {
                helper_called.set(true);
                Extraction::from_pages(
                    vec![Page {
                        page: 1,
                        text: "fallback text".into(),
                    }],
                    "helper",
                )
            },
        )
        .unwrap();
        assert!(helper_called.get());
        assert_eq!(result.pages[0].text, "fallback text");
    }

    fn test_python_bin() -> Option<PathBuf> {
        if let Ok(py) = python_interpreter()
            && py.is_file()
        {
            return Some(py);
        }
        for name in ["python", "python3"] {
            if Command::new(name)
                .arg("--version")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
            {
                return Some(PathBuf::from(name));
            }
        }
        None
    }

    #[test]
    fn extract_helper_rejects_non_finite_and_non_positive_pdf_page_area() {
        let Some(python) = test_python_bin() else {
            return;
        };
        let script = r#"
import sys
from pathlib import Path
from unittest import mock

ns = {'__name__': 'footnote_extract'}
exec(sys.argv[1], ns)

class FakePage:
    def __init__(self, size):
        self._size = size
    def get_textpage(self):
        return mock.Mock(count_chars=lambda: 0, get_text_range=lambda *a: '')
    def get_size(self):
        return self._size
    def close(self):
        pass

class FakeDoc:
    def __init__(self, size):
        self._pages = [FakePage(size)]
    def __len__(self):
        return 1
    def __getitem__(self, n):
        return self._pages[n]
    def close(self):
        pass

for bad in [(float('nan'), 10.0), (10.0, float('nan')), (float('inf'), 10.0), (float('-inf'), 10.0), (0.0, 10.0), (10.0, 0.0)]:
    pdfium = mock.MagicMock()
    pdfium.PdfDocument.return_value = FakeDoc(bad)
    stubs = {m: mock.MagicMock() for m in ('pypdfium2', 'pypdfium2.raw', 'PIL', 'numpy', 'onnxruntime')}
    stubs['pypdfium2'] = pdfium
    with mock.patch.dict(sys.modules, stubs), mock.patch.object(ns['importlib'].metadata, 'version', return_value='0'):
        try:
            ns['extract'](Path('bad.pdf'))
        except ValueError as exc:
            assert 'page area' in str(exc), (bad, exc)
        else:
            raise AssertionError(f'expected ValueError for {bad}')
"#;
        let out = Command::new(&python)
            .args(["-I", "-c", script, HELPER])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn max_chars_astral_unicode_fits_within_max_output_bytes_in_helper_and_warm_worker() {
        let Some(python) = test_python_bin() else {
            return;
        };
        let astral = "😀".repeat(MAX_CHARS);
        let extraction = Extraction::from_pages(
            vec![Page {
                page: 1,
                text: astral,
            }],
            "test",
        )
        .unwrap();
        let rust_json = serde_json::to_vec(&extraction).unwrap();
        assert!(
            rust_json.len() <= MAX_OUTPUT_BYTES,
            "rust JSON {} > MAX_OUTPUT_BYTES {}",
            rust_json.len(),
            MAX_OUTPUT_BYTES
        );

        let helper = format!(
            "def extract(path):\n    return {{'status': 'indexed', 'extractor': 'fixture-astral', 'pages': [{{'page': 1, 'text': '\\U0001f600' * {MAX_CHARS}}}]}}\n"
        );
        let mut worker = WarmWorker::spawn_with_helper(&python, &helper).unwrap();
        let warm = worker
            .extract_path(Path::new("astral.pdf"), EXTRACT_TIMEOUT)
            .unwrap();
        assert_eq!(warm.pages[0].text.chars().count(), MAX_CHARS);
        assert_eq!(warm.pages[0].text.len(), MAX_UTF8_BYTES);

        // Also verify HELPER's own _encode_json stays within MAX_OUTPUT_BYTES for MAX_CHARS astral chars.
        let check_helper = format!(
            r#"
import sys
ns = {{'__name__': 'footnote_extract'}}
exec(sys.argv[1], ns)
payload = ns['_encode_json']({{'status': 'indexed', 'extractor': 'test', 'pages': [{{'page': 1, 'text': '\U0001f600' * {MAX_CHARS}}}]}})
assert len(payload) <= {MAX_OUTPUT_BYTES}, len(payload)
assert ns['MAX_OUTPUT_BYTES'] == {MAX_OUTPUT_BYTES}
"#
        );
        let out = Command::new(&python)
            .args(["-I", "-c", &check_helper, HELPER])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn helper_memory_limits_exceed_pdf_limits() {
        const {
            assert!(PDF_MEMORY_LIMIT_BYTES > 0);
            assert!(HELPER_MEMORY_LIMIT_BYTES > PDF_MEMORY_LIMIT_BYTES);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_child_memory_limit_attaches_to_spawned_process() {
        let Ok(cmd_exe) = footnote_core::windows_system_executable("cmd.exe") else {
            return;
        };
        let mut child = Command::new(cmd_exe)
            .args(["/c", "echo", "ok"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let limit = assign_child_memory_limit(&child, PDF_MEMORY_LIMIT_BYTES);
        let status = child.wait().unwrap();
        assert!(status.success());
        assert!(limit.is_some());
    }
}
