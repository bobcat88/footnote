use super::ooxml::*;
use super::sheets::*;
use super::*;
use calamine::{Data, DataRef, Reader, Xlsx};
use std::io::Cursor;

#[test]
fn attr_value_unescapes_xml_entities() {
    let e = quick_xml::events::BytesStart::from_content(
        r#"a name="Q&amp;A &quot;x&quot; &lt;1&gt;""#,
        1,
    );
    assert_eq!(attr_value(&e, "name").as_deref(), Some(r#"Q&A "x" <1>"#));
}
use std::io::Write;
use zip::write::SimpleFileOptions;

#[test]
fn xlsx_cell_view_formats_data_and_data_ref_identically() {
    use calamine::{CellErrorType, ExcelDateTime, ExcelDateTimeType};
    let dt = ExcelDateTime::new(45000.5, ExcelDateTimeType::DateTime, false);
    let pairs: Vec<(Data, DataRef<'static>)> = vec![
        (Data::Empty, DataRef::Empty),
        (
            Data::String("  hi  ".into()),
            DataRef::String("  hi  ".into()),
        ),
        (Data::String(" 	 ".into()), DataRef::String(" 	 ".into())),
        (
            Data::String(" shared ".into()),
            DataRef::SharedString(" shared "),
        ),
        (Data::String("   ".into()), DataRef::SharedString("   ")),
        (
            Data::DateTimeIso(" 2024-01-02T03:04:05 ".into()),
            DataRef::DateTimeIso(" 2024-01-02T03:04:05 ".into()),
        ),
        (
            Data::DurationIso(" PT1H ".into()),
            DataRef::DurationIso(" PT1H ".into()),
        ),
        (Data::Float(42.0), DataRef::Float(42.0)),
        (Data::Float(-7.0), DataRef::Float(-7.0)),
        (Data::Float(3.25), DataRef::Float(3.25)),
        (Data::Float(1e15), DataRef::Float(1e15)),
        (Data::Float(2.5e16), DataRef::Float(2.5e16)),
        (Data::Int(-12), DataRef::Int(-12)),
        (Data::Bool(true), DataRef::Bool(true)),
        (Data::Bool(false), DataRef::Bool(false)),
        (Data::DateTime(dt), DataRef::DateTime(dt)),
        (
            Data::Error(CellErrorType::Div0),
            DataRef::Error(CellErrorType::Div0),
        ),
    ];
    let expected = [
        "",
        "hi",
        "",
        "shared",
        "",
        "2024-01-02T03:04:05",
        "PT1H",
        "42",
        "-7",
        "3.25",
        "1000000000000000",
        "25000000000000000",
        "-12",
        "true",
        "false",
    ];
    for (i, (data, data_ref)) in pairs.iter().enumerate() {
        assert_eq!(
            is_cell_empty(data),
            is_cell_empty(data_ref),
            "empty mismatch at {i}"
        );
        let mut a = String::new();
        let mut b = String::new();
        write_formatted_cell(data, &mut a);
        write_formatted_cell(data_ref, &mut b);
        assert_eq!(a, b, "format mismatch at {i}");
        if let Some(want) = expected.get(i) {
            assert_eq!(a, *want, "unexpected output at {i}");
            assert_eq!(is_cell_empty(data), want.is_empty(), "empty flag at {i}");
        } else {
            assert!(!a.is_empty(), "non-empty output expected at {i}");
            assert!(!is_cell_empty(data));
        }
    }
}

fn build_zip(entries: &[(&str, &str)]) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut buf);
        let opts = SimpleFileOptions::default();
        for (name, content) in entries {
            zw.start_file(*name, opts).unwrap();
            zw.write_all(content.as_bytes()).unwrap();
        }
        zw.finish().unwrap();
    }
    buf.into_inner()
}

pub(crate) fn sample_docx_bytes() -> Vec<u8> {
    let doc_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p>
      <w:pPr><w:pStyle w:val="Heading1"/></w:pPr>
      <w:r><w:t>Architecture &amp; Sécurité</w:t></w:r>
    </w:p>
    <w:p>
      <w:pPr><w:pStyle w:val="Heading2"/></w:pPr>
      <w:r><w:t>Résumé exécutif</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:t>Évaluation complète : à bientôt, œuvre, garçon, Noël, déjà vu.</w:t></w:r>
    </w:p>
    <w:tbl>
      <w:tr>
        <w:tc><w:p><w:r><w:t>Composant</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>Latence p95</w:t></w:r></w:p></w:tc>
      </w:tr>
      <w:tr>
        <w:tc><w:p><w:r><w:t>Tantivy</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>3.0 ms</w:t></w:r></w:p></w:tc>
      </w:tr>
    </w:tbl>
  </w:body>
</w:document>"#;
    build_zip(&[("word/document.xml", doc_xml)])
}

pub(crate) fn sample_pptx_bytes() -> Vec<u8> {
    let slide1 = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
  <p:cSld><p:spTree>
    <p:sp>
      <p:nvSpPr><p:cNvPr id="2" name="Title"/><p:cNvSpPr/><p:nvPr><p:ph type="ctrTitle"/></p:nvPr></p:nvSpPr>
      <p:txBody><a:p><a:r><a:t>Présentation Produit</a:t></a:r></a:p></p:txBody>
    </p:sp>
    <p:sp>
      <p:nvSpPr><p:cNvPr id="3" name="Body"/><p:cNvSpPr/><p:nvPr><p:ph type="body"/></p:nvPr></p:nvSpPr>
      <p:txBody><a:p><a:r><a:t>Déploiement local sans dépendance Python.</a:t></a:r></a:p></p:txBody>
    </p:sp>
    <p:graphicFrame><a:graphic><a:graphicData><a:tbl>
      <a:tr>
        <a:tc><a:txBody><a:p><a:r><a:t>Format</a:t></a:r></a:p></a:txBody></a:tc>
        <a:tc><a:txBody><a:p><a:r><a:t>Moteur</a:t></a:r></a:p></a:txBody></a:tc>
      </a:tr>
      <a:tr>
        <a:tc><a:txBody><a:p><a:r><a:t>PPTX</a:t></a:r></a:p></a:txBody></a:tc>
        <a:tc><a:txBody><a:p><a:r><a:t>quick-xml</a:t></a:r></a:p></a:txBody></a:tc>
      </a:tr>
    </a:tbl></a:graphicData></a:graphic></p:graphicFrame>
  </p:spTree></p:cSld>
</p:sld>"#;
    let notes1 = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:notes xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
  <p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Note orateur : vérifier les accents français.</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld>
</p:notes>"#;
    let slide2 = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
  <p:cSld><p:spTree>
    <p:sp>
      <p:nvSpPr><p:cNvPr id="2" name="Title"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
      <p:txBody><a:p><a:r><a:t>Résultats Clés</a:t></a:r></a:p></p:txBody>
    </p:sp>
    <p:sp>
      <p:nvSpPr><p:cNvPr id="3" name="Body"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
      <p:txBody><a:p><a:r><a:t>Fidélité supérieure à 99%.</a:t></a:r></a:p></p:txBody>
    </p:sp>
  </p:spTree></p:cSld>
</p:sld>"#;
    build_zip(&[
        ("ppt/slides/slide1.xml", slide1),
        ("ppt/notesSlides/notesSlide1.xml", notes1),
        ("ppt/slides/slide2.xml", slide2),
    ])
}

fn sample_xlsx_entries() -> Vec<(&'static str, &'static str)> {
    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/>
</Types>"#;
    let root_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;
    let wb_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/>
</Relationships>"#;
    let workbook = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="Résumé" sheetId="1" r:id="rId1"/>
    <sheet name="Données" sheetId="2" r:id="rId2"/>
  </sheets>
</workbook>"#;
    let shared = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="4" uniqueCount="4">
  <si><t>Critère</t></si>
  <si><t>Score</t></si>
  <si><t>Précision FR</t></si>
  <si><t>Latence</t></si>
</sst>"#;
    let sheet1 = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row>
    <row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2"><v>0.995</v></c></row>
  </sheetData>
</worksheet>"#;
    let sheet2 = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="s"><v>3</v></c><c r="B1"><v>42</v></c></row>
  </sheetData>
</worksheet>"#;
    vec![
        ("[Content_Types].xml", content_types),
        ("_rels/.rels", root_rels),
        ("xl/_rels/workbook.xml.rels", wb_rels),
        ("xl/workbook.xml", workbook),
        ("xl/sharedStrings.xml", shared),
        ("xl/worksheets/sheet1.xml", sheet1),
        ("xl/worksheets/sheet2.xml", sheet2),
    ]
}

pub(crate) fn sample_xlsx_bytes() -> Vec<u8> {
    build_zip(&sample_xlsx_entries())
}

#[test]
fn docx_preserves_headings_tables_and_french_utf8() {
    let ex = crate::extract::extract(&sample_docx_bytes(), "docx").unwrap();
    assert_eq!(ex.status, "indexed");
    assert!(ex.extractor.starts_with(OFFICE_EXTRACTOR));
    assert_eq!(ex.pages.len(), 1);
    let text = &ex.pages[0].text;
    assert!(text.contains("# Architecture & Sécurité"));
    assert!(text.contains("## Résumé exécutif"));
    assert!(text.contains("Évaluation complète : à bientôt, œuvre, garçon, Noël, déjà vu."));
    assert!(text.contains("Composant | Latence p95"));
    assert!(text.contains("Tantivy | 3.0 ms"));
    assert!(!text.contains('\u{FFFD}'));
}

#[test]
fn docx_utf8_byte_count_uses_shared_character_limit() {
    let text = "é".repeat(MAX_CHARS / 2 + 1);
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>{text}</w:t></w:r></w:p></w:body></w:document>"#
    );
    let extracted = parse_docx_xml(&xml).unwrap();
    assert!(extracted.len() > MAX_CHARS);
    assert!(extracted.len() <= MAX_UTF8_BYTES);
    assert!(extracted.chars().count() <= MAX_CHARS);
}

#[test]
fn pptx_preserves_slides_titles_tables_and_notes() {
    let ex = crate::extract::extract(&sample_pptx_bytes(), "pptx").unwrap();
    assert_eq!(ex.status, "indexed");
    assert_eq!(ex.pages.len(), 2);
    assert_eq!(ex.pages[0].page, 1);
    assert!(ex.pages[0].text.contains("# Présentation Produit"));
    assert!(ex.pages[0].text.contains("Format | Moteur"));
    assert!(ex.pages[0].text.contains("PPTX | quick-xml"));
    assert!(ex.pages[0].text.contains("[Notes]"));
    assert!(ex.pages[0].text.contains("vérifier les accents français."));
    assert_eq!(ex.pages[1].page, 2);
    assert!(ex.pages[1].text.contains("# Résultats Clés"));
    assert!(ex.pages[1].text.contains("Fidélité supérieure à 99%."));
}

#[test]
fn xlsx_preserves_sheets_rows_and_french_utf8() {
    let ex = crate::extract::extract(&sample_xlsx_bytes(), "xlsx").unwrap();
    assert_eq!(ex.status, "indexed");
    assert_eq!(ex.pages.len(), 2);
    assert_eq!(ex.pages[0].page, 1);
    assert!(ex.pages[0].text.contains("# Résumé"));
    assert!(ex.pages[0].text.contains("Critère | Score"));
    assert!(ex.pages[0].text.contains("Précision FR | 0.995"));
    assert_eq!(ex.pages[1].page, 2);
    assert!(ex.pages[1].text.contains("# Données"));
    assert!(ex.pages[1].text.contains("Latence | 42"));
}

#[test]
fn empty_docx_reports_empty_status() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body/></w:document>"#;
    let bytes = build_zip(&[("word/document.xml", xml)]);
    let ex = crate::extract::extract(&bytes, "docx").unwrap();
    assert_eq!(ex.status, "empty");
}

#[test]
fn office_indexing_runs_end_to_end_without_python() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("docs");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("note.docx"), sample_docx_bytes()).unwrap();
    std::fs::write(root.join("deck.pptx"), sample_pptx_bytes()).unwrap();
    std::fs::write(root.join("sheet.xlsx"), sample_xlsx_bytes()).unwrap();

    let mut db = footnote_search::store::open(&dir.path().join("lib.db"), true).unwrap();
    let res = crate::index(
        &mut db,
        &root,
        std::slice::from_ref(&root),
        100,
        100,
        &mut |_, _| {},
    )
    .unwrap();
    assert_eq!(res["indexed"], 3);
    assert_eq!(res["failed"], 0);

    let count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM chunks WHERE text LIKE '%Tantivy%' OR text LIKE '%quick-xml%' OR text LIKE '%0.995%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
    assert!(
        count >= 3,
        "expected chunks from all 3 Office files, got {count}"
    );
}

#[test]
fn docx_nested_table_preserves_outer_cells() {
    let doc_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:tbl>
      <w:tr>
        <w:tc>
          <w:p><w:r><w:t>Outer1</w:t></w:r></w:p>
          <w:tbl><w:tr><w:tc><w:p><w:r><w:t>NestedCell</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
        </w:tc>
        <w:tc><w:p><w:r><w:t>Outer2</w:t></w:r></w:p></w:tc>
      </w:tr>
    </w:tbl>
  </w:body>
</w:document>"#;
    let bytes = build_zip(&[("word/document.xml", doc_xml)]);
    let ex = crate::extract::extract(&bytes, "docx").unwrap();
    let text = &ex.pages[0].text;
    assert!(
        text.contains("Outer1 NestedCell | Outer2"),
        "unexpected nested table output: {text:?}"
    );
}

#[test]
fn office_ext_check_is_case_insensitive() {
    assert!(is_office_ext("DOCX"));
    assert!(is_office_ext("Xlsx"));
    let ex = crate::extract::extract(&sample_docx_bytes(), "DOCX").unwrap();
    assert_eq!(ex.status, "indexed");
}

fn write_spaces(writer: &mut impl Write, count: usize) {
    let chunk = [b' '; 64_000];
    let mut remaining = count;
    while remaining > 0 {
        let n = remaining.min(chunk.len());
        writer.write_all(&chunk[..n]).unwrap();
        remaining -= n;
    }
}

fn build_xlsx_with_extra_entries(
    replace_sheet1_comment: usize,
    extra_space_entries: &[(&str, usize)],
) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut buf);
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, content) in sample_xlsx_entries() {
            zw.start_file(name, opts).unwrap();
            if name == "xl/worksheets/sheet1.xml" && replace_sheet1_comment > 0 {
                zw.write_all(
                    br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <!--"#,
                )
                .unwrap();
                write_spaces(&mut zw, replace_sheet1_comment);
                zw.write_all(
                    br#"-->
  <sheetData>
    <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row>
    <row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2"><v>0.995</v></c></row>
  </sheetData>
</worksheet>"#,
                )
                .unwrap();
            } else {
                zw.write_all(content.as_bytes()).unwrap();
            }
        }
        for (name, spaces) in extra_space_entries {
            zw.start_file(*name, opts).unwrap();
            write_spaces(&mut zw, *spaces);
        }
        zw.finish().unwrap();
    }
    buf.into_inner()
}

fn sample_ods_bytes(extra_comment_bytes: usize) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut buf);
        let stored =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        zw.start_file("mimetype", stored).unwrap();
        zw.write_all(b"application/vnd.oasis.opendocument.spreadsheet")
            .unwrap();

        let deflated =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        let manifest = r#"<?xml version="1.0" encoding="UTF-8"?>
<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0">
  <manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.spreadsheet"/>
  <manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/>
</manifest:manifest>"#;
        zw.start_file("META-INF/manifest.xml", deflated).unwrap();
        zw.write_all(manifest.as_bytes()).unwrap();

        zw.start_file("content.xml", deflated).unwrap();
        zw.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body><office:spreadsheet>
    <table:table table:name="Feuille1">
      <table:table-row><table:table-cell office:value-type="string"><text:p>ok</text:p></table:table-cell></table:table-row>
    </table:table>"#,
            )
            .unwrap();
        if extra_comment_bytes > 0 {
            zw.write_all(b"<!--").unwrap();
            write_spaces(&mut zw, extra_comment_bytes);
            zw.write_all(b"-->").unwrap();
        }
        zw.write_all(b"</office:spreadsheet></office:body></office:document-content>")
            .unwrap();
        zw.finish().unwrap();
    }
    buf.into_inner()
}

fn forge_zip_entry_uncompressed_size(zip_bytes: &mut [u8], target_name: &[u8], forged_size: u32) {
    let forged = forged_size.to_le_bytes();
    let mut lfh_patched = 0usize;
    let mut cdh_patched = 0usize;
    let mut i = 0usize;
    while i + 4 <= zip_bytes.len() {
        if &zip_bytes[i..i + 4] == b"PK\x03\x04" && i + 30 <= zip_bytes.len() {
            let name_len = u16::from_le_bytes([zip_bytes[i + 26], zip_bytes[i + 27]]) as usize;
            if i + 30 + name_len <= zip_bytes.len()
                && &zip_bytes[i + 30..i + 30 + name_len] == target_name
            {
                zip_bytes[i + 22..i + 26].copy_from_slice(&forged);
                lfh_patched += 1;
            }
        } else if &zip_bytes[i..i + 4] == b"PK\x01\x02" && i + 46 <= zip_bytes.len() {
            let name_len = u16::from_le_bytes([zip_bytes[i + 28], zip_bytes[i + 29]]) as usize;
            if i + 46 + name_len <= zip_bytes.len()
                && &zip_bytes[i + 46..i + 46 + name_len] == target_name
            {
                zip_bytes[i + 24..i + 28].copy_from_slice(&forged);
                cdh_patched += 1;
            }
        }
        i += 1;
    }
    assert_eq!(lfh_patched, 1, "expected exactly 1 LFH for entry");
    assert_eq!(cdh_patched, 1, "expected exactly 1 CDH for entry");
}

fn sparse_xlsx_bytes(cells: &str) -> Vec<u8> {
    let sheet = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>{cells}</sheetData>
</worksheet>"#
    );
    let mut entries = sample_xlsx_entries();
    entries.retain(|(name, _)| *name != "xl/worksheets/sheet1.xml");
    entries.push(("xl/worksheets/sheet1.xml", sheet.as_str()));
    build_zip(&entries)
}

#[test]
fn xlsx_sparse_sheet_is_rejected_before_dense_allocation() {
    // Two cells at opposite corners: ~1 KB of XML, but a dense range of
    // 1_048_576 x 16_384 cells (hundreds of GB) if materialized.
    let bytes = sparse_xlsx_bytes(
        r#"<row r="1"><c r="A1" t="inlineStr"><is><t>a</t></is></c></row>
<row r="1048576"><c r="XFD1048576" t="inlineStr"><is><t>b</t></is></c></row>"#,
    );
    assert!(bytes.len() < 4_000);
    let err = extract_spreadsheet(&bytes, "xlsx").unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("sparse") && msg.contains("Résumé"),
        "expected sparse sheet error naming the sheet, got: {msg}"
    );
}

#[test]
fn xlsx_sheet_within_cell_bound_is_still_extracted() {
    let bytes = sparse_xlsx_bytes(
        r#"<row r="1"><c r="A1" t="inlineStr"><is><t>a</t></is></c></row>
<row r="1000"><c r="Z1000" t="inlineStr"><is><t>b</t></is></c></row>"#,
    );
    let pages = extract_spreadsheet(&bytes, "xlsx").unwrap();
    assert!(pages[0].text.contains('a') && pages[0].text.contains('b'));
}

#[test]
fn xlsx_zip_bomb_entry_exceeding_limit_is_rejected() {
    let bytes = build_xlsx_with_extra_entries(MAX_XML_BYTES as usize + 64_000, &[]);
    let err = extract_spreadsheet(&bytes, "xlsx").unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("size limit"),
        "expected size limit error, got: {msg}"
    );
}

#[test]
fn ods_zip_bomb_entry_exceeding_limit_is_rejected() {
    let bytes = sample_ods_bytes(MAX_XML_BYTES as usize + 64_000);
    let err = extract_spreadsheet(&bytes, "ods").unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("size limit"),
        "expected size limit error, got: {msg}"
    );
}

#[test]
fn xlsx_zip_bomb_total_decompressed_size_is_rejected() {
    let extras = [
        ("xl/pad0.xml", 14_000_000usize),
        ("xl/pad1.xml", 14_000_000usize),
        ("xl/pad2.xml", 14_000_000usize),
        ("xl/pad3.xml", 14_000_000usize),
        ("xl/pad4.xml", 14_000_000usize),
    ];
    let bytes = build_xlsx_with_extra_entries(0, &extras);
    let err = extract_spreadsheet(&bytes, "xlsx").unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("total decompressed size"),
        "expected total decompressed size error, got: {msg}"
    );
}

#[test]
fn xlsx_zip_exceeding_entry_count_is_rejected() {
    let names: Vec<String> = (0..1_001).map(|i| format!("xl/extra/e{i}")).collect();
    let extras: Vec<(&str, usize)> = names.iter().map(|s| (s.as_str(), 0)).collect();
    let bytes = build_xlsx_with_extra_entries(0, &extras);
    let err = extract_spreadsheet(&bytes, "xlsx").unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("entries"),
        "expected entry count error, got: {msg}"
    );
}

#[test]
fn xlsx_zip_bomb_forged_header_size_is_rejected() {
    let mut bytes =
        build_xlsx_with_extra_entries(0, &[("xl/pad.xml", MAX_XML_BYTES as usize + 64_000)]);
    forge_zip_entry_uncompressed_size(&mut bytes, b"xl/pad.xml", 16);
    assert_eq!(
        ZipArchive::new(Cursor::new(&bytes))
            .unwrap()
            .by_name("xl/pad.xml")
            .unwrap()
            .size(),
        16
    );
    let err = extract_spreadsheet(&bytes, "xlsx").unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("exceeded decompressed size limit")
            || msg.contains("File is larger than its declared uncompressed size"),
        "expected decompressed size mismatch or cap error, got: {msg}"
    );
}

#[test]
fn xlsx_zip_bomb_with_prepended_bytes_is_rejected() {
    let bomb = build_xlsx_with_extra_entries(MAX_XML_BYTES as usize + 64_000, &[]);
    let mut bytes = b"JUNK".to_vec();
    bytes.extend_from_slice(&bomb);
    let err = extract_spreadsheet(&bytes, "xlsx").unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("size limit"),
        "expected size limit error, got: {msg}"
    );
}

#[test]
fn docx_oversized_single_paragraph_fails_before_end_tag() {
    let text = "a".repeat(MAX_CHARS + 1);
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>{text}</w:t></w:r>"#
    );
    let err = parse_docx_xml(&xml).unwrap_err();
    assert!(
        err.to_string().contains("extracted text limit exceeded"),
        "unexpected error: {err}"
    );
}

#[test]
fn docx_oversized_paragraph_via_entities_and_breaks_fails_before_end_tag() {
    let text = "a".repeat(MAX_CHARS - 1);
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>{text}&amp;</w:t></w:r><w:tab/>"#
    );
    let err = parse_docx_xml(&xml).unwrap_err();
    assert!(
        err.to_string().contains("extracted text limit exceeded"),
        "unexpected error: {err}"
    );
}

#[test]
fn docx_oversized_table_cell_fails_before_cell_end() {
    let p1 = "a".repeat(600_000);
    let p2 = "b".repeat(500_000);
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:tbl><w:tr><w:tc><w:p><w:r><w:t>{p1}</w:t></w:r></w:p><w:p><w:r><w:t>{p2}</w:t></w:r>"#
    );
    let err = parse_docx_xml(&xml).unwrap_err();
    assert!(
        err.to_string().contains("extracted text limit exceeded"),
        "unexpected error: {err}"
    );
}

#[test]
fn pptx_oversized_single_paragraph_fails_before_end_tag() {
    let text = "a".repeat(MAX_CHARS + 1);
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>{text}</a:t></a:r>"#
    );
    let err = parse_pptx_xml(&xml, true).unwrap_err();
    assert!(
        err.to_string().contains("extracted text limit exceeded"),
        "unexpected error: {err}"
    );
}

#[test]
fn pptx_oversized_table_cell_fails_before_cell_end() {
    let p1 = "a".repeat(600_000);
    let p2 = "b".repeat(500_000);
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"><p:cSld><p:spTree><p:graphicFrame><a:graphic><a:graphicData><a:tbl><a:tr><a:tc><a:txBody><a:p><a:r><a:t>{p1}</a:t></a:r></a:p><a:p><a:r><a:t>{p2}</a:t></a:r>"#
    );
    let err = parse_pptx_xml(&xml, true).unwrap_err();
    assert!(
        err.to_string().contains("extracted text limit exceeded"),
        "unexpected error: {err}"
    );
}

#[test]
fn validate_spreadsheet_zip_ignores_non_zip_legacy_xls_bytes() {
    let err = extract_spreadsheet(b"not a spreadsheet", "xls").unwrap_err();
    assert!(
        format!("{err:#}").contains("not a valid OLE2/CFB .xls file"),
        "unexpected error: {err:#}"
    );
    let ods_pages = extract_spreadsheet(&sample_ods_bytes(0), "ods").unwrap();
    assert_eq!(ods_pages.len(), 1);
    assert!(ods_pages[0].text.contains("# Feuille1"));
    assert!(ods_pages[0].text.contains("ok"));
}

#[test]
fn sheet_area_handles_u32_max_without_overflow() {
    assert_eq!(sheet_area((0, u32::MAX), (0, 0)), 4_294_967_296);
}

#[test]
fn docx_and_pptx_do_not_double_count_cleared_buffers() {
    let cell_text = "c".repeat(400_000);
    let para_text = "p".repeat(400_000);

    let docx_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:tbl><w:tr><w:tc><w:p><w:r><w:t>{cell_text}</w:t></w:r></w:p></w:tc></w:tr></w:tbl><w:p><w:r><w:t>{para_text}</w:t></w:r></w:p></w:body></w:document>"#
    );
    let docx_out = parse_docx_xml(&docx_xml).unwrap();
    assert!(docx_out.contains(&cell_text));
    assert!(docx_out.contains(&para_text));

    let pptx_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"><p:cSld><p:spTree><p:graphicFrame><a:graphic><a:graphicData><a:tbl><a:tr><a:tc><a:txBody><a:p><a:r><a:t>{cell_text}</a:t></a:r></a:p></a:txBody></a:tc></a:tr></a:tbl></a:graphicData></a:graphic></p:graphicFrame><p:sp><p:txBody><a:p><a:r><a:t>{para_text}</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#
    );
    let pptx_out = parse_pptx_xml(&pptx_xml, true).unwrap();
    assert!(pptx_out.contains(&cell_text));
    assert!(pptx_out.contains(&para_text));
}

const W_NS: &str = r#"xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main""#;
const P_NS: &str = r#"xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main""#;

fn docx_golden(body: &str) -> String {
    parse_docx_xml(&format!(
        "<w:document {W_NS}><w:body>{body}</w:body></w:document>"
    ))
    .unwrap()
}

fn pptx_golden(body: &str, headings: bool) -> String {
    parse_pptx_xml(
        &format!("<p:sld {P_NS}><p:cSld><p:spTree>{body}</p:spTree></p:cSld></p:sld>"),
        headings,
    )
    .unwrap()
}

#[test]
fn golden_docx_headings_breaks_tabs_and_entities() {
    let out = docx_golden(concat!(
        r#"<w:p><w:pPr><w:pStyle w:val="Heading2"/></w:pPr><w:r><w:t>Intro &amp; Co</w:t></w:r></w:p>"#,
        r#"<w:p><w:pPr><w:pStyle w:val="Title"/></w:pPr><w:r><w:t>Top</w:t></w:r></w:p>"#,
        r#"<w:p><w:r><w:t>a</w:t><w:tab/><w:t>b</w:t><w:br/><w:t>c</w:t><w:cr/><w:t>d &#233;&#x41; &lt;&gt;&quot;&apos; &bogus;</w:t></w:r></w:p>"#,
        r#"<w:p><w:r><w:t>   </w:t></w:r></w:p>"#,
        r#"<w:p><w:r><w:t>plain</w:t></w:r></w:p>"#,
    ));
    assert_eq!(
        out,
        "## Intro & Co\n# Top\na\tb\nc\nd \u{e9}A <>\"'\nplain\n"
    );
}

#[test]
fn golden_docx_tables() {
    let out = docx_golden(concat!(
        r#"<w:tbl><w:tr><w:tc><w:p><w:r><w:t>A</w:t></w:r></w:p><w:p><w:r><w:t>A2</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t> B </w:t></w:r></w:p></w:tc><w:tc></w:tc></w:tr>"#,
        r#"<w:tr><w:tc><w:p></w:p></w:tc><w:tc><w:p></w:p></w:tc></w:tr>"#,
        r#"<w:tr><w:tc><w:p></w:p></w:tc><w:tc><w:p><w:r><w:t>x</w:t></w:r></w:p></w:tc></w:tr></w:tbl>"#,
        r#"<w:p><w:r><w:t>after</w:t></w:r></w:p>"#,
    ));
    assert_eq!(out, "A A2 | B | \n | x\nafter\n");
}

#[test]
fn golden_docx_heading_style_ignored_inside_table() {
    let out = docx_golden(concat!(
        r#"<w:tbl><w:tr><w:tc><w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>cell</w:t></w:r></w:p></w:tc></w:tr></w:tbl>"#,
        r#"<w:p><w:r><w:t>next</w:t></w:r></w:p>"#,
    ));
    assert_eq!(out, "cell\nnext\n");
}

#[test]
fn golden_pptx_headings_breaks_and_entities() {
    let body = concat!(
        r#"<p:sp><p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody>"#,
        r#"<a:p><a:r><a:t>Deck &amp; Co</a:t></a:r></a:p><a:p><a:r><a:t>second</a:t></a:r></a:p></p:txBody></p:sp>"#,
        r#"<p:sp><p:nvSpPr><p:nvPr><p:ph type="subTitle"/></p:nvPr></p:nvSpPr><p:txBody>"#,
        r#"<a:p><a:r><a:t>Sub</a:t></a:r></a:p></p:txBody></p:sp>"#,
        r#"<p:sp><p:txBody><a:p><a:r><a:t>x</a:t></a:r><a:br/><a:r><a:t>y&#233; &lt;z&gt;</a:t></a:r></a:p></p:txBody></p:sp>"#,
        r#"<p:sp><p:nvSpPr><p:nvPr><p:ph type="body"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>body</a:t></a:r></a:p></p:txBody></p:sp>"#,
    );
    assert_eq!(
        pptx_golden(body, true),
        "# Deck & Co\nsecond\n## Sub\nx\ny\u{e9} <z>\nbody\n"
    );
    assert_eq!(
        pptx_golden(body, false),
        "Deck & Co\nsecond\nSub\nx\ny\u{e9} <z>\nbody\n"
    );
}

#[test]
fn golden_pptx_tab_cr_and_pstyle_are_not_special() {
    let out = pptx_golden(
        r#"<p:sp><p:txBody><a:p><a:pPr><a:pStyle val="Heading1"/></a:pPr><a:r><a:t>a</a:t></a:r><a:tab/><a:cr/><a:r><a:t>b</a:t></a:r></a:p></p:txBody></p:sp>"#,
        true,
    );
    assert_eq!(out, "ab\n");
}

#[test]
fn golden_pptx_tables() {
    let out = pptx_golden(
        concat!(
            r#"<p:graphicFrame><a:graphic><a:graphicData><a:tbl>"#,
            r#"<a:tr><a:tc><a:txBody><a:p><a:r><a:t>A</a:t></a:r></a:p><a:p><a:r><a:t>A2</a:t></a:r></a:p></a:txBody></a:tc><a:tc><a:txBody><a:p><a:r><a:t>B</a:t></a:r></a:p></a:txBody></a:tc><a:tc></a:tc></a:tr>"#,
            r#"<a:tr><a:tc><a:txBody><a:p></a:p></a:txBody></a:tc></a:tr>"#,
            r#"<a:tr><a:tc><a:txBody><a:p></a:p></a:txBody></a:tc><a:tc><a:txBody><a:p><a:r><a:t>x</a:t></a:r></a:p></a:txBody></a:tc></a:tr>"#,
            r#"</a:tbl></a:graphicData></a:graphic></p:graphicFrame>"#,
            r#"<p:sp><p:txBody><a:p><a:r><a:t>after</a:t></a:r></a:p></p:txBody></p:sp>"#,
        ),
        true,
    );
    assert_eq!(out, "A A2 | B | \n | x\nafter\n");
}

#[test]
fn golden_xml_errors_name_their_format() {
    let d = parse_docx_xml("<w:p><w:t>a</w:x>").unwrap_err().to_string();
    assert!(d.starts_with("XML parse error in docx"), "{d}");
    let p = parse_pptx_xml("<a:p><a:t>a</a:x>", true)
        .unwrap_err()
        .to_string();
    assert!(p.starts_with("XML parse error in pptx"), "{p}");
}

fn build_docx_with_extra_entries(extra_space_entries: &[(&str, usize)]) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut buf);
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        zw.start_file("word/document.xml", opts).unwrap();
        zw.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>ok</w:t></w:r></w:p></w:body></w:document>"#,
            )
            .unwrap();
        for (name, spaces) in extra_space_entries {
            zw.start_file(*name, opts).unwrap();
            write_spaces(&mut zw, *spaces);
        }
        zw.finish().unwrap();
    }
    buf.into_inner()
}

fn build_pptx_with_extra_entries(extra_space_entries: &[(&str, usize)]) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut buf);
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        zw.start_file("ppt/slides/slide1.xml", opts).unwrap();
        zw.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?><p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>ok</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#,
            )
            .unwrap();
        for (name, spaces) in extra_space_entries {
            zw.start_file(*name, opts).unwrap();
            write_spaces(&mut zw, *spaces);
        }
        zw.finish().unwrap();
    }
    buf.into_inner()
}

fn build_ods_from_content_xml(content_xml: &str) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut buf);
        let stored =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        zw.start_file("mimetype", stored).unwrap();
        zw.write_all(b"application/vnd.oasis.opendocument.spreadsheet")
            .unwrap();

        let deflated =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        let manifest = r#"<?xml version="1.0" encoding="UTF-8"?>
<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0">
  <manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.spreadsheet"/>
  <manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/>
</manifest:manifest>"#;
        zw.start_file("META-INF/manifest.xml", deflated).unwrap();
        zw.write_all(manifest.as_bytes()).unwrap();

        zw.start_file("content.xml", deflated).unwrap();
        zw.write_all(content_xml.as_bytes()).unwrap();
        zw.finish().unwrap();
    }
    buf.into_inner()
}

fn biff_record(typ: u16, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + data.len());
    out.extend_from_slice(&typ.to_le_bytes());
    out.extend_from_slice(&(data.len() as u16).to_le_bytes());
    out.extend_from_slice(data);
    out
}

fn build_minimal_cfb(workbook_stream: &[u8]) -> Vec<u8> {
    // Minimal 512-byte sector CFB with 1 FAT sector (sector 0), 1 dir sector (sector 1),
    // and workbook_stream starting at sector 2.
    let sector_size = 512usize;
    let wb_sectors = workbook_stream.len().div_ceil(sector_size).max(1);
    let total_sectors = 2 + wb_sectors;
    let mut out = vec![0u8; (1 + total_sectors) * sector_size];

    // Header
    out[0..8].copy_from_slice(b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1");
    out[24..26].copy_from_slice(&0x003Eu16.to_le_bytes());
    out[26..28].copy_from_slice(&0x0003u16.to_le_bytes());
    out[28..30].copy_from_slice(&0xFFFEu16.to_le_bytes());
    out[30..32].copy_from_slice(&0x0009u16.to_le_bytes()); // sector_shift = 512
    out[32..34].copy_from_slice(&0x0006u16.to_le_bytes()); // mini_sector_shift = 64
    out[44..48].copy_from_slice(&1u32.to_le_bytes()); // fat_len = 1
    out[48..52].copy_from_slice(&1u32.to_le_bytes()); // dir_start = 1
    out[56..60].copy_from_slice(&4096u32.to_le_bytes()); // mini_stream_cutoff
    out[60..64].copy_from_slice(&0xFFFF_FFFEu32.to_le_bytes()); // mini_fat_start = ENDOFCHAIN
    out[64..68].copy_from_slice(&0u32.to_le_bytes()); // mini_fat_len = 0
    out[68..72].copy_from_slice(&0xFFFF_FFFEu32.to_le_bytes()); // difat_start = ENDOFCHAIN
    out[72..76].copy_from_slice(&0u32.to_le_bytes()); // difat_len = 0
    for i in 0..109 {
        let val = if i == 0 { 0u32 } else { 0xFFFF_FFFFu32 };
        out[76 + i * 4..76 + (i + 1) * 4].copy_from_slice(&val.to_le_bytes());
    }

    // Sector 0: FAT
    let fat_off = sector_size;
    let mut fat = vec![0xFFFF_FFFFu32; sector_size / 4];
    fat[0] = 0xFFFF_FFFD; // FATSECT
    fat[1] = 0xFFFF_FFFE; // ENDOFCHAIN (dir)
    for i in 0..wb_sectors {
        let s = 2 + i;
        fat[s] = if i + 1 < wb_sectors {
            (s + 1) as u32
        } else {
            0xFFFF_FFFE
        };
    }
    for (i, v) in fat.iter().enumerate() {
        out[fat_off + i * 4..fat_off + (i + 1) * 4].copy_from_slice(&v.to_le_bytes());
    }

    // Sector 1: Directory (entry 0 = Root Entry, entry 1 = Workbook)
    let dir_off = 2 * sector_size;
    let root_name: Vec<u16> = "Root Entry\0".encode_utf16().collect();
    for (i, ch) in root_name.iter().enumerate() {
        out[dir_off + i * 2..dir_off + (i + 1) * 2].copy_from_slice(&ch.to_le_bytes());
    }
    out[dir_off + 64..dir_off + 66].copy_from_slice(&((root_name.len() * 2) as u16).to_le_bytes());
    out[dir_off + 66] = 5; // Root Storage
    out[dir_off + 68..dir_off + 72].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // left_sibling = NOSTREAM
    out[dir_off + 72..dir_off + 76].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // right_sibling = NOSTREAM
    out[dir_off + 76..dir_off + 80].copy_from_slice(&1u32.to_le_bytes()); // child = 1
    out[dir_off + 116..dir_off + 120].copy_from_slice(&0xFFFF_FFFEu32.to_le_bytes());

    let wb_dir_off = dir_off + 128;
    let wb_name: Vec<u16> = "Workbook\0".encode_utf16().collect();
    for (i, ch) in wb_name.iter().enumerate() {
        out[wb_dir_off + i * 2..wb_dir_off + (i + 1) * 2].copy_from_slice(&ch.to_le_bytes());
    }
    out[wb_dir_off + 64..wb_dir_off + 66]
        .copy_from_slice(&((wb_name.len() * 2) as u16).to_le_bytes());
    out[wb_dir_off + 66] = 2; // Stream
    out[wb_dir_off + 68..wb_dir_off + 72].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    out[wb_dir_off + 72..wb_dir_off + 76].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    out[wb_dir_off + 76..wb_dir_off + 80].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    out[wb_dir_off + 116..wb_dir_off + 120].copy_from_slice(&2u32.to_le_bytes()); // start sector = 2
    out[wb_dir_off + 120..wb_dir_off + 124]
        .copy_from_slice(&(workbook_stream.len() as u32).to_le_bytes());

    // Sector 2+: Workbook stream
    let wb_off = 3 * sector_size;
    out[wb_off..wb_off + workbook_stream.len()].copy_from_slice(workbook_stream);
    out
}

fn build_minimal_biff8_xls(sheet_records: &[u8]) -> Vec<u8> {
    let mut bof_globals = vec![0u8; 16];
    bof_globals[0..2].copy_from_slice(&0x0600u16.to_le_bytes()); // BIFF8
    bof_globals[2..4].copy_from_slice(&0x0005u16.to_le_bytes()); // Workbook globals

    let mut bof_sheet = vec![0u8; 16];
    bof_sheet[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
    bof_sheet[2..4].copy_from_slice(&0x0010u16.to_le_bytes()); // Worksheet

    let mut sheet_stream = Vec::new();
    sheet_stream.extend_from_slice(&biff_record(0x0809, &bof_sheet));
    sheet_stream.extend_from_slice(sheet_records);
    sheet_stream.extend_from_slice(&biff_record(0x000A, &[]));

    let globals_prefix = biff_record(0x0809, &bof_globals);
    let eof_rec = biff_record(0x000A, &[]);
    // BoundSheet8: 4-byte pos + 2-byte flags + 1-byte len + 1-byte utf8 flag + name
    let sheet_name = b"Sheet1";
    let mut bs_data = Vec::new();
    let placeholder_pos = 0u32;
    bs_data.extend_from_slice(&placeholder_pos.to_le_bytes());
    bs_data.extend_from_slice(&0u16.to_le_bytes());
    bs_data.push(sheet_name.len() as u8);
    bs_data.push(0u8); // compressed 8-bit
    bs_data.extend_from_slice(sheet_name);
    let bs_rec_len = 4 + bs_data.len();

    let sheet_offset = (globals_prefix.len() + bs_rec_len + eof_rec.len()) as u32;
    bs_data[0..4].copy_from_slice(&sheet_offset.to_le_bytes());

    let mut stream = Vec::new();
    stream.extend_from_slice(&globals_prefix);
    stream.extend_from_slice(&biff_record(0x0085, &bs_data));
    stream.extend_from_slice(&eof_rec);
    stream.extend_from_slice(&sheet_stream);

    // Pad to >= 4096 bytes so calamine/CFB treats it as a regular FAT stream.
    if stream.len() < 4096 {
        stream.resize(4096, 0);
    }
    build_minimal_cfb(&stream)
}

#[test]
fn docx_zip_exceeding_entry_count_is_rejected() {
    let names: Vec<String> = (0..1_001).map(|i| format!("word/extra/e{i}")).collect();
    let extras: Vec<(&str, usize)> = names.iter().map(|s| (s.as_str(), 0)).collect();
    let bytes = build_docx_with_extra_entries(&extras);
    let err = extract_office(&bytes, "docx").unwrap_err();
    assert!(format!("{err:#}").contains("entries"), "{err:#}");
}

#[test]
fn docx_zip_bomb_total_decompressed_size_is_rejected() {
    let extras = [
        ("word/pad0.xml", 14_000_000usize),
        ("word/pad1.xml", 14_000_000usize),
        ("word/pad2.xml", 14_000_000usize),
        ("word/pad3.xml", 14_000_000usize),
        ("word/pad4.xml", 14_000_000usize),
    ];
    let bytes = build_docx_with_extra_entries(&extras);
    let err = extract_office(&bytes, "docx").unwrap_err();
    assert!(
        format!("{err:#}").contains("total decompressed size"),
        "{err:#}"
    );
}

#[test]
fn pptx_zip_exceeding_entry_count_is_rejected() {
    let names: Vec<String> = (0..1_001).map(|i| format!("ppt/extra/e{i}")).collect();
    let extras: Vec<(&str, usize)> = names.iter().map(|s| (s.as_str(), 0)).collect();
    let bytes = build_pptx_with_extra_entries(&extras);
    let err = extract_office(&bytes, "pptx").unwrap_err();
    assert!(format!("{err:#}").contains("entries"), "{err:#}");
}

#[test]
fn pptx_zip_bomb_total_decompressed_size_is_rejected() {
    let extras = [
        ("ppt/pad0.xml", 14_000_000usize),
        ("ppt/pad1.xml", 14_000_000usize),
        ("ppt/pad2.xml", 14_000_000usize),
        ("ppt/pad3.xml", 14_000_000usize),
        ("ppt/pad4.xml", 14_000_000usize),
    ];
    let bytes = build_pptx_with_extra_entries(&extras);
    let err = extract_office(&bytes, "pptx").unwrap_err();
    assert!(
        format!("{err:#}").contains("total decompressed size"),
        "{err:#}"
    );
}

fn forged_size_rejected(msg: &str) -> bool {
    msg.contains("exceeded decompressed size limit")
        || msg.contains("File is larger than its declared uncompressed size")
}

#[test]
fn unread_media_classification_is_narrow() {
    for media in [
        "word/media/image1.png",
        "ppt/media/IMAGE2.JPEG",
        "xl/media/blob",
        "word/embeddings/oleObject1.bin",
        "xl/printerSettings/printerSettings1.bin",
        "ppt/slideMasters/thumb.emf",
    ] {
        assert!(is_unread_media(media), "{media}");
    }
    for read in [
        "word/document.xml",
        "ppt/slides/slide1.xml",
        "ppt/slides/_rels/slide1.xml.rels",
        "xl/vbaProject.bin",
        "xl/worksheets/sheet1.xml",
        "content.xml",
        "word/media/forged.xml",
        "word/media/_rels/x.rels",
        "mediafile.bin",
    ] {
        assert!(!is_unread_media(read), "{read}");
    }
}

#[test]
fn docx_forged_header_media_is_not_inflated_but_forged_xml_is_rejected() {
    // 16 MB + 64 KB of spaces compresses to a few KB but would blow the per-entry cap.
    let size = MAX_XML_BYTES as usize + 64_000;
    let mut media = build_docx_with_extra_entries(&[("word/media/image1.png", size)]);
    forge_zip_entry_uncompressed_size(&mut media, b"word/media/image1.png", 16);
    let text = &extract_office(&media, "docx").unwrap().pages[0].text;
    assert!(text.contains("ok"), "{text}");

    let mut xml = build_docx_with_extra_entries(&[("word/pad.xml", size)]);
    forge_zip_entry_uncompressed_size(&mut xml, b"word/pad.xml", 16);
    let err = extract_office(&xml, "docx").unwrap_err();
    assert!(forged_size_rejected(&format!("{err:#}")), "{err:#}");
}

#[test]
fn pptx_declared_oversized_media_is_still_rejected_by_pass_one() {
    let bytes =
        build_pptx_with_extra_entries(&[("ppt/media/image1.png", MAX_XML_BYTES as usize + 1)]);
    let err = extract_office(&bytes, "pptx").unwrap_err();
    assert!(format!("{err:#}").contains("size limit"), "{err:#}");
}

#[test]
fn ods_forged_header_xml_part_is_rejected() {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut buf);
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        zw.start_file("styles.xml", opts).unwrap();
        write_spaces(&mut zw, MAX_XML_BYTES as usize + 64_000);
        zw.finish().unwrap();
    }
    let mut bytes = buf.into_inner();
    forge_zip_entry_uncompressed_size(&mut bytes, b"styles.xml", 16);
    let err = open_bounded_zip(&bytes, ".ods").err().unwrap();
    assert!(forged_size_rejected(&format!("{err:#}")), "{err:#}");
}

#[test]
fn ods_with_trailing_empty_repeated_rows_and_cols_passes() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?><office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"><office:body><office:spreadsheet><table:table table:name="Feuille1"><table:table-row><table:table-cell office:value-type="string"><text:p>ok</text:p></table:table-cell><table:table-cell table:number-columns-repeated="1024"/></table:table-row><table:table-row table:number-rows-repeated="1048570"><table:table-cell table:number-columns-repeated="1025"/></table:table-row></table:table></office:spreadsheet></office:body></office:document-content>"#;
    let bytes = build_ods_from_content_xml(xml);
    let ex = extract_office(&bytes, "ods").unwrap();
    assert!(ex.pages[0].text.contains("ok"));
}

#[test]
fn ods_exceeding_max_pages_is_rejected() {
    let mut tables = String::new();
    for i in 0..=MAX_PAGES {
        tables.push_str(&format!(
                r#"<table:table table:name="S{i}"><table:table-row><table:table-cell office:value-type="string"><text:p>x</text:p></table:table-cell></table:table-row></table:table>"#
            ));
    }
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"><office:body><office:spreadsheet>{tables}</office:spreadsheet></office:body></office:document-content>"#
    );
    let bytes = build_ods_from_content_xml(&xml);
    let err = extract_office(&bytes, "ods").unwrap_err();
    assert!(format!("{err:#}").contains("sheets"), "{err:#}");
}

#[test]
fn ods_counts_repeated_strings_across_rows_and_columns() {
    let xml = r#"<table:table><table:table-row table:number-rows-repeated="2"><table:table-cell
            office:value-type="string" table:number-columns-repeated="3">abcd</table:table-cell>
            </table:table-row></table:table>"#;
    let mut budget = WorkbookBudget {
        text_bytes: MAX_WORKBOOK_STRING_BYTES - 24,
        ..Default::default()
    };
    check_ods_xml(xml, &mut budget).unwrap();
    assert_eq!(budget.text_bytes, MAX_WORKBOOK_STRING_BYTES);
    assert!(
        check_ods_xml(xml, &mut budget)
            .unwrap_err()
            .to_string()
            .contains("expanded strings")
    );
}

#[test]
fn ods_counts_whitespace_as_cells_across_sheets() {
    let xml = r#"<book>
            <table:table><table:table-row><table:table-cell office:value-type="string">   </table:table-cell>
            </table:table-row></table:table>
            <table:table><table:table-row><table:table-cell office:value-type="string"><text:s text:c="2"/>
            </table:table-cell></table:table-row></table:table></book>"#;
    let mut budget = WorkbookBudget {
        cells: MAX_SHEET_CELLS - 2,
        ..Default::default()
    };
    check_ods_xml(xml, &mut budget).unwrap();
    assert_eq!(budget.cells, MAX_SHEET_CELLS);
    assert!(budget.text_bytes >= 5);
    let mut budget = WorkbookBudget {
        cells: MAX_SHEET_CELLS - 1,
        ..Default::default()
    };
    assert!(
        check_ods_xml(xml, &mut budget)
            .unwrap_err()
            .to_string()
            .contains("workbook exceeds")
    );
}

#[test]
fn ods_rejects_nested_tables_before_calamine() {
    let bytes = build_ods_from_content_xml(
        r#"<table:table table:name="outer"><table:table table:name="inner"/>
                <table:table-row><table:table-cell office:string-value="outer"/></table:table-row></table:table>"#,
    );
    let err = extract_office(&bytes, "ods").unwrap_err();
    assert!(err.to_string().contains("nested table"), "{err:#}");
}

#[test]
fn ods_massive_non_empty_row_repeat_is_rejected() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body><office:spreadsheet>
    <table:table table:name="Bomb">
      <table:table-row table:number-rows-repeated="5000000">
        <table:table-cell office:value-type="string"><text:p>x</text:p></table:table-cell>
      </table:table-row>
    </table:table>
  </office:spreadsheet></office:body>
</office:document-content>"#;
    let bytes = build_ods_from_content_xml(xml);
    assert!(extract_office(&bytes, "ods").is_err());
}

#[test]
fn ods_massive_non_empty_col_repeat_is_rejected() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body><office:spreadsheet>
    <table:table table:name="Bomb">
      <table:table-row>
        <table:table-cell table:number-columns-repeated="5000000" office:value-type="string"><text:p>x</text:p></table:table-cell>
      </table:table-row>
    </table:table>
  </office:spreadsheet></office:body>
</office:document-content>"#;
    let bytes = build_ods_from_content_xml(xml);
    assert!(extract_office(&bytes, "ods").is_err());
}

#[test]
fn xls_valid_minimal_biff8_extracts_cleanly() {
    let mut label = Vec::new();
    label.extend_from_slice(&0u16.to_le_bytes()); // row 0
    label.extend_from_slice(&0u16.to_le_bytes()); // col 0
    label.extend_from_slice(&0u16.to_le_bytes()); // xf
    label.extend_from_slice(&2u16.to_le_bytes()); // len = 2
    label.push(0); // compressed 8-bit
    label.extend_from_slice(b"hi");
    let bytes = build_minimal_biff8_xls(&biff_record(0x0204, &label));
    let ex = extract_office(&bytes, "xls").unwrap();
    assert_eq!(ex.status, "indexed");
    assert!(ex.pages[0].text.contains("hi"));
}

#[test]
fn xls_uses_the_root_book_stream_even_with_workbook_decoys() {
    for version in [cfb::Version::V3, cfb::Version::V4] {
        let mut compound =
            cfb::CompoundFile::create_with_version(version, Cursor::new(Vec::new())).unwrap();
        compound.create_storage("/Folder").unwrap();
        compound
            .create_stream("/Folder/Workbook")
            .unwrap()
            .write_all(b"nested")
            .unwrap();
        compound.create_storage("/Workbook").unwrap();
        compound
            .create_stream("/Book")
            .unwrap()
            .write_all(b"root stream")
            .unwrap();
        compound.flush().unwrap();
        let bytes = compound.into_inner().into_inner();
        assert_eq!(cfb_extract_workbook_stream(&bytes).unwrap(), b"root stream");
    }
}

#[test]
fn xls_charges_each_shared_string_use_against_the_workbook_budget() {
    let mut sst = vec![0; 8];
    sst.extend_from_slice(&[3, 0, 0, b'A']);
    let mut biff = biff_record(0x00FC, &sst);
    biff.extend_from_slice(&biff_record(0x003C, &[1, b'B', 0, b'C', 0]));
    let mut boundsheet = biff_record(0x0085, &[0; 4]);
    let eof = biff_record(0x000A, &[]);
    let offset = (biff.len() + boundsheet.len() + eof.len()) as u32;
    boundsheet[4..].copy_from_slice(&offset.to_le_bytes());
    biff.extend(boundsheet);
    biff.extend_from_slice(&eof);
    biff.extend_from_slice(&biff_record(0x00FD, &[0; 10]));
    biff.extend_from_slice(&biff_record(0x00FD, &[1, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
    biff.extend(eof);

    let mut budget = WorkbookBudget::default();
    ensure_biff_bounds(&biff, &mut budget).unwrap();
    assert_eq!(budget.text_bytes, 18);
    let mut budget = WorkbookBudget {
        text_bytes: MAX_WORKBOOK_STRING_BYTES - 17,
        ..Default::default()
    };
    assert!(
        ensure_biff_bounds(&biff, &mut budget)
            .unwrap_err()
            .to_string()
            .contains("expanded strings")
    );
}

#[test]
fn xls_parser_panic_is_contained_in_a_worker() {
    std::thread::scope(|scope| {
        let work = scope.spawn(|| {
            let err = contain_xls_panic::<()>(|| panic!("parser panic")).unwrap_err();
            assert!(err.to_string().contains("malformed .xls"));
            extract_office(&sample_xlsx_bytes(), "xlsx").unwrap().status
        });
        assert_eq!(work.join().unwrap(), "indexed");
    });
}

#[test]
fn xls_inflated_dimensions_is_rejected() {
    let mut dim = [0u8; 14];
    dim[0..4].copy_from_slice(&0u32.to_le_bytes());
    dim[4..8].copy_from_slice(&500_000u32.to_le_bytes());
    dim[8..10].copy_from_slice(&0u16.to_le_bytes());
    dim[10..12].copy_from_slice(&100u16.to_le_bytes());
    let bytes = build_minimal_biff8_xls(&biff_record(0x0200, &dim));
    assert!(extract_office(&bytes, "xls").is_err());
}

#[test]
fn xls_sparse_coordinates_is_rejected() {
    let mut num1 = [0u8; 14];
    num1[0..2].copy_from_slice(&0u16.to_le_bytes());
    num1[2..4].copy_from_slice(&0u16.to_le_bytes());
    let mut num2 = [0u8; 14];
    num2[0..2].copy_from_slice(&60_000u16.to_le_bytes());
    num2[2..4].copy_from_slice(&200u16.to_le_bytes());
    let mut recs = biff_record(0x0203, &num1);
    recs.extend_from_slice(&biff_record(0x0203, &num2));
    let bytes = build_minimal_biff8_xls(&recs);
    assert!(extract_office(&bytes, "xls").is_err());
}

#[test]
fn format_confusion_payloads_are_rejected() {
    let ods = sample_ods_bytes(0);
    let xlsx = sample_xlsx_bytes();
    assert!(extract_office(&ods, "xlsx").is_err());
    assert!(extract_office(&xlsx, "ods").is_err());
    assert!(extract_office(&xlsx, "xls").is_err());
    let fake_xlsb = build_zip(&[("xl/workbook.bin", "binary")]);
    assert!(extract_office(&fake_xlsb, "xlsx").is_err());
}

#[test]
fn xls_fat_len_zero_header_still_rejects_inflated_dimensions() {
    let mut recs = Vec::new();
    for row in 0..40u16 {
        let mut num = [0u8; 14];
        num[0..2].copy_from_slice(&row.to_le_bytes());
        num[2..4].copy_from_slice(&0u16.to_le_bytes());
        recs.extend_from_slice(&biff_record(0x0203, &num));
    }
    let mut dim = [0u8; 14];
    dim[0..4].copy_from_slice(&0u32.to_le_bytes());
    dim[4..8].copy_from_slice(&500_000u32.to_le_bytes());
    dim[8..10].copy_from_slice(&0u16.to_le_bytes());
    dim[10..12].copy_from_slice(&100u16.to_le_bytes());
    recs.extend_from_slice(&biff_record(0x0200, &dim));
    let mut bytes = build_minimal_biff8_xls(&recs);
    bytes[44..48].copy_from_slice(&0u32.to_le_bytes());
    assert!(extract_office(&bytes, "xls").is_err());
}

#[test]
fn xls_uppercase_workbook_directory_name_extracts_cleanly() {
    let mut label = Vec::new();
    label.extend_from_slice(&0u16.to_le_bytes());
    label.extend_from_slice(&0u16.to_le_bytes());
    label.extend_from_slice(&0u16.to_le_bytes());
    label.extend_from_slice(&2u16.to_le_bytes());
    label.push(0);
    label.extend_from_slice(b"hi");
    let mut bytes = build_minimal_biff8_xls(&biff_record(0x0204, &label));
    let dir_off = 2 * 512;
    let wb_dir_off = dir_off + 128;
    let upper: Vec<u16> = "WORKBOOK\0".encode_utf16().collect();
    for (i, ch) in upper.iter().enumerate() {
        bytes[wb_dir_off + i * 2..wb_dir_off + (i + 1) * 2].copy_from_slice(&ch.to_le_bytes());
    }
    let ex = extract_office(&bytes, "xls").unwrap();
    assert!(ex.pages[0].text.contains("hi"));
}

#[test]
fn ods_repeated_non_empty_row_with_trailing_empty_cols_passes() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?><office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"><office:body><office:spreadsheet><table:table table:name="Feuille1"><table:table-row table:number-rows-repeated="2500"><table:table-cell office:value-type="string"><text:p>ok</text:p></table:table-cell><table:table-cell table:number-columns-repeated="1024"/></table:table-row></table:table></office:spreadsheet></office:body></office:document-content>"#;
    let bytes = build_ods_from_content_xml(xml);
    let ex = extract_office(&bytes, "ods").unwrap();
    assert!(ex.pages[0].text.contains("ok"));
}

fn grid_err(result: Result<()>) -> String {
    result.unwrap_err().to_string()
}

#[test]
fn ods_grid_rejects_row_repeat_over_cap() {
    let mut grid = OdsSheetGrid::default();
    grid.start_row(MAX_SHEET_CELLS + 1);
    let err = grid_err(grid.finish_cell(1, true));
    assert!(err.contains("row repeat exceeds"), "{err}");
}

#[test]
fn ods_grid_counts_flushed_empty_cols_toward_pushed_cells() {
    let mut grid = OdsSheetGrid::default();
    grid.start_row(1);
    grid.finish_cell(MAX_SHEET_CELLS, false).unwrap();
    assert_eq!(grid.pushed_cells, 0);
    let err = grid_err(grid.finish_cell(1, true));
    assert!(err.contains("ODS sheet exceeds"), "{err}");
}

#[test]
fn ods_grid_rejects_bounding_box_over_cap() {
    let mut grid = OdsSheetGrid::default();
    grid.start_row(1);
    grid.finish_cell(1, true).unwrap();
    grid.end_row().unwrap();
    grid.skip_empty_row(MAX_SHEET_CELLS).unwrap();
    grid.start_row(1);
    let err = grid_err(grid.finish_cell(1, true));
    assert!(err.contains("bounding box exceeds"), "{err}");
}

#[test]
fn ods_grid_repeated_rows_cap_counts_leading_but_not_trailing_empty_cols() {
    let mut grid = OdsSheetGrid::default();
    grid.start_row(3);
    grid.finish_cell(1, true).unwrap();
    grid.finish_cell(MAX_SHEET_CELLS, false).unwrap();
    grid.end_row().unwrap();
    assert_eq!(grid.row_cursor, 3);

    let mut grid = OdsSheetGrid::default();
    grid.start_row(3);
    grid.finish_cell(MAX_SHEET_CELLS / 2, false).unwrap();
    grid.finish_cell(1, true).unwrap();
    grid.finish_cell(10, false).unwrap();
    let err = grid_err(grid.end_row());
    assert!(err.contains("repeated rows exceed"), "{err}");
}

#[test]
fn ods_grid_counts_zero_repeat_rows_in_the_intermediate_grid() {
    let mut grid = OdsSheetGrid::default();
    grid.start_row(1);
    grid.finish_cell(0, true).unwrap();
    assert_eq!(grid.col_cursor, 0);
    assert!(grid.bounds.is_none());
    grid.end_row().unwrap();

    grid.start_row(0);
    grid.finish_cell(5, true).unwrap();
    assert_eq!(grid.col_cursor, 5);
    assert!(grid.row_has_non_empty);
    assert_eq!(grid.bounds, Some(((1, 1), (0, 4))));
    grid.end_row().unwrap();
    assert_eq!(grid.row_cursor, 2);
}

#[test]
fn docx_nested_paragraph_preserves_outer_heading_and_trailing_text() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:wps="http://schemas.microsoft.com/office/word/2010/wordprocessingShape">
  <w:body>
    <w:p>
      <w:pPr><w:pStyle w:val="Heading1"/></w:pPr>
      <w:r><w:t>Before </w:t></w:r>
      <w:drawing>
        <wps:txbx>
          <w:txbxContent>
            <w:p><w:r><w:t>Inner textbox</w:t></w:r></w:p>
          </w:txbxContent>
        </wps:txbx>
      </w:drawing>
      <w:r><w:t>After</w:t></w:r>
    </w:p>
  </w:body>
</w:document>"#;
    let bytes = build_zip(&[("word/document.xml", xml)]);
    let ex = extract_office(&bytes, "docx").unwrap();
    let text = &ex.pages[0].text;
    assert!(
        text.contains("Inner textbox"),
        "missing inner text: {text:?}"
    );
    assert!(
        text.contains("# Before After"),
        "outer heading before+after clobbered: {text:?}"
    );
}

#[test]
fn docx_excessive_paragraph_nesting_is_rejected() {
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>"#,
    );
    for _ in 0..=64 {
        xml.push_str("<w:p>");
    }
    xml.push_str("<w:r><w:t>deep</w:t></w:r>");
    for _ in 0..=64 {
        xml.push_str("</w:p>");
    }
    xml.push_str("</w:body></w:document>");
    let bytes = build_zip(&[("word/document.xml", &xml)]);
    assert!(extract_office(&bytes, "docx").is_err());
}

#[test]
fn pptx_resolves_notes_via_slide_rels() {
    let slide1 = r#"<?xml version="1.0" encoding="UTF-8"?><p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Slide 1</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#;
    let slide1_rels = r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/></Relationships>"#;
    let slide2 = r#"<?xml version="1.0" encoding="UTF-8"?><p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Slide 2</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#;
    let slide2_rels = r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide" Target="../notesSlides/notesSlide1.xml"/></Relationships>"#;
    let notes1 = r#"<?xml version="1.0" encoding="UTF-8"?><p:notes xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Speaker note for slide 2</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:notes>"#;

    let bytes = build_zip(&[
        ("ppt/slides/slide01.xml", slide1),
        ("ppt/slides/_rels/slide01.xml.rels", slide1_rels),
        ("ppt/slides/slide02.xml", slide2),
        ("ppt/slides/_rels/slide02.xml.rels", slide2_rels),
        ("ppt/notesSlides/notesSlide1.xml", notes1),
    ]);
    let ex = extract_office(&bytes, "pptx").unwrap();
    assert_eq!(ex.pages.len(), 2);
    assert!(
        !ex.pages[0].text.contains("Speaker note for slide 2"),
        "slide 1 should not receive notesSlide1.xml: {:?}",
        ex.pages[0].text
    );
    assert!(
        ex.pages[1].text.contains("Speaker note for slide 2"),
        "slide 2 should receive notesSlide1.xml via .rels: {:?}",
        ex.pages[1].text
    );
}

#[test]
fn pptx_rels_rejects_traversal_and_external_targets() {
    let slide1 = r#"<?xml version="1.0" encoding="UTF-8"?><p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Slide 1</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#;
    let traversal_rels = r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide" Target="../../outside.xml"/></Relationships>"#;
    let bytes_traversal = build_zip(&[
        ("ppt/slides/slide1.xml", slide1),
        ("ppt/slides/_rels/slide1.xml.rels", traversal_rels),
    ]);
    assert!(extract_office(&bytes_traversal, "pptx").is_err());

    let external_rels = r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide" Target="../notesSlides/notesSlide1.xml" TargetMode="External"/></Relationships>"#;
    let notes1 = r#"<?xml version="1.0" encoding="UTF-8"?><p:notes xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Should not load</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:notes>"#;
    let bytes_external = build_zip(&[
        ("ppt/slides/slide1.xml", slide1),
        ("ppt/slides/_rels/slide1.xml.rels", external_rels),
        ("ppt/notesSlides/notesSlide1.xml", notes1),
    ]);
    let ex = extract_office(&bytes_external, "pptx").unwrap();
    assert!(!ex.pages[0].text.contains("Should not load"));
}

#[test]
fn xlsx_streaming_out_of_order_rows_falls_back_cleanly() {
    let cells = r#"<row r="2"><c r="A2" t="s"><v>1</v></c></row>
            <row r="1"><c r="A1" t="s"><v>0</v></c></row>"#;
    let bytes = sparse_xlsx_bytes(cells);
    let ex = extract_office(&bytes, "xlsx").unwrap();
    assert_eq!(ex.status, "indexed");
    assert!(ex.pages[0].text.contains("Critère\nScore\n"));
}

#[test]
fn xlsx_counts_sheet_bounds_across_the_workbook() {
    let sheet = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>
            <row r="1"><c r="A1"><v>1</v></c></row>
            <row r="40000"><c r="Z40000"><v>2</v></c></row>
            </sheetData></worksheet>"#;
    let mut entries = sample_xlsx_entries();
    for (name, content) in &mut entries {
        if name.starts_with("xl/worksheets/") {
            *content = sheet;
        }
    }
    let err = extract_office(&build_zip(&entries), "xlsx").unwrap_err();
    assert!(err.to_string().contains("workbook exceeds"), "{err:#}");
}

#[test]
fn xlsx_streaming_matches_range_when_first_columns_are_empty() {
    let cells = r#"<row r="1"><c r="C1" t="inlineStr"><is><t>val1</t></is></c><c r="E1" t="inlineStr"><is><t>val2</t></is></c></row>
            <row r="3"><c r="B3" t="inlineStr"><is><t>left</t></is></c></row>"#;
    let bytes = sparse_xlsx_bytes(cells);
    let mut workbook = Xlsx::new(Cursor::new(bytes.as_slice())).unwrap();
    let streamed = stream_xlsx_sheet(&mut workbook, "Résumé", 0)
        .unwrap()
        .0
        .unwrap();
    let dense = render_workbook_sheets(&mut workbook, &["Résumé".to_string()]).unwrap();
    assert_eq!(streamed, "# Résumé\n | val1 |  | val2\nleft\n");
    assert_eq!(streamed, dense[0].text);
}

#[test]
fn xlsx_rejects_worksheet_target_inside_unread_media() {
    let mut entries = sample_xlsx_entries();
    let media_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="media/sheet1.bin"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
</Relationships>"#;
    for (name, content) in &mut entries {
        if *name == "xl/_rels/workbook.xml.rels" {
            *content = media_rels;
        }
    }
    entries.push((
        "xl/media/sheet1.bin",
        r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData/></worksheet>"#,
    ));
    let err = extract_office(&build_zip(&entries), "xlsx").unwrap_err();
    assert!(format!("{err:#}").contains("unread media"), "{err:#}");
}

#[test]
fn xlsx_pass_two_rejects_forged_header_media_bin() {
    let size = MAX_XML_BYTES as usize + 64_000;
    let mut bytes = build_xlsx_with_extra_entries(0, &[("xl/media/sheet1.bin", size)]);
    forge_zip_entry_uncompressed_size(&mut bytes, b"xl/media/sheet1.bin", 16);
    let err = extract_office(&bytes, "xlsx").unwrap_err();
    assert!(forged_size_rejected(&format!("{err:#}")), "{err:#}");
}

#[test]
fn xlsx_preflight_rejects_excess_sheets_before_calamine() {
    let mut entries = sample_xlsx_entries();
    let mut sheets = String::new();
    for i in 1..=MAX_PAGES + 1 {
        sheets.push_str(&format!(
            r#"<sheet name="S{i}" sheetId="{i}" r:id="rId{i}"/>"#
        ));
    }
    let workbook = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>{sheets}</sheets>
</workbook>"#
    );
    for (name, content) in &mut entries {
        if *name == "xl/workbook.xml" {
            *content = workbook.as_str();
        }
    }
    let err = extract_office(&build_zip(&entries), "xlsx").unwrap_err();
    assert!(
        format!("{err:#}").contains(&format!("workbook exceeds {MAX_PAGES} sheets")),
        "{err:#}"
    );
}

#[test]
fn xlsx_preflight_rejects_duplicate_worksheet_targets() {
    let mut entries = sample_xlsx_entries();
    let dup_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="/xl/worksheets/sheet1.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/>
</Relationships>"#;
    for (name, content) in &mut entries {
        if *name == "xl/_rels/workbook.xml.rels" {
            *content = dup_rels;
        }
    }
    let err = extract_office(&build_zip(&entries), "xlsx").unwrap_err();
    assert!(
        format!("{err:#}").contains("duplicate worksheet target"),
        "{err:#}"
    );
}

#[test]
fn xlsx_with_legitimate_drawing_image_rel_still_extracts() {
    let mut entries = sample_xlsx_entries();
    let drawing_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image1.png"/>
</Relationships>"#;
    entries.push(("xl/drawings/_rels/drawing1.xml.rels", drawing_rels));
    entries.push(("xl/media/image1.png", "not-a-real-png-but-small"));
    let ex = extract_office(&build_zip(&entries), "xlsx").unwrap();
    assert!(ex.pages[0].text.contains("Précision FR"));
}

const PPTX_SLIDE: &str = r#"<?xml version="1.0" encoding="UTF-8"?><p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Body</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#;

fn notes_rels(target: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide" Target="{target}"/></Relationships>"#
    )
}

#[test]
fn pptx_emits_an_aliased_notes_slide_once() {
    let notes = r#"<?xml version="1.0" encoding="UTF-8"?><p:notes xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Shared note</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:notes>"#;
    let relative = notes_rels("../notesSlides/notesSlide1.xml");
    let absolute = notes_rels("/ppt/notesSlides/notesSlide1.xml");
    // Slide 1 reaches the part by name, slides 2 and 3 through two spellings of its target.
    let bytes = build_zip(&[
        ("ppt/slides/slide1.xml", PPTX_SLIDE),
        ("ppt/slides/slide2.xml", PPTX_SLIDE),
        ("ppt/slides/_rels/slide2.xml.rels", &relative),
        ("ppt/slides/slide3.xml", PPTX_SLIDE),
        ("ppt/slides/_rels/slide3.xml.rels", &absolute),
        ("ppt/notesSlides/notesSlide1.xml", notes),
    ]);
    let ex = extract_office(&bytes, "pptx").unwrap();
    assert_eq!(ex.pages.len(), 3);
    assert!(ex.pages[0].text.contains("Shared note"));
    assert!(!ex.pages[1].text.contains("Shared note"));
    assert!(!ex.pages[2].text.contains("Shared note"));
}

#[test]
fn pptx_never_rereads_a_large_aliased_notes_slide() {
    // No text, so the extracted-text limit never sees it; five reads would pass the XML budget.
    let notes = format!("<notes>{}</notes>", " ".repeat(MAX_XML_BYTES as usize - 64));
    let rels = notes_rels("../notesSlides/notesSlide1.xml");
    let names: Vec<(String, String)> = (1..=5)
        .map(|i| {
            (
                format!("ppt/slides/slide{i}.xml"),
                format!("ppt/slides/_rels/slide{i}.xml.rels"),
            )
        })
        .collect();
    let mut entries = vec![("ppt/notesSlides/notesSlide1.xml", notes.as_str())];
    for (slide, slide_rels) in &names {
        entries.push((slide, PPTX_SLIDE));
        entries.push((slide_rels, &rels));
    }
    let bytes = build_zip(&entries);
    assert_eq!(extract_office(&bytes, "pptx").unwrap().pages.len(), 5);

    let mut archive = open_bounded_zip(&bytes, ".pptx").unwrap();
    let mut read_bytes = 0;
    let mut read = || {
        read_pptx_part(
            &mut archive,
            "ppt/notesSlides/notesSlide1.xml",
            &mut read_bytes,
        )
    };
    for _ in 0..4 {
        assert!(read().unwrap().is_some());
    }
    let err = read().unwrap_err();
    assert!(err.to_string().contains("parsed XML exceeds"), "{err:#}");
}

#[test]
fn pptx_rejects_notes_targets_outside_notes_slides() {
    for target in [
        "../slideLayouts/slideLayout1.xml",
        "slide1.xml",
        "../notesSlides/../presentation.xml",
        "/ppt/notesSlidesX/notesSlide1.xml",
    ] {
        let rels = notes_rels(target);
        let bytes = build_zip(&[
            ("ppt/slides/slide1.xml", PPTX_SLIDE),
            ("ppt/slides/_rels/slide1.xml.rels", &rels),
            ("ppt/slideLayouts/slideLayout1.xml", PPTX_SLIDE),
        ]);
        let err = extract_office(&bytes, "pptx").unwrap_err();
        assert!(
            err.to_string().contains("invalid pptx relationship target"),
            "{target}: {err:#}"
        );
    }
}
