//! Pure-Rust text extraction for Office formats (`.docx`, `.pptx`, `.xlsx`, `.xls`, `.ods`).
//! Replaces Python `.venv` delegation for Office documents (#370).
use crate::extract::{self, Extraction, Page};
use anyhow::{Context, Result, bail};
use calamine::{CellType, Data, DataRef, Ods, Range, Reader, ReaderRef, Xls, Xlsx, XlsxError};
use quick_xml::{Reader as XmlReader, events::Event};
use std::{
    borrow::Cow,
    io::{Cursor, Read},
};
use zip::ZipArchive;

pub const OFFICE_EXTRACTOR: &str = "native-office-v1";
const MAX_UTF8_BYTES: usize = extract::MAX_UTF8_BYTES;
const MAX_CHARS: usize = extract::MAX_CHARS;
const MAX_PAGES: usize = extract::MAX_PAGES;
const MAX_XML_BYTES: u64 = 16_000_000;
const MAX_ZIP_ENTRIES: usize = 1_000;
const MAX_ZIP_TOTAL_BYTES: u64 = 64_000_000;
const MAX_WORKBOOK_STRING_BYTES: u64 = MAX_ZIP_TOTAL_BYTES;
// calamine materializes a dense grid over a sheet's bounding box (32 bytes per cell).
const MAX_SHEET_CELLS: u64 = 2_000_000;

pub fn is_office_ext(ext: &str) -> bool {
    extract::Kind::of(ext) == extract::Kind::Office
}

pub fn extract_office(bytes: &[u8], ext: &str) -> Result<Extraction> {
    let ext = ext.to_ascii_lowercase();
    let pages = match ext.as_str() {
        "docx" => extract_docx(bytes)?,
        "pptx" => extract_pptx(bytes)?,
        "xlsx" | "xls" | "ods" => extract_spreadsheet(bytes, &ext)?,
        _ => bail!("unsupported office extension: {ext}"),
    };
    Extraction::from_pages(pages, OFFICE_EXTRACTOR)
}

fn read_zip_entry(archive: &mut ZipArchive<Cursor<&[u8]>>, name: &str) -> Result<Option<String>> {
    let Ok(file) = archive.by_name(name) else {
        return Ok(None);
    };
    // Cap initial allocation so a forged ZIP header cannot pre-allocate 16 MiB for a tiny entry.
    let cap = (file.size().min(64 * 1024)) as usize;
    let mut buf = Vec::with_capacity(cap);
    file.take(MAX_XML_BYTES + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("reading {name}"))?;
    if buf.len() as u64 > MAX_XML_BYTES {
        bail!("zip entry {name} exceeded XML size limit");
    }
    let text = String::from_utf8(buf).with_context(|| format!("decoding UTF-8 in {name}"))?;
    Ok(Some(text))
}

fn heading_level_from_style(style: &str) -> Option<usize> {
    let lower = style.trim().to_ascii_lowercase();
    if lower == "title" || lower == "titre" {
        return Some(1);
    }
    if lower == "subtitle" || lower == "soustitre" {
        return Some(2);
    }
    for prefix in ["heading", "titre"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let digits = rest.trim();
            if let Ok(lvl) = digits.parse::<usize>()
                && (1..=6).contains(&lvl)
            {
                return Some(lvl);
            }
        }
    }
    None
}

fn attr_value(e: &quick_xml::events::BytesStart<'_>, target: &str) -> Option<String> {
    for attr in e.attributes().flatten() {
        if attr.key.as_ref() == target || attr.key.local_name().as_ref() == target {
            return Some(
                attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                    .map_or_else(|_| attr.value.as_ref().to_string(), |v| v.into_owned()),
            );
        }
    }
    None
}

fn resolve_general_ref(e: &quick_xml::events::BytesRef<'_>) -> Option<char> {
    if let Ok(Some(ch)) = e.resolve_char_ref() {
        Some(ch)
    } else {
        match e.as_ref() {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => None,
        }
    }
}

fn ensure_text_budget(bytes: usize, chars: usize) -> Result<()> {
    if bytes > MAX_UTF8_BYTES || chars > MAX_CHARS {
        bail!("extracted text limit exceeded");
    }
    Ok(())
}

fn push_para_str(
    para_buf: &mut String,
    para_bytes: &mut usize,
    budget_bytes: &mut usize,
    budget_chars: &mut usize,
    text: &str,
) -> Result<()> {
    let bytes = budget_bytes.saturating_add(text.len());
    let chars = budget_chars.saturating_add(text.chars().count());
    ensure_text_budget(bytes, chars)?;
    para_buf.push_str(text);
    *para_bytes = para_bytes.saturating_add(text.len());
    *budget_bytes = bytes;
    *budget_chars = chars;
    Ok(())
}

fn push_para_char(
    para_buf: &mut String,
    para_bytes: &mut usize,
    budget_bytes: &mut usize,
    budget_chars: &mut usize,
    ch: char,
) -> Result<()> {
    let len = ch.len_utf8();
    let bytes = budget_bytes.saturating_add(len);
    let chars = budget_chars.saturating_add(1);
    ensure_text_budget(bytes, chars)?;
    para_buf.push(ch);
    *para_bytes = para_bytes.saturating_add(len);
    *budget_bytes = bytes;
    *budget_chars = chars;
    Ok(())
}

fn extract_docx(bytes: &[u8]) -> Result<Vec<Page>> {
    let mut archive = open_bounded_zip(bytes, ".docx")?;
    let Some(xml) = read_zip_entry(&mut archive, "word/document.xml")? else {
        bail!("missing word/document.xml");
    };
    let text = parse_docx_xml(&xml)?;
    Ok(vec![Page { page: 0, text }])
}

fn parse_docx_xml(xml: &str) -> Result<String> {
    parse_ooxml(xml, OoxmlMode::Docx)
}

fn parse_pptx_xml(xml: &str, emit_headings: bool) -> Result<String> {
    parse_ooxml(xml, OoxmlMode::Pptx { emit_headings })
}

/// Which OOXML flavour [`parse_ooxml`] is reading. The two share one event
/// loop (paragraphs, tables, text budget); only the heading source and the
/// inline break tags differ.
#[derive(Clone, Copy)]
enum OoxmlMode {
    /// `w:` markup: headings from `pStyle`; `tab` is a tab, `br` and `cr` break.
    Docx,
    /// `a:`/`p:` markup: headings from the shape's `ph` type; only `br` breaks.
    Pptx { emit_headings: bool },
}

impl OoxmlMode {
    fn label(self) -> &'static str {
        match self {
            Self::Docx => "docx",
            Self::Pptx { .. } => "pptx",
        }
    }

    fn is_docx(self) -> bool {
        matches!(self, Self::Docx)
    }

    fn reads_placeholders(self) -> bool {
        matches!(
            self,
            Self::Pptx {
                emit_headings: true
            }
        )
    }
}

/// `Some(level)` when the placeholder carries a `type` attribute (the level is
/// `None` for non-title types), `None` when it has no `type`.
fn placeholder_heading_level(e: &quick_xml::events::BytesStart<'_>) -> Option<Option<usize>> {
    attr_value(e, "type").map(|t| match t.as_str() {
        "title" | "ctrTitle" => Some(1),
        "subTitle" => Some(2),
        _ => None,
    })
}

const MAX_PARA_DEPTH: usize = 64;

struct ParaFrame {
    buf: String,
    heading_lvl: Option<usize>,
    in_cell: bool,
}

#[derive(Default)]
struct OoxmlWriter {
    out: String,
    in_table: usize,
    in_row: bool,
    in_cell: bool,
    in_text: bool,
    para_stack: Vec<ParaFrame>,
    para_bytes: usize,
    budget_bytes: usize,
    budget_chars: usize,
    cell_buf: String,
    row_buf: String,
    row_has_cells: bool,
    row_has_text: bool,
    shape_heading_lvl: Option<usize>,
    in_shape: bool,
    shape_emitted_heading: bool,
}

impl OoxmlWriter {
    fn add_synthetic(&mut self, text: &str) -> Result<()> {
        let bytes = self.budget_bytes.saturating_add(text.len());
        let chars = self.budget_chars.saturating_add(text.chars().count());
        ensure_text_budget(bytes, chars)?;
        self.budget_bytes = bytes;
        self.budget_chars = chars;
        Ok(())
    }
}

fn parse_ooxml(xml: &str, mode: OoxmlMode) -> Result<String> {
    let docx = mode.is_docx();
    let mut reader = XmlReader::from_str(xml);
    reader.config_mut().trim_text(false);

    let mut writer = OoxmlWriter::default();

    loop {
        match reader.read_event() {
            Ok(ev @ (Event::Start(_) | Event::Empty(_))) => {
                let is_start = matches!(ev, Event::Start(_));
                let (Event::Start(e) | Event::Empty(e)) = ev else {
                    unreachable!("matched Start or Empty above");
                };
                match e.local_name().as_ref() {
                    "pStyle" if docx && !writer.para_stack.is_empty() && writer.in_table == 0 => {
                        if let Some(val) = attr_value(&e, "val")
                            && let Some(frame) = writer.para_stack.last_mut()
                        {
                            frame.heading_lvl = heading_level_from_style(&val);
                        }
                    }
                    "ph" if writer.in_shape && mode.reads_placeholders() => {
                        if let Some(lvl) = placeholder_heading_level(&e) {
                            writer.shape_heading_lvl = lvl;
                        }
                    }
                    "tab" if docx && !writer.para_stack.is_empty() => {
                        if let Some(frame) = writer.para_stack.last_mut() {
                            push_para_char(
                                &mut frame.buf,
                                &mut writer.para_bytes,
                                &mut writer.budget_bytes,
                                &mut writer.budget_chars,
                                '\t',
                            )?;
                        }
                    }
                    "br" if !writer.para_stack.is_empty() => {
                        if let Some(frame) = writer.para_stack.last_mut() {
                            push_para_char(
                                &mut frame.buf,
                                &mut writer.para_bytes,
                                &mut writer.budget_bytes,
                                &mut writer.budget_chars,
                                '\n',
                            )?;
                        }
                    }
                    "cr" if docx && !writer.para_stack.is_empty() => {
                        if let Some(frame) = writer.para_stack.last_mut() {
                            push_para_char(
                                &mut frame.buf,
                                &mut writer.para_bytes,
                                &mut writer.budget_bytes,
                                &mut writer.budget_chars,
                                '\n',
                            )?;
                        }
                    }
                    "sp" if !docx && is_start => {
                        writer.in_shape = true;
                        writer.shape_heading_lvl = None;
                        writer.shape_emitted_heading = false;
                    }
                    "tbl" if is_start => writer.in_table += 1,
                    "tr" if is_start && writer.in_table == 1 => {
                        writer.in_row = true;
                        writer.row_buf.clear();
                        writer.row_has_cells = false;
                        writer.row_has_text = false;
                    }
                    "tc" if is_start && writer.in_table == 1 && writer.in_row => {
                        writer.in_cell = true;
                        writer.cell_buf.clear();
                    }
                    "p" if is_start => {
                        if writer.para_stack.len() >= MAX_PARA_DEPTH {
                            bail!("OOXML paragraph nesting exceeds {MAX_PARA_DEPTH}");
                        }
                        writer.para_stack.push(ParaFrame {
                            buf: String::new(),
                            heading_lvl: None,
                            in_cell: writer.in_cell,
                        });
                    }
                    "t" if is_start && !writer.para_stack.is_empty() => writer.in_text = true,
                    _ => {}
                }
            }
            Ok(Event::Text(e)) if writer.in_text => {
                if let Some(frame) = writer.para_stack.last_mut() {
                    push_para_str(
                        &mut frame.buf,
                        &mut writer.para_bytes,
                        &mut writer.budget_bytes,
                        &mut writer.budget_chars,
                        e.as_ref(),
                    )?;
                }
            }
            Ok(Event::GeneralRef(e)) if writer.in_text => {
                if let Some(ch) = resolve_general_ref(&e)
                    && let Some(frame) = writer.para_stack.last_mut()
                {
                    push_para_char(
                        &mut frame.buf,
                        &mut writer.para_bytes,
                        &mut writer.budget_bytes,
                        &mut writer.budget_chars,
                        ch,
                    )?;
                }
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "t" => writer.in_text = false,
                "p" => {
                    if let Some(frame) = writer.para_stack.pop() {
                        writer.para_bytes = writer.para_bytes.saturating_sub(frame.buf.len());
                        let trimmed = frame.buf.trim();
                        writer.budget_bytes = writer
                            .budget_bytes
                            .saturating_sub(frame.buf.len().saturating_sub(trimmed.len()));
                        writer.budget_chars = writer.budget_chars.saturating_sub(
                            frame
                                .buf
                                .chars()
                                .count()
                                .saturating_sub(trimmed.chars().count()),
                        );
                        if !trimmed.is_empty() {
                            let lvl = if docx {
                                frame.heading_lvl
                            } else {
                                writer.shape_heading_lvl
                            };
                            if frame.in_cell {
                                if !writer.cell_buf.is_empty() {
                                    writer.add_synthetic(" ")?;
                                    writer.cell_buf.push(' ');
                                }
                                writer.cell_buf.push_str(trimmed);
                            } else if let Some(lvl) = lvl
                                && (docx || !writer.shape_emitted_heading)
                            {
                                writer.shape_emitted_heading = true;
                                for _ in 0..lvl {
                                    writer.add_synthetic("#")?;
                                    writer.out.push('#');
                                }
                                writer.add_synthetic(" ")?;
                                writer.out.push(' ');
                                writer.out.push_str(trimmed);
                                writer.add_synthetic("\n")?;
                                writer.out.push('\n');
                            } else {
                                writer.out.push_str(trimmed);
                                writer.add_synthetic("\n")?;
                                writer.out.push('\n');
                            }
                        }
                        ensure_text_budget(writer.budget_bytes, writer.budget_chars)?;
                    }
                }
                "tc" if writer.in_table == 1 && writer.in_cell => {
                    writer.in_cell = false;
                    if writer.row_has_cells {
                        writer.add_synthetic(" | ")?;
                        writer.row_buf.push_str(" | ");
                    }
                    let cell = writer.cell_buf.trim();
                    writer.row_has_cells = true;
                    writer.row_has_text |= !cell.is_empty();
                    writer.row_buf.push_str(cell);
                    writer.cell_buf.clear();
                    ensure_text_budget(writer.budget_bytes, writer.budget_chars)?;
                }
                "tr" if writer.in_table == 1 && writer.in_row => {
                    writer.in_row = false;
                    if writer.row_has_text {
                        writer.out.push_str(&writer.row_buf);
                        writer.add_synthetic("\n")?;
                        writer.out.push('\n');
                    }
                    writer.row_buf.clear();
                    writer.row_has_cells = false;
                    writer.row_has_text = false;
                    ensure_text_budget(writer.budget_bytes, writer.budget_chars)?;
                }
                "tbl" => writer.in_table = writer.in_table.saturating_sub(1),
                "sp" if !docx => {
                    writer.in_shape = false;
                    writer.shape_heading_lvl = None;
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(e) => bail!("XML parse error in {}: {e}", mode.label()),
            _ => {}
        }
    }
    Ok(writer.out)
}

fn normalize_pptx_target(target: &str) -> Result<String> {
    if target.contains('\\') || target.contains('\0') {
        bail!("invalid pptx relationship target: {target}");
    }
    let (mut parts, rest) = if let Some(rest) = target.strip_prefix('/') {
        (Vec::new(), rest.trim_start_matches('/'))
    } else {
        (vec!["ppt", "slides"], target)
    };
    for seg in rest.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    bail!("invalid pptx relationship target: {target}");
                }
            }
            s => parts.push(s),
        }
    }
    let normalized = parts.join("/");
    if !normalized.starts_with("ppt/") || !normalized.ends_with(".xml") {
        bail!("invalid pptx relationship target: {target}");
    }
    Ok(normalized)
}

fn resolve_pptx_notes_target(rels_xml: &str) -> Result<Option<String>> {
    let mut reader = XmlReader::from_str(rels_xml);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e) | Event::Empty(e)) if e.local_name().as_ref() == "Relationship" => {
                let is_notes = attr_value(&e, "Type")
                    .as_deref()
                    .is_some_and(|t| t.ends_with("/notesSlide"));
                let is_external = attr_value(&e, "TargetMode")
                    .as_deref()
                    .is_some_and(|m| m.eq_ignore_ascii_case("external"));
                if is_notes
                    && !is_external
                    && let Some(target) = attr_value(&e, "Target")
                {
                    return Ok(Some(normalize_pptx_target(&target)?));
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => bail!("XML parse error in pptx .rels: {e}"),
            _ => {}
        }
    }
    Ok(None)
}

fn extract_pptx(bytes: &[u8]) -> Result<Vec<Page>> {
    let mut archive = open_bounded_zip(bytes, ".pptx")?;
    let mut slides: Vec<(u32, String)> = Vec::new();
    for i in 0..archive.len() {
        let Some(Ok(name)) = archive.name_for_index(i) else {
            continue;
        };
        if let Some(rest) = name
            .strip_prefix("ppt/slides/slide")
            .and_then(|s| s.strip_suffix(".xml"))
            && let Ok(num) = rest.parse::<u32>()
        {
            slides.push((num, rest.to_owned()));
        }
    }
    slides.sort_by_key(|(n, _)| *n);
    if slides.len() > MAX_PAGES {
        bail!("presentation exceeds {MAX_PAGES} slides");
    }

    let mut pages = Vec::with_capacity(slides.len());
    let mut total = 0usize;
    for (num, suffix) in slides {
        let path = format!("ppt/slides/slide{suffix}.xml");
        let Some(xml) = read_zip_entry(&mut archive, &path)? else {
            continue;
        };
        let mut text = parse_pptx_xml(&xml, true)?;
        let rels_path = format!("ppt/slides/_rels/slide{suffix}.xml.rels");
        let notes_xml = match read_zip_entry(&mut archive, &rels_path)? {
            Some(rels_xml) => match resolve_pptx_notes_target(&rels_xml)? {
                Some(path) => read_zip_entry(&mut archive, &path)?,
                None => None,
            },
            None => match read_zip_entry(
                &mut archive,
                &format!("ppt/notesSlides/notesSlide{suffix}.xml"),
            )? {
                None if suffix != num.to_string() => read_zip_entry(
                    &mut archive,
                    &format!("ppt/notesSlides/notesSlide{num}.xml"),
                )?,
                notes => notes,
            },
        };
        if let Some(notes_xml) = notes_xml {
            let notes = parse_pptx_xml(&notes_xml, false)?;
            if !notes.trim().is_empty() {
                text.push_str("\n[Notes]\n");
                text.push_str(notes.trim());
                text.push('\n');
            }
        }
        total += text.len();
        if total > MAX_UTF8_BYTES {
            bail!("extracted text limit exceeded");
        }
        pages.push(Page {
            page: i64::from(num),
            text,
        });
    }
    Ok(pages)
}

/// Borrowed view of a calamine cell, shared by owned `Data` and streamed `DataRef`.
enum CellView<'a> {
    Empty,
    Text(&'a str),
    Float(f64),
    Int(i64),
    Bool(bool),
    Other(&'a dyn std::fmt::Display),
}

impl<'a> From<&'a Data> for CellView<'a> {
    fn from(cell: &'a Data) -> Self {
        match cell {
            Data::Empty => CellView::Empty,
            Data::String(s) | Data::DateTimeIso(s) | Data::DurationIso(s) => CellView::Text(s),
            Data::Float(f) => CellView::Float(*f),
            Data::Int(i) => CellView::Int(*i),
            Data::Bool(b) => CellView::Bool(*b),
            Data::DateTime(dt) => CellView::Other(dt),
            Data::Error(e) => CellView::Other(e),
        }
    }
}

impl<'a> From<&'a DataRef<'_>> for CellView<'a> {
    fn from(cell: &'a DataRef<'_>) -> Self {
        match cell {
            DataRef::Empty => CellView::Empty,
            DataRef::String(s) | DataRef::DateTimeIso(s) | DataRef::DurationIso(s) => {
                CellView::Text(s)
            }
            DataRef::SharedString(s) => CellView::Text(s),
            DataRef::Float(f) => CellView::Float(*f),
            DataRef::Int(i) => CellView::Int(*i),
            DataRef::Bool(b) => CellView::Bool(*b),
            DataRef::DateTime(dt) => CellView::Other(dt),
            DataRef::Error(e) => CellView::Other(e),
        }
    }
}

fn is_cell_empty<'a>(cell: impl Into<CellView<'a>>) -> bool {
    match cell.into() {
        CellView::Empty => true,
        CellView::Text(s) => s.trim().is_empty(),
        _ => false,
    }
}

fn write_formatted_cell<'a>(cell: impl Into<CellView<'a>>, out: &mut String) {
    use std::fmt::Write as _;
    match cell.into() {
        CellView::Empty => {}
        CellView::Text(s) => out.push_str(s.trim()),
        CellView::Float(f) => {
            if f.fract() == 0.0 && f.abs() < 1e15 {
                let _ = write!(out, "{}", f as i64);
            } else {
                let _ = write!(out, "{f}");
            }
        }
        CellView::Int(i) => {
            let _ = write!(out, "{i}");
        }
        CellView::Bool(b) => {
            let _ = write!(out, "{b}");
        }
        CellView::Other(v) => {
            let _ = write!(out, "{v}");
        }
    }
}

fn open_bounded_zip<'a>(bytes: &'a [u8], label: &str) -> Result<ZipArchive<Cursor<&'a [u8]>>> {
    let mut archive =
        ZipArchive::new(Cursor::new(bytes)).with_context(|| format!("opening {label} zip"))?;
    validate_zip_bounds(&mut archive, label)?;
    Ok(archive)
}

fn zip_entry_name(
    name: std::result::Result<Cow<'_, str>, zip::result::ZipError>,
    index: usize,
) -> String {
    name.map(Cow::into_owned)
        .unwrap_or_else(|_| format!("#{index}"))
}

/// Binary parts that no extractor reads: images, audio, video, OLE embeddings,
/// printer settings. Everything else (XML, rels, `.bin` such as vbaProject) is
/// still inflated and bounded during validation.
fn is_unread_media(name: &str) -> bool {
    const MEDIA_DIRS: [&str; 3] = ["media", "embeddings", "printerSettings"];
    const MEDIA_EXTS: [&str; 17] = [
        "png", "jpg", "jpeg", "gif", "bmp", "tif", "tiff", "emf", "wmf", "webp", "svg", "wav",
        "mp3", "mp4", "m4a", "mov", "wdp",
    ];
    let mut parts = name.rsplit('/');
    let file = parts.next().unwrap_or_default();
    let in_media_dir = parts.any(|dir| MEDIA_DIRS.iter().any(|m| dir.eq_ignore_ascii_case(m)));
    let media_ext = file
        .rsplit_once('.')
        .is_some_and(|(_, ext)| MEDIA_EXTS.iter().any(|m| ext.eq_ignore_ascii_case(m)));
    // A `media/` directory only exempts non-XML parts: `.xml`/`.rels` stay checked.
    let xml_like = file.rsplit_once('.').is_some_and(|(_, ext)| {
        ext.eq_ignore_ascii_case("xml") || ext.eq_ignore_ascii_case("rels")
    });
    media_ext || (in_media_dir && !xml_like)
}

fn validate_zip_bounds(archive: &mut ZipArchive<Cursor<&[u8]>>, label: &str) -> Result<()> {
    let entry_count = archive.len();
    if entry_count > MAX_ZIP_ENTRIES {
        bail!("{label} zip exceeds {MAX_ZIP_ENTRIES} entries");
    }

    // Pass 1: fail closed on declared header sizes before decompressing any bytes.
    let mut declared_total: u64 = 0;
    for i in 0..entry_count {
        let entry = archive
            .by_index(i)
            .with_context(|| format!("inspecting {label} zip entry #{i}"))?;
        let entry_name = zip_entry_name(entry.name(), i);
        let declared = entry.size();
        if declared > MAX_XML_BYTES {
            bail!("{label} zip entry {entry_name} exceeds size limit");
        }
        declared_total = declared_total.saturating_add(declared);
        if declared_total > MAX_ZIP_TOTAL_BYTES {
            bail!("{label} zip total decompressed size exceeds limit");
        }
    }

    // Pass 2: verify actual decompressed stream lengths via bounded sink copy so
    // forged ZIP headers cannot bypass the per-entry or cumulative limits.
    // Embedded media is never opened by any extractor or by calamine, so it is
    // not inflated (a forged header there cannot hurt); its declared size still
    // counted in pass 1. Unnamed or unreadable names fail closed (inflated).
    let mut actual_total: u64 = 0;
    for i in 0..entry_count {
        if let Some(Ok(name)) = archive.name_for_index(i)
            && is_unread_media(&name)
        {
            continue;
        }
        let entry = archive
            .by_index(i)
            .with_context(|| format!("reading {label} zip entry #{i}"))?;
        let entry_name = zip_entry_name(entry.name(), i);
        let remaining_total = MAX_ZIP_TOTAL_BYTES - actual_total;
        let entry_limit = MAX_XML_BYTES.min(remaining_total);
        let mut limited = entry.take(entry_limit.saturating_add(1));
        let written = std::io::copy(&mut limited, &mut std::io::sink())
            .with_context(|| format!("decompressing {label} zip entry {entry_name}"))?;
        if written > MAX_XML_BYTES {
            bail!("{label} zip entry {entry_name} exceeded decompressed size limit");
        }
        actual_total = actual_total.saturating_add(written);
        if actual_total > MAX_ZIP_TOTAL_BYTES {
            bail!("{label} zip total decompressed size exceeded limit");
        }
    }

    Ok(())
}

fn sheet_area(rows: (u32, u32), cols: (u32, u32)) -> u64 {
    let height = u64::from(rows.1.saturating_sub(rows.0)).saturating_add(1);
    let width = u64::from(cols.1.saturating_sub(cols.0)).saturating_add(1);
    height.saturating_mul(width)
}

fn charge_workbook_cells(total: &mut u64, sheet_cells: u64) -> Result<()> {
    *total = total.saturating_add(sheet_cells);
    if *total > MAX_SHEET_CELLS {
        bail!("workbook exceeds {MAX_SHEET_CELLS} cells");
    }
    Ok(())
}

fn charge_workbook_strings(total: &mut u64, bytes: u64, copies: u64) -> Result<()> {
    *total = total.saturating_add(bytes.saturating_mul(copies));
    if *total > MAX_WORKBOOK_STRING_BYTES {
        bail!("workbook expanded strings exceed {MAX_WORKBOOK_STRING_BYTES} bytes");
    }
    Ok(())
}

/// Streams the populated cells of an xlsx sheet and fails once their bounding box
/// is larger than `MAX_SHEET_CELLS`, before calamine allocates the dense range.
fn ensure_sheet_bounds(xlsx: &mut Xlsx<Cursor<&[u8]>>, name: &str) -> Result<u64> {
    let mut reader = match xlsx.worksheet_cells_reader(name) {
        Ok(reader) => reader,
        // calamine returns an empty range for non-worksheet parts.
        Err(XlsxError::NotAWorksheet(_)) => return Ok(0),
        Err(e) => return Err(e).with_context(|| format!("reading sheet {name}")),
    };
    let (mut rows, mut cols) = ((u32::MAX, 0u32), (u32::MAX, 0u32));
    let mut area = 0;
    while let Some(cell) = reader
        .next_cell()
        .with_context(|| format!("reading sheet {name}"))?
    {
        if matches!(cell.get_value(), DataRef::Empty) {
            continue;
        }
        rows = (
            rows.0.min(cell.get_position().0),
            rows.1.max(cell.get_position().0),
        );
        cols = (
            cols.0.min(cell.get_position().1),
            cols.1.max(cell.get_position().1),
        );
        area = sheet_area(rows, cols);
        if area > MAX_SHEET_CELLS {
            bail!("sheet {name} is too sparse or large (over {MAX_SHEET_CELLS} cells spanned)");
        }
    }
    Ok(area)
}

fn ods_exact_attr<'a>(
    e: &'a quick_xml::events::BytesStart<'a>,
    target: &str,
) -> Option<std::borrow::Cow<'a, str>> {
    for attr in e.attributes().flatten() {
        if attr.key.as_ref() == target {
            return Some(attr.value);
        }
    }
    None
}

fn ods_parse_repeat(e: &quick_xml::events::BytesStart<'_>, target: &str) -> Result<u64> {
    let Some(val) = ods_exact_attr(e, target) else {
        return Ok(1);
    };
    val.trim()
        .parse::<u64>()
        .with_context(|| format!("invalid ODS repeat count {val:?}"))
}

struct OdsCell {
    repeats: u64,
    non_empty: bool,
    text_bytes: u64,
}

impl OdsCell {
    fn new(e: &quick_xml::events::BytesStart<'_>) -> Result<Self> {
        let mut cell = Self {
            repeats: 1,
            non_empty: false,
            text_bytes: 0,
        };
        for attr in e.attributes() {
            let attr = attr?;
            match attr.key.as_ref() {
                "table:number-columns-repeated" => {
                    let val = attr.value.as_ref();
                    cell.repeats = val
                        .trim()
                        .parse::<u64>()
                        .with_context(|| format!("invalid ODS repeat count {val:?}"))?;
                }
                "office:string-value"
                | "office:date-value"
                | "office:time-value"
                | "table:formula" => {
                    cell.non_empty = true;
                    cell.add_text(attr.value.as_ref().len() as u64);
                }
                "office:value" | "office:boolean-value" | "calcext:value-type" => {
                    cell.non_empty = true;
                }
                "office:value-type" if attr.value.as_ref() == "string" => {
                    cell.non_empty = true;
                }
                _ => {}
            }
        }
        Ok(cell)
    }

    fn add_text(&mut self, bytes: u64) {
        self.text_bytes = self.text_bytes.saturating_add(bytes);
    }

    fn finish(self, grid: &mut OdsSheetGrid, total_text: &mut u64) -> Result<()> {
        // Calamine clones strings for columns before it expands repeated rows.
        let copies = self.repeats.saturating_mul(grid.row_repeats.max(1));
        charge_workbook_strings(total_text, self.text_bytes, copies.max(1))?;
        grid.finish_cell(self.repeats, self.non_empty)
    }
}

type GridBounds = ((u64, u64), (u64, u64));

/// Running state of one ODS sheet while its rows and cells stream past.
#[derive(Default)]
struct OdsSheetGrid {
    row_cursor: u64,
    row_repeats: u64,
    col_cursor: u64,
    pending_empty_cols: u64,
    row_has_non_empty: bool,
    pushed_cells: u64,
    expanded_cells: u64,
    bounds: Option<GridBounds>,
}

impl OdsSheetGrid {
    fn start_row(&mut self, repeats: u64) {
        // A zero-repeat row still contributes to calamine's intermediate grid.
        self.row_repeats = repeats.max(1);
        self.col_cursor = 0;
        self.pending_empty_cols = 0;
        self.row_has_non_empty = false;
    }

    fn skip_empty_row(&mut self, repeats: u64) -> Result<()> {
        self.row_cursor = self
            .row_cursor
            .checked_add(repeats.max(1))
            .context("ODS row offset overflow")?;
        Ok(())
    }

    /// Commits one cell (with its column repeat) to the current row.
    fn finish_cell(&mut self, repeats: u64, non_empty: bool) -> Result<()> {
        self.pushed_cells = self.pushed_cells.saturating_add(self.pending_empty_cols);
        self.pending_empty_cols = 0;
        if non_empty && repeats > 0 {
            self.pushed_cells = self.pushed_cells.saturating_add(repeats);
            self.record_non_empty(repeats)?;
        } else {
            self.pending_empty_cols = repeats;
        }
        if self.pushed_cells > MAX_SHEET_CELLS {
            bail!("ODS sheet exceeds {MAX_SHEET_CELLS} cells");
        }
        self.col_cursor = self
            .col_cursor
            .checked_add(repeats)
            .context("ODS column offset overflow")?;
        Ok(())
    }

    fn record_non_empty(&mut self, cell_repeats: u64) -> Result<()> {
        self.row_has_non_empty = true;
        if self.row_repeats > MAX_SHEET_CELLS {
            bail!("ODS sheet row repeat exceeds {MAX_SHEET_CELLS} cells");
        }
        let r0 = self.row_cursor;
        let r1 = self.row_cursor.saturating_add(self.row_repeats - 1);
        let c0 = self.col_cursor;
        let c1 = self.col_cursor.saturating_add(cell_repeats - 1);
        let next = match self.bounds {
            Some(((min_r, max_r), (min_c, max_c))) => (
                (min_r.min(r0), max_r.max(r1)),
                (min_c.min(c0), max_c.max(c1)),
            ),
            None => ((r0, r1), (c0, c1)),
        };
        self.bounds = Some(next);
        if self.area() > MAX_SHEET_CELLS {
            bail!("ODS sheet bounding box exceeds {MAX_SHEET_CELLS} cells");
        }
        Ok(())
    }

    fn end_row(&mut self) -> Result<()> {
        if self.row_has_non_empty {
            // calamine clones non-empty rows for each repeat.
            let active_cols = self.col_cursor.saturating_sub(self.pending_empty_cols);
            let repeated_cells = self.row_repeats.saturating_mul(active_cols);
            self.expanded_cells = self.expanded_cells.saturating_add(repeated_cells);
            if self.expanded_cells > MAX_SHEET_CELLS {
                bail!("ODS sheet repeated rows exceed {MAX_SHEET_CELLS} cells");
            }
        }
        self.skip_empty_row(self.row_repeats)
    }

    fn area(&self) -> u64 {
        self.bounds.map_or(0, |((r0, r1), (c0, c1))| {
            let height = r1.saturating_sub(r0).saturating_add(1);
            let width = c1.saturating_sub(c0).saturating_add(1);
            height.saturating_mul(width)
        })
    }
}

fn ensure_ods_bounds(archive: &mut ZipArchive<Cursor<&[u8]>>) -> Result<()> {
    let Some(xml) = read_zip_entry(archive, "content.xml")? else {
        bail!("missing content.xml in .ods archive");
    };
    check_ods_xml(&xml, &mut WorkbookBudget::default())
}

#[derive(Default)]
struct WorkbookBudget {
    cells: u64,
    text_bytes: u64,
}

fn check_ods_xml(xml: &str, budget: &mut WorkbookBudget) -> Result<()> {
    let mut reader = XmlReader::from_str(xml);
    reader.config_mut().trim_text(false);

    let mut table_count = 0usize;
    // `Some` while inside a `<table:table>`.
    let mut grid: Option<OdsSheetGrid> = None;
    let mut in_row = false;
    let mut cell: Option<OdsCell> = None;

    loop {
        match reader.read_event() {
            Ok(ev @ (Event::Start(_) | Event::Empty(_))) => {
                let is_start = matches!(ev, Event::Start(_));
                let (Event::Start(e) | Event::Empty(e)) = ev else {
                    unreachable!("matched Start or Empty above");
                };
                match (e.name().as_ref(), grid.as_mut()) {
                    // A nested table makes calamine's sheet and cell boundaries ambiguous.
                    ("table:table", Some(_)) => bail!("nested table in ODS sheet"),
                    ("table:table", _) => {
                        table_count += 1;
                        if table_count > MAX_PAGES {
                            bail!("workbook exceeds {MAX_PAGES} sheets");
                        }
                        if is_start {
                            grid = Some(OdsSheetGrid::default());
                        }
                    }
                    ("table:table-row", Some(_)) if in_row => bail!("nested row in ODS sheet"),
                    ("table:table-row", Some(grid)) => {
                        let rep = ods_parse_repeat(&e, "table:number-rows-repeated")?;
                        if is_start {
                            in_row = true;
                            grid.start_row(rep);
                        } else {
                            grid.skip_empty_row(rep)?;
                        }
                    }
                    ("table:table-cell" | "table:covered-table-cell", Some(grid)) if in_row => {
                        if cell.is_some() {
                            bail!("nested cell in ODS sheet");
                        }
                        let next = OdsCell::new(&e)?;
                        if is_start {
                            cell = Some(next);
                        } else {
                            next.finish(grid, &mut budget.text_bytes)?;
                        }
                    }
                    ("text:s", _) => {
                        if let Some(cell) = cell.as_mut() {
                            let spaces = match ods_exact_attr(&e, "text:c") {
                                Some(value) => {
                                    quick_xml::escape::unescape(&value)?.parse::<i32>()?
                                }
                                None => 1,
                            };
                            // Calamine caps generated spaces at 32,767 per cell.
                            cell.add_text(u64::try_from(spaces).unwrap_or(0).min(32_767));
                        }
                    }
                    ("text:p" | "text:tab" | "text:line-break", _) => {
                        if let Some(cell) = cell.as_mut() {
                            cell.add_text(1);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) => {
                if let Some(cell) = cell.as_mut() {
                    cell.add_text(e.as_ref().len() as u64);
                }
            }
            Ok(Event::GeneralRef(_)) => {
                if let Some(cell) = cell.as_mut() {
                    cell.add_text(4);
                }
            }
            Ok(Event::End(e)) => match (e.name().as_ref(), grid.as_mut()) {
                ("table:table-cell" | "table:covered-table-cell", Some(grid)) if cell.is_some() => {
                    if let Some(cell) = cell.take() {
                        cell.finish(grid, &mut budget.text_bytes)?;
                    }
                }
                ("table:table-row", Some(grid)) if in_row => {
                    in_row = false;
                    grid.end_row()?;
                }
                ("table:table", Some(sheet)) => {
                    charge_workbook_cells(
                        &mut budget.cells,
                        sheet
                            .area()
                            .max(sheet.pushed_cells)
                            .max(sheet.expanded_cells),
                    )?;
                    grid = None;
                }
                _ => {}
            },
            Ok(Event::Eof) if grid.is_some() => bail!("unclosed ODS sheet"),
            Ok(Event::Eof) => break,
            Err(e) => bail!("XML parse error in ods: {e}"),
            _ => {}
        }
    }
    Ok(())
}

fn cfb_extract_workbook_stream(bytes: &[u8]) -> Result<Vec<u8>> {
    // Use the same root-directory lookup as calamine, including its case folding
    // and MiniStream handling, so the preflight inspects the actual parsed stream.
    let mut compound =
        cfb::CompoundFile::open(Cursor::new(bytes)).context("not a valid OLE2/CFB .xls file")?;
    let workbook = compound
        .open_stream("Workbook")
        .or_else(|_| compound.open_stream("Book"))
        .context("missing Workbook stream in .xls CFB")?;
    let limit = MAX_ZIP_TOTAL_BYTES.min(bytes.len() as u64);
    if workbook.len() > limit {
        bail!("CFB Workbook stream size exceeds limit");
    }
    let mut stream = Vec::new();
    workbook
        .take(limit.saturating_add(1))
        .read_to_end(&mut stream)?;
    if stream.len() as u64 > limit {
        bail!("CFB Workbook stream size exceeds limit");
    }
    Ok(stream)
}

fn next_biff_record<'a>(input: &mut &'a [u8]) -> Result<Option<(u16, &'a [u8])>> {
    if input.is_empty() {
        return Ok(None);
    }
    let (&[typ_lo, typ_hi, len_lo, len_hi], records) =
        input.split_first_chunk().context("truncated BIFF header")?;
    let len = usize::from(u16::from_le_bytes([len_lo, len_hi]));
    let (record, rest) = records
        .split_at_checked(len)
        .context("truncated BIFF record")?;
    *input = rest;
    Ok(Some((u16::from_le_bytes([typ_lo, typ_hi]), record)))
}

fn take_biff_bytes<const N: usize>(input: &mut &[u8]) -> Result<[u8; N]> {
    let (bytes, rest) = input.split_first_chunk().context("truncated BIFF field")?;
    *input = rest;
    Ok(*bytes)
}

/// Bound the decoded UTF-8 length of each SST entry without materializing its text.
fn xls_shared_string_sizes<'a>(mut data: &'a [u8], globals: &mut &'a [u8]) -> Result<Vec<u64>> {
    take_biff_bytes::<8>(&mut data)?; // Neither declared string count controls parsing.
    let mut segments = Vec::new();
    while globals.starts_with(&0x003Cu16.to_le_bytes()) {
        let (_, continuation) = next_biff_record(globals)?.context("missing BIFF continuation")?;
        if continuation.is_empty() {
            bail!("empty BIFF shared string continuation");
        }
        segments.push(continuation);
    }
    let mut rest = segments.into_iter();
    let mut sizes = Vec::new();
    while !data.is_empty() || !rest.as_slice().is_empty() {
        if data.is_empty() {
            data = rest
                .next()
                .context("missing BIFF shared string continuation")?;
        }
        let mut chars = usize::from(u16::from_le_bytes(take_biff_bytes(&mut data)?));
        let [flags] = take_biff_bytes(&mut data)?;
        let runs = if flags & 8 == 0 {
            0
        } else {
            usize::from(u16::from_le_bytes(take_biff_bytes(&mut data)?))
        };
        let extension = if flags & 4 == 0 {
            0
        } else {
            usize::try_from(i32::from_le_bytes(take_biff_bytes(&mut data)?))?
        };
        let mut width = usize::from(flags & 1).saturating_add(1);
        let mut bytes = 0u64;
        while chars != 0 {
            let count = chars.min(
                data.len()
                    .checked_div(width)
                    .context("invalid BIFF string width")?,
            );
            // Each UTF-16 code unit contributes at most three UTF-8 bytes.
            bytes = bytes.saturating_add((count as u64).saturating_mul(3));
            data = data
                .get(count.saturating_mul(width)..)
                .context("truncated BIFF string")?;
            chars = chars.saturating_sub(count);
            if chars != 0 {
                data = rest
                    .next()
                    .context("missing BIFF shared string continuation")?;
                let [flags] = take_biff_bytes(&mut data)?;
                width = usize::from(flags & 1).saturating_add(1);
            }
        }
        let mut skip = runs.saturating_mul(4).saturating_add(extension);
        while skip != 0 {
            if data.is_empty() {
                data = rest.next().context("truncated BIFF string metadata")?;
            }
            let advance = skip.min(data.len());
            data = data
                .get(advance..)
                .context("truncated BIFF string metadata")?;
            skip = skip.saturating_sub(advance);
        }
        if sizes.len() as u64 == MAX_SHEET_CELLS {
            bail!("too many BIFF shared strings");
        }
        sizes.push(bytes);
    }
    Ok(sizes)
}

fn ensure_xls_bounds(bytes: &[u8]) -> Result<()> {
    let stream = cfb_extract_workbook_stream(bytes)?;
    ensure_biff_bounds(&stream, &mut WorkbookBudget::default())
}

fn ensure_biff_bounds(stream: &[u8], budget: &mut WorkbookBudget) -> Result<()> {
    let mut sheet_offsets = Vec::new();
    let mut strings = Vec::new();
    let mut globals = stream;
    while let Some((typ, mut rec)) = next_biff_record(&mut globals)? {
        if typ == 0x0085 && rec.len() >= 4 {
            let offset = u32::from_le_bytes(take_biff_bytes(&mut rec)?);
            sheet_offsets.push(offset);
            if sheet_offsets.len() > MAX_PAGES {
                bail!("workbook exceeds {MAX_PAGES} sheets");
            }
        } else if typ == 0x00FC {
            strings = xls_shared_string_sizes(rec, &mut globals)?;
        } else if typ == 0x000A {
            break;
        }
    }

    for sheet_off in sheet_offsets {
        let mut sheet = stream
            .get(sheet_off as usize..)
            .context("XLS sheet offset out of bounds")?;
        let mut substream_depth = 0usize;
        let mut first_bof = true;
        let mut bounds: Option<((u32, u32), (u32, u32))> = None;

        while let Some((typ, rec)) = next_biff_record(&mut sheet)? {
            let len = rec.len();

            if typ == 0x0809 {
                if first_bof {
                    first_bof = false;
                } else {
                    substream_depth += 1;
                }
                continue;
            }
            if typ == 0x000A {
                if substream_depth == 0 {
                    break;
                }
                substream_depth -= 1;
                continue;
            }
            if substream_depth > 0 {
                continue;
            }

            if typ == 0x00FD {
                let mut index = rec.get(6..).context("truncated XLS LabelSst record")?;
                let index = u32::from_le_bytes(take_biff_bytes(&mut index)?) as usize;
                if let Some(&size) = strings.get(index) {
                    charge_workbook_strings(&mut budget.text_bytes, size, 1)?;
                }
            }

            match typ {
                0x0200 if len == 10 || len == 14 || len == 16 => {
                    let (rf, rl, mut cf, cl) = if len == 10 {
                        (
                            u32::from(u16::from_le_bytes([rec[0], rec[1]])),
                            u32::from(u16::from_le_bytes([rec[2], rec[3]])),
                            u32::from(u16::from_le_bytes([rec[4], rec[5]])),
                            u32::from(u16::from_le_bytes([rec[6], rec[7]])),
                        )
                    } else {
                        (
                            u32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]),
                            u32::from_le_bytes([rec[4], rec[5], rec[6], rec[7]]),
                            u32::from(u16::from_le_bytes([rec[8], rec[9]])),
                            u32::from(u16::from_le_bytes([rec[10], rec[11]])),
                        )
                    };
                    if 0xFF < cf || cl < cf {
                        cf = 0;
                    }
                    if 1 <= rl && 1 <= cl {
                        // calamine accepts reversed records; normalise instead of refusing them.
                        let (r0, r1) = (rf.min(rl - 1), rf.max(rl - 1));
                        let (c0, c1) = (cf.min(cl - 1), cf.max(cl - 1));
                        if sheet_area((r0, r1), (c0, c1)) > MAX_SHEET_CELLS {
                            bail!("XLS sheet dimensions exceed {MAX_SHEET_CELLS} cells");
                        }
                    }
                }
                0x0203 | 0x0204 | 0x00D6 | 0x0205 | 0x027E | 0x00FD | 0x0006 if len >= 4 => {
                    let row = u32::from(u16::from_le_bytes([rec[0], rec[1]]));
                    let col = u32::from(u16::from_le_bytes([rec[2], rec[3]]));
                    let next = match bounds {
                        Some(((r0, r1), (c0, c1))) => {
                            ((r0.min(row), r1.max(row)), (c0.min(col), c1.max(col)))
                        }
                        None => ((row, row), (col, col)),
                    };
                    bounds = Some(next);
                    if sheet_area(next.0, next.1) > MAX_SHEET_CELLS {
                        bail!(
                            "XLS sheet is too sparse or large (over {MAX_SHEET_CELLS} cells spanned)"
                        );
                    }
                }
                0x00BD if len >= 6 => {
                    let row = u32::from(u16::from_le_bytes([rec[0], rec[1]]));
                    let first_col = u32::from(u16::from_le_bytes([rec[2], rec[3]]));
                    let last_col = u32::from(u16::from_le_bytes([rec[len - 2], rec[len - 1]]));
                    let c_min = first_col.min(last_col);
                    let c_max = first_col.max(last_col);
                    let next = match bounds {
                        Some(((r0, r1), (c0, c1))) => {
                            ((r0.min(row), r1.max(row)), (c0.min(c_min), c1.max(c_max)))
                        }
                        None => ((row, row), (c_min, c_max)),
                    };
                    bounds = Some(next);
                    if sheet_area(next.0, next.1) > MAX_SHEET_CELLS {
                        bail!(
                            "XLS sheet is too sparse or large (over {MAX_SHEET_CELLS} cells spanned)"
                        );
                    }
                }
                _ => {}
            }
        }
        if let Some((rows, cols)) = bounds {
            charge_workbook_cells(&mut budget.cells, sheet_area(rows, cols))?;
        }
    }
    Ok(())
}

fn render_workbook_sheets<'a, R: Reader<Cursor<&'a [u8]>>>(
    workbook: &mut R,
    names: &[String],
) -> Result<Vec<Page>>
where
    R::Error: std::error::Error + Send + Sync + 'static,
{
    let mut pages = Vec::with_capacity(names.len());
    let mut total = 0usize;
    for (idx, name) in names.iter().enumerate() {
        let range = workbook
            .worksheet_range(name)
            .with_context(|| format!("reading sheet {name}"))?;
        let text = render_sheet(&range, name, total)?;
        total = total.saturating_add(text.len());
        pages.push(Page {
            page: (idx + 1) as i64,
            text,
        });
    }
    Ok(pages)
}

fn render_sheet<T: CellType>(range: &Range<T>, name: &str, total: usize) -> Result<String>
where
    for<'a> &'a T: Into<CellView<'a>>,
{
    let mut text = format!("# {name}\n");
    let mut has_data = false;
    for row in range.rows() {
        let Some(last) = row.iter().rposition(|cell| !is_cell_empty(cell)) else {
            continue;
        };
        has_data = true;
        for (i, cell) in row.iter().take(last.saturating_add(1)).enumerate() {
            if i > 0 {
                text.push_str(" | ");
            }
            write_formatted_cell(cell, &mut text);
            if total.saturating_add(text.len()) >= MAX_UTF8_BYTES {
                bail!("extracted text limit exceeded"); // reserve the row newline
            }
        }
        text.push('\n');
    }
    if !has_data {
        text.clear();
    }
    Ok(text)
}

fn stream_xlsx_sheet(
    xlsx: &mut Xlsx<Cursor<&[u8]>>,
    name: &str,
    total: usize,
) -> Result<(Option<String>, u64)> {
    let mut reader = match xlsx.worksheet_cells_reader(name) {
        Ok(reader) => reader,
        // calamine returns an empty range for non-worksheet parts.
        Err(XlsxError::NotAWorksheet(_)) => return Ok((Some(String::new()), 0)),
        Err(e) => return Err(e).with_context(|| format!("reading sheet {name}")),
    };
    let (mut rows, mut cols) = ((u32::MAX, 0u32), (u32::MAX, 0u32));
    let mut text = format!("# {name}\n");
    let mut area = 0;
    let mut last_position = None;
    let mut last_written = None;
    // The global left edge may move as new rows arrive. Record row starts before adding leading cells.
    let mut row_starts = Vec::new();

    while let Some(cell) = reader
        .next_cell()
        .with_context(|| format!("reading sheet {name}"))?
    {
        let val = cell.get_value();
        if matches!(val, DataRef::Empty) {
            continue;
        }
        let (r, c) = cell.get_position();
        rows = (rows.0.min(r), rows.1.max(r));
        cols = (cols.0.min(c), cols.1.max(c));
        area = sheet_area(rows, cols);
        if area > MAX_SHEET_CELLS {
            bail!("sheet {name} is too sparse or large (over {MAX_SHEET_CELLS} cells spanned)");
        }
        if last_position.is_some_and(|position| (r, c) <= position) {
            return Ok((None, area));
        }
        last_position = Some((r, c));
        if is_cell_empty(val) {
            continue;
        }
        if let Some((prev_row, prev_col)) = last_written
            && prev_row == r
        {
            let separators = (c - prev_col) as usize;
            if (total + text.len()).saturating_add(separators.saturating_mul(3)) > MAX_UTF8_BYTES {
                bail!("extracted text limit exceeded");
            }
            for _ in 0..separators {
                text.push_str(" | ");
            }
        } else {
            if last_written.is_some() {
                text.push('\n');
            }
            row_starts.push((text.len(), c));
        }
        write_formatted_cell(val, &mut text);
        last_written = Some((r, c));
        if total + text.len() >= MAX_UTF8_BYTES {
            bail!("extracted text limit exceeded"); // reserve the last newline
        }
    }
    if row_starts.is_empty() {
        return Ok((Some(String::new()), area));
    }
    text.push('\n');
    let padding = row_starts
        .iter()
        .map(|&(_, col)| u64::from(col - cols.0) * 3)
        .sum::<u64>();
    if (total + text.len()) as u64 + padding > MAX_UTF8_BYTES as u64 {
        bail!("extracted text limit exceeded");
    }
    if padding == 0 {
        return Ok((Some(text), area));
    }
    let mut aligned = String::with_capacity(text.len() + padding as usize);
    let mut start = 0;
    for (offset, col) in row_starts {
        aligned.push_str(&text[start..offset]);
        for _ in cols.0..col {
            aligned.push_str(" | ");
        }
        start = offset;
    }
    aligned.push_str(&text[start..]);
    Ok((Some(aligned), area))
}

fn stream_xlsx_sheets(xlsx: &mut Xlsx<Cursor<&[u8]>>, names: &[String]) -> Result<Vec<Page>> {
    let mut pages = Vec::with_capacity(names.len());
    let mut total = 0usize;
    let mut total_cells = 0;
    for (idx, name) in names.iter().enumerate() {
        let (text, area) = stream_xlsx_sheet(xlsx, name, total)?;
        let text = match text {
            Some(text) => {
                charge_workbook_cells(&mut total_cells, area)?;
                text
            }
            None => {
                charge_workbook_cells(&mut total_cells, ensure_sheet_bounds(xlsx, name)?)?;
                let range = xlsx
                    .worksheet_range_ref(name)
                    .with_context(|| format!("reading sheet {name}"))?;
                render_sheet(&range, name, total)?
            }
        };
        total = total.saturating_add(text.len());
        pages.push(Page {
            page: (idx + 1) as i64,
            text,
        });
    }
    Ok(pages)
}

fn contain_xls_panic<T>(parse: impl FnOnce() -> Result<T> + std::panic::UnwindSafe) -> Result<T> {
    std::panic::catch_unwind(parse).map_err(|_| anyhow::anyhow!("malformed .xls workbook"))?
}

fn extract_spreadsheet(bytes: &[u8], ext: &str) -> Result<Vec<Page>> {
    match ext {
        "xlsx" => {
            open_bounded_zip(bytes, ".xlsx")?;
            let mut wb = Xlsx::new(Cursor::new(bytes)).context("opening .xlsx workbook")?;
            let names = wb.sheet_names();
            if names.len() > MAX_PAGES {
                bail!("workbook exceeds {MAX_PAGES} sheets");
            }
            stream_xlsx_sheets(&mut wb, &names)
        }
        "ods" => {
            let mut archive = open_bounded_zip(bytes, ".ods")?;
            ensure_ods_bounds(&mut archive)?;
            let mut wb = Ods::new(Cursor::new(bytes)).context("opening .ods workbook")?;
            let names = wb.sheet_names();
            if names.len() > MAX_PAGES {
                bail!("workbook exceeds {MAX_PAGES} sheets");
            }
            render_workbook_sheets(&mut wb, &names)
        }
        "xls" => contain_xls_panic(|| {
            ensure_xls_bounds(bytes)?;
            let mut wb = Xls::new(Cursor::new(bytes)).context("opening .xls workbook")?;
            let names = wb.sheet_names();
            if names.len() > MAX_PAGES {
                bail!("workbook exceeds {MAX_PAGES} sheets");
            }
            render_workbook_sheets(&mut wb, &names)
        }),
        _ => bail!("unsupported office extension: {ext}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn forge_zip_entry_uncompressed_size(
        zip_bytes: &mut [u8],
        target_name: &[u8],
        forged_size: u32,
    ) {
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
        out[dir_off + 64..dir_off + 66]
            .copy_from_slice(&((root_name.len() * 2) as u16).to_le_bytes());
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
}
