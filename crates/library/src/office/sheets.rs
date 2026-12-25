use super::{
    BoundedZip, MAX_PAGES, MAX_UTF8_BYTES, MAX_ZIP_TOTAL_BYTES, is_unread_media, open_bounded_zip,
    read_zip_entry,
};
use crate::extract::Page;
use anyhow::{Context, Result, bail};
use calamine::{CellType, Data, DataRef, Ods, Range, Reader, ReaderRef, Xls, Xlsx, XlsxError};
use quick_xml::{Reader as XmlReader, events::Event};
use std::{
    fmt::Write as _,
    io::{Cursor, Read},
};

pub(super) const MAX_WORKBOOK_STRING_BYTES: u64 = MAX_ZIP_TOTAL_BYTES;
// calamine materializes a dense grid over a sheet's bounding box (32 bytes per cell).
pub(super) const MAX_SHEET_CELLS: u64 = 2_000_000;

/// Borrowed view of a calamine cell, shared by owned `Data` and streamed `DataRef`.
pub(super) enum CellView<'a> {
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

pub(super) fn is_cell_empty<'a>(cell: impl Into<CellView<'a>>) -> bool {
    match cell.into() {
        CellView::Empty => true,
        CellView::Text(s) => s.trim().is_empty(),
        _ => false,
    }
}

pub(super) fn write_formatted_cell<'a>(cell: impl Into<CellView<'a>>, out: &mut String) {
    // Formatting straight into `out` allocates nothing per cell.
    // lint-ignore: let-underscore-write - writing to a String cannot fail
    let _ = match cell.into() {
        CellView::Empty => Ok(()),
        CellView::Text(s) => out.write_str(s.trim()),
        CellView::Float(f) if f.fract() == 0.0 && f.abs() < 1e15 => write!(out, "{}", f as i64),
        CellView::Float(f) => write!(out, "{f}"),
        CellView::Int(i) => write!(out, "{i}"),
        CellView::Bool(b) => write!(out, "{b}"),
        CellView::Other(v) => write!(out, "{v}"),
    };
}

pub(super) fn sheet_area(rows: (u32, u32), cols: (u32, u32)) -> u64 {
    let height = u64::from(rows.1.saturating_sub(rows.0)).saturating_add(1);
    let width = u64::from(cols.1.saturating_sub(cols.0)).saturating_add(1);
    height.saturating_mul(width)
}

pub(super) fn charge_workbook_cells(total: &mut u64, sheet_cells: u64) -> Result<()> {
    *total = total.saturating_add(sheet_cells);
    if *total > MAX_SHEET_CELLS {
        bail!("workbook exceeds {MAX_SHEET_CELLS} cells");
    }
    Ok(())
}

pub(super) fn charge_workbook_strings(total: &mut u64, bytes: u64, copies: u64) -> Result<()> {
    *total = total.saturating_add(bytes.saturating_mul(copies));
    if *total > MAX_WORKBOOK_STRING_BYTES {
        bail!("workbook expanded strings exceed {MAX_WORKBOOK_STRING_BYTES} bytes");
    }
    Ok(())
}

pub(super) fn ods_exact_attr<'a>(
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

pub(super) fn ods_parse_repeat(e: &quick_xml::events::BytesStart<'_>, target: &str) -> Result<u64> {
    let Some(val) = ods_exact_attr(e, target) else {
        return Ok(1);
    };
    val.trim()
        .parse::<u64>()
        .with_context(|| format!("invalid ODS repeat count {val:?}"))
}

pub(super) struct OdsCell {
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
pub(super) struct OdsSheetGrid {
    pub(super) row_cursor: u64,
    pub(super) row_repeats: u64,
    pub(super) col_cursor: u64,
    pub(super) pending_empty_cols: u64,
    pub(super) row_has_non_empty: bool,
    pub(super) pushed_cells: u64,
    pub(super) expanded_cells: u64,
    pub(super) bounds: Option<GridBounds>,
}

impl OdsSheetGrid {
    pub(super) fn start_row(&mut self, repeats: u64) {
        // A zero-repeat row still contributes to calamine's intermediate grid.
        self.row_repeats = repeats.max(1);
        self.col_cursor = 0;
        self.pending_empty_cols = 0;
        self.row_has_non_empty = false;
    }

    pub(super) fn skip_empty_row(&mut self, repeats: u64) -> Result<()> {
        self.row_cursor = self
            .row_cursor
            .checked_add(repeats.max(1))
            .context("ODS row offset overflow")?;
        Ok(())
    }

    /// Commits one cell (with its column repeat) to the current row.
    pub(super) fn finish_cell(&mut self, repeats: u64, non_empty: bool) -> Result<()> {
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
        let r1 = self
            .row_cursor
            .saturating_add(self.row_repeats.saturating_sub(1));
        let c0 = self.col_cursor;
        let c1 = self
            .col_cursor
            .saturating_add(cell_repeats.saturating_sub(1));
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

    pub(super) fn end_row(&mut self) -> Result<()> {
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

pub(super) fn ensure_ods_bounds(archive: &mut BoundedZip<'_>) -> Result<()> {
    let Some(xml) = read_zip_entry(archive, "content.xml")? else {
        bail!("missing content.xml in .ods archive");
    };
    check_ods_xml(&xml, &mut WorkbookBudget::default())
}

#[derive(Default)]
pub(super) struct WorkbookBudget {
    pub(super) cells: u64,
    pub(super) text_bytes: u64,
}

pub(super) fn check_ods_xml(xml: &str, budget: &mut WorkbookBudget) -> Result<()> {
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
                        table_count = table_count.saturating_add(1);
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

pub(super) fn cfb_extract_workbook_stream(bytes: &[u8]) -> Result<Vec<u8>> {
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

pub(super) fn next_biff_record<'a>(input: &mut &'a [u8]) -> Result<Option<(u16, &'a [u8])>> {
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

pub(super) fn take_biff_bytes<const N: usize>(input: &mut &[u8]) -> Result<[u8; N]> {
    let (bytes, rest) = input.split_first_chunk().context("truncated BIFF field")?;
    *input = rest;
    Ok(*bytes)
}

/// Bound the decoded UTF-8 length of each SST entry without materializing its text.
pub(super) fn xls_shared_string_sizes<'a>(
    mut data: &'a [u8],
    globals: &mut &'a [u8],
) -> Result<Vec<u64>> {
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

pub(super) fn ensure_xls_bounds(bytes: &[u8]) -> Result<()> {
    let stream = cfb_extract_workbook_stream(bytes)?;
    ensure_biff_bounds(&stream, &mut WorkbookBudget::default())
}

pub(super) fn ensure_biff_bounds(stream: &[u8], budget: &mut WorkbookBudget) -> Result<()> {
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
                    substream_depth = substream_depth.saturating_add(1);
                }
                continue;
            }
            if typ == 0x000A {
                if substream_depth == 0 {
                    break;
                }
                substream_depth = substream_depth.saturating_sub(1);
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
                    let mut r = rec;
                    let (rf, rl, mut cf, cl) = if len == 10 {
                        (
                            u32::from(u16::from_le_bytes(take_biff_bytes(&mut r)?)),
                            u32::from(u16::from_le_bytes(take_biff_bytes(&mut r)?)),
                            u32::from(u16::from_le_bytes(take_biff_bytes(&mut r)?)),
                            u32::from(u16::from_le_bytes(take_biff_bytes(&mut r)?)),
                        )
                    } else {
                        (
                            u32::from_le_bytes(take_biff_bytes(&mut r)?),
                            u32::from_le_bytes(take_biff_bytes(&mut r)?),
                            u32::from(u16::from_le_bytes(take_biff_bytes(&mut r)?)),
                            u32::from(u16::from_le_bytes(take_biff_bytes(&mut r)?)),
                        )
                    };
                    if 0xFF < cf || cl < cf {
                        cf = 0;
                    }
                    if 1 <= rl && 1 <= cl {
                        // calamine accepts reversed records; normalise instead of refusing them.
                        let rl_end = rl.saturating_sub(1);
                        let cl_end = cl.saturating_sub(1);
                        let (r0, r1) = (rf.min(rl_end), rf.max(rl_end));
                        let (c0, c1) = (cf.min(cl_end), cf.max(cl_end));
                        if sheet_area((r0, r1), (c0, c1)) > MAX_SHEET_CELLS {
                            bail!("XLS sheet dimensions exceed {MAX_SHEET_CELLS} cells");
                        }
                    }
                }
                0x0203 | 0x0204 | 0x00D6 | 0x0205 | 0x027E | 0x00FD | 0x0006 if len >= 4 => {
                    let mut r = rec;
                    let row = u32::from(u16::from_le_bytes(take_biff_bytes(&mut r)?));
                    let col = u32::from(u16::from_le_bytes(take_biff_bytes(&mut r)?));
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
                    let mut r = rec;
                    let row = u32::from(u16::from_le_bytes(take_biff_bytes(&mut r)?));
                    let first_col = u32::from(u16::from_le_bytes(take_biff_bytes(&mut r)?));
                    let (_, &[last_lo, last_hi]) = rec
                        .split_last_chunk::<2>()
                        .context("truncated XLS MulRk record")?;
                    let last_col = u32::from(u16::from_le_bytes([last_lo, last_hi]));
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

pub(super) fn render_workbook_sheets<'a, R: Reader<Cursor<&'a [u8]>>>(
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
            page: (idx.saturating_add(1)) as i64,
            text,
        });
    }
    Ok(pages)
}

pub(super) fn render_sheet<T: CellType>(
    range: &Range<T>,
    name: &str,
    total: usize,
) -> Result<String>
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

pub(super) fn stream_xlsx_sheet(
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
    let mut ordered = true;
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
        if !ordered {
            continue;
        }
        if last_position.is_some_and(|position| (r, c) <= position) {
            // Keep scanning to finish verifying the full-sheet bounding box so the fallback
            // path does not reopen the sheet just to run a second bounds pass.
            ordered = false;
            continue;
        }
        last_position = Some((r, c));
        if is_cell_empty(val) {
            continue;
        }
        if let Some((prev_row, prev_col)) = last_written
            && prev_row == r
        {
            let separators = (c.saturating_sub(prev_col)) as usize;
            if total
                .saturating_add(text.len())
                .saturating_add(separators.saturating_mul(3))
                > MAX_UTF8_BYTES
            {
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
        if total.saturating_add(text.len()) >= MAX_UTF8_BYTES {
            bail!("extracted text limit exceeded"); // reserve the last newline
        }
    }
    if !ordered {
        return Ok((None, area));
    }
    if row_starts.is_empty() {
        return Ok((Some(String::new()), area));
    }
    text.push('\n');
    let padding = row_starts
        .iter()
        .map(|&(_, col)| u64::from(col.saturating_sub(cols.0)).saturating_mul(3))
        .sum::<u64>();
    if ((total.saturating_add(text.len())) as u64).saturating_add(padding) > MAX_UTF8_BYTES as u64 {
        bail!("extracted text limit exceeded");
    }
    if padding == 0 {
        return Ok((Some(text), area));
    }
    let mut aligned = String::with_capacity(text.len().saturating_add(padding as usize));
    let mut start = 0;
    for (offset, col) in row_starts {
        let slice = text
            .get(start..offset)
            .context("invalid XLSX row slice boundary")?;
        aligned.push_str(slice);
        for _ in cols.0..col {
            aligned.push_str(" | ");
        }
        start = offset;
    }
    let tail = text
        .get(start..)
        .context("invalid XLSX row tail boundary")?;
    aligned.push_str(tail);
    Ok((Some(aligned), area))
}

pub(super) fn stream_xlsx_sheets(
    xlsx: &mut Xlsx<Cursor<&[u8]>>,
    names: &[String],
) -> Result<Vec<Page>> {
    let mut pages = Vec::with_capacity(names.len());
    let mut total = 0usize;
    let mut total_cells = 0;
    for (idx, name) in names.iter().enumerate() {
        let (text, area) = stream_xlsx_sheet(xlsx, name, total)?;
        charge_workbook_cells(&mut total_cells, area)?;
        let text = match text {
            Some(text) => text,
            None => {
                let range = xlsx
                    .worksheet_range_ref(name)
                    .with_context(|| format!("reading sheet {name}"))?;
                render_sheet(&range, name, total)?
            }
        };
        total = total.saturating_add(text.len());
        pages.push(Page {
            page: (idx.saturating_add(1)) as i64,
            text,
        });
    }
    Ok(pages)
}

pub(super) fn contain_xls_panic<T>(
    parse: impl FnOnce() -> Result<T> + std::panic::UnwindSafe,
) -> Result<T> {
    std::panic::catch_unwind(parse).map_err(|_| anyhow::anyhow!("malformed .xls workbook"))?
}

const MAX_XLSX_DEFINED_NAMES: usize = 4_096;

fn read_zip_entry_ci(archive: &mut BoundedZip<'_>, target: &str) -> Result<Option<String>> {
    if let Some(xml) = read_zip_entry(archive, target)? {
        return Ok(Some(xml));
    }
    let matched = (0..archive.archive.len()).find_map(|i| {
        archive
            .archive
            .name_for_index(i)
            .and_then(std::result::Result::ok)
            .filter(|name| name.eq_ignore_ascii_case(target))
            .map(std::borrow::Cow::into_owned)
    });
    match matched {
        Some(name) => read_zip_entry(archive, &name),
        None => Ok(None),
    }
}

fn resolve_ooxml_target(base_dir: &str, raw_target: &str) -> Option<String> {
    let normalized = raw_target.trim().replace('\\', "/");
    if normalized.is_empty() {
        return None;
    }
    let combined = if let Some(abs) = normalized.strip_prefix('/') {
        abs.to_string()
    } else if base_dir.is_empty() {
        normalized
    } else {
        format!("{base_dir}/{normalized}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in combined.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            parts.pop()?;
        } else {
            parts.push(seg);
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn parse_ooxml_rels(xml: &str) -> Result<Vec<(String, String, String, bool)>> {
    let mut reader = XmlReader::from_str(xml);
    let mut out = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e) | Event::Empty(e)) if e.local_name().as_ref() == "Relationship" => {
                let mut id = String::new();
                let mut rel_type = String::new();
                let mut target = String::new();
                let mut external = false;
                for attr in e.attributes().flatten() {
                    let key = attr.key.as_ref();
                    let raw = attr.value.as_ref();
                    let val = quick_xml::escape::unescape(raw)
                        .map_or_else(|_| raw.to_string(), std::borrow::Cow::into_owned);
                    if key.eq_ignore_ascii_case("Id") {
                        id = val;
                    } else if key.eq_ignore_ascii_case("Type") {
                        rel_type = val;
                    } else if key.eq_ignore_ascii_case("Target") {
                        target = val;
                    } else if key.eq_ignore_ascii_case("TargetMode") {
                        external = val.eq_ignore_ascii_case("external");
                    }
                }
                out.push((id, rel_type, target, external));
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => return Err(anyhow::anyhow!("malformed .xlsx relationships XML: {err}")),
        }
    }
    Ok(out)
}

fn rel_allows_unread_media(rel_type: &str, include_non_sheet_parts: bool) -> bool {
    const BASE_ALLOWED: [&str; 6] = [
        "/image",
        "/thumbnail",
        "/audio",
        "/video",
        "/oleObject",
        "/printerSettings",
    ];
    const EXTRA_ALLOWED: [&str; 5] = ["/drawing", "/vmlDrawing", "/chart", "/theme", "/hyperlink"];
    BASE_ALLOWED.iter().any(|s| rel_type.ends_with(s))
        || (include_non_sheet_parts && EXTRA_ALLOWED.iter().any(|s| rel_type.ends_with(s)))
}

fn ensure_xlsx_bounds(archive: &mut BoundedZip<'_>) -> Result<()> {
    let mut wb_path = "xl/workbook.xml".to_string();
    if let Some(root_rels_xml) = read_zip_entry_ci(archive, "_rels/.rels")? {
        for (_id, rel_type, target, external) in parse_ooxml_rels(&root_rels_xml)? {
            if external {
                continue;
            }
            let Some(resolved) = resolve_ooxml_target("", &target) else {
                continue;
            };
            if rel_type.ends_with("/officeDocument") {
                if is_unread_media(&resolved) {
                    bail!(".xlsx workbook target {resolved} points into unread media");
                }
                wb_path = resolved;
            } else if is_unread_media(&resolved) && !rel_allows_unread_media(&rel_type, false) {
                bail!(".xlsx relationship target {resolved} points into unread media");
            }
        }
    }

    let (base_dir, wb_rels_path) = match wb_path.rsplit_once('/') {
        Some((dir, file)) => (dir.to_string(), format!("{dir}/_rels/{file}.rels")),
        None => (String::new(), format!("_rels/{wb_path}.rels")),
    };

    let mut sheet_rids = std::collections::HashSet::new();
    if let Some(wb_xml) = read_zip_entry_ci(archive, &wb_path)? {
        let mut reader = XmlReader::from_str(&wb_xml);
        let mut sheet_count = 0usize;
        let mut defined_count = 0usize;
        loop {
            match reader.read_event() {
                Ok(Event::Start(e) | Event::Empty(e)) => match e.local_name().as_ref() {
                    "sheet" => {
                        sheet_count = sheet_count.saturating_add(1);
                        if sheet_count > MAX_PAGES {
                            bail!("workbook exceeds {MAX_PAGES} sheets");
                        }
                        for attr in e.attributes().flatten() {
                            let key = attr.key.as_ref();
                            if key == "r:id" || key.ends_with(":id") {
                                let raw = attr.value.as_ref();
                                let rid = quick_xml::escape::unescape(raw)
                                    .map_or_else(|_| raw.to_string(), std::borrow::Cow::into_owned);
                                if !rid.is_empty() && !sheet_rids.insert(rid) {
                                    bail!("duplicate worksheet relationship in .xlsx workbook");
                                }
                            }
                        }
                    }
                    "definedName" => {
                        defined_count = defined_count.saturating_add(1);
                        if defined_count > MAX_XLSX_DEFINED_NAMES {
                            bail!("workbook exceeds {MAX_XLSX_DEFINED_NAMES} defined names");
                        }
                    }
                    _ => {}
                },
                Ok(Event::Eof) => break,
                Ok(_) => {}
                Err(err) => return Err(anyhow::anyhow!("malformed .xlsx workbook XML: {err}")),
            }
        }
    }

    if let Some(wb_rels_xml) = read_zip_entry_ci(archive, &wb_rels_path)? {
        let mut seen_targets = std::collections::HashSet::new();
        for (id, rel_type, target, external) in parse_ooxml_rels(&wb_rels_xml)? {
            if external {
                continue;
            }
            let Some(resolved) = resolve_ooxml_target(&base_dir, &target) else {
                if sheet_rids.contains(&id) {
                    bail!("invalid worksheet target in .xlsx workbook");
                }
                continue;
            };
            if sheet_rids.contains(&id) {
                if !seen_targets.insert(resolved.to_ascii_lowercase()) {
                    bail!("duplicate worksheet target in .xlsx workbook");
                }
                if is_unread_media(&resolved) {
                    bail!("worksheet target {resolved} points into unread media");
                }
            } else if is_unread_media(&resolved) && !rel_allows_unread_media(&rel_type, false) {
                bail!(".xlsx relationship target {resolved} points into unread media");
            }
        }
    }

    let other_rels: Vec<String> = (0..archive.archive.len())
        .filter_map(|i| {
            archive
                .archive
                .name_for_index(i)
                .and_then(std::result::Result::ok)
                .map(std::borrow::Cow::into_owned)
        })
        .filter(|name| {
            let norm = name.replace('\\', "/");
            norm.to_ascii_lowercase().ends_with(".rels")
                && !norm.eq_ignore_ascii_case("_rels/.rels")
                && !norm.eq_ignore_ascii_case(&wb_rels_path)
        })
        .collect();
    for rels_name in other_rels {
        let norm = rels_name.replace('\\', "/");
        let owner_base = norm.rsplit_once("/_rels/").map_or("", |(dir, _)| dir);
        if let Some(xml) = read_zip_entry(archive, &rels_name)? {
            for (_id, rel_type, target, external) in parse_ooxml_rels(&xml)? {
                if external {
                    continue;
                }
                if let Some(resolved) = resolve_ooxml_target(owner_base, &target)
                    && is_unread_media(&resolved)
                    && !rel_allows_unread_media(&rel_type, true)
                {
                    bail!(".xlsx relationship target {resolved} points into unread media");
                }
            }
        }
    }
    Ok(())
}

pub(super) fn extract_spreadsheet(bytes: &[u8], ext: &str) -> Result<Vec<Page>> {
    match ext {
        "xlsx" => {
            let mut archive = open_bounded_zip(bytes, ".xlsx")?;
            ensure_xlsx_bounds(&mut archive)?;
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
