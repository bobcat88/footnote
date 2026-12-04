//! Text extraction for Library: Office formats (`.docx`, `.pptx`, `.xlsx`, `.xls`, `.ods`) are extracted natively in
//! pure Rust; digital `.pdf` files extract in-process via dynamically loaded PDFium when available and no page needs
//! OCR (ADR 0004, #109); scanned/image-heavy `.pdf` files, `.pdf` when PDFium is absent, and raster images delegate
//! to the bundled Python helper (`tools/extract.py`) on one document snapshot and read its pages back as JSON.
//! The interpreter is `FOOTNOTE_PYTHON` or the `.venv` beside the binary or checkout.
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use wait_timeout::ChildExt;

#[derive(Debug, Deserialize)]
pub struct Page {
    pub page: i64,
    pub text: String,
}
#[derive(Debug, Deserialize)]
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

const HELPER: &str = include_str!("../../../tools/extract.py");

impl Extraction {
    pub(crate) fn from_pages(pages: Vec<Page>, extractor: &str) -> Result<Self> {
        Self::validate_pages(&pages, "extracted text limit exceeded")?;
        let status = if pages.iter().any(|page| !page.text.trim().is_empty()) {
            "indexed"
        } else {
            "empty"
        };
        Ok(Self {
            status: status.into(),
            extractor: format!("{extractor};{CHUNKER_TAG}"),
            pages,
        })
    }

    pub(crate) fn validate_pages(pages: &[Page], error: &str) -> Result<()> {
        if pages.len() > MAX_PAGES
            || pages.iter().map(|p| p.text.chars().count()).sum::<usize>() > MAX_CHARS
            || pages.iter().map(|p| p.text.len()).sum::<usize>() > MAX_UTF8_BYTES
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

pub fn extract(bytes: &[u8], ext: &str) -> Result<Extraction> {
    if crate::office::is_office_ext(ext) {
        return crate::office::extract_office(bytes, ext);
    }
    if crate::pdf::is_pdf_ext(ext) {
        match crate::pdf::try_extract_pdf(bytes)? {
            crate::pdf::PdfOutcome::Extracted(extraction) => return Ok(extraction),
            crate::pdf::PdfOutcome::Unavailable | crate::pdf::PdfOutcome::NeedsOcr => {}
        }
    }
    let scratch = footnote_core::scratch_dir()?;
    let dir = tempfile::tempdir_in(scratch)?;
    let source = dir.path().join(format!("snapshot.{ext}"));
    fs::write(&source, bytes)?;
    let output = dir.path().join("output.json");
    let python = python_interpreter()?;
    let mut cmd = Command::new(python);
    cmd.args(["-I", "-c", HELPER])
        .arg(source)
        .stdout(fs::File::create(&output)?)
        .stderr(Stdio::null())
        .stdin(Stdio::null());
    // Untrusted documents are parsed here: never hand the agent's credentials on.
    footnote_core::helper_env(&mut cmd);
    let mut child = cmd.spawn()?;
    let Some(status) = child.wait_timeout(Duration::from_secs(120))? else {
        child.kill()?;
        child.wait()?;
        bail!("extractor timed out");
    };
    if !status.success() || fs::metadata(&output)?.len() > 8_000_000 {
        bail!("extractor failed or exceeded output limit");
    }
    let mut result: Extraction = serde_json::from_slice(&fs::read(output)?)?;
    Extraction::validate_pages(&result.pages, "extractor response exceeded limits")?;
    result
        .extractor
        .push_str(&format!(";helper-sha256={}", helper_hash()));
    result.extractor.push(';');
    result.extractor.push_str(CHUNKER_TAG);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
