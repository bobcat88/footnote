use super::{MAX_CHARS, MAX_PAGES, MAX_UTF8_BYTES, open_bounded_zip, read_zip_entry};
use crate::extract::Page;
use anyhow::{Result, bail};
use quick_xml::{Reader as XmlReader, events::Event};

pub(super) fn heading_level_from_style(style: &str) -> Option<usize> {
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

pub(super) fn attr_value(e: &quick_xml::events::BytesStart<'_>, target: &str) -> Option<String> {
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

pub(super) fn resolve_general_ref(e: &quick_xml::events::BytesRef<'_>) -> Option<char> {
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

pub(super) fn ensure_text_budget(bytes: usize, chars: usize) -> Result<()> {
    if bytes > MAX_UTF8_BYTES || chars > MAX_CHARS {
        bail!("extracted text limit exceeded");
    }
    Ok(())
}

pub(super) fn push_para_str(
    para_buf: &mut String,
    budget_bytes: &mut usize,
    budget_chars: &mut usize,
    text: &str,
) -> Result<()> {
    let bytes = budget_bytes.saturating_add(text.len());
    let count = if text.is_ascii() {
        text.len()
    } else {
        text.chars().count()
    };
    let chars = budget_chars.saturating_add(count);
    ensure_text_budget(bytes, chars)?;
    para_buf.push_str(text);
    *budget_bytes = bytes;
    *budget_chars = chars;
    Ok(())
}

pub(super) fn push_para_char(
    para_buf: &mut String,
    budget_bytes: &mut usize,
    budget_chars: &mut usize,
    ch: char,
) -> Result<()> {
    let len = ch.len_utf8();
    let bytes = budget_bytes.saturating_add(len);
    let chars = budget_chars.saturating_add(1);
    ensure_text_budget(bytes, chars)?;
    para_buf.push(ch);
    *budget_bytes = bytes;
    *budget_chars = chars;
    Ok(())
}

pub(super) fn extract_docx(bytes: &[u8]) -> Result<Vec<Page>> {
    let mut archive = open_bounded_zip(bytes, ".docx")?;
    let Some(xml) = read_zip_entry(&mut archive, "word/document.xml")? else {
        bail!("missing word/document.xml");
    };
    let text = parse_docx_xml(&xml)?;
    Ok(vec![Page { page: 0, text }])
}

pub(super) fn parse_docx_xml(xml: &str) -> Result<String> {
    parse_ooxml(xml, OoxmlMode::Docx)
}

pub(super) fn parse_pptx_xml(xml: &str, emit_headings: bool) -> Result<String> {
    parse_ooxml(xml, OoxmlMode::Pptx { emit_headings })
}

/// Which OOXML flavour [`parse_ooxml`] is reading. The two share one event
/// loop (paragraphs, tables, text budget); only the heading source and the
/// inline break tags differ.
#[derive(Clone, Copy)]
pub(super) enum OoxmlMode {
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
pub(super) fn placeholder_heading_level(
    e: &quick_xml::events::BytesStart<'_>,
) -> Option<Option<usize>> {
    attr_value(e, "type").map(|t| match t.as_str() {
        "title" | "ctrTitle" => Some(1),
        "subTitle" => Some(2),
        _ => None,
    })
}

pub(super) const MAX_PARA_DEPTH: usize = 64;

pub(super) struct ParaFrame {
    buf: String,
    heading_lvl: Option<usize>,
    in_cell: bool,
}

#[derive(Default)]
pub(super) struct OoxmlWriter {
    out: String,
    in_table: usize,
    in_row: bool,
    in_cell: bool,
    in_text: bool,
    para_stack: Vec<ParaFrame>,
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

pub(super) fn parse_ooxml(xml: &str, mode: OoxmlMode) -> Result<String> {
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
                    "tbl" if is_start => writer.in_table = writer.in_table.saturating_add(1),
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
                        let head = frame.buf.trim_start();
                        let trimmed = head.trim_end();
                        writer.budget_bytes = writer
                            .budget_bytes
                            .saturating_sub(frame.buf.len().saturating_sub(trimmed.len()));
                        // Only the cut ends are counted, never the whole paragraph.
                        let lead = frame.buf.len().saturating_sub(head.len());
                        let cut = [frame.buf.get(..lead), head.get(trimmed.len()..)]
                            .into_iter()
                            .flatten()
                            .map(|s| s.chars().count())
                            .sum::<usize>();
                        writer.budget_chars = writer.budget_chars.saturating_sub(cut);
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

pub(super) fn normalize_pptx_target(target: &str) -> Result<String> {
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

pub(super) fn resolve_pptx_notes_target(rels_xml: &str) -> Result<Option<String>> {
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

pub(super) fn extract_pptx(bytes: &[u8]) -> Result<Vec<Page>> {
    let mut archive = open_bounded_zip(bytes, ".pptx")?;
    let mut slides: Vec<(u32, String)> = Vec::new();
    for i in 0..archive.archive.len() {
        let Some(Ok(name)) = archive.archive.name_for_index(i) else {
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
        total = total.saturating_add(text.len());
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
