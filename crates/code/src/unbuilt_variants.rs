//! Detection of Rust enum variants referenced in `match`/reads but never constructed in production code (`unbuilt-variant`),
//! read-only (#1153).
//!
//! Supported language: **Rust** (parsed with `tree-sitter-rust` across indexed `.rs` files, guarded by [`GuardCtx`]).
//! Other languages are not analyzed here because existing indexed symbols do not carry variant definitions or
//! pattern-vs-construction positions for them.
//!
//! Confidence labels:
//! - `resolved`: reserved for findings backed by verified SCIP reference edges against construction sites.
//!   SCIP symbol definitions alone (`meta.origin == "compiler"`) are currently reported as `likely` until
//!   SCIP reference edges are cross-checked, avoiding false certainty.
//! - `likely`: private or restricted (`pub(crate)`/`pub(super)`) enum with unique name, explicit production read(s),
//!   zero production constructions, and no ambiguity signals.
//! - `perhaps`: name-only or ambiguous evidence exists (multiple enums share the name, unknown `#[derive(...)]`,
//!   `#[non_exhaustive]`, macro invocation mention, colliding glob import, unresolved call matching the variant name,
//!   or truncated scan budget).
//!
//! False-positive guards:
//! - Unrestricted `pub` enums and enums matching scoped unrestricted `pub use` re-exports in the same crate root
//!   are skipped (`skipped.public`, `skipped.re_exported`).
//! - Enums with `#[serde(...)]` or known constructing derives (`Deserialize`, `FromStr`, `Subcommand`, `ValueEnum`,
//!   `EnumIter`, `FromRepr`, etc.) are skipped (`skipped.derived`).
//! - `#[derive(Default)]` marks only the variant carrying `#[default]` as constructed.
//! - `#[allow(dead_code)]` / `#[allow(unused)]`, `#[expect(dead_code)]` / `#[expect(unused)]`, and file/mod-level
//!   `#![allow(...)]` / `#![expect(...)]` skip the enum or variant (`skipped.allowed`).
//! - Construction handles (e.g. `.map(Enum::Tuple)`), turbofish paths (`Enum::<u8>::Variant`), `Self::Variant`
//!   inside `impl` blocks, `use Enum::Variant`, `use Enum::Variant as Alias`, `use mod::Enum as E`, `type E = Enum`,
//!   and `use Enum::*` are recognized.
//! - `match`, `if let`, `while let`, `let`, `matches!(...)`, and `==`/`!=` comparisons are treated as reads, never
//!   constructions; `match` arm guards (`if <expr>`) are walked as expressions.
//!
//! Resource limits:
//! - AST recursion is capped at [`MAX_AST_DEPTH`] to prevent stack overflow on deeply nested generated Rust code.
//! - File scanning stops after [`MAX_SCANNED_FILES`] files or [`MAX_SCANNED_BYTES`] bytes and reports `truncated: true`.

use crate::origin;
use crate::query::is_test_caller;
use crate::read::{GuardCtx, is_ident};
use crate::ts::rust_node_is_test_scope;
use anyhow::Result;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::Path;
use tree_sitter::{Node, Parser};

/// Maximum AST recursion depth for `walk`, `walk_pattern`, `flatten_use_tree`, and `base_type_name`.
const MAX_AST_DEPTH: usize = 128;

/// Maximum number of indexed `.rs` files scanned by the AST pass to bound latency on huge repos.
const MAX_SCANNED_FILES: usize = 5_000;

/// Maximum cumulative source bytes scanned by the AST pass (64 MiB).
const MAX_SCANNED_BYTES: usize = 64 * 1024 * 1024;

/// Maximum hops when following chained `use ... as` / `type` aliases.
const MAX_ALIAS_HOPS: usize = 8;

/// Derives known to read, clone, compare, or construct only the `#[default]` variant.
const NON_CONSTRUCTING_DERIVES: &[&str] = &[
    "Debug",
    "Clone",
    "Copy",
    "PartialEq",
    "Eq",
    "PartialOrd",
    "Ord",
    "Hash",
    "Serialize",
    "Default",
    "Error",
    "Display",
    "AsRefStr",
    "IntoStaticStr",
];

/// Derives known to construct arbitrary enum variants without explicit Rust construction syntax.
const CONSTRUCTING_DERIVES: &[&str] = &[
    "Deserialize",
    "DeserializeOwned",
    "FromStr",
    "EnumString",
    "EnumIter",
    "IntoEnumIterator",
    "Subcommand",
    "ValueEnum",
    "Parser",
    "Args",
    "FromRepr",
    "FromPrimitive",
    "TryFromPrimitive",
    "Arbitrary",
    "VariantArray",
    "Decode",
    "Oneof",
    "JsonSchema",
    "FromJsonQueryResult",
    "DeriveActiveEnum",
    "Sequence",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Visibility {
    Private,
    /// `pub(crate)`, `pub(super)`, `pub(in ...)`.
    Restricted,
    /// Unrestricted `pub`.
    Public,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MentionRole {
    Read,
    Construct,
    Macro,
}

struct VariantDef {
    name: String,
    shape: &'static str,
    line: i64,
    allowed: bool,
    is_default: bool,
}

struct EnumDef {
    name: String,
    path: String,
    mod_path: Vec<String>,
    visibility: Visibility,
    has_non_exhaustive: bool,
    has_default_derive: bool,
    has_constructing_derive: bool,
    has_serde_attr: bool,
    unknown_derives: Vec<String>,
    allowed: bool,
    variants: Vec<VariantDef>,
}

struct ReExport {
    file_path: String,
    mod_path: Vec<String>,
    prefix_segs: Vec<String>,
    enum_name: String,
}

struct FileScanMeta {
    path: String,
    enums: Range<usize>,
    uses: Range<usize>,
    mentions: Range<usize>,
    re_exports: Range<usize>,
}

struct ScopeNode {
    parent: Option<usize>,
}

enum UseEntry {
    Variant {
        scope_id: usize,
        in_test: bool,
        enum_name: String,
        variant_name: String,
        local_name: String,
    },
    EnumGlob {
        scope_id: usize,
        in_test: bool,
        enum_name: String,
    },
    EnumAlias {
        scope_id: usize,
        in_test: bool,
        target_enum: String,
        local_name: String,
        target_path_hint: Option<String>,
    },
}

struct Mention {
    scope_id: usize,
    in_test: bool,
    /// Immediate qualifier before `::Variant` (e.g. `MyEnum`), resolved `Self`, or `None` for bare idents.
    qualifier: Option<String>,
    /// Multi-segment path prefix before `::Variant` (if any, excluding `Self`).
    path_hint: Option<String>,
    name: String,
    role: MentionRole,
}

#[derive(Default)]
struct VariantStats {
    prod_reads: usize,
    prod_constructions: usize,
    test_constructions: usize,
    macro_mentions: usize,
    glob_collision: bool,
}

#[derive(Default)]
struct Skipped {
    public: usize,
    re_exported: usize,
    derived: usize,
    allowed: usize,
}

/// Pre-fetched SQLite inputs for [`scan_unbuilt_variants`], allowing callers to release the
/// database connection before the disk and tree-sitter pass runs.
pub struct VariantInputs {
    graph_origin: String,
    unresolved_names: HashSet<String>,
    rs_files: Vec<String>,
}

/// Read the minimal SQLite inputs needed for Rust unbuilt-variant analysis so callers can drop
/// the pooled database handle before scanning files from disk.
pub fn query_variant_inputs(c: &Connection) -> Result<VariantInputs> {
    let graph_origin = origin(c)?;
    let unresolved_names: HashSet<String> = c
        .prepare("SELECT DISTINCT name FROM unresolved")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .collect();
    let rs_files: Vec<String> = c
        .prepare("SELECT path FROM files WHERE path LIKE '%.rs' ORDER BY path")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .map(|p| p.replace('\\', "/"))
        .collect();
    Ok(VariantInputs {
        graph_origin,
        unresolved_names,
        rs_files,
    })
}

/// Run the disk and tree-sitter Rust unbuilt-variant pass using inputs previously fetched via
/// [`query_variant_inputs`].
pub fn scan_unbuilt_variants(inputs: VariantInputs, root: &Path, limit: usize) -> Result<Value> {
    scan_unbuilt_variants_with_budget(inputs, root, limit, MAX_SCANNED_FILES, MAX_SCANNED_BYTES)
}

/// Detect Rust enum variants read in production code (e.g. `match`, `if let`, `matches!`, `==`/`!=`)
/// but never constructed in production code, read-only.
pub fn unbuilt_variants(c: &Connection, root: &Path, limit: usize) -> Result<Value> {
    let inputs = query_variant_inputs(c)?;
    scan_unbuilt_variants(inputs, root, limit)
}

fn scan_unbuilt_variants_with_budget(
    inputs: VariantInputs,
    root: &Path,
    limit: usize,
    max_files: usize,
    max_bytes: usize,
) -> Result<Value> {
    if inputs.rs_files.is_empty() {
        return Ok(empty_report(&inputs.graph_origin));
    }

    let guard = GuardCtx::new(root);
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_rust::LANGUAGE.into())?;

    let mut enums: Vec<EnumDef> = Vec::new();
    let mut uses: Vec<UseEntry> = Vec::new();
    let mut mentions: Vec<Mention> = Vec::new();
    let mut re_exports: Vec<ReExport> = Vec::new();
    let mut scopes: Vec<ScopeNode> = Vec::new();
    let mut file_metas: Vec<FileScanMeta> = Vec::new();
    let mut test_mod_files: HashSet<String> = HashSet::new();
    let mut mod_edges: HashMap<String, Vec<String>> = HashMap::new();

    let mut scanned_files = 0usize;
    let mut scanned_bytes = 0usize;
    let mut budget_exceeded = false;

    for rel_path in &inputs.rs_files {
        if scanned_files >= max_files || scanned_bytes >= max_bytes {
            budget_exceeded = true;
            break;
        }
        let Ok(guarded) = guard.read(rel_path) else {
            continue;
        };
        let file_len = guarded.text.len();
        if scanned_bytes.saturating_add(file_len) > max_bytes && scanned_files > 0 {
            budget_exceeded = true;
            break;
        }
        scanned_files += 1;
        scanned_bytes = scanned_bytes.saturating_add(file_len);

        let src = guarded.text.as_bytes();
        let Some(tree) = parser.parse(src, None) else {
            continue;
        };
        let root_node = tree.root_node();
        let file_is_test = is_test_caller(rel_path, "<top-level>", "file", None)
            || rust_node_is_test_scope(root_node, src);
        let file_allowed = has_inner_allow_dead_code(root_node, src);
        let root_scope = scopes.len();
        scopes.push(ScopeNode { parent: None });
        let enum_start = enums.len();
        let use_start = uses.len();
        let mention_start = mentions.len();
        let re_export_start = re_exports.len();

        let mut ctx = WalkCtx {
            rel_path,
            src,
            in_test: file_is_test,
            file_allowed,
            scope_id: root_scope,
            mod_path: Vec::new(),
            depth: 0,
            self_enum: None,
            in_pattern: false,
            scopes: &mut scopes,
            enums: &mut enums,
            uses: &mut uses,
            mentions: &mut mentions,
            re_exports: &mut re_exports,
            test_mod_files: &mut test_mod_files,
            mod_edges: &mut mod_edges,
        };
        ctx.walk(root_node);
        file_metas.push(FileScanMeta {
            path: rel_path.clone(),
            enums: enum_start..enums.len(),
            uses: use_start..uses.len(),
            mentions: mention_start..mentions.len(),
            re_exports: re_export_start..re_exports.len(),
        });
    }

    // Propagate out-of-line `#[cfg(test)] mod <name>;` declarations regardless of file scan order.
    let test_mod_files = propagate_test_mod_files(test_mod_files, mod_edges);
    if !test_mod_files.is_empty() {
        let mut drop_enum = vec![false; enums.len()];
        let mut drop_re_export = vec![false; re_exports.len()];
        for meta in &file_metas {
            if !test_mod_files.contains(&meta.path) {
                continue;
            }
            for flag in &mut drop_enum[meta.enums.clone()] {
                *flag = true;
            }
            for flag in &mut drop_re_export[meta.re_exports.clone()] {
                *flag = true;
            }
            for u in &mut uses[meta.uses.clone()] {
                match u {
                    UseEntry::Variant { in_test, .. }
                    | UseEntry::EnumGlob { in_test, .. }
                    | UseEntry::EnumAlias { in_test, .. } => *in_test = true,
                }
            }
            for m in &mut mentions[meta.mentions.clone()] {
                m.in_test = true;
            }
        }
        let mut ei = 0usize;
        enums.retain(|_| {
            let keep = !drop_enum[ei];
            ei += 1;
            keep
        });
        let mut ri = 0usize;
        re_exports.retain(|_| {
            let keep = !drop_re_export[ri];
            ri += 1;
            keep
        });
    }

    // Index enums by name and variants by name for fast matching and ambiguity detection.
    let mut enums_by_name: HashMap<&str, Vec<usize>> = HashMap::new();
    for (idx, e) in enums.iter().enumerate() {
        enums_by_name.entry(&e.name).or_default().push(idx);
    }
    let mut variant_lookup: HashMap<(&str, &str), Vec<(usize, usize)>> = HashMap::new();
    for (ei, e) in enums.iter().enumerate() {
        for (vi, v) in e.variants.iter().enumerate() {
            variant_lookup
                .entry((&e.name, &v.name))
                .or_default()
                .push((ei, vi));
        }
    }
    let mut stats: Vec<Vec<VariantStats>> = enums
        .iter()
        .map(|e| e.variants.iter().map(|_| VariantStats::default()).collect())
        .collect();

    // Organize uses by scope id for parent-chain lookup without scanning unrelated scopes.
    let mut uses_by_scope: HashMap<usize, Vec<&UseEntry>> = HashMap::new();
    for u in &uses {
        let sid = match u {
            UseEntry::Variant { scope_id, .. }
            | UseEntry::EnumGlob { scope_id, .. }
            | UseEntry::EnumAlias { scope_id, .. } => *scope_id,
        };
        uses_by_scope.entry(sid).or_default().push(u);
    }

    for m in &mentions {
        if let Some(q) = m.qualifier.as_deref() {
            let (resolved_q, alias_hint) = if m.path_hint.is_none() {
                resolve_enum_alias(q, m.scope_id, m.in_test, &scopes, &uses_by_scope)
            } else {
                (q.to_string(), None)
            };
            let effective_hint = m.path_hint.as_deref().or(alias_hint.as_deref());
            let Some(targets) = variant_lookup.get(&(resolved_q.as_str(), m.name.as_str())) else {
                continue;
            };
            let narrowed: Vec<(usize, usize)> = if targets.len() > 1 {
                if let Some(hint) = effective_hint {
                    let filtered: Vec<_> = targets
                        .iter()
                        .copied()
                        .filter(|(ei, _)| {
                            path_matches_hint(&enums[*ei].path, &enums[*ei].mod_path, hint)
                        })
                        .collect();
                    if filtered.is_empty() {
                        targets.clone()
                    } else {
                        filtered
                    }
                } else {
                    targets.clone()
                }
            } else {
                targets.clone()
            };
            for (ei, vi) in narrowed {
                record_role(&mut stats[ei][vi], m.role, m.in_test);
            }
            continue;
        }

        // Bare identifier: match only against explicit `use Enum::Variant` or `use Enum::*` in enclosing scopes.
        let mut matched: Vec<(usize, usize)> = Vec::new();
        let mut from_glob = false;
        let mut cur = Some(m.scope_id);
        while let Some(sid) = cur {
            if let Some(entries) = uses_by_scope.get(&sid) {
                for u in entries {
                    match u {
                        UseEntry::Variant {
                            in_test,
                            enum_name,
                            variant_name,
                            local_name,
                            ..
                        } if local_name == &m.name && (m.in_test || !*in_test) => {
                            if let Some(targets) =
                                variant_lookup.get(&(enum_name.as_str(), variant_name.as_str()))
                            {
                                matched.extend(targets.iter().copied());
                            }
                        }
                        UseEntry::EnumGlob {
                            in_test, enum_name, ..
                        } if m.in_test || !*in_test => {
                            if let Some(targets) =
                                variant_lookup.get(&(enum_name.as_str(), m.name.as_str()))
                            {
                                from_glob = true;
                                matched.extend(targets.iter().copied());
                            }
                        }
                        UseEntry::EnumAlias { .. }
                        | UseEntry::Variant { .. }
                        | UseEntry::EnumGlob { .. } => {}
                    }
                }
            }
            cur = scopes[sid].parent;
        }
        matched.sort_unstable();
        matched.dedup();
        let collides = from_glob && matched.len() > 1;
        for (ei, vi) in matched {
            let st = &mut stats[ei][vi];
            record_role(st, m.role, m.in_test);
            if collides {
                st.glob_collision = true;
            }
        }
    }

    let re_export_keys = build_re_export_keys(&re_exports);
    let mut skipped = Skipped::default();
    let mut findings: Vec<Value> = Vec::new();
    let (mut likely_cnt, mut perhaps_cnt, mut test_only_cnt) = (0usize, 0usize, 0usize);

    for (ei, e) in enums.iter().enumerate() {
        if e.visibility == Visibility::Public {
            skipped.public += 1;
            continue;
        }
        if re_export_keys.contains(&enum_def_key(&e.path, &e.mod_path, &e.name)) {
            skipped.re_exported += 1;
            continue;
        }
        if e.has_serde_attr || e.has_constructing_derive {
            skipped.derived += 1;
            continue;
        }
        if e.allowed {
            skipped.allowed += 1;
            continue;
        }
        let enum_ambiguous = enums_by_name
            .get(e.name.as_str())
            .is_some_and(|v| v.len() > 1);
        for (vi, v) in e.variants.iter().enumerate() {
            if v.allowed {
                skipped.allowed += 1;
                continue;
            }
            let st = &stats[ei][vi];
            let default_constructed = e.has_default_derive && v.is_default;
            if st.prod_constructions > 0 || default_constructed || st.prod_reads == 0 {
                continue;
            }

            let mut why: Vec<String> = Vec::new();
            if enum_ambiguous {
                why.push(format!(
                    "enum name `{}` is defined in multiple places",
                    e.name
                ));
            }
            if !e.unknown_derives.is_empty() {
                why.push(format!(
                    "unknown derive `{}` may construct variants",
                    e.unknown_derives.join(", ")
                ));
            }
            if e.has_non_exhaustive {
                why.push("enum is marked #[non_exhaustive]".to_string());
            }
            if st.macro_mentions > 0 {
                why.push("mentioned inside a macro invocation".to_string());
            }
            if st.glob_collision {
                why.push("bare variant name collides across glob-imported enums".to_string());
            }
            if inputs.unresolved_names.contains(&v.name) {
                why.push(format!("unresolved call named `{}`", v.name));
            }
            if budget_exceeded {
                why.push(
                    "scan budget exceeded; unscanned files may construct this variant".to_string(),
                );
            }

            // Never emit `resolved` until SCIP reference edges are actually cross-checked against
            // construction sites; SCIP symbol definition presence alone stays `likely`.
            let confidence = if !why.is_empty() {
                perhaps_cnt += 1;
                "perhaps"
            } else {
                likely_cnt += 1;
                "likely"
            };
            let test_only = st.test_constructions > 0;
            if test_only {
                test_only_cnt += 1;
            }

            findings.push(json!({
                "name": format!("{}::{}", e.name, v.name),
                "enum": e.name,
                "variant": v.name,
                "kind": "enum_variant",
                "shape": v.shape,
                "path": e.path,
                "line": v.line,
                "status": "unbuilt-variant",
                "confidence": confidence,
                "prod_reads": st.prod_reads,
                "test_constructions": st.test_constructions,
                "test_only_constructed": test_only,
                "why": why,
            }));
        }
    }

    findings.sort_by(|a, b| {
        let ka = (
            a["path"].as_str().unwrap_or(""),
            a["line"].as_i64().unwrap_or(0),
            a["name"].as_str().unwrap_or(""),
        );
        let kb = (
            b["path"].as_str().unwrap_or(""),
            b["line"].as_i64().unwrap_or(0),
            b["name"].as_str().unwrap_or(""),
        );
        ka.cmp(&kb)
    });
    let total = findings.len();
    findings.truncate(limit);

    let note = if budget_exceeded {
        "Read-only Rust AST pass (scan budget exceeded; results truncated). `resolved` is reserved for verified SCIP reference edges. `likely`: unique enum with prod read(s) and no prod construction found. `perhaps`: name-only, macro, or derive caveat; never auto-delete blindly."
    } else {
        "Read-only Rust AST pass (`resolved` is reserved for verified SCIP reference edges; SCIP definitions alone report `likely`). `likely`: unique enum with prod read(s) and no prod construction found. `perhaps`: name-only, macro, or derive caveat; never auto-delete blindly."
    };

    Ok(json!({
        "origin": inputs.graph_origin,
        "supported_languages": ["rust"],
        "findings": findings,
        "counts": {
            "found": total,
            "resolved": 0,
            "likely": likely_cnt,
            "perhaps": perhaps_cnt,
            "test_only_constructed": test_only_cnt,
        },
        "skipped": {
            "public": skipped.public,
            "re_exported": skipped.re_exported,
            "derived": skipped.derived,
            "allowed": skipped.allowed,
        },
        "truncated": total > limit || budget_exceeded,
        "note": note,
    }))
}

fn empty_report(graph_origin: &str) -> Value {
    json!({
        "origin": graph_origin,
        "supported_languages": ["rust"],
        "findings": [],
        "counts": {
            "found": 0,
            "resolved": 0,
            "likely": 0,
            "perhaps": 0,
            "test_only_constructed": 0,
        },
        "skipped": {
            "public": 0,
            "re_exported": 0,
            "derived": 0,
            "allowed": 0,
        },
        "truncated": false,
        "note": "Read-only Rust AST pass: no indexed .rs files found.",
    })
}

fn record_role(st: &mut VariantStats, role: MentionRole, in_test: bool) {
    match (role, in_test) {
        (MentionRole::Read, false) => st.prod_reads += 1,
        (MentionRole::Construct, false) => st.prod_constructions += 1,
        (MentionRole::Construct, true) => st.test_constructions += 1,
        (MentionRole::Macro, false) => st.macro_mentions += 1,
        (MentionRole::Read | MentionRole::Macro, true) => {}
    }
}

fn resolve_enum_alias(
    start_qual: &str,
    start_scope: usize,
    in_test: bool,
    scopes: &[ScopeNode],
    uses_by_scope: &HashMap<usize, Vec<&UseEntry>>,
) -> (String, Option<String>) {
    let mut cur_name = start_qual.to_string();
    let mut hint: Option<String> = None;
    for _ in 0..MAX_ALIAS_HOPS {
        let mut next: Option<(String, Option<String>)> = None;
        let mut sid = Some(start_scope);
        while let Some(id) = sid {
            if let Some(entries) = uses_by_scope.get(&id) {
                for u in entries {
                    if let UseEntry::EnumAlias {
                        in_test: alias_in_test,
                        target_enum,
                        local_name,
                        target_path_hint,
                        ..
                    } = u
                        && *local_name == cur_name
                        && (in_test || !*alias_in_test)
                    {
                        next = Some((target_enum.clone(), target_path_hint.clone()));
                        break;
                    }
                }
            }
            if next.is_some() {
                break;
            }
            sid = scopes[id].parent;
        }
        let Some((target, target_hint)) = next else {
            break;
        };
        if target == cur_name {
            break;
        }
        cur_name = target;
        if hint.is_none() {
            hint = target_hint;
        }
    }
    (cur_name, hint)
}

fn split_crate_and_mod_segs(file_path: &str) -> (String, Vec<String>) {
    let (crate_root, rel) = if let Some(idx) = file_path.find("/src/") {
        let root_end = idx + "/src".len();
        (
            file_path[..root_end].to_string(),
            &file_path[root_end + 1..],
        )
    } else if let Some(rest) = file_path.strip_prefix("src/") {
        ("src".to_string(), rest)
    } else {
        (String::new(), file_path)
    };
    let mut segs: Vec<String> = rel
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if let Some(last) = segs.pop()
        && let Some(stem) = last.strip_suffix(".rs")
        && !matches!(stem, "lib" | "main" | "mod")
    {
        segs.push(stem.to_string());
    }
    (crate_root, segs)
}

fn enum_def_key(
    file_path: &str,
    inline_mod_path: &[String],
    enum_name: &str,
) -> (String, Vec<String>, String) {
    let (crate_root, mut mod_segs) = split_crate_and_mod_segs(file_path);
    mod_segs.extend(inline_mod_path.iter().cloned());
    (crate_root, mod_segs, enum_name.to_string())
}

fn build_re_export_keys(re_exports: &[ReExport]) -> HashSet<(String, Vec<String>, String)> {
    let mut keys = HashSet::new();
    for rx in re_exports {
        let (crate_root, file_mods) = split_crate_and_mod_segs(&rx.file_path);
        let (mut cur, rest): (Vec<String>, &[String]) =
            if rx.prefix_segs.first().map(String::as_str) == Some("crate") {
                (Vec::new(), &rx.prefix_segs[1..])
            } else {
                let mut base = file_mods;
                base.extend(rx.mod_path.iter().cloned());
                (base, &rx.prefix_segs[..])
            };
        for seg in rest {
            match seg.as_str() {
                "self" | "" => {}
                "super" => {
                    cur.pop();
                }
                other => cur.push(other.to_string()),
            }
        }
        keys.insert((crate_root, cur, rx.enum_name.clone()));
    }
    keys
}

fn path_matches_hint(enum_file_path: &str, enum_mod_path: &[String], hint: &str) -> bool {
    let segs: Vec<&str> = hint
        .split("::")
        .filter(|s| !matches!(*s, "" | "crate" | "self" | "super"))
        .collect();
    if segs.is_empty() {
        return true;
    }
    let normalized = enum_file_path.replace('/', "::");
    segs.iter().all(|seg| {
        normalized
            .split("::")
            .any(|p| p == *seg || p.strip_suffix(".rs") == Some(*seg))
            || enum_mod_path.iter().any(|m| m == seg)
    })
}

/// Split a Rust path on `::` outside `<...>` generic/turbofish arguments, dropping turbofish
/// segments and stripping trailing `<...>` type arguments from each segment.
fn split_path_segments_clean(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut angle_depth = 0usize;
    let mut start = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'<' => angle_depth += 1,
            b'>' => angle_depth = angle_depth.saturating_sub(1),
            b':' if angle_depth == 0 && i + 1 < bytes.len() && bytes[i + 1] == b':' => {
                push_clean_segment(&text[start..i], &mut out);
                i += 2;
                start = i;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    push_clean_segment(&text[start..], &mut out);
    out
}

fn push_clean_segment<'a>(raw: &'a str, out: &mut Vec<&'a str>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('<') {
        return;
    }
    let base = trimmed.split('<').next().unwrap_or(trimmed).trim();
    if !base.is_empty() {
        out.push(base);
    }
}

fn resolve_out_of_line_mod_paths(declaring_file: &str, mod_path: &[String]) -> [String; 2] {
    let base_dir = match declaring_file.rsplit_once('/') {
        Some((dir, file)) => {
            if matches!(file, "lib.rs" | "main.rs" | "mod.rs") {
                dir.to_string()
            } else {
                let stem = file.strip_suffix(".rs").unwrap_or(file);
                format!("{dir}/{stem}")
            }
        }
        None => {
            if matches!(declaring_file, "lib.rs" | "main.rs" | "mod.rs") {
                String::new()
            } else {
                declaring_file
                    .strip_suffix(".rs")
                    .unwrap_or(declaring_file)
                    .to_string()
            }
        }
    };
    let mut prefix = base_dir;
    for seg in mod_path {
        if prefix.is_empty() {
            prefix.push_str(seg);
        } else {
            prefix.push('/');
            prefix.push_str(seg);
        }
    }
    [format!("{prefix}.rs"), format!("{prefix}/mod.rs")]
}

fn propagate_test_mod_files(
    mut test_files: HashSet<String>,
    mod_edges: HashMap<String, Vec<String>>,
) -> HashSet<String> {
    let mut queue: VecDeque<String> = test_files.iter().cloned().collect();
    while let Some(file) = queue.pop_front() {
        if let Some(children) = mod_edges.get(&file) {
            for child in children {
                if test_files.insert(child.clone()) {
                    queue.push_back(child.clone());
                }
            }
        }
    }
    test_files
}

struct WalkCtx<'a> {
    rel_path: &'a str,
    src: &'a [u8],
    in_test: bool,
    file_allowed: bool,
    scope_id: usize,
    mod_path: Vec<String>,
    depth: usize,
    self_enum: Option<String>,
    in_pattern: bool,
    scopes: &'a mut Vec<ScopeNode>,
    enums: &'a mut Vec<EnumDef>,
    uses: &'a mut Vec<UseEntry>,
    mentions: &'a mut Vec<Mention>,
    re_exports: &'a mut Vec<ReExport>,
    test_mod_files: &'a mut HashSet<String>,
    mod_edges: &'a mut HashMap<String, Vec<String>>,
}

impl<'a> WalkCtx<'a> {
    fn push_scope(&mut self) -> usize {
        let prev = self.scope_id;
        let next = self.scopes.len();
        self.scopes.push(ScopeNode { parent: Some(prev) });
        self.scope_id = next;
        prev
    }

    fn walk(&mut self, node: Node) {
        if self.depth > MAX_AST_DEPTH {
            return;
        }
        self.depth += 1;
        self.walk_inner(node);
        self.depth -= 1;
    }

    fn walk_inner(&mut self, node: Node) {
        match node.kind() {
            "line_comment"
            | "block_comment"
            | "string_literal"
            | "raw_string_literal"
            | "char_literal"
            | "attribute_item"
            | "inner_attribute_item"
            | "type_arguments"
            | "type_parameters"
            | "where_clause"
            | "generic_type"
            | "scoped_type_identifier"
            | "reference_type"
            | "tuple_type"
            | "array_type"
            | "pointer_type"
            | "function_type" => {
                return;
            }
            "enum_item" => {
                self.visit_enum(node);
                return;
            }
            "use_declaration" => {
                self.visit_use(node);
                return;
            }
            "type_item" => {
                self.visit_type_alias(node);
                return;
            }
            "impl_item" => {
                let prev_self = self.self_enum.take();
                let prev_test = self.in_test;
                self.in_test = prev_test || rust_node_is_test_scope(node, self.src);
                self.self_enum = node
                    .child_by_field_name("type")
                    .and_then(|t| base_type_name(t, self.src, 0));
                if let Some(body) = node.child_by_field_name("body") {
                    self.in_test = self.in_test || rust_node_is_test_scope(body, self.src);
                    self.walk(body);
                }
                self.self_enum = prev_self;
                self.in_test = prev_test;
                return;
            }
            "mod_item" => {
                let prev_scope = self.push_scope();
                let prev_allowed = self.file_allowed;
                let prev_test = self.in_test;
                let pushed_mod = if let Some(name_node) = node.child_by_field_name("name")
                    && let Ok(name) = name_node.utf8_text(self.src)
                {
                    let name = name.trim();
                    if !name.is_empty() {
                        self.mod_path.push(name.to_string());
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if let Some(body) = node.child_by_field_name("body") {
                    self.in_test = prev_test
                        || rust_node_is_test_scope(node, self.src)
                        || rust_node_is_test_scope(body, self.src);
                    self.file_allowed = prev_allowed
                        || has_preceding_allow_dead_code(node, self.src)
                        || has_inner_allow_dead_code(body, self.src);
                    self.walk(body);
                } else if pushed_mod {
                    let candidates = resolve_out_of_line_mod_paths(self.rel_path, &self.mod_path);
                    let is_test_mod = prev_test || rust_node_is_test_scope(node, self.src);
                    if is_test_mod {
                        for path in candidates {
                            self.test_mod_files.insert(path);
                        }
                    } else {
                        self.mod_edges
                            .entry(self.rel_path.to_string())
                            .or_default()
                            .extend(candidates);
                    }
                }
                if pushed_mod {
                    self.mod_path.pop();
                }
                self.in_test = prev_test;
                self.file_allowed = prev_allowed;
                self.scope_id = prev_scope;
                return;
            }
            "trait_item" | "function_item" | "const_item" | "static_item" => {
                let prev_test = self.in_test;
                self.in_test = prev_test || rust_node_is_test_scope(node, self.src);
                self.walk_children(node);
                self.in_test = prev_test;
                return;
            }
            "block" => {
                let prev_scope = self.push_scope();
                self.walk_children(node);
                self.scope_id = prev_scope;
                return;
            }
            "match_arm" => {
                if let Some(pat) = node.child_by_field_name("pattern") {
                    self.walk_pattern(pat);
                }
                if let Some(cond) = node.child_by_field_name("condition") {
                    let prev = self.in_pattern;
                    self.in_pattern = false;
                    self.walk(cond);
                    self.in_pattern = prev;
                }
                if let Some(val) = node.child_by_field_name("value") {
                    let prev = self.in_pattern;
                    self.in_pattern = false;
                    self.walk(val);
                    self.in_pattern = prev;
                }
                return;
            }
            "match_pattern" | "or_pattern" | "slice_pattern" | "reference_pattern"
            | "mut_pattern" | "captured_pattern" | "tuple_pattern" => {
                self.walk_pattern(node);
                return;
            }
            "let_declaration" | "let_condition" => {
                if let Some(pat) = node.child_by_field_name("pattern") {
                    self.walk_pattern(pat);
                }
                if let Some(val) = node.child_by_field_name("value") {
                    let prev = self.in_pattern;
                    self.in_pattern = false;
                    self.walk(val);
                    self.in_pattern = prev;
                }
                if let Some(alt) = node.child_by_field_name("alternative") {
                    let prev = self.in_pattern;
                    self.in_pattern = false;
                    self.walk(alt);
                    self.in_pattern = prev;
                }
                return;
            }
            "for_expression" => {
                if let Some(pat) = node.child_by_field_name("pattern") {
                    self.walk_pattern(pat);
                }
                if let Some(val) = node.child_by_field_name("value") {
                    self.walk(val);
                }
                if let Some(body) = node.child_by_field_name("body") {
                    self.walk(body);
                }
                return;
            }
            "parameter" | "closure_parameters" => {
                return;
            }
            "struct_expression" => {
                if let Some(name) = node.child_by_field_name("name") {
                    let role = if self.in_pattern || is_equality_operand(node) {
                        MentionRole::Read
                    } else {
                        MentionRole::Construct
                    };
                    self.record_path_or_ident(name, role);
                }
                if let Some(body) = node.child_by_field_name("body") {
                    self.walk(body);
                }
                return;
            }
            "struct_pattern" => {
                if let Some(name) = node.child_by_field_name("type") {
                    self.record_path_or_ident(name, MentionRole::Read);
                }
                let type_id = node.child_by_field_name("type").map(|n| n.id());
                let mut c = node.walk();
                for child in node.named_children(&mut c) {
                    if Some(child.id()) != type_id {
                        self.walk_pattern(child);
                    }
                }
                return;
            }
            "field_pattern" => {
                if let Some(pat) = node.child_by_field_name("pattern") {
                    self.walk_pattern(pat);
                }
                return;
            }
            "field_initializer" => {
                if let Some(val) = node.child_by_field_name("value") {
                    self.walk(val);
                }
                return;
            }
            "call_expression" => {
                if let Some(func) = node.child_by_field_name("function") {
                    match func.kind() {
                        "scoped_identifier" | "identifier" => {
                            let role = if self.in_pattern || is_equality_operand(node) {
                                MentionRole::Read
                            } else {
                                MentionRole::Construct
                            };
                            self.record_path_or_ident(func, role);
                        }
                        _ => self.walk(func),
                    }
                }
                if let Some(args) = node.child_by_field_name("arguments") {
                    self.walk(args);
                }
                return;
            }
            "tuple_struct_pattern" => {
                if let Some(ty) = node.child_by_field_name("type") {
                    self.record_path_or_ident(ty, MentionRole::Read);
                }
                let type_id = node.child_by_field_name("type").map(|n| n.id());
                let mut c = node.walk();
                for child in node.named_children(&mut c) {
                    if Some(child.id()) != type_id {
                        self.walk_pattern(child);
                    }
                }
                return;
            }
            "field_expression" => {
                // Only inspect the receiver (`value`), not the field/method name.
                if let Some(val) = node.child_by_field_name("value") {
                    self.walk(val);
                }
                return;
            }
            "macro_invocation" => {
                self.visit_macro(node);
                return;
            }
            "scoped_identifier" => {
                let role = if self.in_pattern || is_equality_operand(node) {
                    MentionRole::Read
                } else {
                    MentionRole::Construct
                };
                self.record_path_or_ident(node, role);
                return;
            }
            "identifier" => {
                if should_ignore_bare_ident(node) {
                    return;
                }
                let role = if self.in_pattern || is_equality_operand(node) {
                    MentionRole::Read
                } else {
                    MentionRole::Construct
                };
                self.record_path_or_ident(node, role);
                return;
            }
            _ => {}
        }
        self.walk_children(node);
    }

    fn walk_pattern(&mut self, node: Node) {
        if self.depth > MAX_AST_DEPTH {
            return;
        }
        self.depth += 1;
        self.walk_pattern_inner(node);
        self.depth -= 1;
    }

    fn walk_pattern_inner(&mut self, node: Node) {
        let prev = self.in_pattern;
        self.in_pattern = true;
        match node.kind() {
            "scoped_identifier" => self.record_path_or_ident(node, MentionRole::Read),
            "identifier" => {
                if !should_ignore_bare_ident(node) {
                    self.record_path_or_ident(node, MentionRole::Read);
                }
            }
            "match_pattern" => {
                let cond_id = node.child_by_field_name("condition").map(|n| n.id());
                let mut c = node.walk();
                for child in node.named_children(&mut c) {
                    if Some(child.id()) == cond_id {
                        self.in_pattern = false;
                        self.walk(child);
                        self.in_pattern = true;
                    } else {
                        self.walk_pattern(child);
                    }
                }
            }
            "struct_pattern" | "tuple_struct_pattern" | "field_pattern" => self.walk(node),
            _ => self.walk_children_pattern(node),
        }
        self.in_pattern = prev;
    }

    fn walk_children(&mut self, node: Node) {
        let mut c = node.walk();
        for child in node.named_children(&mut c) {
            self.walk(child);
        }
    }

    fn walk_children_pattern(&mut self, node: Node) {
        let mut c = node.walk();
        for child in node.named_children(&mut c) {
            self.walk_pattern(child);
        }
    }

    fn record_path_or_ident(&mut self, node: Node, role: MentionRole) {
        let Ok(text) = node.utf8_text(self.src) else {
            return;
        };
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let in_test = self.in_test;
        match node.kind() {
            "scoped_identifier" | "scoped_type_identifier" => {
                let segs = split_path_segments_clean(text);
                if segs.len() < 2 {
                    return;
                }
                let variant = segs[segs.len() - 1];
                let raw_qual = segs[segs.len() - 2];
                let (qualifier, path_hint) = if raw_qual == "Self" {
                    let Some(self_name) = self.self_enum.clone() else {
                        return;
                    };
                    (Some(self_name), None)
                } else {
                    let hint = if segs.len() > 2 {
                        Some(segs[..segs.len() - 2].join("::"))
                    } else {
                        None
                    };
                    (Some(raw_qual.to_string()), hint)
                };
                self.mentions.push(Mention {
                    scope_id: self.scope_id,
                    in_test,
                    qualifier,
                    path_hint,
                    name: variant.to_string(),
                    role,
                });
            }
            "identifier" | "type_identifier" => {
                // Only PascalCase-like names or explicitly imported names can be enum variants;
                // keeping it unfiltered would only cost memory for every local variable, so gate on uppercase start.
                if !text.starts_with(|ch: char| ch.is_ascii_uppercase()) {
                    return;
                }
                self.mentions.push(Mention {
                    scope_id: self.scope_id,
                    in_test,
                    qualifier: None,
                    path_hint: None,
                    name: text.to_string(),
                    role,
                });
            }
            _ => {}
        }
    }

    fn visit_enum(&mut self, node: Node) {
        // Ignore helper enums defined solely inside tests.
        if self.in_test || rust_node_is_test_scope(node, self.src) {
            return;
        }
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let Ok(enum_name) = name_node.utf8_text(self.src) else {
            return;
        };
        let visibility = parse_visibility(node, self.src);
        let mut has_non_exhaustive = false;
        let mut has_default_derive = false;
        let mut has_constructing_derive = false;
        let mut has_serde_attr = false;
        let mut unknown_derives = Vec::new();
        let mut allowed = self.file_allowed;

        for attr_text in preceding_attrs(node, self.src) {
            let attr = parse_attr(&attr_text);
            match attr.name.as_str() {
                "non_exhaustive" => has_non_exhaustive = true,
                "serde" => has_serde_attr = true,
                "allow" | "expect" => {
                    if attr_mentions_dead_code(&attr.args) {
                        allowed = true;
                    }
                }
                "derive" => {
                    for d in split_top_level(&attr.args) {
                        let d_name = d.rsplit("::").next().unwrap_or(d).trim();
                        if d_name.is_empty() {
                            continue;
                        }
                        if d_name == "Default" {
                            has_default_derive = true;
                        }
                        if CONSTRUCTING_DERIVES.contains(&d_name) {
                            has_constructing_derive = true;
                        } else if !NON_CONSTRUCTING_DERIVES.contains(&d_name) {
                            unknown_derives.push(d_name.to_string());
                        }
                    }
                }
                _ => {}
            }
        }

        let mut variants = Vec::new();
        if let Some(body) = node.child_by_field_name("body") {
            let mut c = body.walk();
            for var in body.named_children(&mut c) {
                if var.kind() != "enum_variant" {
                    continue;
                }
                let Some(vn) = var.child_by_field_name("name") else {
                    continue;
                };
                let Ok(vname) = vn.utf8_text(self.src) else {
                    continue;
                };
                let shape = match var.child_by_field_name("body").map(|b| b.kind()) {
                    Some("ordered_field_declaration_list") => "tuple",
                    Some("field_declaration_list") => "struct",
                    _ => "unit",
                };
                let mut v_allowed = false;
                let mut v_default = false;
                let mut v_cfg_test = false;
                for attr_text in preceding_attrs(var, self.src) {
                    let attr = parse_attr(&attr_text);
                    match attr.name.as_str() {
                        "allow" | "expect" if attr_mentions_dead_code(&attr.args) => {
                            v_allowed = true;
                        }
                        "default" => v_default = true,
                        "cfg" if cfg_args_require_test(&attr.args) => {
                            v_cfg_test = true;
                        }
                        _ => {}
                    }
                }
                if v_cfg_test {
                    continue;
                }
                variants.push(VariantDef {
                    name: vname.to_string(),
                    shape,
                    line: (vn.start_position().row + 1) as i64,
                    allowed: v_allowed,
                    is_default: v_default,
                });
            }
        }

        self.enums.push(EnumDef {
            name: enum_name.to_string(),
            path: self.rel_path.to_string(),
            mod_path: self.mod_path.clone(),
            visibility,
            has_non_exhaustive,
            has_default_derive,
            has_constructing_derive,
            has_serde_attr,
            unknown_derives,
            allowed,
            variants,
        });
    }

    fn visit_type_alias(&mut self, node: Node) {
        // Skip associated types declared directly inside `impl` or `trait` bodies.
        if node
            .parent()
            .and_then(|p| p.parent())
            .is_some_and(|gp| matches!(gp.kind(), "impl_item" | "trait_item"))
        {
            return;
        }
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let Ok(alias_name) = name_node.utf8_text(self.src) else {
            return;
        };
        let alias_name = alias_name.trim();
        if !alias_name.starts_with(|ch: char| ch.is_ascii_uppercase()) {
            return;
        }
        let Some(mut target_node) = node.child_by_field_name("type") else {
            return;
        };
        while target_node.kind() == "generic_type" {
            let Some(inner) = target_node.child_by_field_name("type") else {
                return;
            };
            target_node = inner;
        }
        if !matches!(
            target_node.kind(),
            "type_identifier" | "scoped_type_identifier"
        ) {
            return;
        }
        let Ok(target_text) = target_node.utf8_text(self.src) else {
            return;
        };
        let segs = split_path_segments_clean(target_text);
        let Some(target_enum) = segs.last().copied() else {
            return;
        };
        if !target_enum.starts_with(|ch: char| ch.is_ascii_uppercase()) || target_enum == alias_name
        {
            return;
        }
        let target_path_hint = if segs.len() > 1 {
            Some(segs[..segs.len() - 1].join("::"))
        } else {
            None
        };
        let in_test = self.in_test || rust_node_is_test_scope(node, self.src);
        self.uses.push(UseEntry::EnumAlias {
            scope_id: self.scope_id,
            in_test,
            target_enum: target_enum.to_string(),
            local_name: alias_name.to_string(),
            target_path_hint,
        });
    }

    fn visit_use(&mut self, node: Node) {
        let is_pub_reexport = parse_visibility(node, self.src) == Visibility::Public;
        let Some(arg) = node.child_by_field_name("argument") else {
            return;
        };
        let mut flat = Vec::new();
        flatten_use_tree(arg, self.src, &[], 0, &mut flat);
        let scope_id = self.scope_id;
        let in_test = self.in_test || rust_node_is_test_scope(node, self.src);

        for (segs, alias, wildcard) in flat {
            if is_pub_reexport {
                if wildcard {
                    if let Some(last) = segs.last()
                        && last.starts_with(|ch: char| ch.is_ascii_uppercase())
                    {
                        self.re_exports.push(ReExport {
                            file_path: self.rel_path.to_string(),
                            mod_path: self.mod_path.clone(),
                            prefix_segs: segs[..segs.len() - 1].to_vec(),
                            enum_name: last.clone(),
                        });
                    }
                } else if let Some(last) = segs.last() {
                    if last.starts_with(|ch: char| ch.is_ascii_uppercase()) {
                        self.re_exports.push(ReExport {
                            file_path: self.rel_path.to_string(),
                            mod_path: self.mod_path.clone(),
                            prefix_segs: segs[..segs.len() - 1].to_vec(),
                            enum_name: last.clone(),
                        });
                    }
                    if segs.len() >= 2 {
                        let prev = &segs[segs.len() - 2];
                        if prev.starts_with(|ch: char| ch.is_ascii_uppercase()) {
                            self.re_exports.push(ReExport {
                                file_path: self.rel_path.to_string(),
                                mod_path: self.mod_path.clone(),
                                prefix_segs: segs[..segs.len() - 2].to_vec(),
                                enum_name: prev.clone(),
                            });
                        }
                    }
                }
            }
            if wildcard {
                if let Some(last) = segs.last()
                    && last.starts_with(|ch: char| ch.is_ascii_uppercase())
                {
                    self.uses.push(UseEntry::EnumGlob {
                        scope_id,
                        in_test,
                        enum_name: last.clone(),
                    });
                }
            } else if segs.len() >= 2
                && segs[segs.len() - 2].starts_with(|ch: char| ch.is_ascii_uppercase())
            {
                let enum_name = segs[segs.len() - 2].clone();
                let variant_name = segs[segs.len() - 1].clone();
                let local_name = alias.unwrap_or_else(|| variant_name.clone());
                self.uses.push(UseEntry::Variant {
                    scope_id,
                    in_test,
                    enum_name,
                    variant_name,
                    local_name,
                });
            } else if let Some(alias_name) = alias
                && let Some(last) = segs.last()
                && last.starts_with(|ch: char| ch.is_ascii_uppercase())
                && alias_name.starts_with(|ch: char| ch.is_ascii_uppercase())
                && alias_name != *last
            {
                let target_path_hint = if segs.len() > 1 {
                    Some(segs[..segs.len() - 1].join("::"))
                } else {
                    None
                };
                self.uses.push(UseEntry::EnumAlias {
                    scope_id,
                    in_test,
                    target_enum: last.clone(),
                    local_name: alias_name,
                    target_path_hint,
                });
            }
        }
    }

    fn visit_macro(&mut self, node: Node) {
        let Some(mac) = node.child_by_field_name("macro") else {
            return;
        };
        let mac_text = mac.utf8_text(self.src).unwrap_or("");
        let mac_name = mac_text.rsplit("::").next().unwrap_or(mac_text).trim();
        let mut c = node.walk();
        let Some(tt) = node
            .named_children(&mut c)
            .find(|k| k.kind() == "token_tree")
        else {
            return;
        };
        let Ok(raw) = tt.utf8_text(self.src) else {
            return;
        };
        // Strip outer delimiter pair `(...)`, `[...]`, or `{...}`.
        let inner = raw.get(1..raw.len().saturating_sub(1)).unwrap_or(raw);
        let in_test = self.in_test;
        if mac_name == "matches"
            && let Some((expr_part, pat_part)) = split_first_top_level_comma(inner)
        {
            self.scan_macro_tokens(expr_part, MentionRole::Macro, in_test);
            self.scan_macro_tokens(pat_part, MentionRole::Read, in_test);
            return;
        }
        // `vec![...]` always evaluates its elements as expressions; test assertions frequently construct variants inline.
        let role = if mac_name == "vec"
            || (in_test && matches!(mac_name, "assert" | "assert_eq" | "assert_ne" | "dbg"))
        {
            MentionRole::Construct
        } else {
            MentionRole::Macro
        };
        self.scan_macro_tokens(inner, role, in_test);
    }

    fn scan_macro_tokens(&mut self, text: &str, role: MentionRole, in_test: bool) {
        let tokens = tokenize_rust_code_idents(text);
        let mut i = 0;
        while i < tokens.len() {
            // Collect any `A::B::C` chain.
            let mut chain = vec![tokens[i].as_str()];
            while i + 2 < tokens.len() && tokens[i + 1] == "::" && is_ident(&tokens[i + 2]) {
                chain.push(tokens[i + 2].as_str());
                i += 2;
            }
            if chain.len() >= 2 {
                let variant = chain[chain.len() - 1];
                let raw_qual = chain[chain.len() - 2];
                let qualifier = if raw_qual == "Self" {
                    self.self_enum.clone()
                } else {
                    Some(raw_qual.to_string())
                };
                if let Some(q) = qualifier {
                    let hint = if chain.len() > 2 && raw_qual != "Self" {
                        Some(chain[..chain.len() - 2].join("::"))
                    } else {
                        None
                    };
                    self.mentions.push(Mention {
                        scope_id: self.scope_id,
                        in_test,
                        qualifier: Some(q),
                        path_hint: hint,
                        name: variant.to_string(),
                        role,
                    });
                }
            } else if is_ident(chain[0]) && chain[0].starts_with(|ch: char| ch.is_ascii_uppercase())
            {
                self.mentions.push(Mention {
                    scope_id: self.scope_id,
                    in_test,
                    qualifier: None,
                    path_hint: None,
                    name: chain[0].to_string(),
                    role,
                });
            }
            i += 1;
        }
    }
}

fn parse_visibility(node: Node, src: &[u8]) -> Visibility {
    let mut c = node.walk();
    for child in node.named_children(&mut c) {
        if child.kind() == "visibility_modifier" {
            let text = child.utf8_text(src).unwrap_or("").trim();
            return if text == "pub" {
                Visibility::Public
            } else {
                Visibility::Restricted
            };
        }
    }
    Visibility::Private
}

fn base_type_name(node: Node, src: &[u8], depth: usize) -> Option<String> {
    if depth > MAX_AST_DEPTH {
        return None;
    }
    match node.kind() {
        "type_identifier" => node.utf8_text(src).ok().map(str::to_string),
        "generic_type" => node
            .child_by_field_name("type")
            .and_then(|t| base_type_name(t, src, depth + 1)),
        "scoped_type_identifier" => node
            .child_by_field_name("name")
            .and_then(|t| base_type_name(t, src, depth + 1)),
        _ => None,
    }
}

fn is_equality_operand(mut node: Node) -> bool {
    // Handle `&Enum::Variant`, `(Enum::Struct { .. })`, and `&(Enum::Struct { .. })`.
    while let Some(p) = node.parent()
        && matches!(
            p.kind(),
            "reference_expression" | "parenthesized_expression"
        )
    {
        node = p;
    }
    let Some(parent) = node.parent() else {
        return false;
    };
    if parent.kind() != "binary_expression" {
        return false;
    }
    parent
        .child_by_field_name("operator")
        .is_some_and(|op| matches!(op.kind(), "==" | "!="))
}

fn should_ignore_bare_ident(node: Node) -> bool {
    let Some(p) = node.parent() else {
        return false;
    };
    let is_field = |field: &str| p.child_by_field_name(field).map(|n| n.id()) == Some(node.id());
    match p.kind() {
        "function_item" | "struct_item" | "enum_item" | "enum_variant" | "trait_item"
        | "type_item" | "const_item" | "static_item" | "mod_item" => is_field("name"),
        "field_expression" => is_field("field"),
        "field_initializer" => is_field("field"),
        "field_pattern" => is_field("name"),
        "let_declaration" => is_field("pattern"),
        "parameter" | "closure_parameters" => true,
        _ => false,
    }
}

fn preceding_attrs(node: Node, src: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut sib = node.prev_sibling();
    while let Some(cur) = sib {
        match cur.kind() {
            "attribute_item" => {
                if let Ok(t) = cur.utf8_text(src) {
                    out.push(t.to_string());
                }
            }
            "line_comment" | "block_comment" => {}
            _ => break,
        }
        sib = cur.prev_sibling();
    }
    out.reverse();
    out
}

fn has_preceding_allow_dead_code(node: Node, src: &[u8]) -> bool {
    preceding_attrs(node, src).into_iter().any(|t| {
        let attr = parse_attr(&t);
        matches!(attr.name.as_str(), "allow" | "expect") && attr_mentions_dead_code(&attr.args)
    })
}

fn has_inner_allow_dead_code(container: Node, src: &[u8]) -> bool {
    let mut c = container.walk();
    container.named_children(&mut c).any(|k| {
        if k.kind() != "inner_attribute_item" {
            return false;
        }
        let Ok(t) = k.utf8_text(src) else {
            return false;
        };
        let attr = parse_attr(t);
        matches!(attr.name.as_str(), "allow" | "expect") && attr_mentions_dead_code(&attr.args)
    })
}

struct ParsedAttr {
    name: String,
    args: String,
}

fn parse_attr(raw: &str) -> ParsedAttr {
    let s = raw.trim();
    let s = s
        .strip_prefix("#![")
        .or_else(|| s.strip_prefix("#["))
        .and_then(|x| x.strip_suffix(']'))
        .unwrap_or(s)
        .trim();
    if let Some((head, rest)) = s.split_once('(') {
        let args = rest.rsplit_once(')').map_or(rest, |(inner, _)| inner);
        let name = head.rsplit("::").next().unwrap_or(head).trim();
        ParsedAttr {
            name: name.to_string(),
            args: args.trim().to_string(),
        }
    } else {
        let name = s.rsplit("::").next().unwrap_or(s).trim();
        ParsedAttr {
            name: name.to_string(),
            args: String::new(),
        }
    }
}

fn attr_mentions_dead_code(args: &str) -> bool {
    split_top_level(args).into_iter().any(|item| {
        let last = item.rsplit("::").next().unwrap_or(item).trim();
        matches!(last, "dead_code" | "unused")
    })
}

/// Mirror `ts::parse::rust::cfg_expr_requires_test` (crate-private to `ts`) for `enum_variant`
/// attributes, which `rust_node_is_test_scope` does not handle.
fn cfg_args_require_test(args: &str) -> bool {
    cfg_args_require_test_at(args, 0)
}

fn cfg_args_require_test_at(args: &str, depth: usize) -> bool {
    if depth > 32 {
        return false;
    }
    let s = args.trim();
    if s == "test" {
        return true;
    }
    let Some(inner) = s
        .strip_prefix("all")
        .map(str::trim_start)
        .and_then(|rest| rest.strip_prefix('('))
        .and_then(|rest| rest.strip_suffix(')'))
    else {
        return false;
    };
    let mut paren_depth = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    let mut start = 0usize;
    let mut items = Vec::new();
    for (idx, ch) in inner.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '(' | '[' | '{' => paren_depth += 1,
            ')' | ']' | '}' => {
                let Some(d) = paren_depth.checked_sub(1) else {
                    return false;
                };
                paren_depth = d;
            }
            ',' if paren_depth == 0 => {
                items.push(&inner[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if in_str || paren_depth != 0 {
        return false;
    }
    items.push(&inner[start..]);
    items
        .into_iter()
        .any(|item| cfg_args_require_test_at(item, depth + 1))
}

fn split_top_level(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in s.char_indices() {
        match ch {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                let piece = s[start..idx].trim();
                if !piece.is_empty() {
                    out.push(piece);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

/// If a Rust string literal (`"..."`, `b"..."`, `c"..."`, `r"..."`, `r#"..."#`, `br#"..."#`,
/// `cr#"..."#`) starts at `start`, return the byte index immediately after its closing delimiter.
pub(crate) fn skip_rust_string_at(b: &[u8], start: usize) -> Option<usize> {
    let is_ident_byte = |x: u8| x.is_ascii_alphanumeric() || x == b'_';
    let preceded_by_ident = start > 0 && is_ident_byte(b[start - 1]);

    // Raw string literals: r"...", r#"..."#, br"...", br#"..."#, cr"...", cr#"..."#.
    if !preceded_by_ident {
        let after_prefix = if b[start] == b'r' {
            Some(start + 1)
        } else if matches!(b[start], b'b' | b'c') && b.get(start + 1) == Some(&b'r') {
            Some(start + 2)
        } else {
            None
        };
        if let Some(mut j) = after_prefix {
            let mut hashes = 0usize;
            while j < b.len() && b[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < b.len() && b[j] == b'"' {
                j += 1;
                while j < b.len() {
                    if b[j] == b'"' {
                        let mut matched = 0usize;
                        while matched < hashes
                            && j + 1 + matched < b.len()
                            && b[j + 1 + matched] == b'#'
                        {
                            matched += 1;
                        }
                        if matched == hashes {
                            return Some(j + 1 + hashes);
                        }
                    }
                    j += 1;
                }
                return Some(b.len());
            }
        }
    }

    // Normal, byte, or C string literals with `\` escapes.
    let mut j = if b[start] == b'"' {
        start + 1
    } else if !preceded_by_ident
        && matches!(b[start], b'b' | b'c')
        && b.get(start + 1) == Some(&b'"')
    {
        start + 2
    } else {
        return None;
    };
    while j < b.len() {
        if b[j] == b'\\' {
            j = (j + 2).min(b.len());
        } else if b[j] == b'"' {
            return Some(j + 1);
        } else {
            j += 1;
        }
    }
    Some(b.len())
}

fn skip_rust_trivia_or_literal(b: &[u8], i: usize) -> Option<usize> {
    let ch = *b.get(i)?;
    if ch == b'/' && b.get(i + 1) == Some(&b'/') {
        let mut j = i + 2;
        while j < b.len() && b[j] != b'\n' {
            j += 1;
        }
        return Some(j);
    }
    if ch == b'/' && b.get(i + 1) == Some(&b'*') {
        let mut j = i + 2;
        while j + 1 < b.len() && !(b[j] == b'*' && b[j + 1] == b'/') {
            j += 1;
        }
        return Some((j + 2).min(b.len()));
    }
    if let Some(end) = skip_rust_string_at(b, i) {
        return Some(end);
    }
    if ch == b'\'' {
        if i + 2 < b.len() && b[i + 1] != b'\\' && b[i + 2] == b'\'' {
            return Some(i + 3);
        }
        if i + 3 < b.len() && b[i + 1] == b'\\' && b[i + 3] == b'\'' {
            return Some(i + 4);
        }
    }
    None
}

/// Map each balanced `<` byte offset to the byte offset just after its matching `>` in O(N) time
/// (respecting nested `<...>`, `()`/`[]`/`{}`, `->`/`=>`, comments, strings, and char literals).
fn find_balanced_angle_ends(b: &[u8]) -> HashMap<usize, usize> {
    let mut ends = HashMap::new();
    if !b.contains(&b'>') {
        return ends;
    }
    let mut stack: Vec<(usize, usize)> = Vec::new();
    let mut delim = 0usize;
    let mut i = 0usize;
    while i < b.len() {
        if let Some(end) = skip_rust_trivia_or_literal(b, i) {
            i = end;
            continue;
        }
        match b[i] {
            b'(' | b'[' | b'{' => delim += 1,
            b')' | b']' | b'}' => {
                delim = delim.saturating_sub(1);
                while stack.last().is_some_and(|&(_, d)| d > delim) {
                    stack.pop();
                }
            }
            b'<' => stack.push((i, delim)),
            b'>' if !(i > 0 && matches!(b[i - 1], b'-' | b'=')) => {
                if let Some(&(open, d)) = stack.last()
                    && d == delim
                {
                    stack.pop();
                    ends.insert(open, i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    ends
}

fn split_first_top_level_comma(s: &str) -> Option<(&str, &str)> {
    let b = s.as_bytes();
    let mut depth = 0usize;
    let mut i = 0usize;
    let mut angle_ends: Option<HashMap<usize, usize>> = None;
    while i < b.len() {
        if let Some(end) = skip_rust_trivia_or_literal(b, i) {
            i = end;
            continue;
        }
        if b[i] == b':' && b.get(i + 1) == Some(&b':') {
            let mut j = i + 2;
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if b.get(j) == Some(&b'<')
                && let Some(&after) = angle_ends
                    .get_or_insert_with(|| find_balanced_angle_ends(b))
                    .get(&j)
            {
                i = after;
                continue;
            }
        }
        match b[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => return Some((&s[..i], &s[i + 1..])),
            _ => {}
        }
        i += 1;
    }
    None
}

fn flatten_use_tree(
    node: Node,
    src: &[u8],
    prefix: &[String],
    depth: usize,
    out: &mut Vec<(Vec<String>, Option<String>, bool)>,
) {
    if depth > MAX_AST_DEPTH {
        return;
    }
    match node.kind() {
        "identifier" | "crate" | "super" | "self" => {
            if let Ok(t) = node.utf8_text(src) {
                let mut segs = prefix.to_vec();
                segs.push(t.trim().to_string());
                out.push((segs, None, false));
            }
        }
        "scoped_identifier" => {
            if let Ok(t) = node.utf8_text(src) {
                let mut segs = prefix.to_vec();
                for part in t.split("::").map(str::trim).filter(|p| !p.is_empty()) {
                    segs.push(part.to_string());
                }
                out.push((segs, None, false));
            }
        }
        "use_wildcard" => {
            if let Some(child) = node.named_child(0) {
                let mut base = Vec::new();
                flatten_use_tree(child, src, prefix, depth + 1, &mut base);
                for (segs, _, _) in base {
                    out.push((segs, None, true));
                }
            } else {
                out.push((prefix.to_vec(), None, true));
            }
        }
        "use_as_clause" => {
            let alias = node
                .child_by_field_name("alias")
                .and_then(|a| a.utf8_text(src).ok())
                .map(|s| s.trim().to_string());
            if let Some(path) = node.child_by_field_name("path") {
                let mut base = Vec::new();
                flatten_use_tree(path, src, prefix, depth + 1, &mut base);
                for (segs, _, wc) in base {
                    out.push((segs, alias.clone(), wc));
                }
            }
        }
        "scoped_use_list" => {
            let mut next_prefix = prefix.to_vec();
            if let Some(path) = node.child_by_field_name("path")
                && let Ok(t) = path.utf8_text(src)
            {
                for part in t.split("::").map(str::trim).filter(|p| !p.is_empty()) {
                    next_prefix.push(part.to_string());
                }
            }
            if let Some(list) = node.child_by_field_name("list") {
                flatten_use_tree(list, src, &next_prefix, depth + 1, out);
            }
        }
        "use_list" => {
            let mut c = node.walk();
            for child in node.named_children(&mut c) {
                flatten_use_tree(child, src, prefix, depth + 1, out);
            }
        }
        _ => {}
    }
}

/// Tokenize identifiers and `::` separators in macro token text, skipping comments, raw/normal
/// strings, char literals, and balanced turbofish `::<...>` arguments in O(N) time.
fn tokenize_rust_code_idents(s: &str) -> Vec<String> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut angle_ends: Option<HashMap<usize, usize>> = None;
    let mut i = 0;
    while i < b.len() {
        if let Some(end) = skip_rust_trivia_or_literal(b, i) {
            i = end;
            continue;
        }
        let ch = b[i];
        if ch == b':' && i + 1 < b.len() && b[i + 1] == b':' {
            let mut j = i + 2;
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if b.get(j) == Some(&b'<')
                && let Some(&after) = angle_ends
                    .get_or_insert_with(|| find_balanced_angle_ends(b))
                    .get(&j)
            {
                i = after;
                continue;
            }
            out.push("::".to_string());
            i += 2;
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == b'_' {
            let start = i;
            i += 1;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            out.push(s[start..i].to_string());
            continue;
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn index_and_analyze(files: &[(&str, &str)]) -> (tempfile::TempDir, Value) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("proj");
        let db = dir.path().join("code.db");
        for (rel, body) in files {
            let full = repo.join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        }
        crate::indexer::index(&repo, &db).unwrap();
        let c = Connection::open(&db).unwrap();
        let v = unbuilt_variants(&c, &repo, 200).unwrap();
        (dir, v)
    }

    fn finding_by_name<'a>(v: &'a Value, name: &str) -> Option<&'a Value> {
        v["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == name)
    }

    #[test]
    fn detects_unit_tuple_and_struct_unbuilt_variants_and_skips_constructed_ones() {
        let (_dir, v) = index_and_analyze(&[(
            "src/state.rs",
            r#"
enum Mode {
    BuiltUnit,
    DeadUnit,
    BuiltTuple(u8),
    DeadTuple(u8),
    BuiltStruct { x: u8 },
    DeadStruct { y: u8 },
    ViaSelf,
    ViaMap(u8),
    ViaUse,
    ViaAlias,
    ViaGlob,
}

impl Mode {
    fn make_self() -> Self {
        Self::ViaSelf
    }
}

fn build() -> Vec<Mode> {
    use Mode::ViaUse;
    use Mode::ViaAlias as Alias;
    let s = Mode::BuiltStruct { x: 2 };
    let mapped: Vec<Mode> = [1u8].into_iter().map(Mode::ViaMap).collect();
    let mut out = vec![
        Mode::BuiltUnit,
        Mode::BuiltTuple(1),
        s,
        Mode::make_self(),
        ViaUse,
        Alias,
    ];
    out.extend(mapped);
    out.push(make_glob());
    out
}

fn make_glob() -> Mode {
    use Mode::*;
    ViaGlob
}

fn inspect(m: &Mode) -> u8 {
    if matches!(m, Mode::DeadUnit) {
        return 1;
    }
    if *m == Mode::DeadUnit {
        return 2;
    }
    match m {
        Mode::BuiltUnit => 10,
        Mode::DeadUnit => 11,
        Mode::BuiltTuple(v) => *v,
        Mode::DeadTuple(v) => *v,
        Mode::BuiltStruct { x } => *x,
        Mode::DeadStruct { y } => *y,
        Mode::ViaSelf => 12,
        Mode::ViaMap(v) => *v,
        Mode::ViaUse => 13,
        Mode::ViaAlias => 14,
        Mode::ViaGlob => 15,
    }
}
"#,
        )]);

        for built in [
            "Mode::BuiltUnit",
            "Mode::BuiltTuple",
            "Mode::BuiltStruct",
            "Mode::ViaSelf",
            "Mode::ViaMap",
            "Mode::ViaUse",
            "Mode::ViaAlias",
            "Mode::ViaGlob",
        ] {
            assert!(
                finding_by_name(&v, built).is_none(),
                "false positive for {built}: {v}"
            );
        }

        for (name, shape) in [
            ("Mode::DeadUnit", "unit"),
            ("Mode::DeadTuple", "tuple"),
            ("Mode::DeadStruct", "struct"),
        ] {
            let f = finding_by_name(&v, name).unwrap_or_else(|| panic!("missing {name}: {v}"));
            assert_eq!(f["status"], "unbuilt-variant", "{f}");
            assert_eq!(f["shape"], shape, "{f}");
            assert_eq!(f["confidence"], "likely", "{f}");
            assert_eq!(f["test_only_constructed"], false, "{f}");
            assert!(f["prod_reads"].as_u64().unwrap() >= 1, "{f}");
        }
        assert_eq!(v["counts"]["found"], 3, "{v}");
        assert_eq!(v["supported_languages"], json!(["rust"]), "{v}");
    }

    #[test]
    fn reports_test_only_constructed_variant_and_flags_it() {
        let (_dir, v) = index_and_analyze(&[(
            "src/job.rs",
            r#"
enum Status {
    Live,
    TestOnly,
}

fn run() -> Status {
    Status::Live
}

fn label(s: Status) -> &'static str {
    match s {
        Status::Live => "live",
        Status::TestOnly => "test",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_test_only() {
        assert_eq!(label(Status::TestOnly), "test");
    }
}
"#,
        )]);

        assert!(finding_by_name(&v, "Status::Live").is_none(), "{v}");
        let f = finding_by_name(&v, "Status::TestOnly").expect("Status::TestOnly");
        assert_eq!(f["status"], "unbuilt-variant", "{f}");
        assert_eq!(f["confidence"], "likely", "{f}");
        assert_eq!(f["test_only_constructed"], true, "{f}");
        assert_eq!(f["test_constructions"], 1, "{f}");
        assert_eq!(v["counts"]["test_only_constructed"], 1, "{v}");
    }

    #[test]
    fn guards_public_reexport_serde_derives_default_and_allow() {
        let (_dir, v) = index_and_analyze(&[(
            "src/lib.rs",
            r#"
pub enum PublicApi {
    OnlyMatched,
}

pub(crate) enum ReExported {
    OnlyMatched,
}
pub use self::ReExported;

#[derive(Deserialize)]
enum FromWire {
    OnlyMatched,
}

#[derive(Debug)]
#[serde(rename_all = "snake_case")]
enum SerdeAttr {
    OnlyMatched,
}

#[allow(dead_code)]
enum AllowedEnum {
    OnlyMatched,
}

enum AllowedVariant {
    #[allow(dead_code)]
    OnlyMatched,
    Active,
}

#[derive(Debug, Default)]
enum WithDefault {
    #[default]
    Defaulted,
    Unbuilt,
}

#[derive(Debug, CustomDerive)]
enum WithCustomDerive {
    OnlyMatched,
}

#[non_exhaustive]
enum NonExhaustive {
    OnlyMatched,
}

fn use_all(
    a: PublicApi,
    b: ReExported,
    c: FromWire,
    d: SerdeAttr,
    e: AllowedEnum,
    f: AllowedVariant,
    g: WithDefault,
    h: WithCustomDerive,
    i: NonExhaustive,
) {
    match a { PublicApi::OnlyMatched => {} }
    match b { ReExported::OnlyMatched => {} }
    match c { FromWire::OnlyMatched => {} }
    match d { SerdeAttr::OnlyMatched => {} }
    match e { AllowedEnum::OnlyMatched => {} }
    match f {
        AllowedVariant::OnlyMatched => {}
        AllowedVariant::Active => {}
    }
    match g {
        WithDefault::Defaulted => {}
        WithDefault::Unbuilt => {}
    }
    match h { WithCustomDerive::OnlyMatched => {} }
    match i { NonExhaustive::OnlyMatched => {} }
}

fn build_active() -> AllowedVariant {
    AllowedVariant::Active
}
"#,
        )]);

        assert_eq!(v["skipped"]["public"], 1, "{v}");
        assert_eq!(v["skipped"]["re_exported"], 1, "{v}");
        assert_eq!(v["skipped"]["derived"], 2, "{v}");
        assert_eq!(v["skipped"]["allowed"], 2, "{v}");
        assert!(
            finding_by_name(&v, "WithDefault::Defaulted").is_none(),
            "{v}"
        );

        let unbuilt_default = finding_by_name(&v, "WithDefault::Unbuilt").expect("Unbuilt");
        assert_eq!(unbuilt_default["confidence"], "likely", "{unbuilt_default}");

        let custom = finding_by_name(&v, "WithCustomDerive::OnlyMatched").expect("CustomDerive");
        assert_eq!(custom["confidence"], "perhaps", "{custom}");
        assert!(
            custom["why"][0].as_str().unwrap().contains("CustomDerive"),
            "{custom}"
        );

        let non_ex = finding_by_name(&v, "NonExhaustive::OnlyMatched").expect("NonExhaustive");
        assert_eq!(non_ex["confidence"], "perhaps", "{non_ex}");
        assert!(
            non_ex["why"][0]
                .as_str()
                .unwrap()
                .contains("non_exhaustive"),
            "{non_ex}"
        );
    }

    #[test]
    fn downgrades_macro_mentions_and_duplicate_enum_names_to_perhaps() {
        let (_dir, v) = index_and_analyze(&[
            (
                "src/a.rs",
                r#"
enum Dup {
    OnlyMatched,
}
fn read_a(d: Dup) {
    match d { Dup::OnlyMatched => {} }
}
"#,
            ),
            (
                "src/b.rs",
                r#"
enum Dup {
    OnlyMatched,
}
fn read_b(d: Dup) {
    match d { Dup::OnlyMatched => {} }
}
"#,
            ),
            (
                "src/mac.rs",
                r#"
enum MacEnum {
    InMacro,
}
fn read_m(m: MacEnum) {
    let _ = my_macro!(MacEnum::InMacro);
    match m { MacEnum::InMacro => {} }
}
"#,
            ),
        ]);

        let mac = finding_by_name(&v, "MacEnum::InMacro").expect("InMacro");
        assert_eq!(mac["confidence"], "perhaps", "{mac}");
        assert!(mac["why"][0].as_str().unwrap().contains("macro"), "{mac}");

        let dups: Vec<&Value> = v["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["enum"] == "Dup")
            .collect();
        assert_eq!(dups.len(), 2, "{v}");
        for d in dups {
            assert_eq!(d["confidence"], "perhaps", "{d}");
            assert!(
                d["why"][0].as_str().unwrap().contains("multiple places"),
                "{d}"
            );
        }
    }

    #[test]
    fn scip_definition_only_without_ref_verification_is_likely() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("proj");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(
            repo.join("src/lib.rs"),
            "enum Ev {\n    Never,\n}\nfn f(e: Ev) { match e { Ev::Never => {} } }\n",
        )
        .unwrap();
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute_batch(
            "INSERT INTO meta VALUES ('origin', 'compiler');
             INSERT INTO files(id, path, sha256) VALUES (1, 'src/lib.rs', 'h1');
             INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                 (1, 's_never', 'Never', 'enum_variant', 'Never', 1, 2, 2);",
        )
        .unwrap();
        let v = unbuilt_variants(&c, &repo, 50).unwrap();
        let f = finding_by_name(&v, "Ev::Never").expect("Ev::Never");
        assert_eq!(f["confidence"], "likely", "{f}");
        assert_eq!(v["counts"]["resolved"], 0, "{v}");
        assert_eq!(v["counts"]["likely"], 1, "{v}");
    }

    #[test]
    fn handles_turbofish_enum_construction_without_false_positive() {
        let (_dir, v) = index_and_analyze(&[(
            "src/gen.rs",
            r#"
enum MyEnum<T> {
    Built(T),
    BuiltNested(T),
    Dead(T),
}

fn make() -> Vec<MyEnum<u8>> {
    vec![
        MyEnum::<u8>::Built(1),
        MyEnum::<std::vec::Vec<u8>>::BuiltNested(vec![]),
    ]
}

fn make_real() -> (MyEnum<u8>, MyEnum<Vec<u8>>) {
    (
        MyEnum::<u8>::Built(1),
        MyEnum::<std::vec::Vec<u8>>::BuiltNested(vec![]),
    )
}

fn read(e: MyEnum<u8>) -> u8 {
    match e {
        MyEnum::Built(x) => x,
        MyEnum::BuiltNested(x) => x,
        MyEnum::Dead(x) => x,
    }
}
"#,
        )]);

        assert!(finding_by_name(&v, "MyEnum::Built").is_none(), "{v}");
        assert!(finding_by_name(&v, "MyEnum::BuiltNested").is_none(), "{v}");
        assert!(finding_by_name(&v, "MyEnum::Dead").is_some(), "{v}");
    }

    #[test]
    fn resolves_use_and_type_aliases_for_enum_constructions() {
        let (_dir, v) = index_and_analyze(&[(
            "src/lib.rs",
            r#"
mod m {
    pub(crate) enum Mode {
        ViaUseAlias,
        ViaTypeAlias,
        ViaChain,
        Dead,
    }
}

use crate::m::Mode as M;

fn build() -> (M, M, M) {
    type T = m::Mode;
    type C = M;
    (M::ViaUseAlias, T::ViaTypeAlias, C::ViaChain)
}

fn read(x: m::Mode) {
    match x {
        m::Mode::ViaUseAlias => {}
        m::Mode::ViaTypeAlias => {}
        m::Mode::ViaChain => {}
        m::Mode::Dead => {}
    }
}
"#,
        )]);

        assert!(finding_by_name(&v, "Mode::ViaUseAlias").is_none(), "{v}");
        assert!(finding_by_name(&v, "Mode::ViaTypeAlias").is_none(), "{v}");
        assert!(finding_by_name(&v, "Mode::ViaChain").is_none(), "{v}");
        assert!(finding_by_name(&v, "Mode::Dead").is_some(), "{v}");
    }

    #[test]
    fn match_arm_guard_expression_counts_as_construction() {
        let (_dir, v) = index_and_analyze(&[(
            "src/guard.rs",
            r#"
enum Mode {
    A,
    B,
    Dead,
}

fn make(m: Mode) -> bool {
    let _ = m;
    true
}

fn check(m: Mode) -> u8 {
    match m {
        Mode::A if make(Mode::B) => 1,
        Mode::B => 2,
        Mode::Dead => 3,
        _ => 0,
    }
}
"#,
        )]);

        assert!(finding_by_name(&v, "Mode::B").is_none(), "{v}");
        assert!(finding_by_name(&v, "Mode::A").is_some(), "{v}");
        assert!(finding_by_name(&v, "Mode::Dead").is_some(), "{v}");
    }

    #[test]
    fn raw_string_in_macro_does_not_swallow_subsequent_tokens() {
        let tokens = tokenize_rust_code_idents(r##"r#"foo\"bar"#, MacEnum::InMacro"##);
        assert_eq!(tokens, vec!["MacEnum", "::", "InMacro"]);

        let tokens_byte = tokenize_rust_code_idents(r###"br##"a\"#b"##, MacEnum::InMacro"###);
        assert_eq!(tokens_byte, vec!["MacEnum", "::", "InMacro"]);

        let split = split_first_top_level_comma(r##"r#"a,\"b"#, Mode::Dead"##).unwrap();
        assert_eq!(split.0, r##"r#"a,\"b"#"##);
        assert_eq!(split.1.trim(), "Mode::Dead");

        let (_dir, v) = index_and_analyze(&[(
            "src/raw_mac.rs",
            r##"
enum MacEnum {
    AfterRaw,
}
fn read(m: MacEnum) {
    let _ = my_macro!(r#"foo\"bar"#, MacEnum::AfterRaw);
    match m {
        MacEnum::AfterRaw => {}
    }
}
"##,
        )]);

        let f = finding_by_name(&v, "MacEnum::AfterRaw").expect("AfterRaw");
        assert_eq!(f["confidence"], "perhaps", "{f}");
        assert!(f["why"][0].as_str().unwrap().contains("macro"), "{f}");
    }

    #[test]
    fn expect_dead_code_and_inner_expect_are_skipped() {
        let (_dir, v) = index_and_analyze(&[
            (
                "src/items.rs",
                r#"
#[expect(dead_code)]
enum ExpectedEnum {
    OnlyMatched,
}

enum ExpectedVariant {
    #[expect(dead_code)]
    Suppressed,
    #[expect(unused)]
    SuppressedUnused,
    Dead,
}

fn read(a: ExpectedEnum, b: ExpectedVariant) {
    match a { ExpectedEnum::OnlyMatched => {} }
    match b {
        ExpectedVariant::Suppressed => {}
        ExpectedVariant::SuppressedUnused => {}
        ExpectedVariant::Dead => {}
    }
}
"#,
            ),
            (
                "src/file_expect.rs",
                r#"
#![expect(dead_code)]
enum FileSuppressed {
    OnlyMatched,
}
fn read(e: FileSuppressed) {
    match e { FileSuppressed::OnlyMatched => {} }
}
"#,
            ),
        ]);

        assert!(
            finding_by_name(&v, "ExpectedEnum::OnlyMatched").is_none(),
            "{v}"
        );
        assert!(
            finding_by_name(&v, "ExpectedVariant::Suppressed").is_none(),
            "{v}"
        );
        assert!(
            finding_by_name(&v, "ExpectedVariant::SuppressedUnused").is_none(),
            "{v}"
        );
        assert!(
            finding_by_name(&v, "FileSuppressed::OnlyMatched").is_none(),
            "{v}"
        );
        assert!(
            finding_by_name(&v, "ExpectedVariant::Dead").is_some(),
            "{v}"
        );
        assert_eq!(v["skipped"]["allowed"], 4, "{v}");
    }

    #[test]
    fn unrelated_pub_use_does_not_hide_private_enum() {
        let (_dir, v) = index_and_analyze(&[
            (
                "src/lib.rs",
                r#"
mod other;
mod internal;
pub use other::Foo;
"#,
            ),
            (
                "src/other.rs",
                r#"
pub(crate) enum Foo {
    OnlyMatched,
}
fn read(f: Foo) {
    match f { Foo::OnlyMatched => {} }
}
"#,
            ),
            (
                "src/internal.rs",
                r#"
enum Foo {
    OnlyMatched,
}
fn read(f: Foo) {
    match f { Foo::OnlyMatched => {} }
}
"#,
            ),
        ]);

        assert_eq!(v["skipped"]["re_exported"], 1, "{v}");
        let findings = v["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 1, "{v}");
        assert_eq!(findings[0]["path"], "src/internal.rs", "{v}");
        assert_eq!(findings[0]["name"], "Foo::OnlyMatched", "{v}");
    }

    #[test]
    fn deeply_nested_ast_and_use_tree_hit_depth_guard_without_panicking() {
        let depth = MAX_AST_DEPTH + 40;
        let open_blocks = "{".repeat(depth);
        let close_blocks = "}".repeat(depth);
        let open_uses = "a::{".repeat(depth);
        let close_uses = "}".repeat(depth);
        let src = format!(
            "use {open_uses}X{close_uses};\n\
             enum Shallow {{ Dead }}\n\
             fn deep() {{ {open_blocks} let _ = 1; {close_blocks} }}\n\
             fn read(s: Shallow) {{ match s {{ Shallow::Dead => {{}} }} }}\n"
        );
        let (_dir, v) = index_and_analyze(&[("src/deep.rs", &src)]);
        assert!(finding_by_name(&v, "Shallow::Dead").is_some(), "{v}");
    }

    #[test]
    fn budget_guard_sets_truncated_when_exceeded() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("proj");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(
            repo.join("src/a.rs"),
            "enum A { Dead }\nfn r(x: A) { match x { A::Dead => {} } }\n",
        )
        .unwrap();
        fs::write(
            repo.join("src/b.rs"),
            "enum B { Dead }\nfn r(x: B) { match x { B::Dead => {} } }\n",
        )
        .unwrap();
        let inputs = VariantInputs {
            graph_origin: "tree-sitter".to_string(),
            unresolved_names: HashSet::new(),
            rs_files: vec!["src/a.rs".to_string(), "src/b.rs".to_string()],
        };
        let v =
            scan_unbuilt_variants_with_budget(inputs, &repo, 200, 1, MAX_SCANNED_BYTES).unwrap();
        assert_eq!(v["truncated"], true, "{v}");
        assert!(
            v["note"].as_str().unwrap().contains("budget exceeded"),
            "{v}"
        );
    }

    #[test]
    fn skips_cfg_test_enum_variant_but_reports_non_test_sibling() {
        let (_dir, v) = index_and_analyze(&[(
            "src/cache.rs",
            r#"
enum CacheTarget<'a> {
    Default,
    Dead,
    #[cfg(not(test))]
    ProdOnlyDead,
    #[cfg(test)]
    Explicit(&'a str),
    #[cfg(all(test, not(windows)))]
    TestAll,
}

fn run() -> CacheTarget<'static> {
    CacheTarget::Default
}

fn read(t: CacheTarget<'_>) -> &'static str {
    match t {
        CacheTarget::Default => "default",
        CacheTarget::Dead => "dead",
        #[cfg(not(test))]
        CacheTarget::ProdOnlyDead => "prod",
        #[cfg(test)]
        CacheTarget::Explicit(_) => "explicit",
        #[cfg(all(test, not(windows)))]
        CacheTarget::TestAll => "test_all",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_explicit() {
        assert_eq!(read(CacheTarget::Explicit("x")), "explicit");
        assert_eq!(read(CacheTarget::TestAll), "test_all");
    }
}
"#,
        )]);

        assert!(finding_by_name(&v, "CacheTarget::Default").is_none(), "{v}");
        assert!(
            finding_by_name(&v, "CacheTarget::Explicit").is_none(),
            "{v}"
        );
        assert!(finding_by_name(&v, "CacheTarget::TestAll").is_none(), "{v}");
        assert!(finding_by_name(&v, "CacheTarget::Dead").is_some(), "{v}");
        assert!(
            finding_by_name(&v, "CacheTarget::ProdOnlyDead").is_some(),
            "{v}"
        );
        assert_eq!(v["counts"]["found"], 2, "{v}");
        assert_eq!(v["counts"]["test_only_constructed"], 0, "{v}");
        assert_eq!(v["skipped"]["allowed"], 0, "{v}");
    }

    #[test]
    fn let_else_alternative_counts_as_construction() {
        let (_dir, v) = index_and_analyze(&[(
            "src/mode.rs",
            r#"
enum Mode {
    Primary,
    Fallback,
    Dead,
}

fn pick(opt: Option<()>) -> Mode {
    let Some(()) = opt else {
        return Mode::Fallback;
    };
    Mode::Primary
}

fn read(m: Mode) -> &'static str {
    match m {
        Mode::Primary => "primary",
        Mode::Fallback => "fallback",
        Mode::Dead => "dead",
    }
}
"#,
        )]);

        assert!(finding_by_name(&v, "Mode::Primary").is_none(), "{v}");
        assert!(finding_by_name(&v, "Mode::Fallback").is_none(), "{v}");
        assert!(finding_by_name(&v, "Mode::Dead").is_some(), "{v}");
    }

    #[test]
    fn out_of_line_cfg_test_mod_is_skipped() {
        let (_dir, v) = index_and_analyze(&[
            (
                "src/helper.rs",
                r#"
mod sub;

enum HelperMode {
    OnlyMatched,
}

fn read_helper(m: HelperMode) {
    match m {
        HelperMode::OnlyMatched => {}
    }
}

fn make_prod() -> crate::ProdMode {
    crate::ProdMode::OnlyTestBuilt
}
"#,
            ),
            (
                "src/helper/sub.rs",
                r#"
enum NestedHelper {
    OnlyMatched,
}

fn read_nested(m: NestedHelper) {
    match m {
        NestedHelper::OnlyMatched => {}
    }
}
"#,
            ),
            (
                "src/lib.rs",
                r#"
#[cfg(test)]
mod helper;

enum ProdMode {
    OnlyTestBuilt,
}

fn read_prod(m: ProdMode) {
    match m {
        ProdMode::OnlyTestBuilt => {}
    }
}
"#,
            ),
        ]);

        assert!(
            finding_by_name(&v, "HelperMode::OnlyMatched").is_none(),
            "{v}"
        );
        assert!(
            finding_by_name(&v, "NestedHelper::OnlyMatched").is_none(),
            "{v}"
        );
        let prod = finding_by_name(&v, "ProdMode::OnlyTestBuilt").expect("prod finding");
        assert_eq!(prod["test_only_constructed"], true, "{v}");
        assert_eq!(prod["test_constructions"], 1, "{v}");
        assert_eq!(v["counts"]["found"], 1, "{v}");
    }

    #[test]
    fn non_rust_repo_returns_empty_supported_languages_rust() {
        let (_dir, v) =
            index_and_analyze(&[("src/app.js", "export function main() { return 1; }\n")]);
        assert_eq!(v["supported_languages"], json!(["rust"]));
        assert_eq!(v["counts"]["found"], 0);
        assert_eq!(v["findings"], json!([]));
    }

    #[test]
    fn equality_comparisons_on_tuple_and_struct_variants_are_reads() {
        let (_dir, v) = index_and_analyze(&[(
            "src/eq.rs",
            r#"
#[derive(PartialEq)]
enum Event {
    Tuple(u8),
    Struct { code: u8 },
    BuiltTuple(u8),
    BuiltStruct { code: u8 },
}

fn build() -> (Event, Event) {
    (Event::BuiltTuple(1), Event::BuiltStruct { code: 2 })
}

fn check(e: &Event) -> bool {
    let a = *e == Event::Tuple(1);
    let b = *e != Event::Struct { code: 2 };
    let c = e == &Event::Tuple(3);
    let d = e == &(Event::Struct { code: 4 });
    a || b || c || d
}
"#,
        )]);

        assert!(finding_by_name(&v, "Event::BuiltTuple").is_none(), "{v}");
        assert!(finding_by_name(&v, "Event::BuiltStruct").is_none(), "{v}");
        let tuple = finding_by_name(&v, "Event::Tuple").expect("Event::Tuple");
        assert!(tuple["prod_reads"].as_u64().unwrap() >= 2, "{tuple}");
        let st = finding_by_name(&v, "Event::Struct").expect("Event::Struct");
        assert!(st["prod_reads"].as_u64().unwrap() >= 2, "{st}");
    }

    #[test]
    fn macro_turbofish_resolves_enum_qualifier_instead_of_type_arg() {
        assert_eq!(
            tokenize_rust_code_idents("MyEnum::<u8>::Built(1)"),
            vec!["MyEnum", "::", "Built"]
        );
        assert_eq!(
            tokenize_rust_code_idents("MyEnum::<std::vec::Vec<u8>>::BuiltNested(vec![])"),
            vec!["MyEnum", "::", "BuiltNested", "vec"]
        );
        assert_eq!(
            tokenize_rust_code_idents("MyEnum::<fn(u8) -> u8>::FnVar"),
            vec!["MyEnum", "::", "FnVar"]
        );

        let (_dir, v) = index_and_analyze(&[(
            "src/mac_turbo.rs",
            r#"
enum MyEnum<T> {
    Built(T),
    Dead(T),
}

fn make() -> Vec<MyEnum<u8>> {
    vec![MyEnum::<u8>::Built(1)]
}

fn inspect(e: MyEnum<u8>) -> bool {
    matches!(e, MyEnum::<u8>::Built(_)) || matches!(e, MyEnum::<u8>::Dead(_))
}
"#,
        )]);

        assert!(finding_by_name(&v, "MyEnum::Built").is_none(), "{v}");
        let dead = finding_by_name(&v, "MyEnum::Dead").expect("MyEnum::Dead");
        assert!(dead["prod_reads"].as_u64().unwrap() >= 1, "{dead}");
    }

    #[test]
    fn matches_turbofish_comma_and_repeated_unmatched_angles() {
        assert_eq!(
            split_first_top_level_comma("fetch::<A, B>(1, 2), Mode::Ready"),
            Some(("fetch::<A, B>(1, 2)", " Mode::Ready"))
        );
        assert_eq!(
            split_first_top_level_comma("fetch::<fn(u8, u16) -> u8, B>(x), Mode::Ready"),
            Some(("fetch::<fn(u8, u16) -> u8, B>(x)", " Mode::Ready"))
        );
        assert_eq!(
            split_first_top_level_comma("unclosed::<a + fetch::<A, B>(x), Mode::Ready"),
            Some(("unclosed::<a + fetch::<A, B>(x)", " Mode::Ready"))
        );

        let (_dir, v) = index_and_analyze(&[(
            "src/matches_turbo.rs",
            r#"
enum Mode {
    Ready,
}
fn fetch<A, B>() -> Mode {
    let _ = [Mode::Ready];
    unreachable!()
}
fn check() -> bool {
    matches!(fetch::<u8, u16>(), Mode::Ready)
}
"#,
        )]);
        assert!(finding_by_name(&v, "Mode::Ready").is_none(), "{v}");

        let (_dir, v_dead) = index_and_analyze(&[(
            "src/matches_turbo_read.rs",
            r#"
enum Mode {
    Ready,
}
fn fetch<A, B>() -> Mode {
    unreachable!()
}
fn check() -> bool {
    matches!(fetch::<u8, u16>(), Mode::Ready)
}
"#,
        )]);
        let ready = finding_by_name(&v_dead, "Mode::Ready").expect("Mode::Ready");
        assert!(ready["prod_reads"].as_u64().unwrap() >= 1, "{ready}");

        // Pathological repeated unmatched `::<` prefixes (with and without a trailing `>`): must stay linear.
        let unmatched_no_gt = "x::<".repeat(10_000);
        let unmatched_with_gt = format!("{}>", "x::<".repeat(10_000));
        let start = std::time::Instant::now();
        let _ = tokenize_rust_code_idents(&unmatched_no_gt);
        let _ = tokenize_rust_code_idents(&unmatched_with_gt);
        let _ = split_first_top_level_comma(&unmatched_with_gt);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "turbofish scanning too slow: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn budget_exceeded_marks_findings_perhaps_with_why() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("proj");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(
            repo.join("src/a.rs"),
            "enum A { Dead }\nfn r(x: A) { match x { A::Dead => {} } }\n",
        )
        .unwrap();
        fs::write(
            repo.join("src/b.rs"),
            "enum B { Dead }\nfn r(x: B) { match x { B::Dead => {} } }\n",
        )
        .unwrap();
        let inputs = VariantInputs {
            graph_origin: "tree-sitter".to_string(),
            unresolved_names: HashSet::new(),
            rs_files: vec!["src/a.rs".to_string(), "src/b.rs".to_string()],
        };
        let v =
            scan_unbuilt_variants_with_budget(inputs, &repo, 200, 1, MAX_SCANNED_BYTES).unwrap();
        assert_eq!(v["truncated"], true, "{v}");
        let f = finding_by_name(&v, "A::Dead").expect("A::Dead");
        assert_eq!(f["confidence"], "perhaps", "{f}");
        assert!(
            f["why"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w.as_str().is_some_and(|s| s.contains("budget exceeded"))),
            "{f}"
        );
        assert_eq!(v["counts"]["likely"], 0, "{v}");
        assert_eq!(v["counts"]["perhaps"], 1, "{v}");
    }

    #[test]
    fn cfg_test_trait_default_method_is_test_construction() {
        let (_dir, v) = index_and_analyze(&[(
            "src/tr.rs",
            r#"
enum Mode {
    OnlyInTestTrait,
}

fn read(m: Mode) {
    match m {
        Mode::OnlyInTestTrait => {}
    }
}

#[cfg(test)]
trait TestFactory {
    fn build(&self) -> Mode {
        Mode::OnlyInTestTrait
    }
}
"#,
        )]);

        let f = finding_by_name(&v, "Mode::OnlyInTestTrait").expect("Mode::OnlyInTestTrait");
        assert_eq!(f["test_only_constructed"], true, "{f}");
        assert_eq!(f["test_constructions"], 1, "{f}");
    }
}
