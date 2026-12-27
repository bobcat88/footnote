//! Import-cycle detection after proposed move/dissolve rewrites.

use super::imports::{PyModuleResolution, PyWorkspaceCtx, js_import_sources, strip_quotes};
use super::rust_mod::{
    RustCrate, RustUseLeaf, discover_rust_crates_with_guard, resolve_rust_segs,
    rust_crate_for_file, rust_module_path, visit_rust_use_leaves,
};
use super::transfer::TransferSpec;
use super::{
    BTreeMap, BTreeSet, CodeLang, HashMap, HashSet, JsAliasResolution, Node, ParseDepthExceeded,
    ParseFailure, PlanFileCache, RefactorConflict, TsConfigMap, load_tsconfigs_with_guard,
    node_text, resolve_js_import,
};
use std::path::Path;

/// Detect directed import cycles involving `to_norm` in the projected post-refactor import graph.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn check_import_cycle_after_rewrite(
    root: &Path,
    cache: &mut PlanFileCache,
    files: &[String],
    spec: &TransferSpec<'_>,
    conflicts: &mut Vec<RefactorConflict>,
) {
    check_import_cycle_after_rewrite_with_guard(
        &crate::read::GuardCtx::new(root),
        cache,
        files,
        spec,
        conflicts,
    );
}

/// The workspace facts the import rules resolve against: Rust crates, tsconfig aliases and Python modules.
struct ImportCtx<'a> {
    crates: &'a [RustCrate],
    tsconfigs: &'a TsConfigMap,
    py_ctx: &'a PyWorkspaceCtx,
}

/// File-level import edges of `files` under `root`, for `footnote code-audit`: the rules this planner checks cycles with,
/// over the workspace as it is (nothing is moved and no edge is dropped).
pub(crate) fn import_edges(root: &Path, files: &[String]) -> BTreeMap<String, BTreeSet<String>> {
    let guard = crate::read::GuardCtx::new(root);
    let crates = discover_rust_crates_with_guard(&guard, files);
    let tsconfigs = load_tsconfigs_with_guard(&guard, files);
    let py_ctx = PyWorkspaceCtx::with_extra(files, "");
    let ctx = ImportCtx {
        crates: &crates,
        tsconfigs: &tsconfigs,
        py_ctx: &py_ctx,
    };
    let identity = |p: String| p;
    file_import_edges(
        &guard,
        &mut PlanFileCache::default(),
        files,
        &ctx,
        false,
        &identity,
        &mut Vec::new(),
    )
}

pub(super) fn check_import_cycle_after_rewrite_with_guard(
    guard: &crate::read::GuardCtx<'_>,
    cache: &mut PlanFileCache,
    files: &[String],
    spec: &TransferSpec<'_>,
    conflicts: &mut Vec<RefactorConflict>,
) {
    let from_norm = spec.from_norm;
    let to_norm = spec.to_norm;
    let remap = |p: String| -> String {
        if p == from_norm {
            to_norm.to_string()
        } else {
            p
        }
    };
    let ctx = ImportCtx {
        crates: spec.crates,
        tsconfigs: spec.tsconfigs,
        py_ctx: spec.py_ctx,
    };
    let edges = file_import_edges(
        guard,
        cache,
        files,
        &ctx,
        spec.is_dissolve,
        &remap,
        conflicts,
    );
    // BFS/DFS from `to_norm` checking if `to_norm` reaches back to `to_norm`.
    if let Some(cycle_path) = find_cycle_from(&edges, to_norm) {
        conflicts.push(RefactorConflict::at(
            "import_cycle",
            to_norm,
            None,
            format!(
                "refactor introduces/participates in an import cycle: {}",
                cycle_path.join(" -> ")
            ),
        ));
    }
}

/// Import edges between `files`, as importer -> imported paths after `remap` (a planned move). With `is_dissolve`, an edge
/// that stays inside one file is dropped.
fn file_import_edges(
    guard: &crate::read::GuardCtx<'_>,
    cache: &mut PlanFileCache,
    files: &[String],
    ctx: &ImportCtx<'_>,
    is_dissolve: bool,
    remap: &dyn Fn(String) -> String,
    conflicts: &mut Vec<RefactorConflict>,
) -> BTreeMap<String, BTreeSet<String>> {
    let crates = ctx.crates;
    let tsconfigs = ctx.tsconfigs;
    let py_ctx = ctx.py_ctx;
    let mod_to_file: HashMap<(String, Vec<String>), String> = files
        .iter()
        .filter_map(|f| {
            rust_module_path(crates, f).map(|m| ((m.crate_src_dir, m.segments), f.clone()))
        })
        .collect();
    let js_set: HashSet<&str> = files.iter().map(String::as_str).collect();

    let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for f in files {
        let Some(lang) = CodeLang::from_path(f) else {
            continue;
        };
        let Some(cached) = cache.get_with_guard(guard, f, lang) else {
            continue;
        };
        let live = &cached.live;
        let tree = match &cached.tree {
            Ok(tree) => tree,
            Err(ParseFailure::Depth(path)) => {
                conflicts.push(ParseDepthExceeded { path: path.clone() }.conflict());
                continue;
            }
            Err(ParseFailure::Other(_)) => continue,
        };
        let src = remap(f.clone());
        let file_mod = rust_module_path(crates, f);
        let imp_crate = rust_crate_for_file(crates, f);
        let dir = f.rsplit_once('/').map_or("", |(d, _)| d);

        if matches!(lang, CodeLang::Ts | CodeLang::Tsx | CodeLang::Js) {
            for src_node in js_import_sources(tree.root_node()) {
                let spec_txt = strip_quotes(node_text(src_node, live.bytes()));
                if let JsAliasResolution::Resolved(tf) =
                    resolve_js_import(tsconfigs, f, spec_txt, None, |c| js_set.contains(c))
                {
                    let dst = remap(tf.file);
                    if !(is_dissolve && dst == src) && dst != src {
                        edges.entry(src.clone()).or_default().insert(dst);
                    }
                }
            }
            continue;
        }

        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            match lang {
                CodeLang::Rust => {
                    if node.kind() == "use_declaration"
                        && let Some(arg) = node.child_by_field_name("argument")
                    {
                        for segs in extract_rust_use_targets(arg, live.bytes(), &[]) {
                            if let Some((crate_src, abs)) =
                                resolve_rust_segs(&segs, file_mod.as_ref(), imp_crate)
                            {
                                // Check full path or parent module if path points to item inside module.
                                let target_file = mod_to_file
                                    .get(&(crate_src.clone(), abs.clone()))
                                    .or_else(|| {
                                        (abs.len() >= 2)
                                            .then(|| (crate_src, abs[..abs.len() - 1].to_vec()))
                                            .and_then(|k| mod_to_file.get(&k))
                                    });
                                if let Some(tf) = target_file {
                                    let dst = remap(tf.clone());
                                    if !(is_dissolve && dst == src) && dst != src {
                                        edges.entry(src.clone()).or_default().insert(dst);
                                    }
                                }
                            }
                        }
                        continue;
                    }
                }
                CodeLang::Ts | CodeLang::Tsx | CodeLang::Js => {}
                CodeLang::Python => {
                    if node.kind() == "import_statement" {
                        let mut cur = node.walk();
                        for ch in node.children(&mut cur) {
                            let mod_txt = if ch.kind() == "dotted_name" {
                                Some(node_text(ch, live.bytes()))
                            } else if ch.kind() == "aliased_import" {
                                ch.child_by_field_name("name")
                                    .map(|n| node_text(n, live.bytes()))
                            } else {
                                None
                            };
                            if let Some(m) = mod_txt
                                && let PyModuleResolution::Resolved { file: tf, .. } =
                                    py_ctx.resolve_module(dir, m, None)
                            {
                                let dst = remap(tf);
                                if !(is_dissolve && dst == src) && dst != src {
                                    edges.entry(src.clone()).or_default().insert(dst);
                                }
                            }
                        }
                    } else if node.kind() == "import_from_statement"
                        && let Some(mnode) = node.child_by_field_name("module_name")
                    {
                        let mtxt = node_text(mnode, live.bytes());
                        if let PyModuleResolution::Resolved { file: tf, .. } =
                            py_ctx.resolve_module(dir, mtxt, None)
                        {
                            let dst = remap(tf);
                            if !(is_dissolve && dst == src) && dst != src {
                                edges.entry(src.clone()).or_default().insert(dst);
                            }
                        }
                        // Also resolve `from . import mod` / `from pkg import submod` to submodule files.
                        let mut cur = node.walk();
                        for ch in node.children(&mut cur) {
                            if ch == mnode {
                                continue;
                            }
                            let imp_name = if ch.kind() == "dotted_name" {
                                Some(node_text(ch, live.bytes()))
                            } else if ch.kind() == "aliased_import" {
                                ch.child_by_field_name("name")
                                    .map(|n| node_text(n, live.bytes()))
                            } else {
                                None
                            };
                            if let Some(name) = imp_name {
                                let sub_spec = if mtxt.ends_with('.') {
                                    format!("{mtxt}{name}")
                                } else {
                                    format!("{mtxt}.{name}")
                                };
                                if let PyModuleResolution::Resolved { file: tf, .. } =
                                    py_ctx.resolve_module(dir, &sub_spec, None)
                                {
                                    let dst = remap(tf);
                                    if !(is_dissolve && dst == src) && dst != src {
                                        edges.entry(src.clone()).or_default().insert(dst);
                                    }
                                }
                            }
                        }
                    }
                }
                CodeLang::Go | CodeLang::Java => {}
            }
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                stack.push(ch);
            }
        }
    }

    edges
}

pub(crate) fn find_cycle_from(
    edges: &BTreeMap<String, BTreeSet<String>>,
    start: &str,
) -> Option<Vec<String>> {
    let mut visited: HashSet<String> = HashSet::new();
    let mut parent: HashMap<String, String> = HashMap::new();
    let mut queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    let first_neighbors = edges.get(start)?;
    for n in first_neighbors {
        if n == start {
            return Some(vec![start.to_string(), start.to_string()]);
        }
        if visited.insert(n.clone()) {
            parent.insert(n.clone(), start.to_string());
            queue.push_back(n.clone());
        }
    }
    while let Some(cur) = queue.pop_front() {
        let Some(nexts) = edges.get(&cur) else {
            continue;
        };
        for nxt in nexts {
            if nxt == start {
                let mut rev = vec![start.to_string(), cur.clone()];
                let mut walk = cur.as_str();
                while let Some(p) = parent.get(walk) {
                    rev.push(p.clone());
                    if p == start {
                        break;
                    }
                    walk = p;
                }
                rev.reverse();
                return Some(rev);
            }
            if visited.insert(nxt.clone()) {
                parent.insert(nxt.clone(), cur.clone());
                queue.push_back(nxt.clone());
            }
        }
    }
    None
}

pub(super) fn extract_rust_use_targets(
    node: Node<'_>,
    bytes: &[u8],
    prefix: &[String],
) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    visit_rust_use_leaves(node, prefix, bytes, |leaf| match leaf {
        RustUseLeaf::Plain { segs, .. }
        | RustUseLeaf::Alias { segs, .. }
        | RustUseLeaf::Glob { segs, .. } => out.push(segs),
    });
    out
}
