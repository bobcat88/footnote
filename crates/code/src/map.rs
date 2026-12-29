use super::{annotated, bridges, open_reader, origin, read, ts};
use anyhow::{Result, bail};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;

/// What an outside package is for, from a hand-written list across Rust, JavaScript and Python; `None` when not listed.
/// `server` and `mcp` mean the project is called in (it serves HTTP or MCP); the other kinds are what it calls out to.
/// Names compare as Python packaging does (case and `_` against `-` ignored): scip-python reports `SQLAlchemy`, `PyYAML`,
/// and rust-analyzer gives one crate as both `hyper-util` and `hyper_util`. The list grows from indexed projects (#429).
pub(crate) fn class(package: &str) -> Option<&'static str> {
    let name = package.to_ascii_lowercase().replace('_', "-");
    Some(match name.as_str() {
        "rusqlite"
        | "sqlx"
        | "diesel"
        | "postgres"
        | "tokio-postgres"
        | "redis"
        | "mongodb"
        | "sled"
        | "rocksdb"
        | "duckdb"
        | "libsql"
        | "tantivy"
        | "qdrant-client"
        | "lancedb"
        | "sea-orm"
        | "pg"
        | "mysql2"
        | "better-sqlite3"
        | "sqlite3"
        | "@prisma/client"
        | "prisma"
        | "mongoose"
        | "ioredis"
        | "typeorm"
        | "drizzle-orm"
        | "knex"
        | "sqlalchemy"
        | "psycopg"
        | "psycopg2"
        | "pymongo"
        | "asyncpg"
        | "chromadb"
        | "pinecone"
        | "@supabase/supabase-js"
        | "firebase-admin"
        // A facade crate's types live in its parts: sqlx's in sqlx-core and the driver crates.
        | "sqlx-core"
        | "sqlx-sqlite"
        | "sqlx-postgres"
        | "sqlx-mysql"
        | "fjall"
        | "@redis/client"
        | "@clickhouse/client"
        | "@prisma/adapter-pg"
        | "@prisma/extension-read-replicas"
        | "alembic" => "database",
        "axum" | "actix-web" | "warp" | "rocket" | "poem" | "tonic" | "express" | "fastify"
        | "koa" | "hono" | "@nestjs/core" | "next" | "fastapi" | "flask" | "django"
        | "starlette" | "aiohttp" | "axum-core" | "tower-http" | "uvicorn" => "server",
        "rmcp" | "mcp-sdk" | "@modelcontextprotocol/sdk" | "@modelcontextprotocol/server" | "mcp"
        | "fastmcp" => "mcp",
        "reqwest" | "ureq" | "hyper" | "url" | "http" | "isahc" | "surf" | "tungstenite"
        | "tokio-tungstenite" | "iroh" | "axios" | "node-fetch" | "undici" | "got" | "ky"
        | "requests" | "httpx" | "urllib3" | "websockets" | "stripe" | "@aws-sdk/client-s3"
        | "boto3" | "googleapis" | "reqwest-middleware" | "hyper-util" | "hyper-tls"
        | "@modelcontextprotocol/client" | "kafkajs" | "paho-mqtt" | "apprise" | "curl-cffi" => {
            "network"
        }
        "async-openai" | "openai" | "anthropic" | "@anthropic-ai/sdk" | "ollama-rs" | "ollama"
        | "rig-core" | "genai" | "ort" | "llama-cpp-2" | "candle-core" | "tokenizers"
        | "mistralrs" | "langchain" | "@langchain/core" | "transformers" | "torch"
        | "onnxruntime" | "onnxruntime-node" | "ai" => "model",
        "windows-sys" | "windows" | "libc" | "nix" | "walkdir" | "notify" | "dirs" | "keyring"
        | "fs-extra" | "chokidar" | "watchdog" | "psutil" | "zstd" | "notify-types"
        | "notify-debouncer-full" | "fs-err" | "sysinfo" | "rustix" => "system",
        // scip-python files the Python standard library under `python-stdlib`, scip-typescript the built-in types
        // (`Array`, `Promise`) under `typescript`, and Node's modules come as `@types/node` or `node`.
        "std" | "core" | "alloc" | "python-stdlib" | "typescript" | "@types/node" | "node" => {
            "standard library"
        }
        _ => return None,
    })
}

/// The block a file belongs to: the first `depth` folders of its path (`.` for files at the root).
#[cfg(test)]
pub(crate) fn block(path: &str, depth: usize) -> String {
    crate::modules::raw_block(path, depth)
}

/// What a block says it is, as its author wrote it: the `description` of the manifest in its folder (or, for a `src` or
/// `lib` folder, its parent's). `Cargo.toml` and `package.json` only; no model writes these.
pub(crate) fn block_description(
    guard: &read::GuardCtx<'_>,
    block: &str,
) -> Option<(String, String)> {
    // Repo-relative paths (`""` is the root) through the guarded read: block `.` is the root, never its parent, even
    // when the root folder itself is called `src`.
    let dir = if block == "." { "" } else { block };
    let up = match dir.rsplit_once('/') {
        Some((parent, "src" | "lib")) => Some(parent),
        None if matches!(dir, "src" | "lib") => Some(""),
        _ => None,
    };
    for d in std::iter::once(dir).chain(up) {
        let at = |name: &str| {
            if d.is_empty() {
                name.to_string()
            } else {
                format!("{d}/{name}")
            }
        };
        if let Ok(f) = guard.read(&at("Cargo.toml")) {
            // The `[package]` table's `description = "..."`, read by line: enough for the one string we show.
            let pkg = f
                .text
                .split("\n[")
                .find(|s| s.starts_with("package]") || s.trim_start().starts_with("[package]"));
            if let Some(v) = pkg.and_then(|p| {
                p.lines().find_map(|l| {
                    l.trim()
                        .strip_prefix("description")?
                        .trim()
                        .strip_prefix('=')
                })
            }) {
                let v = v.trim().trim_matches('"').trim();
                if !v.is_empty() {
                    return Some((v.to_string(), f.rel_path));
                }
            }
        }
        if let Ok(f) = guard.read(&at("package.json"))
            && let Some(v) = serde_json::from_str::<Value>(&f.text)
                .ok()
                .and_then(|j| j["description"].as_str().map(str::to_string))
            && !v.trim().is_empty()
        {
            return Some((v.trim().to_string(), f.rel_path));
        }
    }
    None
}

/// A file's own one-line description: the first sentence of its leading module doc (`//!` in Rust, a module docstring in
/// Python, a leading `/** */` in JavaScript and TypeScript), and its line count. A file the guarded read refuses or cannot
/// find has neither: no description, `0` lines.
pub(crate) fn file_doc(guard: &read::GuardCtx<'_>, rel: &str) -> (Option<String>, usize) {
    let Ok(f) = guard.read(rel) else {
        return (None, 0);
    };
    let lines = f.total_lines();
    let body = f.text.trim_start_matches('\u{feff}').trim_start();
    let text: String = if body.starts_with("//!") {
        body.lines()
            .take_while(|l| l.trim_start().starts_with("//!"))
            .map(|l| l.trim_start()[3..].trim())
            .collect::<Vec<_>>()
            .join(" ")
    } else if let Some((delim, rest)) = body
        .strip_prefix("\"\"\"")
        .map(|r| ("\"\"\"", r))
        .or_else(|| body.strip_prefix("'''").map(|r| ("'''", r)))
    {
        rest.split(delim)
            .next()
            .unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    } else if let Some(rest) = body.strip_prefix("/**") {
        rest.split("*/")
            .next()
            .unwrap_or("")
            .lines()
            .map(|l| l.trim().trim_start_matches('*').trim())
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        String::new()
    };
    let text = text.replace('`', "");
    let first = text.split_inclusive(". ").next().unwrap_or("").trim();
    let first = first.chars().take(200).collect::<String>();
    ((!first.is_empty()).then_some(first), lines)
}

/// How many symbol names the map lists per link.
pub(crate) const TOP_SYMBOLS: usize = 3;

/// The architecture map (see `map_conn`), with the graph's `graph` block (#415).
pub fn map(db: &Path, depth: usize, inside: Option<&str>) -> Result<Value> {
    map_in(&open_reader(db)?, db, depth, inside)
}

/// [`map`] on an already-open graph reader (for connection pooling).
pub fn map_in(c: &Connection, db: &Path, depth: usize, inside: Option<&str>) -> Result<Value> {
    annotated(db, map_conn(c, depth, inside))
}

/// The architecture map: blocks (folders, `depth` deep) with their symbols, links between blocks counted in
/// references with the symbol names they use most, and the outside packages each block uses. With `inside`, only the
/// files under that folder count and each file is its own block (the module level of one block, #504).
pub(crate) fn map_conn(c: &Connection, depth: usize, inside: Option<&str>) -> Result<Value> {
    let has_outside: bool = c.query_row(
        "SELECT count(*) > 0 FROM sqlite_master WHERE name = 'outside'",
        [],
        |r| r.get(0),
    )?;
    if !has_outside {
        bail!(
            "this code graph was built before the architecture map; run `footnote code-index` again"
        );
    }
    let root: String = c.query_row("SELECT value FROM meta WHERE key='root'", [], |r| r.get(0))?;
    let ig = ts::load_footnote_ignore(Path::new(&root));
    let inside = inside.map(|b| {
        let norm = b.replace('\\', "/");
        let trimmed = norm.trim_matches('/');
        let trimmed = trimmed.strip_prefix("./").unwrap_or(trimmed);
        if trimmed.is_empty() || trimmed == "." {
            String::new()
        } else {
            format!("{trimmed}/")
        }
    });
    let mut blocks: HashMap<i64, String> = HashMap::new();
    let mut file_paths: HashMap<i64, String> = HashMap::new();
    let mut file_to_block: HashMap<String, String> = HashMap::new();
    let mut display_names: HashMap<String, String> = HashMap::new();
    let mut raw_files: Vec<(i64, String)> = Vec::new();
    let mut q = c.prepare("SELECT id, path FROM files")?;
    for r in q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
        let (id, p) = r?;
        let norm = p.replace('\\', "/");
        if ts::is_ignored_rel(&ig, &norm) {
            continue;
        }
        raw_files.push((id, norm));
    }
    match &inside {
        None => {
            let norm_paths: Vec<String> = raw_files.iter().map(|(_, p)| p.clone()).collect();
            let resolver = crate::modules::ModuleResolver::from_root(Path::new(&root), depth);
            let (resolved, labels) = resolver.resolve_all(&norm_paths);
            display_names = labels;
            for (id, norm) in raw_files {
                let blk = resolved
                    .get(&norm)
                    .cloned()
                    .unwrap_or_else(|| crate::modules::module_block(&norm, depth));
                file_to_block.insert(norm.clone(), blk.clone());
                file_paths.insert(id, norm);
                blocks.insert(id, blk);
            }
        }
        Some(pre) => {
            for (id, norm) in raw_files {
                if norm.starts_with(pre.as_str()) {
                    file_to_block.insert(norm.clone(), norm.clone());
                    file_paths.insert(id, norm.clone());
                    blocks.insert(id, norm);
                }
            }
        }
    }
    if let Some(pre) = &inside
        && blocks.is_empty()
    {
        let label = if pre.is_empty() { "." } else { pre.as_str() };
        bail!("no indexed file under {label}");
    }
    let rows = |sql: &str| -> Result<Vec<(i64, i64, i64)>> {
        Ok(c.prepare(sql)?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?)
    };
    let mut sizes: HashMap<&str, (i64, i64)> = HashMap::new(); // block -> (files, symbols)
    let mut block_langs: HashMap<&str, HashMap<&'static str, (i64, i64)>> = HashMap::new(); // block -> lang -> (files, symbols)
    for (file_id, b) in &blocks {
        sizes.entry(b).or_default().0 += 1;
        if let Some(lang) = file_paths.get(file_id).and_then(|p| ts::lang_name(p)) {
            block_langs.entry(b).or_default().entry(lang).or_default().0 += 1;
        }
    }
    for (file, n, _) in
        rows("SELECT file_id, count(*), 0 FROM symbols WHERE kind != 'module' GROUP BY file_id")?
    {
        if let Some(b) = blocks.get(&file) {
            sizes.entry(b).or_default().1 += n;
            if let Some(lang) = file_paths.get(&file).and_then(|p| ts::lang_name(p)) {
                block_langs.entry(b).or_default().entry(lang).or_default().1 += n;
            }
        }
    }
    type Names = HashMap<String, i64>; // symbol name -> references
    let mut links: HashMap<(&str, &str), (i64, Names)> = HashMap::new();
    let mut q = c.prepare(
        "SELECT r.file_id, s.file_id, s.name, count(*) FROM refs r JOIN symbols s ON s.id = r.symbol_id WHERE s.kind != 'module' GROUP BY 1, 2, 3",
    )?;
    let found = q.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    for r in found {
        let (from, to, name, n) = r?;
        let (Some(a), Some(b)) = (blocks.get(&from), blocks.get(&to)) else {
            continue;
        };
        let (a, b) = (a.as_str(), b.as_str());
        if a != b {
            let e = links.entry((a, b)).or_default();
            e.0 += n;
            *e.1.entry(name).or_default() += n;
        }
    }
    let mut outside: HashMap<(String, String), (i64, std::collections::BTreeSet<&str>)> =
        HashMap::new();
    let mut q = c.prepare("SELECT file_id, package, version, refs FROM outside")?;
    let found = q.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    for r in found {
        let (file, pkg, ver, n) = r?;
        let Some(b) = blocks.get(&file) else { continue };
        let e = outside.entry((pkg, ver)).or_default();
        e.0 += n;
        e.1.insert(b);
    }
    let mut blocks: Vec<_> = sizes.into_iter().collect();
    blocks.sort_by(|a, b| b.1.1.cmp(&a.1.1).then(a.0.cmp(b.0)));
    let mut links: Vec<_> = links.into_iter().collect();
    links.sort_by(|a, b| b.1.0.cmp(&a.1.0).then(a.0.cmp(&b.0)));
    let linked_to: std::collections::HashSet<&str> = links.iter().map(|((_, to), _)| *to).collect();
    let mut outside: Vec<_> = outside.into_iter().collect();
    outside.sort_by(|a, b| b.1.0.cmp(&a.1.0).then(a.0.cmp(&b.0)));
    let bridges = bridges::detect(Path::new(&root), &file_to_block);
    let guard = read::GuardCtx::new(Path::new(&root));
    Ok(json!({
        "root": root, "origin": origin(c)?, "depth": depth, "block": inside.as_deref().map(|b| b.trim_end_matches('/')),
        // An entry block is one no other block references: where a run, a request or a test starts.
        // What each box says it is, from the project's own words: a manifest `description`, or a file's leading doc.
        "blocks": blocks.iter().map(|(b, (f, s))| {
            let mut langs: Vec<_> = block_langs
                .get(*b)
                .map(|m| m.iter().map(|(l, (lf, ls))| (*l, *lf, *ls)).collect::<Vec<_>>())
                .unwrap_or_default();
            langs.sort_by(|x, y| y.2.cmp(&x.2).then(y.1.cmp(&x.1)).then(x.0.cmp(y.0)));
            let primary_lang = langs.first().map(|x| x.0);
            let mut v = json!({
                "name": b,
                "files": f,
                "symbols": s,
                "entry": !linked_to.contains(b),
                "language": primary_lang,
                "languages": langs.iter().map(|(l, lf, ls)| json!({"name": l, "files": lf, "symbols": ls})).collect::<Vec<_>>(),
            });
            if inside.is_some() {
                let (doc, lines) = file_doc(&guard, b);
                v["lines"] = json!(lines);
                v["description"] = json!(doc);
            } else {
                if let Some(label) = display_names.get(*b) {
                    v["display_name"] = json!(label);
                }
                if let Some((d, from)) = block_description(&guard, b) {
                    v["description"] = json!(d);
                    v["described_in"] = json!(from);
                }
            }
            v
        }).collect::<Vec<_>>(),
        // The names a link uses most, so a reader sees what crosses it; `other_symbols` counts the names left out.
        "links": links.iter().map(|((a, b), (n, names))| {
            let mut names: Vec<_> = names.iter().collect();
            names.sort_by(|x, y| y.1.cmp(x.1).then(x.0.cmp(y.0)));
            json!({"from": a, "to": b, "references": n,
                "symbols": names.iter().take(TOP_SYMBOLS).map(|(s, n)| json!({"name": s, "references": n})).collect::<Vec<_>>(),
                "other_symbols": names.len().saturating_sub(TOP_SYMBOLS)})
        }).collect::<Vec<_>>(),
        "bridges": bridges,
        "outside": outside.iter().map(|((p, v), (n, used))| json!({"package": p, "version": v, "references": n,
            "class": class(p), "used_by": used})).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_inside_root_variants_include_root_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.rs"), "fn main() {}\n").unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "pub fn helper() {}\n").unwrap();
        let db = dir.path().join(".footnote.db");
        crate::index_fast(dir.path(), &db).unwrap();

        for root_arg in [".", "", "/"] {
            let v = map(&db, 1, Some(root_arg)).unwrap();
            let blocks: Vec<&str> = v["blocks"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|b| b["name"].as_str())
                .collect();
            assert!(
                blocks.contains(&"main.rs"),
                "expected main.rs for inside={root_arg:?}, got {blocks:?}"
            );
        }
    }

    #[test]
    fn file_doc_matches_exact_python_triple_quote_delimiter() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("dbl.py"),
            "\"\"\"Module's \"quoted\" and '''inner''' doc. Second.\"\"\"\nx = 1\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("sgl.py"),
            "'''Module's \"quoted\" and \"\"\"inner\"\"\" doc. Second.'''\nx = 1\n",
        )
        .unwrap();
        let guard = read::GuardCtx::new(dir.path());
        assert_eq!(
            file_doc(&guard, "dbl.py").0.as_deref(),
            Some("Module's \"quoted\" and '''inner''' doc.")
        );
        assert_eq!(
            file_doc(&guard, "sgl.py").0.as_deref(),
            Some("Module's \"quoted\" and \"\"\"inner\"\"\" doc.")
        );
    }
}
