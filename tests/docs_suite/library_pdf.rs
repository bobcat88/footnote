use crate::support;
use serde_json::Value;
use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

fn platform_pdfium_name() -> &'static str {
    if cfg!(windows) {
        "pdfium.dll"
    } else if cfg!(target_os = "macos") {
        "libpdfium.dylib"
    } else {
        "libpdfium.so"
    }
}

fn find_pdfium_in_venv(venv: &Path) -> Option<PathBuf> {
    let lib = platform_pdfium_name();
    let win = venv
        .join("Lib")
        .join("site-packages")
        .join("pypdfium2_raw")
        .join(lib);
    if win.is_file() {
        return Some(win);
    }
    if let Ok(entries) = fs::read_dir(venv.join("lib")) {
        for entry in entries.flatten() {
            let p = entry
                .path()
                .join("site-packages")
                .join("pypdfium2_raw")
                .join(lib);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn discover_test_pdfium() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os("FOOTNOTE_PDFIUM_PATH")
        && !raw.is_empty()
    {
        let p = PathBuf::from(raw);
        let candidate = if p.is_dir() {
            p.join(platform_pdfium_name())
        } else {
            p
        };
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(py) = std::env::var_os("FOOTNOTE_PYTHON")
        && let Some(venv) = Path::new(&py).parent().and_then(Path::parent)
        && let Some(found) = find_pdfium_in_venv(venv)
    {
        return Some(found);
    }
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    find_pdfium_in_venv(&repo.join(".venv"))
}

fn discover_test_python() -> Option<PathBuf> {
    if let Some(py) = std::env::var_os("FOOTNOTE_PYTHON") {
        let p = PathBuf::from(py);
        if p.is_file() {
            return Some(p);
        }
    }
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    let rel = if cfg!(windows) {
        ".venv/Scripts/python.exe"
    } else {
        ".venv/bin/python"
    };
    let p = repo.join(rel);
    p.is_file().then_some(p)
}

fn build_pdf(objects: &[Vec<u8>], extra_trailer: &str) -> Vec<u8> {
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::with_capacity(objects.len() + 1);
    offsets.push(0usize);
    for (idx, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", idx + 1).as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref_pos = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for off in offsets.iter().skip(1) {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R {extra_trailer} >>\nstartxref\n{xref_pos}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

fn rotated_form_xobject_pdf() -> Vec<u8> {
    let s5 = b"BT /F1 14 Tf 72 720 Td (Main page body text) Tj ET\nq 1 0 0 1 72 680 cm /Fm1 Do Q\n";
    let s6 = b"BT /F1 12 Tf 0 10 Td (Form XObject stamped text) Tj ET\n";
    let mut obj5 = format!("<< /Length {} >>\nstream\n", s5.len()).into_bytes();
    obj5.extend_from_slice(s5);
    obj5.extend_from_slice(b"endstream");

    let mut obj6 = format!(
        "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 300 40] /Resources << /Font << /F1 4 0 R >> >> /Length {} >>\nstream\n",
        s6.len()
    )
    .into_bytes();
    obj6.extend_from_slice(s6);
    obj6.extend_from_slice(b"endstream");

    build_pdf(
        &[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Rotate 90 /Resources << /Font << /F1 4 0 R >> /XObject << /Fm1 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            obj5,
            obj6,
        ],
        "",
    )
}

fn french_diacritics_pdf() -> Vec<u8> {
    // WinAnsiEncoding bytes for: "Café résumé naïve façade cœur État Çà œuvre"
    let mut stream = Vec::new();
    stream.extend_from_slice(b"BT /F1 12 Tf 72 720 Td (Caf");
    stream.push(0xE9);
    stream.extend_from_slice(b" r");
    stream.push(0xE9);
    stream.extend_from_slice(b"sum");
    stream.push(0xE9);
    stream.extend_from_slice(b" na");
    stream.push(0xEF);
    stream.extend_from_slice(b"ve fa");
    stream.push(0xE7);
    stream.extend_from_slice(b"ade c");
    stream.push(0x9C);
    stream.extend_from_slice(b"ur ");
    stream.push(0xC9);
    stream.extend_from_slice(b"tat ");
    stream.push(0xC7);
    stream.push(0xE0);
    stream.extend_from_slice(b" ");
    stream.push(0x8C);
    stream.extend_from_slice(b"uvre) Tj ET\n");
    let mut obj5 = format!("<< /Length {} >>\nstream\n", stream.len()).into_bytes();
    obj5.extend_from_slice(&stream);
    obj5.extend_from_slice(b"endstream");

    build_pdf(
        &[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_vec(),
            obj5,
        ],
        "",
    )
}

fn pdf_with_text_and_image(text: &str, img_w: u32, img_h: u32) -> Vec<u8> {
    let img_data = [0x90u8; 4 * 4 * 3];
    let content =
        format!("BT /F1 8 Tf 36 720 Td ({text}) Tj ET\nq {img_w} 0 0 {img_h} 50 50 cm /Im1 Do Q\n");
    let mut obj5 = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
    obj5.extend_from_slice(content.as_bytes());
    obj5.extend_from_slice(b"endstream");

    let mut obj6 = format!(
        "<< /Type /XObject /Subtype /Image /Width 4 /Height 4 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {} >>\nstream\n",
        img_data.len()
    )
    .into_bytes();
    obj6.extend_from_slice(&img_data);
    obj6.extend_from_slice(b"\nendstream");

    build_pdf(
        &[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> /XObject << /Im1 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            obj5,
            obj6,
        ],
        "",
    )
}

fn encrypted_password_pdf() -> Vec<u8> {
    let content = b"BT /F1 12 Tf 72 720 Td (Secret text) Tj ET\n";
    let mut obj5 = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
    obj5.extend_from_slice(content);
    obj5.extend_from_slice(b"endstream");

    build_pdf(
        &[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            obj5,
            b"<< /Filter /Standard /V 1 /R 2 /O (01234567890123456789012345678901) /U (01234567890123456789012345678901) /P -44 >>".to_vec(),
        ],
        "/Encrypt 6 0 R /ID [<0011223344556677> <0011223344556677>]",
    )
}

fn run_footnote(
    db: &Path,
    state: &Path,
    pdfium_env: Option<&OsStr>,
    python_env: &OsStr,
    args: &[&str],
) -> Value {
    let mut cmd = crate::common::cli_cmd(state);
    cmd.env("FOOTNOTE_PYTHON", python_env)
        .arg("--db")
        .arg(db)
        .args(args);
    match pdfium_env {
        Some(v) => {
            cmd.env("FOOTNOTE_PDFIUM_PATH", v);
        }
        None => {
            cmd.env_remove("FOOTNOTE_PDFIUM_PATH");
        }
    }
    let out = cmd.assert().success().get_output().stdout.clone();
    serde_json::from_slice(&out).unwrap()
}

fn query_extractors(db: &Path) -> Vec<(String, String, String)> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut stmt = conn
        .prepare("SELECT path, status, extractor FROM sources ORDER BY path")
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn native_pdfium_indexes_digital_french_rotated_and_small_logo_without_python() {
    let Some(pdfium_lib) = discover_test_pdfium() else {
        support::skip("dynamic pdfium shared library unavailable");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let root = tmp.path().join("docs");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&root).unwrap();

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/text-layer.pdf");
    fs::copy(&fixture, root.join("01_text_layer.pdf")).unwrap();
    fs::write(root.join("02_french.pdf"), french_diacritics_pdf()).unwrap();
    fs::write(root.join("03_rotated_xobj.pdf"), rotated_form_xobject_pdf()).unwrap();
    fs::write(
        root.join("04_small_logo.pdf"),
        pdf_with_text_and_image(
            "This digital academic paper contains ample selectable prose over eighty chars plus a small decorative logo.",
            100,
            100,
        ),
    )
    .unwrap();

    let db = tmp.path().join("lib.db");
    let r = root.to_str().unwrap();
    let missing_python = tmp.path().join("no-python-available");

    let first = run_footnote(
        &db,
        &state,
        Some(pdfium_lib.as_os_str()),
        missing_python.as_os_str(),
        &["index", "--root", r, "--allow", r],
    );
    assert_eq!(first["indexed"], 4, "{first}");
    assert_eq!(first["failed"], 0, "{first}");

    for (path, status, extractor) in query_extractors(&db) {
        assert_eq!(status, "indexed", "{path}");
        assert_eq!(extractor, "native-pdfium-v1;chunker-v3", "{path}");
    }

    // Verify search finds text from every fixture (including /Rotate 90 + Form XObject + French).
    let needles = [
        "PDFcheckpoint",
        "façade",
        "Main page body text",
        "Form XObject stamped text",
        "decorative logo",
    ];
    let calls: Vec<(i64, &str, Value)> = needles
        .iter()
        .enumerate()
        .map(|(i, needle)| {
            (
                (i + 1) as i64,
                "footnote_recall",
                serde_json::json!({ "query": needle, "verbose": true }),
            )
        })
        .collect();
    let responses = crate::common::mcp_batch(&state, Some(&db), None, &calls);
    for (needle, resp) in needles.iter().zip(responses.iter()) {
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        let res: Value = serde_json::from_str(text).unwrap();
        let hits = res["results"].as_array().unwrap();
        assert!(
            !hits.is_empty(),
            "expected search hit for {needle:?}: {res}"
        );
        assert_eq!(
            hits[0]["page"], 1,
            "expected page 1 provenance for {needle:?}"
        );
    }

    // Verify incremental cache hit preserves stability (0 re-extractions on second index).
    let second = run_footnote(
        &db,
        &state,
        Some(pdfium_lib.as_os_str()),
        missing_python.as_os_str(),
        &["index", "--root", r, "--allow", r],
    );
    assert_eq!(second["indexed"], 0, "{second}");
    assert_eq!(second["unchanged"], 4, "{second}");
}

#[test]
fn state_modules_pdfium_discovery_loads_without_env_override() {
    let Some(pdfium_lib) = discover_test_pdfium() else {
        support::skip("dynamic pdfium shared library unavailable");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let modules_pdfium = state.join("modules").join("pdfium");
    let root = tmp.path().join("docs");
    fs::create_dir_all(&modules_pdfium).unwrap();
    fs::create_dir_all(&root).unwrap();

    fs::copy(&pdfium_lib, modules_pdfium.join(platform_pdfium_name())).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/text-layer.pdf");
    fs::copy(&fixture, root.join("paper.pdf")).unwrap();

    let db = tmp.path().join("lib.db");
    let r = root.to_str().unwrap();
    let missing_python = tmp.path().join("no-python-available");

    let report = run_footnote(
        &db,
        &state,
        None,
        missing_python.as_os_str(),
        &["index", "--root", r, "--allow", r],
    );
    assert_eq!(report["indexed"], 1, "{report}");
    let rows = query_extractors(&db);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].2, "native-pdfium-v1;chunker-v3");
}

#[test]
fn encrypted_and_malformed_pdfs_fail_closed_with_zero_panics() {
    let Some(pdfium_lib) = discover_test_pdfium() else {
        support::skip("dynamic pdfium shared library unavailable");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let root = tmp.path().join("docs");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&root).unwrap();

    fs::write(root.join("malformed.pdf"), b"%PDF-1.4\ntruncated corrupt").unwrap();
    fs::write(root.join("encrypted.pdf"), encrypted_password_pdf()).unwrap();

    let db = tmp.path().join("lib.db");
    let r = root.to_str().unwrap();
    let missing_python = tmp.path().join("no-python-available");

    let report = run_footnote(
        &db,
        &state,
        Some(pdfium_lib.as_os_str()),
        missing_python.as_os_str(),
        &["index", "--root", r, "--allow", r],
    );
    assert_eq!(report["indexed"], 0, "{report}");
    assert_eq!(report["failed"], 2, "{report}");
}

#[test]
fn falls_back_to_python_helper_when_pdfium_disabled() {
    let Some(python) = discover_test_python() else {
        support::skip("Python extraction venv unavailable");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let root = tmp.path().join("docs");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&root).unwrap();

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/text-layer.pdf");
    fs::copy(&fixture, root.join("01_digital.pdf")).unwrap();

    let db = tmp.path().join("fallback.db");
    let r = root.to_str().unwrap();

    // Explicitly disable dynamic pdfium -> transparently delegates to tools/extract.py.
    let report = run_footnote(
        &db,
        &state,
        Some(OsStr::new("")),
        python.as_os_str(),
        &["index", "--root", r, "--allow", r],
    );
    assert_eq!(report["indexed"], 1, "{report}");
    let rows = query_extractors(&db);
    assert!(
        rows[0].2.contains("pdfium+rapidocr-v1") && rows[0].2.contains("ocr_used=False"),
        "expected Python fallback without OCR on pure digital PDF: {:?}",
        rows[0]
    );
}

#[test]
fn watermarked_scan_escalates_to_python_ocr_and_caches_result() {
    let Some(python) = discover_test_python() else {
        support::skip("Python extraction venv unavailable");
        return;
    };
    // With native PDFium enabled, a 23-char watermarked scan escalates to tools/extract.py (OCR).
    let Some(pdfium_lib) = discover_test_pdfium() else {
        support::skip("dynamic pdfium shared library unavailable");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let ocr_root = tmp.path().join("ocr_docs");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&ocr_root).unwrap();
    fs::write(
        ocr_root.join("watermarked_scan.pdf"),
        pdf_with_text_and_image("Scanned watermark 2026!", 500, 600),
    )
    .unwrap();
    let ocr_db = tmp.path().join("ocr.db");
    let or = ocr_root.to_str().unwrap();

    let ocr_report = run_footnote(
        &ocr_db,
        &state,
        Some(pdfium_lib.as_os_str()),
        python.as_os_str(),
        &["index", "--root", or, "--allow", or],
    );
    assert_eq!(ocr_report["indexed"], 1, "{ocr_report}");
    let ocr_rows = query_extractors(&ocr_db);
    assert!(
        ocr_rows[0].2.contains("pdfium+rapidocr-v1") && ocr_rows[0].2.contains("ocr_used=True"),
        "expected OCR escalation to tools/extract.py: {:?}",
        ocr_rows[0]
    );

    // Second index run keeps OCR-indexed PDF unchanged (no redundant OCR).
    let repeat = run_footnote(
        &ocr_db,
        &state,
        Some(pdfium_lib.as_os_str()),
        python.as_os_str(),
        &["index", "--root", or, "--allow", or],
    );
    assert_eq!(repeat["unchanged"], 1, "{repeat}");
    assert_eq!(repeat["indexed"], 0, "{repeat}");
}
