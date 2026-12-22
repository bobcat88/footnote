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
            .and_then(|g| crate::ts::cargo_package_name(&g.text));
        crates.push(RustCrate {
            root_dir,
            src_dir,
            pkg_ident,
        });
    }
    crates.sort_by_key(|c| std::cmp::Reverse(c.src_dir.len()));
    crates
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

/// Leaf item visited inside a Rust `use` tree (`use_declaration` argument).
pub(super) enum RustUseLeaf<'a> {
    Plain {
        node: Node<'a>,
        segs: Vec<String>,
    },
    Alias {
        path: Node<'a>,
        segs: Vec<String>,
        alias: Option<Node<'a>>,
    },
    Glob {
        path: Option<Node<'a>>,
        segs: Vec<String>,
    },
}

/// Decision returned by the `scoped_use_list` hook in [`rebuild_rust_use_tree`].
pub(super) enum RustUseScopeAction {
    Descend,
    Replace {
        kept: Option<String>,
        extracted: Vec<String>,
        changed: bool,
    },
}

fn rust_use_wildcard_path<'a>(
    node: Node<'a>,
    prefix: &[String],
    bytes: &[u8],
) -> (Option<Node<'a>>, Vec<String>) {
    let mut segs = prefix.to_vec();
    let mut path = None;
    let mut cur = node.walk();
    for ch in node.children(&mut cur) {
        if matches!(
            ch.kind(),
            "scoped_identifier" | "identifier" | "crate" | "super" | "self"
        ) {
            path = Some(ch);
            extend_rust_path_segs(ch, bytes, &mut segs);
        }
    }
    (path, segs)
}

/// Event emitted by [`visit_rust_use_tree`]: either a `scoped_use_list` path before descending
/// (return `false` to skip descending into its list) or a leaf item.
pub(super) enum RustUseVisit<'a> {
    Scope { path: Node<'a> },
    Leaf(RustUseLeaf<'a>),
}

/// Walk a Rust `use` tree, invoking `on_visit` for each `scoped_use_list` path and leaf item.
pub(super) fn visit_rust_use_tree<'a>(
    node: Node<'a>,
    prefix: &[String],
    bytes: &[u8],
    on_visit: &mut impl FnMut(&[String], RustUseVisit<'a>) -> bool,
) {
    match node.kind() {
        "scoped_use_list" => {
            let path = node.child_by_field_name("path");
            let mut segs = prefix.to_vec();
            if let Some(p) = path {
                extend_rust_path_segs(p, bytes, &mut segs);
                if !on_visit(prefix, RustUseVisit::Scope { path: p }) {
                    return;
                }
            }
            if let Some(list) = node.child_by_field_name("list") {
                let mut cur = list.walk();
                for ch in list.children(&mut cur) {
                    if !matches!(ch.kind(), "{" | "}" | ",") {
                        visit_rust_use_tree(ch, &segs, bytes, on_visit);
                    }
                }
            }
        }
        "use_list" => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if !matches!(ch.kind(), "{" | "}" | ",") {
                    visit_rust_use_tree(ch, prefix, bytes, on_visit);
                }
            }
        }
        "use_as_clause" => {
            if let Some(path) = node.child_by_field_name("path") {
                let mut segs = prefix.to_vec();
                extend_rust_path_segs(path, bytes, &mut segs);
                let _ = on_visit(
                    prefix,
                    RustUseVisit::Leaf(RustUseLeaf::Alias {
                        path,
                        segs,
                        alias: node.child_by_field_name("alias"),
                    }),
                );
            }
        }
        "use_wildcard" => {
            let (path, segs) = rust_use_wildcard_path(node, prefix, bytes);
            let _ = on_visit(prefix, RustUseVisit::Leaf(RustUseLeaf::Glob { path, segs }));
        }
        "scoped_identifier" | "identifier" | "self" => {
            let mut segs = prefix.to_vec();
            extend_rust_path_segs(node, bytes, &mut segs);
            let _ = on_visit(
                prefix,
                RustUseVisit::Leaf(RustUseLeaf::Plain { node, segs }),
            );
        }
        _ => {}
    }
}

/// Visit every leaf item in a Rust `use` tree with its accumulated path segments.
pub(super) fn visit_rust_use_leaves<'a>(
    node: Node<'a>,
    prefix: &[String],
    bytes: &[u8],
    mut on_leaf: impl FnMut(RustUseLeaf<'a>),
) {
    visit_rust_use_tree(node, prefix, bytes, &mut |_, visit| match visit {
        RustUseVisit::Scope { .. } => true,
        RustUseVisit::Leaf(leaf) => {
            on_leaf(leaf);
            true
        }
    });
}

fn rebuild_rust_use_list_children<'a>(
    list: Node<'a>,
    prefix: &[String],
    bytes: &[u8],
    on_scope: &mut impl FnMut(Node<'a>, Node<'a>, &[String], &[String]) -> RustUseScopeAction,
    on_leaf: &mut impl FnMut(&[String], RustUseLeaf<'a>) -> Option<(Option<String>, Vec<String>)>,
) -> (Vec<String>, Vec<String>, bool) {
    let mut kept_items = Vec::new();
    let mut extracted = Vec::new();
    let mut any_changed = false;
    let mut cur = list.walk();
    for ch in list.children(&mut cur) {
        if !matches!(ch.kind(), "{" | "}" | ",") {
            let (k, ext, ch_changed) = rebuild_rust_use_tree(ch, prefix, bytes, on_scope, on_leaf);
            any_changed |= ch_changed;
            if let Some(s) = k {
                kept_items.push(s);
            }
            extracted.extend(ext);
        }
    }
    (kept_items, extracted, any_changed)
}

/// Rebuild a Rust `use` tree while optionally extracting or filtering subtrees and leaves.
///
/// Returns `(kept_text, extracted_items, changed)`.
pub(super) fn rebuild_rust_use_tree<'a>(
    node: Node<'a>,
    prefix: &[String],
    bytes: &[u8],
    on_scope: &mut impl FnMut(Node<'a>, Node<'a>, &[String], &[String]) -> RustUseScopeAction,
    on_leaf: &mut impl FnMut(&[String], RustUseLeaf<'a>) -> Option<(Option<String>, Vec<String>)>,
) -> (Option<String>, Vec<String>, bool) {
    let unchanged = || (Some(node_text(node, bytes).to_string()), Vec::new(), false);
    match node.kind() {
        "scoped_use_list" => {
            let Some(p) = node.child_by_field_name("path") else {
                return unchanged();
            };
            let mut segs = prefix.to_vec();
            extend_rust_path_segs(p, bytes, &mut segs);
            if let RustUseScopeAction::Replace {
                kept,
                extracted,
                changed,
            } = on_scope(node, p, prefix, &segs)
            {
                return (kept, extracted, changed);
            }
            let Some(list) = node.child_by_field_name("list") else {
                return unchanged();
            };
            let (kept_items, extracted, changed) =
                rebuild_rust_use_list_children(list, &segs, bytes, on_scope, on_leaf);
            if !changed {
                return unchanged();
            }
            let kept = (!kept_items.is_empty())
                .then(|| format!("{}::{{{}}}", node_text(p, bytes), kept_items.join(", ")));
            (kept, extracted, true)
        }
        "use_list" => {
            let (kept_items, extracted, changed) =
                rebuild_rust_use_list_children(node, prefix, bytes, on_scope, on_leaf);
            if !changed {
                return unchanged();
            }
            let kept = (!kept_items.is_empty()).then(|| format!("{{{}}}", kept_items.join(", ")));
            (kept, extracted, true)
        }
        "use_as_clause" => {
            let Some(path) = node.child_by_field_name("path") else {
                return unchanged();
            };
            let mut segs = prefix.to_vec();
            extend_rust_path_segs(path, bytes, &mut segs);
            let leaf = RustUseLeaf::Alias {
                path,
                segs,
                alias: node.child_by_field_name("alias"),
            };
            on_leaf(prefix, leaf).map_or_else(unchanged, |(k, ext)| (k, ext, true))
        }
        "use_wildcard" => {
            let (path, segs) = rust_use_wildcard_path(node, prefix, bytes);
            let leaf = RustUseLeaf::Glob { path, segs };
            on_leaf(prefix, leaf).map_or_else(unchanged, |(k, ext)| (k, ext, true))
        }
        "scoped_identifier" | "identifier" | "self" => {
            let mut segs = prefix.to_vec();
            extend_rust_path_segs(node, bytes, &mut segs);
            let leaf = RustUseLeaf::Plain { node, segs };
            on_leaf(prefix, leaf).map_or_else(unchanged, |(k, ext)| (k, ext, true))
        }
        _ => unchanged(),
    }
}
