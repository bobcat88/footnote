//! Graph-local symbol IDs carried forward when the SQLite graph is replaced.

use crate::scip::Occurrence;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};
use std::collections::HashMap;

pub(crate) const HIGH_WATER_KEY: &str = "symbol_id_high_water";

#[derive(Default)]
pub(crate) struct SymbolIds {
    files: HashMap<String, PreviousFile>,
    pub(crate) high_water: i64,
}

struct PreviousFile {
    sha: String,
    ids: HashMap<String, i64>,
}

impl SymbolIds {
    pub(crate) fn read(graph: &Connection) -> Result<Self> {
        // Graphs written before stable IDs have no high-water mark. Seed from their IDs.
        let mut high_water = graph
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                [HIGH_WATER_KEY],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or_default();
        let mut files = HashMap::<String, PreviousFile>::new();
        let mut stmt = graph.prepare(
            "SELECT f.path, f.sha256, s.id, s.scip FROM symbols s JOIN files f ON f.id = s.file_id",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let path = row.get_ref(0)?.as_str()?;
            let id: i64 = row.get(2)?;
            let mut scip: String = row.get(3)?;
            high_water = high_water.max(id);
            scip.truncate(stored_symbol(&scip, path).len());
            let file = match files.get_mut(path) {
                Some(file) => file,
                None => files.entry(path.to_owned()).or_insert(PreviousFile {
                    sha: row.get(1)?,
                    ids: HashMap::new(),
                }),
            };
            file.ids.insert(scip, id);
        }
        Ok(Self { files, high_water })
    }

    pub(crate) fn for_file<'a>(
        &mut self,
        path: &str,
        sha: &str,
        definitions: &[&'a Occurrence],
    ) -> HashMap<&'a str, i64> {
        let Some(old) = self.files.remove(path) else {
            return HashMap::new();
        };
        let unchanged = !sha.is_empty() && old.sha == sha;
        let mut old_parser = HashMap::new();
        let mut new_parser = HashMap::new();
        if !unchanged {
            for (symbol, &id) in &old.ids {
                if let Some(key) = parser_key(symbol) {
                    old_parser
                        .entry(key)
                        .and_modify(|id| *id = None)
                        .or_insert(Some(id));
                }
            }
            for definition in definitions {
                if let Some(key) = parser_key(&definition.symbol) {
                    *new_parser.entry(key).or_insert(0_u32) += 1;
                }
            }
        }
        definitions
            .iter()
            .filter_map(|definition| {
                let symbol = definition.symbol.as_str();
                let id = match parser_key(symbol) {
                    // A parser SCIP descriptor encodes its line. For edited files, match it
                    // without the line only when both sides have a single definition.
                    Some(key) if !unchanged => match new_parser.get(&key) {
                        Some(1) => old_parser.get(&key).copied().flatten(),
                        _ => None,
                    },
                    _ => old.ids.get(symbol).copied(),
                };
                id.map(|id| (symbol, id))
            })
            .collect()
    }

    pub(crate) fn allocate(&mut self) -> Result<i64> {
        self.high_water = self
            .high_water
            .checked_add(1)
            .context("symbol IDs exhausted")?;
        Ok(self.high_water)
    }
}

/// A duplicated compiler definition may have ` @<path>` appended in storage. Which file
/// gets this decoration depends on write order, so match the underlying descriptor per file.
fn stored_symbol<'a>(scip: &'a str, path: &str) -> &'a str {
    scip.strip_suffix(path)
        .and_then(|prefix| prefix.strip_suffix(" @"))
        .unwrap_or(scip)
}

fn parser_key(symbol: &str) -> Option<(&str, &str)> {
    if !symbol.starts_with("treesitter local ") {
        return None;
    }
    let (definition, location) = symbol.rsplit_once(':')?;
    let suffix = location.trim_start_matches(|c: char| c.is_ascii_digit());
    (suffix.len() < location.len() && matches!(suffix, "()." | "/" | "." | "#"))
        .then_some((definition, suffix))
}
