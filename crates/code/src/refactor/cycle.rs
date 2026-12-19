//! Import-cycle detection after proposed move/dissolve rewrites.

use super::imports::{
    js_import_sources, python_module_name, resolve_python_from_in_files, strip_quotes,
};
use super::rust_mod::{
    extend_rust_path_segs, resolve_rust_segs, rust_crate_for_file, rust_module_path,
};
use super::transfer::TransferSpec;
use super::{
    BTreeMap, BTreeSet, CodeLang, HashMap, HashSet, Node, ParseDepthExceeded, ParseFailure,
    PlanFileCache, RefactorConflict, node_text, resolve_relative_js_import,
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

pub(super) fn check_import_cycle_after_rewrite_with_guard(
    guard: &crate::read::GuardCtx<'_>,
    cache: &mut PlanFileCache,
    files: &[String],
    spec: &TransferSpec<'_>,
    conflicts: &mut Vec<RefactorConflict>,
) {
    let crates = spec.crates;
    let from_norm = spec.from_norm;
    let to_norm = spec.to_norm;
    let is_dissolve = spec.is_dissolve;
    let mod_to_file: HashMap<(String, Vec<String>), String> = files
        .iter()
        .filter_map(|f| {
            rust_module_path(crates, f).map(|m| ((m.crate_src_dir, m.segments), f.clone()))
        })
        .collect();
    let js_set: HashSet<&str> = files.iter().map(String::as_str).collect();
    let py_set: HashSet<&str> = files
        .iter()
        .filter(|f| f.ends_with(".py"))
        .map(String::as_str)
        .collect();
    let py_to_file: HashMap<String, String> = files
        .iter()
        .filter(|f| f.ends_with(".py"))
        .map(|f| (python_module_name(f), f.clone()))
        .collect();

    let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let remap = |p: String| -> String {
        if p == from_norm {
            to_norm.to_string()
        } else {
            p
        }
    };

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
                let spec = strip_quotes(node_text(src_node, live.bytes()));
                if let Some(tf) = resolve_relative_js_import(f, spec, |c| js_set.contains(c)) {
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
                                && let Some(tf) = py_to_file.get(m)
                            {
                                let dst = remap(tf.clone());
                                if !(is_dissolve && dst == src) && dst != src {
                                    edges.entry(src.clone()).or_default().insert(dst);
                                }
                            }
                        }
                    } else if node.kind() == "import_from_statement"
                        && let Some(mnode) = node.child_by_field_name("module_name")
                    {
                        let mtxt = node_text(mnode, live.bytes());
                        let tf = resolve_python_from_in_files(dir, mtxt, |c| py_set.contains(c))
                            .or_else(|| py_to_file.get(mtxt).cloned());
                        if let Some(tf) = tf {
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
                                let sub_tf = resolve_python_from_in_files(dir, &sub_spec, |c| {
                                    py_set.contains(c)
                                })
                                .filter(|cand| py_set.contains(cand.as_str()))
                                .or_else(|| py_to_file.get(&sub_spec).cloned());
                                if let Some(tf) = sub_tf {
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

pub(super) fn find_cycle_from(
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
    match node.kind() {
        "scoped_use_list" => {
            let mut segs = prefix.to_vec();
            if let Some(p) = node.child_by_field_name("path") {
                extend_rust_path_segs(p, bytes, &mut segs);
            }
            if let Some(list) = node.child_by_field_name("list") {
                let mut cur = list.walk();
                for ch in list.children(&mut cur) {
                    if !matches!(ch.kind(), "{" | "}" | ",") {
                        out.extend(extract_rust_use_targets(ch, bytes, &segs));
                    }
                }
            }
        }
        "use_list" => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if !matches!(ch.kind(), "{" | "}" | ",") {
                    out.extend(extract_rust_use_targets(ch, bytes, prefix));
                }
            }
        }
        "use_as_clause" => {
            if let Some(p) = node.child_by_field_name("path") {
                let mut segs = prefix.to_vec();
                extend_rust_path_segs(p, bytes, &mut segs);
                out.push(segs);
            }
        }
        "use_wildcard" => {
            let mut segs = prefix.to_vec();
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if matches!(
                    ch.kind(),
                    "scoped_identifier" | "identifier" | "crate" | "super" | "self"
                ) {
                    extend_rust_path_segs(ch, bytes, &mut segs);
                }
            }
            out.push(segs);
        }
        "scoped_identifier" | "identifier" | "self" => {
            let mut segs = prefix.to_vec();
            extend_rust_path_segs(node, bytes, &mut segs);
            out.push(segs);
        }
        _ => {}
    }
    out
}
