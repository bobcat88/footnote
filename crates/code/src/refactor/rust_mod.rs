//! Rust crate discovery, module path mapping, and `use`/path segment resolution.

use super::{BTreeSet, Node, node_text};
use std::path::Path;

// ---------------------------------------------------------------------------
// Rust Crate / Module Layout & Import Resolution Helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(super) struct RustCrate {
    /// Directory containing Cargo.toml (or "" for repo root), without trailing slash.
    pub(super) root_dir: String,
    /// `src` directory path relative to repo root (`"src"` or `"crates/foo/src"`).
    pub(super) src_dir: String,
    /// Crate identifier (package name with `-` replaced by `_`), if known from Cargo.toml.
    pub(super) pkg_ident: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RustModPath {
    pub(super) crate_src_dir: String,
    pub(super) pkg_ident: Option<String>,
    pub(super) segments: Vec<String>,
}

pub(super) fn discover_rust_crates(root: &Path, files: &[String]) -> Vec<RustCrate> {
    discover_rust_crates_with_guard(&crate::read::GuardCtx::new(root), files)
}

pub(super) fn discover_rust_crates_with_guard(
    guard: &crate::read::GuardCtx<'_>,
    files: &[String],
) -> Vec<RustCrate> {
    let mut src_dirs: BTreeSet<String> = BTreeSet::new();
    for f in files {
        if f.ends_with("/src/lib.rs")
            || f.ends_with("/src/main.rs")
            || f == "src/lib.rs"
            || f == "src/main.rs"
        {
            let dir = f.rsplit_once('/').map_or("", |(d, _)| d).to_string();
            src_dirs.insert(dir);
        }
    }
    let mut crates = Vec::new();
    for src_dir in src_dirs {
        let root_dir = if src_dir == "src" {
            String::new()
        } else {
            src_dir.strip_suffix("/src").unwrap_or("").to_string()
        };
        let manifest_rel = if root_dir.is_empty() {
            "Cargo.toml".to_string()
        } else {
            format!("{root_dir}/Cargo.toml")
        };
        let pkg_ident = guard
            .read(&manifest_rel)
            .ok()
            .and_then(|g| parse_cargo_pkg_name(&g.text));
        crates.push(RustCrate {
            root_dir,
            src_dir,
            pkg_ident,
        });
    }
    crates.sort_by_key(|c| std::cmp::Reverse(c.src_dir.len()));
    crates
}

pub(super) fn parse_cargo_pkg_name(toml_text: &str) -> Option<String> {
    let mut in_package = false;
    for raw in toml_text.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if in_package
            && let Some(rest) = line.strip_prefix("name")
            && let Some((_, val)) = rest.trim_start().split_once('=')
        {
            let name = val.trim().trim_matches('"').trim_matches('\'');
            if !name.is_empty() {
                return Some(name.replace('-', "_"));
            }
        }
    }
    None
}

pub(super) fn rust_crate_for_file<'a>(crates: &'a [RustCrate], rel: &str) -> Option<&'a RustCrate> {
    crates.iter().find(|c| {
        if c.root_dir.is_empty() {
            true
        } else {
            rel == c.root_dir || rel.starts_with(&format!("{}/", c.root_dir))
        }
    })
}

pub(super) fn rust_module_path(crates: &[RustCrate], rel: &str) -> Option<RustModPath> {
    if !rel.ends_with(".rs") {
        return None;
    }
    let cr = crates
        .iter()
        .find(|c| rel == c.src_dir || rel.starts_with(&format!("{}/", c.src_dir)))?;
    let inside = rel.strip_prefix(&format!("{}/", cr.src_dir))?;
    let segments = match inside {
        "lib.rs" | "main.rs" => vec![],
        _ => {
            let trimmed = inside.strip_suffix(".rs")?;
            let mut parts: Vec<String> = trimmed.split('/').map(str::to_string).collect();
            if parts.last().is_some_and(|s| s == "mod") {
                parts.pop();
            }
            parts
        }
    };
    Some(RustModPath {
        crate_src_dir: cr.src_dir.clone(),
        pkg_ident: cr.pkg_ident.clone(),
        segments,
    })
}

pub(super) fn find_rust_parent_files(
    root: &Path,
    crates: &[RustCrate],
    mod_path: &RustModPath,
    all_files: &[String],
) -> Vec<String> {
    let mut parents = Vec::new();
    let Some(cr) = crates.iter().find(|c| c.src_dir == mod_path.crate_src_dir) else {
        return parents;
    };
    if mod_path.segments.is_empty() {
        return parents;
    }
    if mod_path.segments.len() == 1 {
        for root_file in ["lib.rs", "main.rs"] {
            let cand = format!("{}/{root_file}", cr.src_dir);
            if all_files.iter().any(|f| f == &cand) || root.join(&cand).is_file() {
                parents.push(cand);
            }
        }
    } else {
        let parent_dir = mod_path.segments[..mod_path.segments.len() - 1].join("/");
        for cand in [
            format!("{}/{parent_dir}/mod.rs", cr.src_dir),
            format!("{}/{parent_dir}.rs", cr.src_dir),
        ] {
            if all_files.iter().any(|f| f == &cand) || root.join(&cand).is_file() {
                parents.push(cand);
            }
        }
    }
    parents
}

pub(super) fn extend_rust_path_segs(node: Node<'_>, bytes: &[u8], out: &mut Vec<String>) {
    match node.kind() {
        "scoped_identifier" | "scoped_type_identifier" => {
            if let Some(p) = node.child_by_field_name("path") {
                extend_rust_path_segs(p, bytes, out);
            }
            if let Some(n) = node.child_by_field_name("name") {
                extend_rust_path_segs(n, bytes, out);
            }
        }
        _ => {
            let txt = node_text(node, bytes).trim();
            if !txt.is_empty() {
                for seg in txt.split("::") {
                    let s = seg.trim();
                    if !s.is_empty() {
                        out.push(s.to_string());
                    }
                }
            }
        }
    }
}

pub(super) fn flatten_rust_path_nodes<'a>(node: Node<'a>, out: &mut Vec<Node<'a>>) {
    match node.kind() {
        "scoped_identifier" | "scoped_type_identifier" => {
            if let Some(p) = node.child_by_field_name("path") {
                flatten_rust_path_nodes(p, out);
            }
            if let Some(n) = node.child_by_field_name("name") {
                flatten_rust_path_nodes(n, out);
            }
        }
        _ => out.push(node),
    }
}

/// Resolve raw Rust path segments (`["crate", "foo", "bar"]` or `["super", "foo"]` or `["foo", "bar"]`)
/// to `(crate_src_dir, absolute_module_segments)`.
pub(super) fn resolve_rust_segs(
    segs: &[String],
    file_mod: Option<&RustModPath>,
    importer_crate: Option<&RustCrate>,
) -> Option<(String, Vec<String>)> {
    if segs.is_empty() {
        return None;
    }
    let first = segs[0].as_str();
    if first == "crate" {
        let src_dir = file_mod
            .map(|fm| fm.crate_src_dir.clone())
            .or_else(|| importer_crate.map(|c| c.src_dir.clone()))?;
        return Some((src_dir, segs[1..].to_vec()));
    }
    if importer_crate
        .and_then(|c| c.pkg_ident.as_deref())
        .is_some_and(|p| p == first)
    {
        let src_dir = importer_crate?.src_dir.clone();
        return Some((src_dir, segs[1..].to_vec()));
    }
    if first == "self" {
        let fm = file_mod?;
        let mut base = fm.segments.clone();
        base.extend(segs[1..].iter().cloned());
        return Some((fm.crate_src_dir.clone(), base));
    }
    if first == "super" {
        let fm = file_mod?;
        let mut base = fm.segments.clone();
        let mut idx = 0;
        while idx < segs.len() && segs[idx] == "super" {
            if base.is_empty() {
                return None;
            }
            base.pop();
            idx += 1;
        }
        base.extend(segs[idx..].iter().cloned());
        return Some((fm.crate_src_dir.clone(), base));
    }
    // Unqualified child path from crate root (`use foo::bar;` inside src/lib.rs or src/main.rs).
    if let Some(fm) = file_mod {
        let mut base = fm.segments.clone();
        base.extend(segs.iter().cloned());
        return Some((fm.crate_src_dir.clone(), base));
    }
    None
}

pub(super) fn resolved_matches_mod(
    resolved: Option<&(String, Vec<String>)>,
    target: &RustModPath,
) -> bool {
    resolved.is_some_and(|(src, segs)| {
        src == &target.crate_src_dir && segs.as_slice() == target.segments.as_slice()
    })
}

pub(super) fn resolved_in_or_under_mod(
    resolved: Option<&(String, Vec<String>)>,
    target: &RustModPath,
) -> bool {
    resolved.is_some_and(|(src, segs)| {
        src == &target.crate_src_dir
            && (segs.as_slice() == target.segments.as_slice()
                || (segs.len() > target.segments.len()
                    && segs[..segs.len() - 1] == target.segments[..]))
    })
}
