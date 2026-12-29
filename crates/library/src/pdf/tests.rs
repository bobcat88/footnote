use super::precheck::*;
use super::*;
use crate::test_links::{create_dir_link, try_create_file_link};

fn build_pdf(objects: &[Vec<u8>]) -> Vec<u8> {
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
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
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

    build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Rotate 90 /Resources << /Font << /F1 4 0 R >> /XObject << /Fm1 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            obj5,
            obj6,
        ])
}

fn french_winansi_pdf() -> Vec<u8> {
    // WinAnsiEncoding bytes for: "Café résumé naïve façade cœur État Çà œuvre"
    let mut stream = Vec::new();
    stream.extend_from_slice(b"BT /F1 12 Tf 72 720 Td (Caf");
    stream.push(0xE9); // é
    stream.extend_from_slice(b" r");
    stream.push(0xE9); // é
    stream.extend_from_slice(b"sum");
    stream.push(0xE9); // é
    stream.extend_from_slice(b" na");
    stream.push(0xEF); // ï
    stream.extend_from_slice(b"ve fa");
    stream.push(0xE7); // ç
    stream.extend_from_slice(b"ade c");
    stream.push(0x9C); // œ
    stream.extend_from_slice(b"ur ");
    stream.push(0xC9); // É
    stream.extend_from_slice(b"tat ");
    stream.push(0xC7); // Ç
    stream.push(0xE0); // à
    stream.extend_from_slice(b" ");
    stream.push(0x8C); // Œ
    stream.extend_from_slice(b"uvre) Tj ET\n");
    let mut obj5 = format!("<< /Length {} >>\nstream\n", stream.len()).into_bytes();
    obj5.extend_from_slice(&stream);
    obj5.extend_from_slice(b"endstream");

    build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_vec(),
            obj5,
        ])
}

fn pdf_with_text_and_image(text: &str, img_w: u32, img_h: u32) -> Vec<u8> {
    let img_data = [0x80u8; 2 * 2 * 3]; // 2x2 RGB
    let content =
        format!("BT /F1 8 Tf 36 720 Td ({text}) Tj ET\nq {img_w} 0 0 {img_h} 50 50 cm /Im1 Do Q\n");
    let mut obj5 = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
    obj5.extend_from_slice(content.as_bytes());
    obj5.extend_from_slice(b"endstream");

    let mut obj6 = format!(
            "<< /Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {} >>\nstream\n",
            img_data.len()
        )
        .into_bytes();
    obj6.extend_from_slice(&img_data);
    obj6.extend_from_slice(b"\nendstream");

    build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> /XObject << /Im1 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            obj5,
            obj6,
        ])
}

fn multi_page_pdf(page_count: usize) -> Vec<u8> {
    // Object 1: Catalog, 2: Pages, 3: Font, 4: shared Content stream, 5..: Page objects
    let kids: String = (0..page_count)
        .map(|i| format!("{} 0 R", i + 5))
        .collect::<Vec<_>>()
        .join(" ");
    let content = b"BT /F1 12 Tf 72 720 Td (Page text) Tj ET\n";
    let mut obj4 = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
    obj4.extend_from_slice(content);
    obj4.extend_from_slice(b"endstream");

    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!("<< /Type /Pages /Kids [{kids}] /Count {page_count} >>").into_bytes(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        obj4,
    ];
    for _ in 0..page_count {
        objects.push(
                b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents 4 0 R >>"
                    .to_vec(),
            );
    }
    build_pdf(&objects)
}

#[test]
fn normalize_newlines_handles_crlf_cr_and_lf() {
    assert_eq!(normalize_newlines("a\r\nb\rc\nd\r\n"), "a\nb\nc\nd\n");
    assert_eq!(normalize_newlines("café\névénement"), "café\névénement");
}

#[test]
fn ocr_escalation_rule_distinguishes_digital_papers_from_scans_and_diagrams() {
    // Short pure-digital text-layer page (e.g. text-layer.pdf, 24 chars, 0 images): no OCR.
    assert!(!page_needs_ocr(
        "PDFcheckpoint provenance",
        false,
        0.0,
        false
    ));
    // Completely blank page: no OCR.
    assert!(!page_needs_ocr("   \n\t ", false, 0.0, false));
    // Vector-only page with 0 extractable text: OCR.
    assert!(page_needs_ocr("", false, 0.0, true));
    // Image-only scan (0 chars): OCR.
    assert!(page_needs_ocr("", true, 0.95, true));
    // Watermarked scan (23 chars < 80, even with tiled/small image): OCR.
    assert!(page_needs_ocr("Scanned by OfficeScan 1", true, 0.10, true));
    // Digital academic paper (>= 80 chars) with small logo/figure (< 25% area): NO OCR.
    let prose = "Attention Is All You Need introduces the Transformer architecture based solely on self-attention mechanisms.";
    assert!(prose.chars().count() >= OCR_MIN_TEXT_CHARS);
    assert!(!page_needs_ocr(prose, true, 0.12, true));
    assert!(!page_needs_ocr(prose, true, 0.249, true));
    // Mixed digital page (>= 80 chars) with large raster diagram (>= 25% area): OCR.
    assert!(page_needs_ocr(prose, true, 0.25, true));
    assert!(page_needs_ocr(prose, true, 0.42, true));
}

#[test]
fn ocr_decision_never_flips_back_as_objects_accumulate() {
    // A scan only ever adds facts: flags turn on, the ratio grows.
    let steps = [
        (false, 0.0, false),
        (false, 0.0, true),
        (true, 0.1, true),
        (true, OCR_IMAGE_AREA_RATIO, true),
        (true, 0.9, true),
    ];
    for chars in [0, 1, OCR_MIN_TEXT_CHARS - 1, OCR_MIN_TEXT_CHARS, 500] {
        let verdicts: Vec<bool> = steps
            .iter()
            .map(|&(img, ratio, non)| {
                PageObjectStats {
                    has_images: img,
                    max_image_area_ratio: ratio,
                    has_non_text_objects: non,
                }
                .needs_ocr(chars)
            })
            .collect();
        assert!(
            verdicts.windows(2).all(|w| !w[0] || w[1]),
            "chars={chars}: {verdicts:?}"
        );
        // The raw-text wrapper agrees with the counted form.
        let text = " ".repeat(3) + &"x".repeat(chars);
        for &(img, ratio, non) in &steps {
            assert_eq!(
                page_needs_ocr(&text, img, ratio, non),
                PageObjectStats {
                    has_images: img,
                    max_image_area_ratio: ratio,
                    has_non_text_objects: non,
                }
                .needs_ocr(chars)
            );
        }
    }
}

#[test]
fn ocr_scan_settles_on_the_first_deciding_object() {
    let mut stats = PageObjectStats::default();
    // No text: the first non-text object decides.
    assert!(!stats.needs_ocr(0));
    stats.has_non_text_objects = true;
    assert!(stats.needs_ocr(0));
    // Short text: a non-image object does not decide, the first image does.
    assert!(!stats.needs_ocr(5));
    stats.has_images = true;
    assert!(stats.needs_ocr(5));
    // Long text: a small image does not decide, a large one does.
    stats.max_image_area_ratio = OCR_IMAGE_AREA_RATIO - 0.01;
    assert!(!stats.needs_ocr(OCR_MIN_TEXT_CHARS));
    stats.max_image_area_ratio = OCR_IMAGE_AREA_RATIO;
    assert!(stats.needs_ocr(OCR_MIN_TEXT_CHARS));
}

#[test]
fn pdf_object_load_error_stops_inspection_with_an_error() {
    let objects = [
        Ok(1),
        Err(PdfiumError::PdfiumLibraryInternalError(
            PdfiumInternalError::PageError,
        )),
        Ok(2),
    ];
    let mut visited = Vec::new();
    let err = visit_objects(objects.into_iter(), |object| {
        visited.push(*object);
        Ok(VisitOutcome::Continue)
    })
    .unwrap_err();
    assert_eq!(visited, [1]);
    assert!(
        err.to_string().contains("loading PDF page object"),
        "{err:#}"
    );
}

#[test]
fn pdf_page_lookup_error_is_reported() {
    let Some(pdfium) = pdfium() else { return };
    let bytes = multi_page_pdf(2);
    let doc = pdfium.load_pdf_from_byte_slice(&bytes, None).unwrap();
    load_pdf_page(doc.pages(), 1).unwrap();
    let err = load_pdf_page(doc.pages(), 2).err().unwrap();
    assert!(err.to_string().contains("loading PDF page 3"), "{err:#}");
}

#[test]
fn invalid_pdf_page_area_cannot_skip_ocr_checks_and_be_indexed() {
    assert!(checked_page_area(f32::NAN, 72.0).is_err());
    assert!(checked_page_area(f32::INFINITY, 72.0).is_err());
    assert!(checked_page_area(0.0, 72.0).is_err());
    assert_eq!(checked_page_area(72.0, 144.0).unwrap(), 10_368.0);
}

fn clean_tempdir() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = if cfg!(target_os = "macos") {
        fs::canonicalize(dir.path()).unwrap()
    } else {
        dir.path().to_path_buf()
    };
    (dir, path)
}

#[test]
fn discovery_candidates_respect_priority_order_and_venv_layouts() {
    let (_dir, base) = clean_tempdir();
    let state = base.join("state");
    let repo = base.join("repo");
    let py_unix = repo
        .join(".venv")
        .join("lib")
        .join("python3.12")
        .join("site-packages")
        .join("pypdfium2_raw");
    fs::create_dir_all(&py_unix).unwrap();
    let exe = repo.join("target").join("release").join("footnote");
    let lib = OsStr::new("libpdfium.so");

    let candidates = discovery_candidates(Some(&state), Some(&exe), None, lib);
    assert_eq!(
        candidates[0],
        state.join("plugins").join("pdfium").join("libpdfium.so"),
        "state/plugins/pdfium must come first"
    );
    assert_eq!(
        candidates[1],
        state.join("modules").join("pdfium").join("libpdfium.so"),
        "state/modules/pdfium must come before .venv"
    );
    assert!(
        candidates.contains(&py_unix.join("libpdfium.so")),
        "must discover Unix .venv/lib/python3.X/site-packages/pypdfium2_raw"
    );
    assert!(
        candidates.contains(
            &repo
                .join(".venv")
                .join("Lib")
                .join("site-packages")
                .join("pypdfium2_raw")
                .join("libpdfium.so")
        ),
        "must include Windows .venv/Lib/site-packages/pypdfium2_raw layout"
    );
}

#[test]
fn discovery_candidates_excludes_cwd_and_ancestor_venvs() {
    let (_dir, base) = clean_tempdir();
    let state = base.join("state");
    let install_dir = base.join("install");
    let exe = install_dir.join("footnote");
    let untrusted_repo = base.join("untrusted_repo");
    fs::create_dir_all(untrusted_repo.join(".git")).unwrap();

    let nested_cwd = untrusted_repo.join("sub").join("work");
    for root in [&untrusted_repo, &nested_cwd] {
        let win_raw = root
            .join(".venv")
            .join("Lib")
            .join("site-packages")
            .join("pypdfium2_raw");
        let unix_raw = root
            .join(".venv")
            .join("lib")
            .join("python3.12")
            .join("site-packages")
            .join("pypdfium2_raw");
        fs::create_dir_all(&win_raw).unwrap();
        fs::create_dir_all(&unix_raw).unwrap();
        for lib_name in ["pdfium.dll", "libpdfium.so"] {
            fs::write(win_raw.join(lib_name), b"untrusted").unwrap();
            fs::write(unix_raw.join(lib_name), b"untrusted").unwrap();
        }
    }

    let cwd = std::env::current_dir().unwrap();
    let cwd_repo = cwd.ancestors().find(|a| a.join(".git").exists());

    for lib_name in ["pdfium.dll", "libpdfium.so"] {
        let lib = OsStr::new(lib_name);
        let candidates = discovery_candidates(Some(&state), Some(&exe), None, lib);
        assert!(
            candidates
                .iter()
                .all(|p| p.starts_with(&state) || p.starts_with(&install_dir)),
            "unexpected candidate outside trusted state/exe dirs for {lib_name}: {candidates:?}"
        );
        assert!(
            candidates.iter().all(|p| !p.starts_with(&untrusted_repo)),
            "untrusted cwd/ancestor candidates must not be returned for {lib_name}: {candidates:?}"
        );
        assert!(
            candidates.iter().all(|p| !p.starts_with(&cwd)),
            "process cwd must never appear in candidates for {lib_name}: {candidates:?}"
        );
        if let Some(repo_root) = cwd_repo {
            assert!(
                candidates.iter().all(|p| !p.starts_with(repo_root)),
                "process cwd repo ancestor must never appear in candidates: {candidates:?}"
            );
        }
        assert!(
            discovery_candidates(None, None, Some(Path::new("bin/python")), lib).is_empty(),
            "relative 2-component bin/python must not produce cwd-relative candidates"
        );
        assert!(
            discovery_candidates(None, None, Some(Path::new("Scripts/python.exe")), lib).is_empty(),
            "relative 2-component Scripts/python.exe must not produce cwd-relative candidates"
        );
    }
}

#[test]
fn discovery_candidates_rejects_symlinked_intermediate_dirs_and_keeps_trusted_roots() {
    let (_dir, base) = clean_tempdir();
    let lib = OsStr::new("libpdfium.so");

    let outside = base.join("outside");
    let outside_win_raw = outside
        .join("Lib")
        .join("site-packages")
        .join("pypdfium2_raw");
    let outside_unix_raw = outside
        .join("lib")
        .join("python3.12")
        .join("site-packages")
        .join("pypdfium2_raw");
    fs::create_dir_all(&outside_win_raw).unwrap();
    fs::create_dir_all(&outside_unix_raw).unwrap();
    fs::write(outside_win_raw.join(lib), b"outside").unwrap();
    fs::write(outside_unix_raw.join(lib), b"outside").unwrap();
    fs::write(outside.join(lib), b"outside").unwrap();

    // Case A: symlinked .venv directory under exe's checkout root.
    let repo_a = base.join("repo_symlink_venv");
    fs::create_dir_all(repo_a.join("target").join("release")).unwrap();
    create_dir_link(&outside, &repo_a.join(".venv"));
    let exe_a = repo_a.join("target").join("release").join("footnote");
    let candidates_a = discovery_candidates(None, Some(&exe_a), None, lib);
    assert!(
        !candidates_a
            .iter()
            .any(|p| p.starts_with(repo_a.join(".venv"))),
        "symlinked .venv must be rejected: {candidates_a:?}"
    );

    create_dir_link(&outside, &exe_a.parent().unwrap().join(".venv"));
    assert!(
        extract::python_path_for(&exe_a).is_err(),
        "Python discovery must reject linked venvs without trying a bare interpreter directory"
    );

    // Case B: symlinked pypdfium2_raw directory inside real .venv.
    let repo_b = base.join("repo_symlink_raw");
    let site_b = repo_b.join(".venv").join("Lib").join("site-packages");
    fs::create_dir_all(&site_b).unwrap();
    create_dir_link(&outside_win_raw, &site_b.join("pypdfium2_raw"));
    let exe_b = repo_b.join("footnote");
    let candidates_b = discovery_candidates(None, Some(&exe_b), None, lib);
    assert!(
        !candidates_b
            .iter()
            .any(|p| p.starts_with(site_b.join("pypdfium2_raw"))),
        "symlinked pypdfium2_raw must be rejected: {candidates_b:?}"
    );

    // Case C: symlinked <state>/plugins/pdfium and <state>/modules/pdfium directories.
    let bad_state = base.join("bad_state");
    fs::create_dir_all(bad_state.join("plugins")).unwrap();
    fs::create_dir_all(bad_state.join("modules")).unwrap();
    create_dir_link(&outside, &bad_state.join("plugins").join("pdfium"));
    create_dir_link(&outside, &bad_state.join("modules").join("pdfium"));
    let candidates_c = discovery_candidates(Some(&bad_state), None, None, lib);
    assert!(
        candidates_c.is_empty(),
        "symlinked state/plugins/pdfium and state/modules/pdfium must be rejected: {candidates_c:?}"
    );

    // Case D: real trusted roots keep expected priority order (including Unix-style symlinked bin/python).
    let good_state = base.join("good_state");
    fs::create_dir_all(good_state.join("plugins").join("pdfium")).unwrap();
    fs::create_dir_all(good_state.join("modules").join("pdfium")).unwrap();

    let py_venv = base.join("py_venv");
    let py_raw = py_venv
        .join("lib")
        .join("python3.12")
        .join("site-packages")
        .join("pypdfium2_raw");
    fs::create_dir_all(&py_raw).unwrap();
    let py_exe = if cfg!(windows) {
        py_venv.join("Scripts").join("python.exe")
    } else {
        py_venv.join("bin").join("python")
    };
    if let Some(py_bin_dir) = py_exe.parent() {
        fs::create_dir_all(py_bin_dir).unwrap();
        let real_py = base.join("system_python");
        fs::write(&real_py, b"").unwrap();
        let _ = try_create_file_link(&real_py, &py_exe);
    }

    let good_repo = base.join("good_repo");
    let deps_dir = good_repo.join("target").join("debug").join("deps");
    fs::create_dir_all(&deps_dir).unwrap();
    let exe_d = deps_dir.join("footnote-test");
    let exe_dir_raw = deps_dir
        .join(".venv")
        .join("lib")
        .join("python3.12")
        .join("site-packages")
        .join("pypdfium2_raw");
    fs::create_dir_all(&exe_dir_raw).unwrap();
    let repo_raw = good_repo
        .join(".venv")
        .join("lib")
        .join("python3.12")
        .join("site-packages")
        .join("pypdfium2_raw");
    fs::create_dir_all(&repo_raw).unwrap();

    let candidates_d = discovery_candidates(Some(&good_state), Some(&exe_d), Some(&py_exe), lib);
    let expected_plugin = good_state.join("plugins").join("pdfium").join(lib);
    let expected_state = good_state.join("modules").join("pdfium").join(lib);
    let expected_py = py_raw.join(lib);
    let expected_exe_dir = exe_dir_raw.join(lib);
    let expected_repo = repo_raw.join(lib);

    let pos = |target: &Path| {
        candidates_d
            .iter()
            .position(|p| p == target)
            .unwrap_or_else(|| {
                panic!(
                    "missing trusted candidate {}: {candidates_d:?}",
                    target.display()
                )
            })
    };
    let plugin_idx = pos(&expected_plugin);
    let state_idx = pos(&expected_state);
    let py_idx = pos(&expected_py);
    let exe_dir_idx = pos(&expected_exe_dir);
    let repo_idx = pos(&expected_repo);
    assert!(plugin_idx < state_idx);
    assert!(state_idx < py_idx);
    assert!(py_idx < exe_dir_idx);
    assert!(exe_dir_idx < repo_idx);
}

#[test]
fn verify_plugin_pdfium_checks_receipt_hash_policy_and_links() {
    let (_dir, base) = clean_tempdir();
    let state = base.join("state");
    let plugin_dir = state.join("plugins").join(PDFIUM_PLUGIN_ID);
    fs::create_dir_all(&plugin_dir).unwrap();

    let lib_name = Pdfium::pdfium_platform_library_name();
    let lib_path = plugin_dir.join(&lib_name);
    let payload = b"fake-pdfium-binary";
    fs::write(&lib_path, payload).unwrap();
    let sha256 = footnote_core::hash(payload);

    let write_receipt = |id: &str, version: &str, abi: u32, platform: &str, hash: &str| {
        let receipt = serde_json::json!({
            "id": id,
            "name": "PDFium",
            "platform": platform,
            "version": version,
            "abi_version": abi,
            "sha256": hash,
            "size_bytes": payload.len(),
            "source": "https://example.com",
            "path": lib_path,
            "installed_at": 1,
            "verified_at": 1,
        });
        fs::write(
            plugin_dir.join("installed.json"),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
    };

    let missing_policy = Some(base.join("missing-policy.json"));
    let platform = footnote_search::device::current_platform();
    let engine = env!("CARGO_PKG_VERSION");

    // Missing receipt must fail.
    assert!(verify_plugin_pdfium_at(&state, &lib_path, missing_policy.clone()).is_err());

    // Valid receipt + matching hash must pass.
    write_receipt(
        PDFIUM_PLUGIN_ID,
        engine,
        PDFIUM_ABI_VERSION,
        platform,
        &sha256,
    );
    assert!(
        verify_plugin_pdfium_at(&state, &lib_path, missing_policy.clone()).is_ok(),
        "valid pdfium plugin install must verify"
    );

    // Wrong SHA-256 must fail.
    write_receipt(
        PDFIUM_PLUGIN_ID,
        engine,
        PDFIUM_ABI_VERSION,
        platform,
        &"0".repeat(64),
    );
    assert!(verify_plugin_pdfium_at(&state, &lib_path, missing_policy.clone()).is_err());

    // Wrong engine version, ABI, platform, or id must fail.
    write_receipt(
        PDFIUM_PLUGIN_ID,
        "0.0.0",
        PDFIUM_ABI_VERSION,
        platform,
        &sha256,
    );
    assert!(verify_plugin_pdfium_at(&state, &lib_path, missing_policy.clone()).is_err());
    write_receipt(
        PDFIUM_PLUGIN_ID,
        engine,
        PDFIUM_ABI_VERSION + 1,
        platform,
        &sha256,
    );
    assert!(verify_plugin_pdfium_at(&state, &lib_path, missing_policy.clone()).is_err());
    write_receipt(
        PDFIUM_PLUGIN_ID,
        engine,
        PDFIUM_ABI_VERSION,
        "other-arch",
        &sha256,
    );
    assert!(verify_plugin_pdfium_at(&state, &lib_path, missing_policy.clone()).is_err());
    write_receipt(
        "other-plugin",
        engine,
        PDFIUM_ABI_VERSION,
        platform,
        &sha256,
    );
    assert!(verify_plugin_pdfium_at(&state, &lib_path, missing_policy.clone()).is_err());

    // Policy forbid must fail even when receipt and hash match.
    write_receipt(
        PDFIUM_PLUGIN_ID,
        engine,
        PDFIUM_ABI_VERSION,
        platform,
        &sha256,
    );
    let policy_path = base.join("policy.json");
    fs::write(
        &policy_path,
        r#"{"plugins": {"pdfium": {"action": "forbid", "reason": "no pdfium"}}}"#,
    )
    .unwrap();
    let err = verify_plugin_pdfium_at(&state, &lib_path, Some(policy_path)).unwrap_err();
    assert!(err.contains("no pdfium"), "{err}");

    // Symlinked library leaf must fail when symlinks are permitted.
    let outside = base.join("outside.bin");
    fs::write(&outside, payload).unwrap();
    let linked_lib = plugin_dir.join("linked_pdfium.bin");
    if try_create_file_link(&outside, &linked_lib) {
        assert!(verify_plugin_pdfium_at(&state, &linked_lib, missing_policy).is_err());
    }
}

#[test]
fn verify_plugin_pdfium_cached_hits_once_and_rechecks_receipt_and_policy() {
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let state = base.join("state");
    let plugin_dir = state.join("plugins").join(PDFIUM_PLUGIN_ID);
    fs::create_dir_all(&plugin_dir).unwrap();
    let lib_path = plugin_dir.join("fake_pdfium.bin");
    let payload = b"cached-pdfium-test-bytes";
    fs::write(&lib_path, payload).unwrap();
    let sha256 = footnote_core::hash(payload);
    let receipt_path = plugin_dir.join("installed.json");
    let write_receipt = |hash: &str| {
        let receipt = serde_json::json!({
            "id": PDFIUM_PLUGIN_ID,
            "version": env!("CARGO_PKG_VERSION"),
            "abi_version": PDFIUM_ABI_VERSION,
            "platform": footnote_search::device::current_platform(),
            "sha256": hash,
            "installed_at": "2026-11-01T00:00:00Z",
        });
        fs::write(&receipt_path, serde_json::to_vec(&receipt).unwrap()).unwrap();
    };
    let missing_policy = Some(base.join("missing-policy.json"));
    write_receipt(&sha256);

    let misses_before = pdfium_verify_cache_misses();
    assert!(verify_plugin_pdfium_cached_at(&state, &lib_path, missing_policy.clone()).is_ok());
    assert_eq!(pdfium_verify_cache_misses(), misses_before + 1);
    // Second call with identical file + receipt must hit the cache.
    assert!(verify_plugin_pdfium_cached_at(&state, &lib_path, missing_policy.clone()).is_ok());
    assert_eq!(pdfium_verify_cache_misses(), misses_before + 1);
    // Overwriting receipt with wrong hash (same length) must miss and fail.
    write_receipt(&"0".repeat(64));
    assert!(verify_plugin_pdfium_cached_at(&state, &lib_path, missing_policy.clone()).is_err());
    assert_eq!(pdfium_verify_cache_misses(), misses_before + 2);
    // Adding a forbid policy must fail closed even when receipt & hash match again.
    write_receipt(&sha256);
    let policy_path = base.join("policy.json");
    fs::write(
        &policy_path,
        r#"{"plugins": {"pdfium": {"action": "forbid", "reason": "blocked"}}}"#,
    )
    .unwrap();
    assert!(verify_plugin_pdfium_cached_at(&state, &lib_path, Some(policy_path)).is_err());
}

#[test]
fn forbid_policy_fails_closed_without_falling_through_to_venv_or_system() {
    let (_dir, base) = clean_tempdir();
    let state = base.join("state");
    let lib_name = Pdfium::pdfium_platform_library_name();
    let plugin_dir = state.join("plugins").join(PDFIUM_PLUGIN_ID);
    let module_dir = state.join("modules").join("pdfium");
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::create_dir_all(&module_dir).unwrap();
    fs::write(plugin_dir.join(&lib_name), b"plugin").unwrap();
    fs::write(module_dir.join(&lib_name), b"module").unwrap();

    let policy_path = base.join("policy.json");
    fs::write(
        &policy_path,
        r#"{"plugins": {"pdfium": {"action": "forbid", "reason": "pdfium banned"}}}"#,
    )
    .unwrap();

    let mut bind_called = false;
    let mut system_called = false;
    let res = load_pdfium_with(
        Some(policy_path.clone()),
        None,
        Some(&state),
        None,
        None,
        lib_name.as_os_str(),
        true,
        |_| {
            bind_called = true;
            Some(())
        },
        || {
            system_called = true;
            Some(())
        },
    );
    assert!(res.is_none());
    assert!(
        !bind_called,
        "must not fall through to modules/venv on Forbid"
    );
    assert!(
        !system_called,
        "must not fall through to system pdfium on Forbid"
    );

    // FOOTNOTE_PDFIUM_PATH must also fail closed under Forbid policy.
    let custom = base.join(&lib_name);
    fs::write(&custom, b"custom").unwrap();
    let err = resolve_pdfium_override_at(
        Some(&state),
        custom.as_os_str(),
        lib_name.as_os_str(),
        Some(policy_path),
        true,
    )
    .unwrap_err();
    assert!(err.contains("pdfium banned"), "{err}");
}

#[test]
fn pdfium_override_requires_receipt_in_release_mode_and_enforces_no_links() {
    let (_dir, base) = clean_tempdir();
    let state = base.join("state");
    let lib_name = Pdfium::pdfium_platform_library_name();
    let plugin_dir = state.join("plugins").join(PDFIUM_PLUGIN_ID);
    fs::create_dir_all(&plugin_dir).unwrap();
    let lib_path = plugin_dir.join(&lib_name);
    let payload = b"verified-pdfium";
    fs::write(&lib_path, payload).unwrap();
    let missing_policy = Some(base.join("missing-policy.json"));

    // Release mode (`allow_unverified_override = false`) rejects unverified override.
    assert!(
        resolve_pdfium_override_at(
            Some(&state),
            lib_path.as_os_str(),
            lib_name.as_os_str(),
            missing_policy.clone(),
            false,
        )
        .is_err()
    );

    // With a valid receipt matching SHA-256, release mode accepts it.
    let receipt = serde_json::json!({
        "id": PDFIUM_PLUGIN_ID,
        "version": env!("CARGO_PKG_VERSION"),
        "abi_version": PDFIUM_ABI_VERSION,
        "platform": footnote_core::plugin_verify::current_platform(),
        "sha256": footnote_core::hash(payload),
    });
    fs::write(
        plugin_dir.join("installed.json"),
        serde_json::to_vec(&receipt).unwrap(),
    )
    .unwrap();
    assert_eq!(
        resolve_pdfium_override_at(
            Some(&state),
            lib_path.as_os_str(),
            lib_name.as_os_str(),
            missing_policy.clone(),
            false,
        )
        .unwrap(),
        Some(lib_path.clone())
    );

    // Empty override disables native PDFium.
    assert_eq!(
        resolve_pdfium_override_at(
            Some(&state),
            OsStr::new(""),
            lib_name.as_os_str(),
            missing_policy,
            false,
        )
        .unwrap(),
        None
    );
}

#[test]
fn is_safe_library_path_rejects_symlinked_segments_and_accepts_trusted_files() {
    let (_dir, base) = clean_tempdir();
    let lib_name = OsStr::new("pdfium.dll");

    let trusted_dir = base.join("trusted");
    fs::create_dir_all(&trusted_dir).unwrap();
    let real_file = trusted_dir.join(lib_name);
    fs::write(&real_file, b"trusted").unwrap();
    assert!(is_safe_library_path(&real_file));
    assert!(is_safe_library_path(&resolve_override_path(
        &trusted_dir,
        lib_name
    )));

    let outside = base.join("outside");
    let outside_raw = outside.join("pypdfium2_raw");
    fs::create_dir_all(&outside_raw).unwrap();
    fs::write(outside_raw.join(lib_name), b"outside").unwrap();

    // Symlinked pypdfium2_raw directory.
    let venv_site = base.join("venv1").join("Lib").join("site-packages");
    fs::create_dir_all(&venv_site).unwrap();
    create_dir_link(&outside_raw, &venv_site.join("pypdfium2_raw"));
    assert!(!is_safe_library_path(
        &venv_site.join("pypdfium2_raw").join(lib_name)
    ));

    // Symlinked .venv directory.
    let repo2 = base.join("repo2");
    fs::create_dir_all(&repo2).unwrap();
    create_dir_link(&outside, &repo2.join(".venv"));
    assert!(!is_safe_library_path(
        &repo2.join(".venv").join("pypdfium2_raw").join(lib_name)
    ));

    // Symlinked directory passed as FOOTNOTE_PDFIUM_PATH override.
    let override_link = base.join("override_link");
    create_dir_link(&outside_raw, &override_link);
    let resolved = resolve_override_path(&override_link, lib_name);
    assert!(!is_safe_library_path(&resolved));

    // Symlinked leaf file (always tested on Unix; tested on Windows when permitted).
    let leaf_link = trusted_dir.join("linked_pdfium.dll");
    if try_create_file_link(&real_file, &leaf_link) {
        assert!(!is_safe_library_path(&leaf_link));
    }

    // Directory and missing paths must not pass.
    assert!(!is_safe_library_path(&trusted_dir));
    assert!(!is_safe_library_path(
        &base.join("missing").join("pdfium.dll")
    ));
}

#[test]
fn rotated_page_and_form_xobject_text_extracts_completely() {
    if !is_available() {
        return;
    }
    let pdf = rotated_form_xobject_pdf();
    let PdfOutcome::Extracted(ex) = try_extract_pdf(&pdf).expect("rotated PDF must extract") else {
        panic!("expected native extraction for rotated digital PDF");
    };
    assert_eq!(ex.status, "indexed");
    assert_eq!(ex.extractor, format!("{PDF_EXTRACTOR};chunker-v3"));
    assert_eq!(ex.pages.len(), 1);
    assert!(
        ex.pages[0].text.contains("Main page body text"),
        "missing main body text on /Rotate 90 page: {:?}",
        ex.pages[0].text
    );
    assert!(
        ex.pages[0].text.contains("Form XObject stamped text"),
        "missing Form XObject text on /Rotate 90 page: {:?}",
        ex.pages[0].text
    );
    assert!(!ex.pages[0].text.contains('\r'));
}

#[test]
fn french_diacritics_extract_without_replacement_chars() {
    if !is_available() {
        return;
    }
    let pdf = french_winansi_pdf();
    let PdfOutcome::Extracted(ex) = try_extract_pdf(&pdf).expect("French PDF must extract") else {
        panic!("expected native extraction for French digital PDF");
    };
    let text = &ex.pages[0].text;
    assert!(!text.contains('\u{FFFD}'), "unexpected U+FFFD in {text:?}");
    for expected in [
        "Café", "résumé", "naïve", "façade", "cœur", "État", "Çà", "Œuvre",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in {text:?}");
    }
}

#[test]
fn malformed_and_over_limit_pdfs_fail_closed_without_panics() {
    if !is_available() {
        return;
    }
    let err = try_extract_pdf(b"%PDF-1.4\ntruncated garbage").unwrap_err();
    assert!(
        err.to_string().contains("FormatError") || err.to_string().contains("PDFium"),
        "unexpected error: {err}"
    );

    let too_many_pages = multi_page_pdf(MAX_PAGES + 1);
    let err = try_extract_pdf(&too_many_pages).unwrap_err();
    assert!(
        err.to_string().contains("page limit"),
        "unexpected page-limit error: {err}"
    );

    let encrypted = encrypted_password_pdf();
    let err = try_extract_pdf(&encrypted).unwrap_err();
    assert!(
        err.to_string().contains("PasswordError") || err.to_string().contains("encrypted"),
        "unexpected encrypted error: {err}"
    );
}

fn encrypted_password_pdf() -> Vec<u8> {
    let content = b"BT /F1 12 Tf 72 720 Td (Secret text) Tj ET\n";
    let mut obj5 = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
    obj5.extend_from_slice(content);
    obj5.extend_from_slice(b"endstream");

    let objects = [
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            obj5,
            b"<< /Filter /Standard /V 1 /R 2 /O (01234567890123456789012345678901) /U (01234567890123456789012345678901) /P -44 >>".to_vec(),
        ];
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = vec![0usize];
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
                "trailer\n<< /Size {} /Root 1 0 R /Encrypt 6 0 R /ID [<0011223344556677> <0011223344556677>] >>\nstartxref\n{xref_pos}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
    out
}

#[test]
fn image_coverage_and_text_density_control_ocr_escalation() {
    if !is_available() {
        return;
    }
    let long_prose = "This digital academic document contains ample selectable text exceeding eighty characters on the page plus a small decorative logo.";
    assert!(long_prose.chars().count() >= OCR_MIN_TEXT_CHARS);

    // Small logo: 100x100 = 10,000 / 484,704 (~2.1% < 25%) with >= 80 chars -> native!
    let small_logo_pdf = pdf_with_text_and_image(long_prose, 100, 100);
    match try_extract_pdf(&small_logo_pdf).unwrap() {
        PdfOutcome::Extracted(ex) => {
            assert!(ex.pages[0].text.contains("decorative logo"));
        }
        other => panic!("expected native extraction for small logo, got {other:?}"),
    }

    // Large diagram: 400x400 = 160,000 / 484,704 (~33% >= 25%) -> NeedsOcr!
    let large_diagram_pdf = pdf_with_text_and_image(long_prose, 400, 400);
    assert!(matches!(
        try_extract_pdf(&large_diagram_pdf).unwrap(),
        PdfOutcome::NeedsOcr
    ));

    // 23-char watermarked scan with image -> NeedsOcr!
    let watermark_scan_pdf = pdf_with_text_and_image("Scanned watermark 2026!", 100, 100);
    assert!(matches!(
        try_extract_pdf(&watermark_scan_pdf).unwrap(),
        PdfOutcome::NeedsOcr
    ));
}

#[test]
fn form_xobject_dag_aborts_within_visit_budget() {
    if !is_available() {
        return;
    }
    // Build a 15-level Form XObject DAG where each level invokes 4 copies of the next level
    // (4^15 = 1.07B paths through ~18 objects).
    let mut objects: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(), // 1
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(), // 2
            // Page (3) references Font (4), Contents (5), and top Form XObject /F0 (6).
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> /XObject << /F0 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(), // 4
        ];
    let page_stream = b"/F0 Do\n";
    let mut obj5 = format!("<< /Length {} >>\nstream\n", page_stream.len()).into_bytes();
    obj5.extend_from_slice(page_stream);
    obj5.extend_from_slice(b"endstream");
    objects.push(obj5); // 5

    let levels = 15usize;
    for level in 0..levels {
        let next_obj_num = 6 + level + 1;
        let body = if level + 1 < levels {
            b"/Sub Do /Sub Do /Sub Do /Sub Do\n".to_vec()
        } else {
            b"BT /F1 12 Tf 72 720 Td (Leaf DAG text) Tj ET\n".to_vec()
        };
        let resources = if level + 1 < levels {
            format!("<< /XObject << /Sub {next_obj_num} 0 R >> >>")
        } else {
            "<< /Font << /F1 4 0 R >> >>".to_string()
        };
        let mut form = format!(
                "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Resources {resources} /Length {} >>\nstream\n",
                body.len()
            )
            .into_bytes();
        form.extend_from_slice(&body);
        form.extend_from_slice(b"endstream");
        objects.push(form);
    }

    let pdf = build_pdf(&objects);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let res = try_extract_pdf(&pdf).map(|_| ());
        let _ = tx.send(res);
    });
    let outcome = rx
        .recv_timeout(std::time::Duration::from_secs(3))
        .expect("Form XObject DAG must abort within visit budget without hanging");
    let err = outcome.expect_err("Form XObject DAG must be rejected before PDFium hangs");
    assert!(
        format!("{err:#}").contains("visit budget"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn form_xobject_precheck_accepts_benign_form_xobject() {
    let form_stream = b"BT /F1 12 Tf 72 720 Td (Stamp) Tj ET\n";
    let mut form_obj = format!(
            "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Resources << /Font << /F1 4 0 R >> >> /Length {} >>\nstream\n",
            form_stream.len()
        )
        .into_bytes();
    form_obj.extend_from_slice(form_stream);
    form_obj.extend_from_slice(b"endstream");
    let page_stream = b"/F0 Do\n";
    let mut contents_obj = format!("<< /Length {} >>\nstream\n", page_stream.len()).into_bytes();
    contents_obj.extend_from_slice(page_stream);
    contents_obj.extend_from_slice(b"endstream");
    let objects: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> /XObject << /F0 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            contents_obj,
            form_obj,
        ];
    let pdf = build_pdf(&objects);
    assert!(matches!(
        check_form_xobject_expansion_budget(&pdf),
        Ok(PrecheckOutcome::Safe)
    ));
}

#[test]
fn form_xobject_precheck_rejects_exponential_dag_and_cycle() {
    let mut objects: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> /XObject << /F0 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        ];
    let page_stream = b"/F0 Do\n";
    let mut obj5 = format!("<< /Length {} >>\nstream\n", page_stream.len()).into_bytes();
    obj5.extend_from_slice(page_stream);
    obj5.extend_from_slice(b"endstream");
    objects.push(obj5);
    let levels = 15usize;
    for level in 0..levels {
        let next_obj_num = 6 + level + 1;
        let body = if level + 1 < levels {
            b"/Sub Do /Sub Do /Sub Do /Sub Do\n".to_vec()
        } else {
            b"BT /F1 12 Tf 72 720 Td (Leaf DAG text) Tj ET\n".to_vec()
        };
        let resources = if level + 1 < levels {
            format!("<< /XObject << /Sub {next_obj_num} 0 R >> >>")
        } else {
            "<< /Font << /F1 4 0 R >> >>".to_string()
        };
        let mut form = format!(
                "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Resources {resources} /Length {} >>\nstream\n",
                body.len()
            )
            .into_bytes();
        form.extend_from_slice(&body);
        form.extend_from_slice(b"endstream");
        objects.push(form);
    }
    let dag_pdf = build_pdf(&objects);
    let dag_err = check_form_xobject_expansion_budget(&dag_pdf).unwrap_err();
    assert!(
        format!("{dag_err:#}").contains("visit budget"),
        "{dag_err:#}"
    );

    let cycle_body = b"/Sub Do\n";
    let mut cycle_form = format!(
            "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Resources << /XObject << /Sub 6 0 R >> >> /Length {} >>\nstream\n",
            cycle_body.len()
        )
        .into_bytes();
    cycle_form.extend_from_slice(cycle_body);
    cycle_form.extend_from_slice(b"endstream");
    let cycle_pdf = build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /F0 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            {
                let mut c = format!("<< /Length {} >>\nstream\n", page_stream.len()).into_bytes();
                c.extend_from_slice(page_stream);
                c.extend_from_slice(b"endstream");
                c
            },
            cycle_form,
        ]);
    let cycle_err = check_form_xobject_expansion_budget(&cycle_pdf).unwrap_err();
    assert!(
        format!("{cycle_err:#}").contains("visit budget"),
        "{cycle_err:#}"
    );
}

#[test]
fn visit_budget_caps_exponential_dag_traversal() {
    fn walk_dag(depth: usize, remaining: &mut usize, visited: &mut usize) {
        if !consume_page_object_visit(remaining) {
            return;
        }
        *visited += 1;
        if depth >= MAX_FORM_DEPTH {
            return;
        }
        for _ in 0..4 {
            walk_dag(depth + 1, remaining, visited);
        }
    }
    let mut remaining = MAX_PAGE_OBJECT_VISITS;
    let mut visited = 0usize;
    walk_dag(0, &mut remaining, &mut visited);
    assert_eq!(visited, MAX_PAGE_OBJECT_VISITS);
    assert_eq!(remaining, 0);
}

#[test]
fn scan_indirect_objects_handles_20k_tiny_non_stream_objects_with_1mib_tail_fast() {
    let mut pdf = Vec::with_capacity(20_000 * 20 + 1_048_576);
    pdf.extend_from_slice(b"%PDF-1.4\n");
    for n in 1..=20_000u32 {
        pdf.extend_from_slice(format!("{n} 0 obj<<>>endobj\n").as_bytes());
    }
    pdf.extend(std::iter::repeat_n(b'%', 1_048_576));

    let t0 = std::time::Instant::now();
    let objects = scan_indirect_objects(&pdf);
    let elapsed = t0.elapsed();
    assert_eq!(objects.len(), 20_000);
    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "scan_indirect_objects took {elapsed:?} on 20k tiny objects + 1 MiB tail"
    );
}

#[test]
fn visit_objects_stops_immediately_when_remaining_visits_reaches_zero() {
    // Case 1: starting with remaining_visits == 0 halts on first item without pulling the rest.
    let mut fetched = 0usize;
    let mut remaining = 0usize;
    let outcome = visit_objects(
        (0..500).map(|i| {
            fetched += 1;
            Ok::<usize, PdfiumError>(i)
        }),
        |_| {
            if !consume_page_object_visit(&mut remaining) {
                return Ok(VisitOutcome::BudgetExceeded);
            }
            Ok(VisitOutcome::Continue)
        },
    )
    .unwrap();
    assert_eq!(outcome, VisitOutcome::BudgetExceeded);
    assert!(outcome.escalates_to_ocr());
    assert_eq!(remaining, 0);
    assert_eq!(
        fetched, 1,
        "must halt immediately without further iterator/FFI calls"
    );

    // Case 2: exhausting mid-iteration halts immediately on the first over-budget item.
    let mut fetched = 0usize;
    let mut remaining = 3usize;
    let outcome = visit_objects(
        (0..500).map(|i| {
            fetched += 1;
            Ok::<usize, PdfiumError>(i)
        }),
        |_| {
            if !consume_page_object_visit(&mut remaining) {
                return Ok(VisitOutcome::BudgetExceeded);
            }
            Ok(VisitOutcome::Continue)
        },
    )
    .unwrap();
    assert_eq!(outcome, VisitOutcome::BudgetExceeded);
    assert!(outcome.escalates_to_ocr());
    assert_eq!(remaining, 0);
    assert_eq!(fetched, 4);
}

#[test]
fn form_depth_cap_stops_traversal_and_escalates_to_ocr() {
    assert_eq!(
        check_form_depth_budget(MAX_FORM_DEPTH - 1),
        VisitOutcome::Continue
    );
    assert_eq!(
        check_form_depth_budget(MAX_FORM_DEPTH),
        VisitOutcome::BudgetExceeded
    );
    assert!(check_form_depth_budget(MAX_FORM_DEPTH).escalates_to_ocr());

    // Simulate nested XObjectForm traversal using visit_objects + check_form_depth_budget:
    // once depth == MAX_FORM_DEPTH is reached, remaining sibling objects must not be fetched.
    fn walk_nested(
        depth: usize,
        remaining: &mut usize,
        fetched: &std::cell::Cell<usize>,
    ) -> Result<VisitOutcome> {
        let siblings = (0..10).map(|idx| {
            fetched.set(fetched.get() + 1);
            Ok::<usize, PdfiumError>(idx)
        });
        visit_objects(siblings, |_| {
            if !consume_page_object_visit(remaining) {
                return Ok(VisitOutcome::BudgetExceeded);
            }
            if check_form_depth_budget(depth) == VisitOutcome::BudgetExceeded {
                return Ok(VisitOutcome::BudgetExceeded);
            }
            walk_nested(depth + 1, remaining, fetched)
        })
    }

    let mut remaining = MAX_PAGE_OBJECT_VISITS;
    let fetched = std::cell::Cell::new(0usize);
    let outcome = walk_nested(0, &mut remaining, &fetched).unwrap();
    assert_eq!(outcome, VisitOutcome::BudgetExceeded);
    assert!(outcome.escalates_to_ocr());
    // Only one child per level (0..=MAX_FORM_DEPTH) is fetched before immediate halt.
    assert_eq!(fetched.get(), MAX_FORM_DEPTH + 1);

    // End-to-end PDFium check when available: linear nested Form XObject chain of depth
    // MAX_FORM_DEPTH + 1 has plenty of text and no images, yet escalates to NeedsOcr.
    if !is_available() {
        return;
    }
    let long_text = "This digital document has ample selectable text exceeding eighty characters on the page while nesting Form XObjects past the recursion limit.";
    assert!(long_text.chars().count() >= OCR_MIN_TEXT_CHARS);
    let levels = MAX_FORM_DEPTH + 2;
    let mut objects: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> /XObject << /F0 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        ];
    let page_stream = format!("BT /F1 10 Tf 36 720 Td ({long_text}) Tj ET\n/F0 Do\n");
    let mut obj5 = format!("<< /Length {} >>\nstream\n", page_stream.len()).into_bytes();
    obj5.extend_from_slice(page_stream.as_bytes());
    obj5.extend_from_slice(b"endstream");
    objects.push(obj5);
    for level in 0..levels {
        let next_obj_num = 6 + level + 1;
        let body = if level + 1 < levels {
            b"/Sub Do\n".to_vec()
        } else {
            b"BT /F1 10 Tf 36 680 Td (Deep leaf) Tj ET\n".to_vec()
        };
        let resources = if level + 1 < levels {
            format!("<< /XObject << /Sub {next_obj_num} 0 R >> >>")
        } else {
            "<< /Font << /F1 4 0 R >> >>".to_string()
        };
        let mut form = format!(
                "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Resources {resources} /Length {} >>\nstream\n",
                body.len()
            )
            .into_bytes();
        form.extend_from_slice(&body);
        form.extend_from_slice(b"endstream");
        objects.push(form);
    }
    let pdf = build_pdf(&objects);
    assert!(matches!(
        try_extract_pdf(&pdf).unwrap(),
        PdfOutcome::NeedsOcr
    ));
}

fn zlib_compress(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn ascii_hex_encode(data: &[u8]) -> Vec<u8> {
    let mut out = String::with_capacity(data.len().saturating_mul(2).saturating_add(1));
    for b in data {
        out.push_str(&format!("{b:02X}"));
    }
    out.push('>');
    out.into_bytes()
}

fn ascii85_encode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for chunk in data.chunks(4) {
        let mut buf = [0u8; 4];
        buf[..chunk.len()].copy_from_slice(chunk);
        let val = u32::from_be_bytes(buf);
        if chunk.len() == 4 && val == 0 {
            out.push(b'z');
            continue;
        }
        let mut rem = val;
        let mut digits = [0u8; 5];
        for slot in digits.iter_mut().rev() {
            *slot = u8::try_from(rem % 85).unwrap().saturating_add(b'!');
            rem /= 85;
        }
        out.extend_from_slice(&digits[..chunk.len().saturating_add(1)]);
    }
    out.extend_from_slice(b"~>");
    out
}

fn build_objstm(entries: &[(u32, &[u8])]) -> Vec<u8> {
    let mut index = Vec::new();
    let mut body = Vec::new();
    for &(obj_num, obj_bytes) in entries {
        index.extend_from_slice(format!("{obj_num} {} ", body.len()).as_bytes());
        body.extend_from_slice(obj_bytes);
        body.push(b'\n');
    }
    let first = index.len();
    index.extend_from_slice(&body);
    let compressed = zlib_compress(&index);
    let mut obj = format!(
        "<< /Type /ObjStm /N {} /First {first} /Filter /FlateDecode /Length {} >>\nstream\n",
        entries.len(),
        compressed.len()
    )
    .into_bytes();
    obj.extend_from_slice(&compressed);
    obj.extend_from_slice(b"\nendstream");
    obj
}

#[test]
fn precheck_rejects_16mib_flate_truncation() {
    assert_eq!(MAX_PRECHECK_INFLATE_BYTES, 16 * 1024 * 1024);
    assert_eq!(MAX_PRECHECK_TOTAL_BYTES, 64 * 1024 * 1024);

    // Direct decode_stream_for_precheck check: payload inflating to >= 16 MiB fails closed.
    let mut padded = vec![b' '; usize::try_from(MAX_PRECHECK_INFLATE_BYTES).unwrap()];
    padded.extend_from_slice(b"/Sub Do /Sub Do /Sub Do /Sub Do\n");
    let compressed = zlib_compress(&padded);
    let err = decode_stream_for_precheck(b"<< /Filter /FlateDecode >>", &compressed).unwrap_err();
    assert!(
        format!("{err:#}").contains("inflation limit"),
        "unexpected error: {err:#}"
    );

    // Exact MAX_PRECHECK_INFLATE_BYTES also fails closed.
    let exact = vec![b' '; usize::try_from(MAX_PRECHECK_INFLATE_BYTES).unwrap()];
    assert!(
        decode_stream_for_precheck(b"<< /Filter /FlateDecode >>", &zlib_compress(&exact)).is_err()
    );

    // Full PDF check: a Form XObject inflating past 16 MiB fails closed.
    let mut form = format!(
            "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Filter /FlateDecode /Resources << /XObject << /Sub 6 0 R >> >> /Length {} >>\nstream\n",
            compressed.len()
        )
        .into_bytes();
    form.extend_from_slice(&compressed);
    form.extend_from_slice(b"\nendstream");
    let page_stream = b"/F0 Do\n";
    let mut contents = format!("<< /Length {} >>\nstream\n", page_stream.len()).into_bytes();
    contents.extend_from_slice(page_stream);
    contents.extend_from_slice(b"endstream");
    let pdf = build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /F0 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            contents,
            form,
        ]);
    let err = check_form_xobject_expansion_budget(&pdf).unwrap_err();
    assert!(
        format!("{err:#}").contains("inflation limit"),
        "unexpected PDF precheck error: {err:#}"
    );
}

#[test]
fn precheck_accepts_1mib_content_stream() {
    let mut page_stream = vec![b' '; 1024 * 1024];
    page_stream.extend_from_slice(b"BT /F1 12 Tf 72 720 Td (Large stream) Tj ET\n");
    let compressed = zlib_compress(&page_stream);
    let mut contents = format!(
        "<< /Filter /FlateDecode /Length {} >>\nstream\n",
        compressed.len()
    )
    .into_bytes();
    contents.extend_from_slice(&compressed);
    contents.extend_from_slice(b"\nendstream");
    let pdf = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        contents,
    ]);
    assert_eq!(
        check_form_xobject_expansion_budget(&pdf).unwrap(),
        PrecheckOutcome::Safe
    );
}

#[test]
fn precheck_rejects_total_decoded_bytes_over_64mib() {
    let chunk = vec![b' '; 14 * 1024 * 1024];
    let compressed = zlib_compress(&chunk);
    let mut stream_obj = format!(
        "<< /Filter /FlateDecode /Length {} >>\nstream\n",
        compressed.len()
    )
    .into_bytes();
    stream_obj.extend_from_slice(&compressed);
    stream_obj.extend_from_slice(b"\nendstream");
    let pdf = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents [5 0 R 6 0 R 7 0 R 8 0 R 9 0 R] >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        stream_obj.clone(),
        stream_obj.clone(),
        stream_obj.clone(),
        stream_obj.clone(),
        stream_obj,
    ]);
    let err = check_form_xobject_expansion_budget(&pdf).unwrap_err();
    assert!(
        format!("{err:#}").contains("total inflation limit"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn precheck_hex_unescapes_and_decodes_ascii_and_chained_filters() {
    let plain = b"/Sub Do /Sub Do\n";
    let compressed = zlib_compress(plain);
    let a85_plain = ascii85_encode(plain);
    let a85_flate = ascii85_encode(&compressed);
    let hex_plain = ascii_hex_encode(plain);
    let hex_flate = ascii_hex_encode(&compressed);
    let double_compressed = zlib_compress(&compressed);

    // Supported single filters (including hex-escaped names).
    assert_eq!(
        decode_stream_for_precheck(b"<< /Filter /Fl#61teDecode >>", &compressed).unwrap(),
        StreamDecode::Decoded(plain.to_vec())
    );
    assert_eq!(
        decode_stream_for_precheck(b"<< /F#69lter [/Fl#61teDecode] >>", &compressed).unwrap(),
        StreamDecode::Decoded(plain.to_vec())
    );
    assert_eq!(
        decode_stream_for_precheck(b"<< /Filter /ASCIIHexDecode >>", &hex_plain).unwrap(),
        StreamDecode::Decoded(plain.to_vec())
    );
    assert_eq!(
        decode_stream_for_precheck(b"<< /Filter /ASCII85Decode >>", &a85_plain).unwrap(),
        StreamDecode::Decoded(plain.to_vec())
    );
    assert_eq!(
        decode_stream_for_precheck(b"<< /Filter /ASCII#38#35Decode >>", &a85_plain).unwrap(),
        StreamDecode::Decoded(plain.to_vec())
    );
    assert_eq!(
        decode_stream_for_precheck(b"<< /Filter [/ASCII85Decode] >>", &a85_plain).unwrap(),
        StreamDecode::Decoded(plain.to_vec())
    );

    // Supported chained filters ending in /FlateDecode.
    assert_eq!(
        decode_stream_for_precheck(b"<< /Filter [/ASCII85Decode /FlateDecode] >>", &a85_flate)
            .unwrap(),
        StreamDecode::Decoded(plain.to_vec())
    );
    assert_eq!(
        decode_stream_for_precheck(b"<< /Filter [/ASCIIHexDecode /FlateDecode] >>", &hex_flate)
            .unwrap(),
        StreamDecode::Decoded(plain.to_vec())
    );
    assert_eq!(
        decode_stream_for_precheck(
            b"<< /Filter [/FlateDecode /FlateDecode] >>",
            &double_compressed
        )
        .unwrap(),
        StreamDecode::Decoded(plain.to_vec())
    );

    // Unsupported filters and indirect /Filter return Undecided.
    for header in [
        b"<< /Filter /LZWDecode >>".as_slice(),
        b"<< /Filter /RunLengthDecode >>".as_slice(),
        b"<< /Filter [/LZWDecode /FlateDecode] >>".as_slice(),
        b"<< /Filter 9 0 R >>".as_slice(),
    ] {
        assert_eq!(
            decode_stream_for_precheck(header, plain).unwrap(),
            StreamDecode::Undecided,
            "expected Undecided for header {}",
            String::from_utf8_lossy(header)
        );
    }

    let page_stream = b"/F0 Do\n";
    let mut contents = format!("<< /Length {} >>\nstream\n", page_stream.len()).into_bytes();
    contents.extend_from_slice(page_stream);
    contents.extend_from_slice(b"endstream");

    // Full PDF precheck catches a Form XObject cycle compressed with /Fl#61teDecode.
    let cycle_compressed = zlib_compress(b"/Sub Do\n");
    let mut cycle_form = format!(
            "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Filter /Fl#61teDecode /Resources << /XObject << /Sub 6 0 R >> >> /Length {} >>\nstream\n",
            cycle_compressed.len()
        )
        .into_bytes();
    cycle_form.extend_from_slice(&cycle_compressed);
    cycle_form.extend_from_slice(b"\nendstream");
    let hex_cycle_pdf = build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /F0 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            contents.clone(),
            cycle_form,
        ]);
    let err = check_form_xobject_expansion_budget(&hex_cycle_pdf).unwrap_err();
    assert!(format!("{err:#}").contains("visit budget"), "{err:#}");

    // Full PDF precheck decodes [/ASCII85Decode /FlateDecode] Form XObjects and catches cycles.
    let cycle_a85_flate = ascii85_encode(&cycle_compressed);
    let mut a85_cycle_form = format!(
            "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Filter [/ASCII85Decode /FlateDecode] /Resources << /XObject << /Sub 6 0 R >> >> /Length {} >>\nstream\n",
            cycle_a85_flate.len()
        )
        .into_bytes();
    a85_cycle_form.extend_from_slice(&cycle_a85_flate);
    a85_cycle_form.extend_from_slice(b"\nendstream");
    let a85_cycle_pdf = build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /F0 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            contents.clone(),
            a85_cycle_form,
        ]);
    let err = check_form_xobject_expansion_budget(&a85_cycle_pdf).unwrap_err();
    assert!(format!("{err:#}").contains("visit budget"), "{err:#}");

    // Full PDF precheck returns Undecided for an LZW-filtered Form XObject.
    let lzw_form = format!(
            "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Filter /LZWDecode /Length {} >>\nstream\n",
            plain.len()
        )
        .into_bytes();
    let mut lzw_form_full = lzw_form;
    lzw_form_full.extend_from_slice(plain);
    lzw_form_full.extend_from_slice(b"\nendstream");
    let lzw_pdf = build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /F0 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            contents.clone(),
            lzw_form_full,
        ]);
    assert_eq!(
        check_form_xobject_expansion_budget(&lzw_pdf).unwrap(),
        PrecheckOutcome::Undecided
    );

    // Benign JPEG Image XObject (/Subtype /Image /Filter /DCTDecode) must still be accepted.
    let jpeg_img = b"<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode /Length 4 >>\nstream\n\xFF\xD8\xFF\xD9\nendstream".to_vec();
    let img_pdf = build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /Im1 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            contents,
            jpeg_img,
        ]);
    assert_eq!(
        check_form_xobject_expansion_budget(&img_pdf).unwrap(),
        PrecheckOutcome::Safe
    );
}

#[test]
fn precheck_applies_visit_budget_to_objstm_resources() {
    // Store the shared /Resources /XObject map in an /ObjStm (obj 21), referenced indirectly by
    // Form XObject 6.
    let levels = 15usize;
    let mut xobj_entries = String::new();
    for level in 1..levels {
        let obj_num = 6 + level;
        xobj_entries.push_str(&format!("/F{level} {obj_num} 0 R "));
    }
    let res_dict = format!("<< /XObject << {xobj_entries}>> >>");
    let objstm = build_objstm(&[(21, res_dict.as_bytes())]);

    let mut objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> /XObject << /F0 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
    ];
    let page_stream = b"/F0 Do\n";
    let mut obj5 = format!("<< /Length {} >>\nstream\n", page_stream.len()).into_bytes();
    obj5.extend_from_slice(page_stream);
    obj5.extend_from_slice(b"endstream");
    objects.push(obj5);

    let root_body = b"/F1 Do /F1 Do /F1 Do /F1 Do\n";
    let mut root_form = format!(
        "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Resources 21 0 R /Length {} >>\nstream\n",
        root_body.len()
    )
    .into_bytes();
    root_form.extend_from_slice(root_body);
    root_form.extend_from_slice(b"endstream");
    objects.push(root_form);

    for level in 1..levels {
        let body = if level + 1 < levels {
            let next = level + 1;
            format!("/F{next} Do /F{next} Do /F{next} Do /F{next} Do\n").into_bytes()
        } else {
            b"BT /F1 12 Tf 72 720 Td (Leaf) Tj ET\n".to_vec()
        };
        let mut form = format!(
            "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Length {} >>\nstream\n",
            body.len()
        )
        .into_bytes();
        form.extend_from_slice(&body);
        form.extend_from_slice(b"endstream");
        objects.push(form);
    }
    objects.push(objstm);

    let dag_pdf = build_pdf(&objects);
    let err = check_form_xobject_expansion_budget(&dag_pdf).unwrap_err();
    assert!(
        format!("{err:#}").contains("visit budget"),
        "expected ObjStm DAG rejection, got: {err:#}"
    );

    // Undecodable /ObjStm (corrupt payload, unsupported filter, bogus /First, nested /ObjStm,
    // comment between /Type and /ObjStm with invalid payload, missing endstream, space after
    // stream keyword, unreadable /Type, duplicate /N or /First) returns PrecheckOutcome::Undecided.
    let nested_objstm = build_objstm(&[(99, b"<< /Type /ObjStm /N 0 /First 0 >>")]);
    for bad_objstm in [
        b"<< /Type /ObjStm /N 1 /First 10 /Filter /FlateDecode /Length 4 >>\nstream\nXXXX\nendstream".to_vec(),
        b"<< /Type /ObjStm /N 1 /First 10 /Filter /LZWDecode /Length 4 >>\nstream\nXXXX\nendstream".to_vec(),
        b"<< /Type /ObjStm /N 1 /First 999 /Length 4 >>\nstream\nXXXX\nendstream".to_vec(),
        b"<< /Type%c\n/ObjStm /N 1 /First 10 /Filter /FlateDecode /Length 4 >>\nstream\nXXXX\nendstream".to_vec(),
        b"<< /Type /ObjStm /N 1 /First 4 /Length 4 >>\nstream\nXXXX".to_vec(),
        b"<< /Type /ObjStm /N 1 /First 4 /Length 4 >>\nstream \nXXXX\nendstream".to_vec(),
        b"<< /Type 9 0 R /N 1 /First 4 /Length 4 >>\nstream\nXXXX\nendstream".to_vec(),
        b"<< /Type /ObjStm /N 1 /N 2 /First 4 /Length 4 >>\nstream\nXXXX\nendstream".to_vec(),
        b"<< /Type /ObjStm /N 1 /First 4 /First 8 /Length 4 >>\nstream\nXXXX\nendstream".to_vec(),
        b"<< /Info (a\nstream\nb) /Type /ObjStm /N 1 /First 4 /Length 4 >>\nstream\nXXXX\nendstream".to_vec(),
        b"<< % stream\n/Type /ObjStm /N 1 /First 4 /Length 4 >>\nstream\nXXXX\nendstream".to_vec(),
        b"<< /Hex <73747265616D> /Type /ObjStm /N 1 /First 4 /Length 4 >>\nstream\nXXXX\nendstream".to_vec(),
        b"<< /Type /ObjStm /N 1 /First 4 /Filter /FlateDecode /DecodeParms << /Predictor 12 /Columns 4 >> /Length 4 >>\nstream\nXXXX\nendstream".to_vec(),
        b"<< /Type 9 0 R /N 1 /First 4 >>".to_vec(),
        b"<< /Type /ObjStm /N 9 0 R /First 4 /Length 4 >>\nstream\nXXXX\nendstream".to_vec(),
        b"<< /Type /ObjStm /N 1 /First 9 0 R /Length 4 >>\nstream\nXXXX\nendstream".to_vec(),
        nested_objstm,
    ] {
        let pdf = build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            b"<< /Length 0 >>\nstream\nendstream".to_vec(),
            bad_objstm.clone(),
        ]);
        assert_eq!(
            check_form_xobject_expansion_budget(&pdf).unwrap(),
            PrecheckOutcome::Undecided,
            "expected Undecided for {}",
            String::from_utf8_lossy(&bad_objstm)
        );
    }

    // Comment between /Type and /ObjStm is parsed like standard whitespace.
    let mut comment_objects = objects.clone();
    if let Some(last) = comment_objects.last_mut() {
        let raw = build_objstm(&[(21, res_dict.as_bytes())]);
        let needle = b"/Type /ObjStm";
        if let Some(pos) = raw.windows(needle.len()).position(|w| w == needle) {
            let mut updated = Vec::with_capacity(raw.len() + 4);
            updated.extend_from_slice(&raw[..pos]);
            updated.extend_from_slice(b"/Type%c\n/ObjStm");
            updated.extend_from_slice(&raw[pos + needle.len()..]);
            *last = updated;
        }
    }
    let comment_dag_pdf = build_pdf(&comment_objects);
    let err = check_form_xobject_expansion_budget(&comment_dag_pdf).unwrap_err();
    assert!(
        format!("{err:#}").contains("visit budget"),
        "expected commented ObjStm DAG rejection, got: {err:#}"
    );
}

#[test]
fn precheck_charges_intermediate_and_partial_stage_bytes_against_total_budget() {
    // Five ObjStm objects with [/FlateDecode /ASCIIHexDecode] whose first stage inflates 14 MiB
    // of whitespace reach MAX_PRECHECK_TOTAL_BYTES.
    let whitespace = vec![b' '; 14 * 1024 * 1024];
    let compressed = zlib_compress(&whitespace);
    let mut chained_objstm = format!(
        "<< /Type /ObjStm /N 1 /First 4 /Filter [/FlateDecode /ASCIIHexDecode] /Length {} >>\nstream\n",
        compressed.len()
    )
    .into_bytes();
    chained_objstm.extend_from_slice(&compressed);
    chained_objstm.extend_from_slice(b"\nendstream");

    let chained_pdf = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 5 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        b"<< /Length 0 >>\nstream\nendstream".to_vec(),
        chained_objstm.clone(),
        chained_objstm.clone(),
        chained_objstm.clone(),
        chained_objstm.clone(),
        chained_objstm,
    ]);
    let err = check_form_xobject_expansion_budget(&chained_pdf).unwrap_err();
    assert!(
        format!("{err:#}").contains("total inflation limit"),
        "expected total inflation limit error for chained stage, got: {err:#}"
    );

    // Five ObjStm objects whose truncated FlateDecode streams inflate 14 MiB before failing
    // count partial output toward MAX_PRECHECK_TOTAL_BYTES.
    let mut truncated = compressed;
    truncated.truncate(truncated.len().saturating_sub(2));
    let mut trunc_objstm = format!(
        "<< /Type /ObjStm /N 1 /First 4 /Filter /FlateDecode /Length {} >>\nstream\n",
        truncated.len()
    )
    .into_bytes();
    trunc_objstm.extend_from_slice(&truncated);
    trunc_objstm.extend_from_slice(b"\nendstream");

    let trunc_pdf = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 5 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        b"<< /Length 0 >>\nstream\nendstream".to_vec(),
        trunc_objstm.clone(),
        trunc_objstm.clone(),
        trunc_objstm.clone(),
        trunc_objstm.clone(),
        trunc_objstm,
    ]);
    let err = check_form_xobject_expansion_budget(&trunc_pdf).unwrap_err();
    assert!(
        format!("{err:#}").contains("total inflation limit"),
        "expected total inflation limit error for partial inflate, got: {err:#}"
    );
}

#[test]
fn precheck_rejects_filter_chain_and_objstm_count_limits() {
    let err = decode_stream_for_precheck(
        b"<< /Filter [/FlateDecode /FlateDecode /FlateDecode /FlateDecode /FlateDecode] >>",
        b"",
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("filter chain exceeds"),
        "unexpected filter chain limit error: {err:#}"
    );

    let err = decode_stream_for_precheck(
        b"<< /Filter [/FlateDecode /FlateDecode /FlateDecode /FlateDecode /LZWDecode] >>",
        b"",
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("filter chain exceeds"),
        "unexpected mixed filter chain limit error: {err:#}"
    );

    let too_many_objstm =
        b"<< /Type /ObjStm /N 100001 /First 0 /Length 0 >>\nstream\nendstream".to_vec();
    let pdf = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 5 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        b"<< /Length 0 >>\nstream\nendstream".to_vec(),
        too_many_objstm,
    ]);
    let err = check_form_xobject_expansion_budget(&pdf).unwrap_err();
    assert!(
        format!("{err:#}").contains("object stream count exceeds"),
        "unexpected ObjStm count limit error: {err:#}"
    );
}

#[test]
fn precheck_propagates_inherited_form_xobject_resources() {
    // Case 1: Parent Form XObject (obj 6) defines /XObject << /F1 7 0 R ... /F14 20 0 R >>;
    // child Form XObjects (objs 7..19) omit /Resources and inherit them across multiple hops.
    let levels = 15usize;
    let mut parent_xobjs = String::new();
    for level in 1..levels {
        let obj_num = 6 + level;
        parent_xobjs.push_str(&format!("/F{level} {obj_num} 0 R "));
    }
    let mut objects: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> /XObject << /F0 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        ];
    let page_stream = b"/F0 Do\n";
    let mut obj5 = format!("<< /Length {} >>\nstream\n", page_stream.len()).into_bytes();
    obj5.extend_from_slice(page_stream);
    obj5.extend_from_slice(b"endstream");
    objects.push(obj5);

    // Obj 6: root Form XObject carrying the shared /Resources /XObject map.
    let root_body = b"/F1 Do /F1 Do /F1 Do /F1 Do\n";
    let mut root_form = format!(
            "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Resources << /XObject << {parent_xobjs}>> >> /Length {} >>\nstream\n",
            root_body.len()
        )
        .into_bytes();
    root_form.extend_from_slice(root_body);
    root_form.extend_from_slice(b"endstream");
    objects.push(root_form);

    // Objs 7..=20: NO /Resources dictionary at all — each inherits from parent Form XObject 6.
    for level in 1..levels {
        let body = if level + 1 < levels {
            let next = level + 1;
            format!("/F{next} Do /F{next} Do /F{next} Do /F{next} Do\n").into_bytes()
        } else {
            b"BT /F1 12 Tf 72 720 Td (Leaf) Tj ET\n".to_vec()
        };
        let mut form = format!(
                "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Length {} >>\nstream\n",
                body.len()
            )
            .into_bytes();
        form.extend_from_slice(&body);
        form.extend_from_slice(b"endstream");
        objects.push(form);
    }

    let inherited_dag_pdf = build_pdf(&objects);
    let err = check_form_xobject_expansion_budget(&inherited_dag_pdf).unwrap_err();
    assert!(
        format!("{err:#}").contains("visit budget"),
        "expected inherited-resources DAG rejection, got: {err:#}"
    );

    // Case 2: Multi-hop inheritance where grandparent (Page 3) defines /Cycle -> 7,
    // parent Form (obj 6) only defines /Child -> 7, and Child (obj 7) invokes /Root -> 6.
    let form6_body = b"/Child Do\n";
    let mut form6 = format!(
            "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Resources << /XObject << /Child 7 0 R >> >> /Length {} >>\nstream\n",
            form6_body.len()
        )
        .into_bytes();
    form6.extend_from_slice(form6_body);
    form6.extend_from_slice(b"endstream");
    let form7_body = b"/Root Do\n";
    let mut form7 = format!(
        "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Length {} >>\nstream\n",
        form7_body.len()
    )
    .into_bytes();
    form7.extend_from_slice(form7_body);
    form7.extend_from_slice(b"endstream");
    let page_contents = b"/Root Do\n";
    let mut obj5_cycle = format!("<< /Length {} >>\nstream\n", page_contents.len()).into_bytes();
    obj5_cycle.extend_from_slice(page_contents);
    obj5_cycle.extend_from_slice(b"endstream");
    let multihop_cycle_pdf = build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /Root 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            obj5_cycle,
            form6,
            form7,
        ]);
    let err = check_form_xobject_expansion_budget(&multihop_cycle_pdf).unwrap_err();
    assert!(
        format!("{err:#}").contains("visit budget"),
        "expected multi-hop inherited cycle rejection, got: {err:#}"
    );
}

#[test]
fn parse_xobject_entries_handles_50k_unclosed_dicts_linearly() {
    let mut input = b"/XObject << ".repeat(50_000);
    input.extend_from_slice(b"/XObject << /F0 6 0 R >>");

    let t0 = std::time::Instant::now();
    let (inline, indirect) = parse_xobject_entries(&input);
    let elapsed = t0.elapsed();
    assert_eq!(inline, vec![(b"F0".to_vec(), 6)]);
    assert!(indirect.is_empty());
    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "parse_xobject_entries took {elapsed:?} on 50k unclosed /XObject <<"
    );
}

#[test]
fn precheck_scanners_handle_comments_and_ref_array_whitespace_linearly() {
    let repeated_comment = b"/a%".repeat(256 * 1024 / 3);
    let mut dict_obj = b"<< ".to_vec();
    dict_obj.extend_from_slice(&repeated_comment);
    dict_obj.extend_from_slice(b"\n >>");
    let mut stream_obj = format!("<< /Length {} >>\nstream\n", repeated_comment.len()).into_bytes();
    stream_obj.extend_from_slice(&repeated_comment);
    stream_obj.extend_from_slice(b"\nendstream");
    let comment_pdf = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>".to_vec(),
        dict_obj,
        stream_obj,
    ]);
    let t0 = std::time::Instant::now();
    let res = check_form_xobject_expansion_budget(&comment_pdf).unwrap();
    let comment_elapsed = t0.elapsed();
    assert_eq!(res, PrecheckOutcome::Safe);
    assert!(
        comment_elapsed < std::time::Duration::from_secs(1),
        "repeated /a% precheck took {comment_elapsed:?}"
    );
    eprintln!("repeated /a% (256 KiB) precheck elapsed: {comment_elapsed:?}");

    let mut ws_array = vec![b' '; 128 * 1024];
    ws_array.extend_from_slice(b"% c\n");
    ws_array.extend(std::iter::repeat_n(b' ', 128 * 1024));
    let mut arr_obj = b"[ ".to_vec();
    arr_obj.extend_from_slice(&ws_array);
    arr_obj.extend_from_slice(b"5 0 R ]");
    let mut page_obj = b"<< /Type /Page /Parent 2 0 R /Contents [ ".to_vec();
    page_obj.extend_from_slice(&ws_array);
    page_obj.extend_from_slice(b"5 0 R ] >>");
    let pdf = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        page_obj,
        arr_obj,
        b"<< /Length 0 >>\nstream\nendstream".to_vec(),
    ]);
    let t1 = std::time::Instant::now();
    let pdf_res = check_form_xobject_expansion_budget(&pdf).unwrap();
    let pdf_elapsed = t1.elapsed();
    assert_eq!(pdf_res, PrecheckOutcome::Safe);
    assert!(
        pdf_elapsed < std::time::Duration::from_secs(1),
        "whitespace ref array precheck took {pdf_elapsed:?}"
    );
    eprintln!("whitespace/comment ref array (256 KiB) precheck elapsed: {pdf_elapsed:?}");

    assert_eq!(
        decode_stream_for_precheck(
            b"<< /Filter /FlateDecode /DecodeParms << /Predictor 12 /Columns 4 >> >>",
            b"XXXX"
        )
        .unwrap(),
        StreamDecode::Undecided
    );
}

#[test]
fn precheck_handles_strings_percent_objstm_and_edge_cases() {
    // Percent inside a literal string in content stream does not hide trailing Do operators.
    let levels = 15usize;
    let mut xobj_entries = String::new();
    for level in 1..levels {
        let obj_num = 6 + level;
        xobj_entries.push_str(&format!("/F{level} {obj_num} 0 R "));
    }
    let mut objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!(
            "<< /Type /Page /Parent 2 0 R /X (%) /Resources << /XObject << /F0 6 0 R {xobj_entries}>> >> /Contents 5 0 R >>"
        )
        .into_bytes(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
    ];
    let page_stream = b"/F0 Do\n";
    let mut obj5 = format!("<< /Length {} >>\nstream\n", page_stream.len()).into_bytes();
    obj5.extend_from_slice(page_stream);
    obj5.extend_from_slice(b"endstream");
    objects.push(obj5);

    let root_body = b"BT (100%) Tj ET /F1 Do /F1 Do /F1 Do\n";
    let mut root_form = format!(
        "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Length {} >>\nstream\n",
        root_body.len()
    )
    .into_bytes();
    root_form.extend_from_slice(root_body);
    root_form.extend_from_slice(b"endstream");
    objects.push(root_form);

    for level in 1..levels {
        let body = if level + 1 < levels {
            let next = level + 1;
            format!("BT (100%) Tj ET /F{next} Do /F{next} Do /F{next} Do\n").into_bytes()
        } else {
            b"BT /F1 12 Tf 72 720 Td (Leaf) Tj ET\n".to_vec()
        };
        let mut form = format!(
            "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Length {} >>\nstream\n",
            body.len()
        )
        .into_bytes();
        form.extend_from_slice(&body);
        form.extend_from_slice(b"endstream");
        objects.push(form);
    }

    let pct_pdf = build_pdf(&objects);
    let t_pct = std::time::Instant::now();
    let err = check_form_xobject_expansion_budget(&pct_pdf).unwrap_err();
    let pct_elapsed = t_pct.elapsed();
    assert!(
        format!("{err:#}").contains("visit budget"),
        "expected visit budget error with literal string percent, got: {err:#}"
    );
    eprintln!("literal string (100%) precheck elapsed: {pct_elapsed:?}");

    // Comment containing ']' inside /Contents array must not truncate later references.
    let mut bracket_comment_objects = objects.clone();
    bracket_comment_objects[2] = format!(
        "<< /Type /Page /Parent 2 0 R /Resources << /XObject << /F0 6 0 R {xobj_entries}>> >> /Contents [ % ]\n 5 0 R ] >>"
    )
    .into_bytes();
    let bracket_comment_pdf = build_pdf(&bracket_comment_objects);
    let err = check_form_xobject_expansion_budget(&bracket_comment_pdf).unwrap_err();
    assert!(
        format!("{err:#}").contains("visit budget"),
        "expected visit budget error with commented bracket, got: {err:#}"
    );

    // /Type as a value followed by /Type /ObjStm must be recognized as an ObjStm.
    let type_as_val = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        b"<< /Length 0 >>\nstream\nendstream".to_vec(),
        b"<< /K /Type /Type /ObjStm /N 1 /First 4 /Length 4 >>\nstream\nXXXX\nendstream".to_vec(),
    ]);
    assert_eq!(
        check_form_xobject_expansion_budget(&type_as_val).unwrap(),
        PrecheckOutcome::Undecided
    );

    // 'endobj' inside a literal string before /Type /ObjStm must not truncate the object.
    let endobj_in_str = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        b"<< /Length 0 >>\nstream\nendstream".to_vec(),
        b"<< /X (endobj) /Type /ObjStm /N 1 /First 4 /Length 4 >>\nstream\nXXXX\nendstream"
            .to_vec(),
    ]);
    assert_eq!(
        check_form_xobject_expansion_budget(&endobj_in_str).unwrap(),
        PrecheckOutcome::Undecided
    );

    // Hex string containing '(' must not mask a following /Filter.
    assert_eq!(
        decode_stream_for_precheck(b"<< /X <(> /Filter /LZWDecode >>", b"XXXX").unwrap(),
        StreamDecode::Undecided
    );

    // Repeated unclosed dict objects scan linearly.
    let unclosed = b"1 0 obj<<endobj ".repeat(10_000);
    let t_unclosed = std::time::Instant::now();
    let scanned = scan_indirect_objects(&unclosed);
    let unclosed_elapsed = t_unclosed.elapsed();
    assert_eq!(scanned.len(), 10_000);
    assert!(
        unclosed_elapsed < std::time::Duration::from_secs(1),
        "10k unclosed dict scan took {unclosed_elapsed:?}"
    );
    eprintln!("10k 1 0 obj<<endobj scan elapsed: {unclosed_elapsed:?}");

    // Long run of digits in a reference array scans linearly.
    let zeros = vec![b'0'; 256 * 1024];
    let mut zero_page = b"<< /Type /Page /Parent 2 0 R /Contents [ ".to_vec();
    zero_page.extend_from_slice(&zeros);
    zero_page.extend_from_slice(b" 5 0 R ] >>");
    let zero_pdf = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        zero_page,
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        b"<< /Length 0 >>\nstream\nendstream".to_vec(),
    ]);
    let t_zeros = std::time::Instant::now();
    assert_eq!(
        check_form_xobject_expansion_budget(&zero_pdf).unwrap(),
        PrecheckOutcome::Safe
    );
    let zeros_elapsed = t_zeros.elapsed();
    assert!(
        zeros_elapsed < std::time::Duration::from_secs(1),
        "256 KiB zero run precheck took {zeros_elapsed:?}"
    );
    eprintln!("256 KiB zero run ref array precheck elapsed: {zeros_elapsed:?}");

    // Outlines with indirect /First (and non-ObjStm dicts with indirect /N) stay Safe.
    let outlines_pdf = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R /Outlines 6 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        b"<< /Length 0 >>\nstream\nendstream".to_vec(),
        b"<< /Type /Outlines /First 12 0 R /Last 20 0 R >>".to_vec(),
        b"<< /Type /Bead /N 13 0 R /V 14 0 R >>".to_vec(),
    ]);
    assert_eq!(
        check_form_xobject_expansion_budget(&outlines_pdf).unwrap(),
        PrecheckOutcome::Safe
    );

    // Literal string containing '%' before a Form XObject Do must still count the Do.
    let pct_str_cycle = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /F1 6 0 R >> >> /Contents 5 0 R >>"
            .to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        b"<< /Length 16 >>\nstream\n(/X %) Tj /F1 Do\nendstream".to_vec(),
        b"<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Resources << /XObject << /F1 6 0 R >> >> /Length 7 >>\nstream\n/F1 Do\nendstream"
            .to_vec(),
    ]);
    assert!(
        check_form_xobject_expansion_budget(&pct_str_cycle).is_err(),
        "expected cycle after literal string containing '%' to be rejected"
    );

    // Comment between name and Do must still count the Do.
    let comment_before_do = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /F1 6 0 R >> >> /Contents 5 0 R >>"
            .to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        b"<< /Length 10 >>\nstream\n/F1%c\nDo\nendstream".to_vec(),
        b"<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Resources << /XObject << /F1 6 0 R >> >> /Length 7 >>\nstream\n/F1 Do\nendstream"
            .to_vec(),
    ]);
    assert!(
        check_form_xobject_expansion_budget(&comment_before_do).is_err(),
        "expected cycle with comment between name and Do to be rejected"
    );

    // Repeated '/A%' without newline scans linearly in count_do_invocations.
    let pct_repeat = b"/A%".repeat(85 * 1024);
    let mut pct_stream = format!("<< /Length {} >>\nstream\n", pct_repeat.len()).into_bytes();
    pct_stream.extend_from_slice(&pct_repeat);
    pct_stream.extend_from_slice(b"\nendstream");
    let pct_pdf = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        pct_stream,
    ]);
    let t_pct = std::time::Instant::now();
    assert_eq!(
        check_form_xobject_expansion_budget(&pct_pdf).unwrap(),
        PrecheckOutcome::Safe
    );
    let pct_elapsed = t_pct.elapsed();
    assert!(
        pct_elapsed < std::time::Duration::from_secs(1),
        "256 KiB /A% stream precheck took {pct_elapsed:?}"
    );
    eprintln!("256 KiB /A% stream precheck elapsed: {pct_elapsed:?}");

    // Unclosed '<<' whose matching '>>' sits in a later object must not silently swallow objects.
    let swallowed_objs = b"%PDF-1.4\n\
1 0 obj << endobj\n\
2 0 obj << /Type /Catalog /Pages 3 0 R >> endobj\n\
3 0 obj << /Type /Pages /Kids [] /Count 0 >> endobj\n\
9 0 obj >> endobj\n";
    assert_eq!(
        check_form_xobject_expansion_budget(swallowed_objs).unwrap(),
        PrecheckOutcome::Undecided
    );

    // Literal string containing '>>' inside /XObject dict must not hide later entries.
    let (inline_xobjs, _) = parse_xobject_entries(b"<< /XObject << /X (>>) /Fm 5 0 R >> >>");
    assert_eq!(inline_xobjs, vec![(b"Fm".to_vec(), 5)]);

    // Repeated 'stream' without 'endstream' scans linearly.
    let no_endstream = b"1 0 obj stream\nendobj ".repeat(10_000);
    let t_no_es = std::time::Instant::now();
    let scanned_no_es = scan_indirect_objects(&no_endstream);
    let no_es_elapsed = t_no_es.elapsed();
    assert_eq!(scanned_no_es.len(), 10_000);
    assert!(
        no_es_elapsed < std::time::Duration::from_secs(1),
        "10k stream-without-endstream scan took {no_es_elapsed:?}"
    );
    eprintln!("10k stream-without-endstream scan elapsed: {no_es_elapsed:?}");

    // Literal string containing '%' followed by '/F1 Do' and a trailing 'Do' must still detect cycle.
    let pct_str_trailing_do_cycle = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /F1 6 0 R >> >> /Contents 5 0 R >>"
            .to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        b"<< /Length 19 >>\nstream\n(/X %) Tj /F1 Do\nDo\nendstream".to_vec(),
        b"<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Resources << /XObject << /F1 6 0 R >> >> /Length 7 >>\nstream\n/F1 Do\nendstream"
            .to_vec(),
    ]);
    let t_pct_trailing = std::time::Instant::now();
    assert!(
        check_form_xobject_expansion_budget(&pct_str_trailing_do_cycle).is_err(),
        "expected cycle in '(/X %) Tj /F1 Do\\nDo' to be rejected"
    );
    eprintln!(
        "pct_str_trailing_do_cycle elapsed: {:?}",
        t_pct_trailing.elapsed()
    );

    // Repeated '%/A\n' scans linearly in count_do_invocations.
    let pct_nl_repeat = b"%/A\n".repeat(20_000);
    let mut pct_nl_stream = format!("<< /Length {} >>\nstream\n", pct_nl_repeat.len()).into_bytes();
    pct_nl_stream.extend_from_slice(&pct_nl_repeat);
    pct_nl_stream.extend_from_slice(b"\nendstream");
    let pct_nl_pdf = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        pct_nl_stream,
    ]);
    let t_pct_nl = std::time::Instant::now();
    assert_eq!(
        check_form_xobject_expansion_budget(&pct_nl_pdf).unwrap(),
        PrecheckOutcome::Safe
    );
    let pct_nl_elapsed = t_pct_nl.elapsed();
    assert!(
        pct_nl_elapsed < std::time::Duration::from_secs(1),
        "20k %/A\\n stream precheck took {pct_nl_elapsed:?}"
    );
    eprintln!("20k %/A\\n stream precheck elapsed: {pct_nl_elapsed:?}");

    // Repeated '1 0 obj%endobj ' scans linearly in scan_indirect_objects.
    let pct_endobj = b"1 0 obj%endobj ".repeat(10_000);
    let t_pct_endobj = std::time::Instant::now();
    let scanned_pct_endobj = scan_indirect_objects(&pct_endobj);
    let pct_endobj_elapsed = t_pct_endobj.elapsed();
    assert_eq!(scanned_pct_endobj.len(), 10_000);
    assert!(
        pct_endobj_elapsed < std::time::Duration::from_secs(1),
        "10k obj%endobj scan took {pct_endobj_elapsed:?}"
    );
    eprintln!("10k obj%endobj scan elapsed: {pct_endobj_elapsed:?}");
}

#[test]
#[ignore = "microbenchmark: set FOOTNOTE_RUN_BENCHES=1 to run"]
fn bench_pdf_extraction() {
    if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none() {
        return;
    }
    let text_layer = include_bytes!("../../../../tests/fixtures/text-layer.pdf").to_vec();
    let french = french_winansi_pdf();
    let rotated = rotated_form_xobject_pdf();
    let long_prose = "This digital academic document contains ample selectable text exceeding eighty characters on the page plus a small decorative logo.";
    let small_logo = pdf_with_text_and_image(long_prose, 100, 100);
    let encrypted = encrypted_password_pdf();
    let malformed = b"%PDF-1.4\ntruncated garbage".to_vec();
    let watermark_scan = pdf_with_text_and_image("Scanned watermark 2026!", 500, 600);

    let cases: &[(&str, &[u8], usize, usize)] = &[
        ("text-layer.pdf", &text_layer, 2, 15),
        ("french_diacritics", &french, 2, 15),
        ("rotate90_form_xobject", &rotated, 2, 15),
        ("digital_small_logo (<25%)", &small_logo, 2, 15),
        ("encrypted_fail_closed", &encrypted, 1, 5),
        ("malformed_fail_closed", &malformed, 1, 5),
        ("watermark_scan_ocr (23 chars)", &watermark_scan, 1, 2),
    ];

    let mode = if is_available() {
        "native-pdfium-v1"
    } else {
        "python-fallback"
    };
    println!("mode={mode}");
    for &(name, data, warmup, runs) in cases {
        let mut times_ms = Vec::with_capacity(runs);
        let mut last_tag = String::new();
        for i in 0..(warmup + runs) {
            let t0 = std::time::Instant::now();
            let res = crate::extract::extract(data, "pdf");
            let dt_ms = t0.elapsed().as_secs_f64() * 1000.0;
            last_tag = match &res {
                Ok(ex) => format!("ok:{}:{}", ex.status, ex.extractor),
                Err(e) => format!("err:{e}"),
            };
            if i >= warmup {
                times_ms.push(dt_ms);
            }
        }
        times_ms.sort_by(|a, b| a.total_cmp(b));
        let p50 = times_ms[times_ms.len() / 2];
        println!("{name:<30} | p50={p50:8.3} ms | {last_tag}");
    }
}

#[test]
fn precheck_missing_endobj_returns_undecided() {
    let cases: &[&[u8]] = &[
        b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\n",
        b"%PDF-1.4\n1 0 obj\n<< /Title (endobj) >>\n",
        b"%PDF-1.4\n1 0 obj\n<< /Length 4 >>\nstream\nabcd\nendstream\n",
    ];
    for bytes in cases {
        assert_eq!(
            precheck::check_form_xobject_expansion_budget(bytes).unwrap(),
            precheck::PrecheckOutcome::Undecided
        );
    }
}

#[test]
fn precheck_stream_keyword_followed_by_space_returns_undecided() {
    for sep in [&b" \n"[..], &b" \r\n"[..]] {
        let mut obj = b"<< /Length 4 >>\nstream".to_vec();
        obj.extend_from_slice(sep);
        obj.extend_from_slice(b"q\nQ\nendstream");
        let pdf = build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>".to_vec(),
            obj,
        ]);
        assert_eq!(
            precheck::check_form_xobject_expansion_budget(&pdf).unwrap(),
            precheck::PrecheckOutcome::Undecided
        );
    }
}

#[test]
fn precheck_dedups_and_caps_indirect_content_owner_expansion() {
    // Duplicate refs: 600 repeated owner refs x 600 repeated array refs deduplicate to 1 pair -> Safe.
    let dup_objs = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!(
            "<< /Type /Page /Parent 2 0 R /Contents [{}] >>",
            "4 0 R ".repeat(600)
        )
        .into_bytes(),
        format!("[{}]", "5 0 R ".repeat(600)).into_bytes(),
        b"<< /Length 3 >>\nstream\nq Q\nendstream".to_vec(),
    ];
    let dup_pdf = build_pdf(&dup_objs);
    assert_eq!(
        precheck::check_form_xobject_expansion_budget(&dup_pdf).unwrap(),
        precheck::PrecheckOutcome::Safe
    );

    // Unique Cartesian product: 600 pages x 600 streams = 360_000 pairs (> 250_000 cap) -> Undecided.
    let mut objs = vec![b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()];
    let mut kids = String::new();
    for i in 0..600u32 {
        kids.push_str(&format!("{} 0 R ", 3 + i));
    }
    objs.push(format!("<< /Type /Pages /Kids [{kids}] /Count 600 >>").into_bytes());
    let array_obj = 3 + 600;
    for _ in 0..600u32 {
        objs.push(
            format!("<< /Type /Page /Parent 2 0 R /Contents {array_obj} 0 R >>").into_bytes(),
        );
    }
    let mut arr = String::from("[");
    for i in 0..600u32 {
        arr.push_str(&format!("{} 0 R ", array_obj + 1 + i));
    }
    arr.push(']');
    objs.push(arr.into_bytes());
    for _ in 0..600u32 {
        objs.push(b"<< /Length 3 >>\nstream\nq Q\nendstream".to_vec());
    }
    let dense_pdf = build_pdf(&objs);
    assert_eq!(
        precheck::check_form_xobject_expansion_budget(&dense_pdf).unwrap(),
        precheck::PrecheckOutcome::Undecided
    );
}

#[test]
fn precheck_preserves_repeated_contents_multiplicity_for_form_xobjects() {
    let build_repeated_form_pdf = |outer_repeats: usize, inner_repeats: usize| {
        let content_stream = b"/Fm0 Do";
        let form_stream = b"q Q";
        build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            format!(
                "<< /Type /Page /Parent 2 0 R /Resources << /XObject << /Fm0 6 0 R >> >> /Contents [{}] >>",
                "4 0 R ".repeat(outer_repeats)
            )
            .into_bytes(),
            format!("[{}]", "5 0 R ".repeat(inner_repeats)).into_bytes(),
            format!(
                "<< /Length {} >>\nstream\n/Fm0 Do\nendstream",
                content_stream.len()
            )
            .into_bytes(),
            format!(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 10 10] /Length {} >>\nstream\nq Q\nendstream",
                form_stream.len()
            )
            .into_bytes(),
        ])
    };

    // 50 x 50 = 2_500 Form invocations (+ 1 root) <= MAX_PAGE_OBJECT_VISITS -> Safe.
    let under_budget = build_repeated_form_pdf(50, 50);
    assert_eq!(
        precheck::check_form_xobject_expansion_budget(&under_budget).unwrap(),
        precheck::PrecheckOutcome::Safe
    );

    // 120 x 120 = 14_400 Form invocations (> MAX_PAGE_OBJECT_VISITS) -> Err.
    let over_budget = build_repeated_form_pdf(120, 120);
    let err = precheck::check_form_xobject_expansion_budget(&over_budget)
        .expect_err("repeated /Contents invoking Form XObject past visit budget must fail");
    assert!(
        err.to_string().contains("exceeds visit budget"),
        "unexpected error: {err}"
    );
}

#[test]
fn precheck_preserves_repeated_contents_multiplicity_with_local_xobject_map() {
    let build_local_map_pdf = |outer_repeats: usize, inner_repeats: usize| {
        let content_stream = b"/Fm0 Do";
        let form_stream = b"q Q";
        build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            format!(
                "<< /Type /Page /Parent 2 0 R /Contents [{}] >>",
                "4 0 R ".repeat(outer_repeats)
            )
            .into_bytes(),
            format!("[{}]", "5 0 R ".repeat(inner_repeats)).into_bytes(),
            format!(
                "<< /Resources << /XObject << /Fm0 6 0 R >> >> /Length {} >>\nstream\n/Fm0 Do\nendstream",
                content_stream.len()
            )
            .into_bytes(),
            format!(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 10 10] /Length {} >>\nstream\nq Q\nendstream",
                form_stream.len()
            )
            .into_bytes(),
        ])
    };

    // 50 x 50 = 2_500 Form invocations (+ 1 root) <= MAX_PAGE_OBJECT_VISITS -> Safe.
    let under_budget = build_local_map_pdf(50, 50);
    assert_eq!(
        precheck::check_form_xobject_expansion_budget(&under_budget).unwrap(),
        precheck::PrecheckOutcome::Safe
    );

    // 120 x 120 = 14_400 Form invocations (> MAX_PAGE_OBJECT_VISITS) -> Err.
    let over_budget = build_local_map_pdf(120, 120);
    let err = precheck::check_form_xobject_expansion_budget(&over_budget).expect_err(
        "repeated /Contents with local /XObject map invoking Form XObject past visit budget must fail",
    );
    assert!(
        err.to_string().contains("exceeds visit budget"),
        "unexpected error: {err}"
    );
}

#[test]
fn precheck_caps_direct_local_xobject_edge_expansion() {
    // 600 pages sharing a content stream with 450 distinct local XObjects = 270_000 edges
    // (> 250_000 MAX_CONTENT_OWNER_PAIRS) without using indirect /Contents arrays -> Undecided.
    const OWNER_COUNT: u32 = 600;
    const TARGET_COUNT: u32 = 450;

    let mut objs = vec![b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()];
    let mut kids = String::new();
    for i in 0..OWNER_COUNT {
        kids.push_str(&format!("{} 0 R ", 3 + i));
    }
    objs.push(format!("<< /Type /Pages /Kids [{kids}] /Count {OWNER_COUNT} >>").into_bytes());

    let content_obj = 3 + OWNER_COUNT;
    for _ in 0..OWNER_COUNT {
        objs.push(
            format!("<< /Type /Page /Parent 2 0 R /Contents {content_obj} 0 R >>").into_bytes(),
        );
    }

    let mut xobj_dict = String::new();
    let mut body = String::new();
    for i in 0..TARGET_COUNT {
        xobj_dict.push_str(&format!("/F{i} {} 0 R ", content_obj + 1 + i));
        body.push_str(&format!("/F{i} Do "));
    }
    objs.push(
        format!(
            "<< /Resources << /XObject << {xobj_dict}>> >> /Length {} >>\nstream\n{body}\nendstream",
            body.len()
        )
        .into_bytes(),
    );

    for _ in 0..TARGET_COUNT {
        objs.push(
            b"<< /Type /XObject /Subtype /Form /BBox [0 0 10 10] /Length 3 >>\nstream\nq Q\nendstream"
                .to_vec(),
        );
    }

    let pdf = build_pdf(&objs);
    assert_eq!(
        precheck::check_form_xobject_expansion_budget(&pdf).unwrap(),
        precheck::PrecheckOutcome::Undecided
    );
}
