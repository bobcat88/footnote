//! Pure-Rust text extraction for Office formats (`.docx`, `.pptx`, `.xlsx`, `.xls`, `.ods`).
//! Replaces Python `.venv` delegation for Office documents (#370).

#[deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]
mod ooxml;
#[deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]
mod sheets;

#[cfg(test)]
mod tests;

use crate::extract::{self, Extraction};
use anyhow::{Context, Result, bail};
use std::{
    borrow::Cow,
    collections::HashMap,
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

pub fn is_office_ext(ext: &str) -> bool {
    extract::Kind::of(ext) == extract::Kind::Office
}

pub fn extract_office(bytes: &[u8], ext: &str) -> Result<Extraction> {
    let ext = ext.to_ascii_lowercase();
    let pages = match ext.as_str() {
        "docx" => ooxml::extract_docx(bytes)?,
        "pptx" => ooxml::extract_pptx(bytes)?,
        "xlsx" | "xls" | "ods" => sheets::extract_spreadsheet(bytes, &ext)?,
        _ => bail!("unsupported office extension: {ext}"),
    };
    Extraction::from_pages(pages, OFFICE_EXTRACTOR)
}

/// A validated archive, holding the parts validation already inflated so the extractor does not inflate them again.
struct BoundedZip<'a> {
    archive: ZipArchive<Cursor<&'a [u8]>>,
    inflated: HashMap<usize, Vec<u8>>,
}

fn read_zip_entry(zip: &mut BoundedZip<'_>, name: &str) -> Result<Option<String>> {
    let kept = zip
        .archive
        .index_for_name(name)
        .and_then(|i| zip.inflated.remove(&i));
    let buf = match kept {
        Some(buf) => buf,
        None => {
            let Ok(file) = zip.archive.by_name(name) else {
                return Ok(None);
            };
            // Cap initial allocation so a forged ZIP header cannot pre-allocate 16 MiB for a tiny entry.
            let cap = (file.size().min(64 * 1024)) as usize;
            let mut buf = Vec::with_capacity(cap);
            file.take(MAX_XML_BYTES.saturating_add(1))
                .read_to_end(&mut buf)
                .with_context(|| format!("reading {name}"))?;
            if buf.len() as u64 > MAX_XML_BYTES {
                bail!("zip entry {name} exceeded XML size limit");
            }
            buf
        }
    };
    let text = String::from_utf8(buf).with_context(|| format!("decoding UTF-8 in {name}"))?;
    Ok(Some(text))
}

fn open_bounded_zip<'a>(bytes: &'a [u8], label: &str) -> Result<BoundedZip<'a>> {
    let mut archive =
        ZipArchive::new(Cursor::new(bytes)).with_context(|| format!("opening {label} zip"))?;
    let inflated = validate_zip_bounds(&mut archive, label)?;
    Ok(BoundedZip { archive, inflated })
}

/// The parts the extractor for `label` reads itself; validation keeps their bytes.
fn is_read_part(label: &str, name: &str) -> bool {
    match label {
        ".docx" => name == "word/document.xml",
        ".pptx" => name.starts_with("ppt/slides/") || name.starts_with("ppt/notesSlides/"),
        ".xlsx" => name.ends_with(".rels") || name == "xl/workbook.xml",
        ".ods" => name == "content.xml",
        _ => false,
    }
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

fn validate_zip_bounds(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    label: &str,
) -> Result<HashMap<usize, Vec<u8>>> {
    let entry_count = archive.len();
    if entry_count > MAX_ZIP_ENTRIES {
        bail!("{label} zip exceeds {MAX_ZIP_ENTRIES} entries");
    }

    // Pass 1: fail closed on declared header sizes before decompressing any bytes.
    let mut declared_total: u64 = 0;
    for i in 0..entry_count {
        // Central-directory lookup: nothing is opened or decompressed here.
        let entry = archive
            .by_index_data(i)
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

    // Pass 2: verify actual decompressed stream lengths via bounded copy so
    // forged ZIP headers cannot bypass the per-entry or cumulative limits.
    // Embedded media is never opened by any extractor or by calamine, so it is
    // not inflated (a forged header there cannot hurt); its declared size still
    // counted in pass 1. Unnamed or unreadable names fail closed (inflated).
    let mut actual_total: u64 = 0;
    let mut inflated = HashMap::new();
    for i in 0..entry_count {
        if label != ".xlsx"
            && let Some(Ok(name)) = archive.name_for_index(i)
            && is_unread_media(&name)
        {
            continue;
        }
        let entry = archive
            .by_index(i)
            .with_context(|| format!("reading {label} zip entry #{i}"))?;
        let entry_name = zip_entry_name(entry.name(), i);
        let remaining_total = MAX_ZIP_TOTAL_BYTES.saturating_sub(actual_total);
        let entry_limit = MAX_XML_BYTES.min(remaining_total);
        let keep = is_read_part(label, &entry_name);
        let mut limited = entry.take(entry_limit.saturating_add(1));
        let mut kept = Vec::new();
        let written = if keep {
            limited.read_to_end(&mut kept).map(|n| n as u64)
        } else {
            std::io::copy(&mut limited, &mut std::io::sink())
        }
        .with_context(|| format!("decompressing {label} zip entry {entry_name}"))?;
        if written > MAX_XML_BYTES {
            bail!("{label} zip entry {entry_name} exceeded decompressed size limit");
        }
        actual_total = actual_total.saturating_add(written);
        if actual_total > MAX_ZIP_TOTAL_BYTES {
            bail!("{label} zip total decompressed size exceeded limit");
        }
        if keep {
            inflated.insert(i, kept);
        }
    }

    Ok(inflated)
}
