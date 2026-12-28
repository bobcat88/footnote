//! Cross-workspace import rewriting and JS/Python specifier helpers.

use super::graph::validate_repo_path_with_guard;
use super::rust_mod::{
    RustCrate, RustModPath, RustUseLeaf, RustUseScopeAction, RustUseVisit, flatten_rust_path_nodes,
    rebuild_rust_use_tree, resolve_rust_segs, resolved_matches_mod, rust_crate_for_file,
    rust_module_path, visit_rust_use_tree,
};
use super::transfer::{
    RustModRewriteCtx, TransferOutputs, TransferSpec, node_text_edit, quoted_js_text_edit,
};
use super::{
    BTreeSet, CodeLang, HashSet, JsAliasResolution, JsImportKind, LiveFile, Node,
    ParseDepthExceeded, ParseFailure, PlanFileCache, RefactorConflict, Result, TextEdit, Tree,
    TsConfigMap, bail, dir_of, node_text, resolve_js_import, rewrite_js_alias_specifier,
    strip_js_ext, walk_ast,
};
use std::path::Path;

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn rewrite_workspace_imports(
    root: &Path,
    cache: &mut PlanFileCache,
    canon_root: &Path,
    files: &[String],
    spec: &TransferSpec<'_>,
    out: &mut TransferOutputs<'_>,
) -> Result<()> {
    let guard = crate::read::GuardCtx::new(root);
    rewrite_workspace_imports_with_guard(&guard, root, cache, canon_root, files, spec, out)
}

pub(super) fn rewrite_workspace_imports_with_guard(
    guard: &crate::read::GuardCtx<'_>,
    root: &Path,
    cache: &mut PlanFileCache,
    canon_root: &Path,
    files: &[String],
    spec: &TransferSpec<'_>,
    out: &mut TransferOutputs<'_>,
) -> Result<()> {
    let crates = spec.crates;
    let from_norm = spec.from_norm;
    let to_norm = spec.to_norm;
    let old_mod = spec.old_mod;
    let new_mod = spec.new_mod;
    let is_dissolve = spec.is_dissolve;
    let tsconfigs = spec.tsconfigs;
    let py_ctx = spec.py_ctx;
    let edits_by_file = &mut *out.edits_by_file;
    let shas = &mut *out.shas;
    let conflicts = &mut *out.conflicts;

    if matches!(
        CodeLang::from_path(from_norm),
        Some(CodeLang::Go | CodeLang::Java)
    ) || matches!(
        CodeLang::from_path(to_norm),
        Some(CodeLang::Go | CodeLang::Java)
    ) {
        let op = if is_dissolve { "dissolve" } else { "move" };
        conflicts.push(RefactorConflict::at(
            "unsupported_language",
            from_norm,
            None,
            format!(
                "{op} is not supported for Go/Java files (`{from_norm}`): package declarations, class names, and imports cannot be safely rewritten"
            ),
        ));
        return Ok(());
    }

    let js_files: HashSet<&str> = files.iter().map(String::as_str).collect();

    for f in files {
        if f == from_norm || (is_dissolve && f == to_norm) {
            continue;
        }
        let Some(lang) = CodeLang::from_path(f) else {
            continue;
        };

        // Stage 1: Validate and load cached live file + parsed AST.
        let Some((live, tree)) =
            load_cached_file_for_rewrite(guard, root, canon_root, cache, f, lang)?
        else {
            continue;
        };

        // Stage 2: Dispatch per-language import rewriter.
        let file_edits = match lang {
            CodeLang::Rust => {
                rewrite_rust_imports(f, tree.root_node(), live.bytes(), crates, old_mod, new_mod)
            }
            CodeLang::Ts | CodeLang::Tsx | CodeLang::Js => rewrite_ts_imports(
                f,
                tree.root_node(),
                live.bytes(),
                from_norm,
                to_norm,
                tsconfigs,
                &js_files,
                conflicts,
            ),
            CodeLang::Python => rewrite_python_imports(
                f,
                tree.root_node(),
                live.bytes(),
                from_norm,
                to_norm,
                py_ctx,
                conflicts,
            ),
            CodeLang::Go | CodeLang::Java => Vec::new(),
        };

        // Stage 3: Record file precondition SHA-256 and edits.
        if !file_edits.is_empty() {
            shas.insert(f.clone(), live.guarded.sha256.clone());
            edits_by_file
                .entry(f.clone())
                .or_default()
                .extend(file_edits);
        }
    }
    Ok(())
}

pub(super) fn load_cached_file_for_rewrite<'a>(
    guard: &crate::read::GuardCtx<'_>,
    root: &Path,
    canon_root: &Path,
    cache: &'a mut PlanFileCache,
    path: &str,
    lang: CodeLang,
) -> Result<Option<(&'a LiveFile, &'a Tree)>> {
    if validate_repo_path_with_guard(guard, root, canon_root, path, true).is_err() {
        return Ok(None);
    }
    let Some(cached) = cache.get_with_guard(guard, path, lang) else {
        return Ok(None);
    };
    let tree = match &cached.tree {
        Ok(tree) => tree,
        Err(ParseFailure::Depth(deep_path)) => {
            return Err(ParseDepthExceeded {
                path: deep_path.clone(),
            }
            .into());
        }
        Err(ParseFailure::Other(msg)) => bail!("{msg}"),
    };
    Ok(Some((&cached.live, tree)))
}

pub(super) fn rewrite_rust_imports(
    importer_path: &str,
    root: Node<'_>,
    bytes: &[u8],
    crates: &[RustCrate],
    old_mod: Option<&RustModPath>,
    new_mod: Option<&RustModPath>,
) -> Vec<TextEdit> {
    let (Some(om), Some(nm)) = (old_mod, new_mod) else {
        return Vec::new();
    };
    let mut file_edits = Vec::new();
    let file_mod = rust_module_path(crates, importer_path);
    let crate_ref = rust_crate_for_file(crates, importer_path);
    let mut module_aliases: HashSet<String> = HashSet::new();

    let rw_ctx = RustModRewriteCtx {
        bytes,
        old_mod: om,
        new_mod: nm,
        file_mod: file_mod.as_ref(),
        crate_ref,
    };

    // First pass: rewrite `use` statements and record any unaliased `use crate::old_mod;` bindings.
    walk_ast(root, |node| {
        if node.kind() == "use_declaration"
            && let Some(arg) = node.child_by_field_name("argument")
        {
            if !try_split_grouped_rust_use(node, arg, &rw_ctx, &mut module_aliases, &mut file_edits)
            {
                rewrite_rust_use_mod_prefix(
                    arg,
                    &[],
                    &rw_ctx,
                    &mut module_aliases,
                    &mut file_edits,
                );
            }
            return false;
        }
        if matches!(node.kind(), "scoped_identifier" | "scoped_type_identifier")
            && !node
                .parent()
                .is_some_and(|p| matches!(p.kind(), "scoped_identifier" | "scoped_type_identifier"))
        {
            rewrite_rust_path_mod_prefix(node, &rw_ctx, &mut file_edits);
            return false;
        }
        true
    });

    // If file imported whole module `use crate::old_mod;` unaliased AND last segment changed (`old_mod -> new_mod`),
    // update qualified `old_mod::foo` calls across file too!
    if !module_aliases.is_empty()
        && om.segments.last() != nm.segments.last()
        && let Some(nl) = nm.segments.last()
    {
        rewrite_rust_module_alias_refs(root, bytes, &module_aliases, nl, &mut file_edits);
    }
    file_edits
}

pub(super) fn rewrite_rust_module_alias_refs(
    root: Node<'_>,
    bytes: &[u8],
    module_aliases: &HashSet<String>,
    new_last: &str,
    file_edits: &mut Vec<TextEdit>,
) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "use_declaration" {
            continue;
        }
        if matches!(node.kind(), "scoped_identifier" | "scoped_type_identifier")
            && !node
                .parent()
                .is_some_and(|p| matches!(p.kind(), "scoped_identifier" | "scoped_type_identifier"))
        {
            let mut nodes = Vec::new();
            flatten_rust_path_nodes(node, &mut nodes);
            if let Some(first) = nodes.first()
                && module_aliases.contains(node_text(*first, bytes))
            {
                let sb = first.start_byte();
                let eb = first.end_byte();
                if !file_edits
                    .iter()
                    .any(|e| e.start_byte == sb && e.end_byte == eb)
                {
                    file_edits.push(node_text_edit(*first, bytes, new_last.to_string()));
                }
            }
            continue;
        }
        let mut cur = node.walk();
        for ch in node.children(&mut cur) {
            stack.push(ch);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn rewrite_ts_imports(
    importer_path: &str,
    root: Node<'_>,
    bytes: &[u8],
    from_norm: &str,
    to_norm: &str,
    tsconfigs: &TsConfigMap,
    js_files: &HashSet<&str>,
    conflicts: &mut Vec<RefactorConflict>,
) -> Vec<TextEdit> {
    let mut file_edits = Vec::new();
    let imp_dir = dir_of(importer_path);
    let is_file = |c: &str| c == from_norm || js_files.contains(c);
    let post_move_is_file = |c: &str| c == to_norm || (c != from_norm && js_files.contains(c));
    for src in js_import_sources(root) {
        let raw = strip_quotes(node_text(src, bytes));
        let line = src.start_position().row + 1;
        match resolve_js_import(tsconfigs, importer_path, raw, Some(from_norm), is_file) {
            JsAliasResolution::Resolved(hit) if hit.file == from_norm => {
                if hit.kind == JsImportKind::Relative {
                    let target = retarget_js_specifier(raw, hit.wrote_ext, from_norm, to_norm);
                    let rel_spec = make_relative_specifier(imp_dir, &target);
                    file_edits.push(quoted_js_text_edit(src, bytes, &rel_spec));
                } else {
                    match rewrite_js_alias_specifier(
                        tsconfigs,
                        importer_path,
                        raw,
                        &hit,
                        from_norm,
                        to_norm,
                        post_move_is_file,
                    ) {
                        Ok(new_spec) => file_edits.push(quoted_js_text_edit(src, bytes, &new_spec)),
                        Err(detail) => conflicts.push(RefactorConflict::at(
                            "unresolved_alias",
                            importer_path,
                            Some(line),
                            detail,
                        )),
                    }
                }
            }
            JsAliasResolution::Ambiguous(detail) => {
                conflicts.push(RefactorConflict::at(
                    "ambiguous_import",
                    importer_path,
                    Some(line),
                    detail,
                ));
            }
            JsAliasResolution::Resolved(_) | JsAliasResolution::None => {}
        }
    }
    // `import("./a")` / `require("./a")` cannot be rewritten safely (the argument is an expression), so
    // report them rather than leave a broken reference.
    for src in js_dynamic_import_sources(root, bytes) {
        let raw = strip_quotes(node_text(src, bytes));
        let line = src.start_position().row + 1;
        match resolve_js_import(tsconfigs, importer_path, raw, Some(from_norm), is_file) {
            JsAliasResolution::Resolved(hit) if hit.file == from_norm => {
                conflicts.push(RefactorConflict::at(
                    "dynamic_import",
                    importer_path,
                    Some(line),
                    format!(
                        "dynamic import or require of `{raw}` names `{from_norm}`, which this refactor moves; update it by hand"
                    ),
                ));
            }
            JsAliasResolution::Ambiguous(detail) => {
                conflicts.push(RefactorConflict::at(
                    "dynamic_import",
                    importer_path,
                    Some(line),
                    detail,
                ));
            }
            JsAliasResolution::Resolved(_) | JsAliasResolution::None => {}
        }
    }
    file_edits
}

/// Outcome of resolving a Python module specifier against workspace source roots and relative paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::refactor) enum PyModuleResolution {
    None,
    Resolved {
        file: String,
        /// `None` for relative imports; `Some(source_root)` (`""`, `"src"`, etc.) for absolute imports.
        source_root: Option<String>,
    },
    Ambiguous(String),
}

/// Workspace-level Python file set and discovered source roots (repo root, `src/`, and parents of
/// top-level `__init__.py` package chains).
#[derive(Debug, Default)]
pub(in crate::refactor) struct PyWorkspaceCtx {
    py_files: HashSet<String>,
    source_roots: Vec<String>,
}

impl PyWorkspaceCtx {
    #[cfg(test)]
    pub(in crate::refactor) fn new(files: &[String]) -> Self {
        let py_files: HashSet<String> = files
            .iter()
            .filter(|f| f.ends_with(".py"))
            .cloned()
            .collect();
        Self::from_py_files(py_files)
    }

    pub(in crate::refactor) fn with_extra(files: &[String], extra: &str) -> Self {
        let mut py_files: HashSet<String> = files
            .iter()
            .filter(|f| f.ends_with(".py"))
            .cloned()
            .collect();
        if extra.ends_with(".py") {
            py_files.insert(extra.to_string());
        }
        Self::from_py_files(py_files)
    }

    fn from_py_files(py_files: HashSet<String>) -> Self {
        let mut roots: BTreeSet<String> = BTreeSet::new();
        roots.insert(String::new());
        if !py_files.contains("src/__init__.py") && py_files.iter().any(|f| f.starts_with("src/")) {
            roots.insert("src".to_string());
        }
        for f in &py_files {
            if let Some(dir) = f.strip_suffix("/__init__.py") {
                let mut top = dir;
                while let Some((parent, _)) = top.rsplit_once('/') {
                    if py_files.contains(&format!("{parent}/__init__.py")) {
                        top = parent;
                    } else {
                        break;
                    }
                }
                let sr = top.rsplit_once('/').map_or("", |(p, _)| p);
                roots.insert(sr.to_string());
            }
        }
        Self {
            py_files,
            source_roots: roots.into_iter().collect(),
        }
    }

    pub(in crate::refactor) fn top_package_dir(&self, dir: &str) -> Option<String> {
        if dir.is_empty() || !self.py_files.contains(&format!("{dir}/__init__.py")) {
            return None;
        }
        let mut top = dir;
        while let Some((parent, _)) = top.rsplit_once('/') {
            if self.py_files.contains(&format!("{parent}/__init__.py")) {
                top = parent;
            } else {
                break;
            }
        }
        Some(top.to_string())
    }

    pub(in crate::refactor) fn has_file(&self, path: &str) -> bool {
        self.py_files.contains(path)
    }

    pub(in crate::refactor) fn relative_stays_in_package(
        &self,
        imp_dir: &str,
        to_norm: &str,
    ) -> bool {
        let Some(top) = self.top_package_dir(imp_dir) else {
            return false;
        };
        to_norm.starts_with(&format!("{top}/"))
    }

    pub(in crate::refactor) fn module_name_under_root(
        path: &str,
        source_root: &str,
    ) -> Option<String> {
        if source_root.is_empty() {
            return Some(python_module_name(path));
        }
        let prefix = format!("{source_root}/");
        let rel = path.strip_prefix(&prefix)?;
        Some(python_module_name(rel))
    }

    pub(in crate::refactor) fn resolve_module(
        &self,
        imp_dir: &str,
        spec: &str,
        target_hint: Option<&str>,
    ) -> PyModuleResolution {
        if spec.is_empty() {
            return PyModuleResolution::None;
        }
        if spec.starts_with('.') {
            let dots = spec.bytes().take_while(|&b| b == b'.').count();
            let mut parts: Vec<&str> = if imp_dir.is_empty() {
                vec![]
            } else {
                imp_dir.split('/').collect()
            };
            for _ in 1..dots {
                if parts.pop().is_none() {
                    return PyModuleResolution::None;
                }
            }
            let rest = &spec[dots..];
            if !rest.is_empty() {
                parts.extend(rest.split('.'));
            }
            let base = parts.join("/");
            let (cand_py, cand_init) = if base.is_empty() {
                (String::new(), "__init__.py".to_string())
            } else {
                (format!("{base}.py"), format!("{base}/__init__.py"))
            };
            let has_py = !cand_py.is_empty() && self.py_files.contains(&cand_py);
            let has_init = self.py_files.contains(&cand_init);
            if has_py && has_init {
                if target_hint.is_none_or(|t| t == cand_py || t == cand_init) {
                    return PyModuleResolution::Ambiguous(format!(
                        "relative Python import `{spec}` matches both `{cand_py}` and `{cand_init}`"
                    ));
                }
                return PyModuleResolution::None;
            }
            if has_init {
                return PyModuleResolution::Resolved {
                    file: cand_init,
                    source_root: None,
                };
            }
            if has_py {
                return PyModuleResolution::Resolved {
                    file: cand_py,
                    source_root: None,
                };
            }
            return PyModuleResolution::None;
        }

        let rel_base = spec.replace('.', "/");
        let mut hits: Vec<(String, String)> = Vec::new();
        for sr in &self.source_roots {
            let base = if sr.is_empty() {
                rel_base.clone()
            } else {
                format!("{sr}/{rel_base}")
            };
            let cand_py = format!("{base}.py");
            let cand_init = format!("{base}/__init__.py");
            if self.py_files.contains(&cand_py) && !hits.iter().any(|(f, _)| f == &cand_py) {
                hits.push((cand_py, sr.clone()));
            }
            if self.py_files.contains(&cand_init) && !hits.iter().any(|(f, _)| f == &cand_init) {
                hits.push((cand_init, sr.clone()));
            }
        }
        match hits.len() {
            0 => PyModuleResolution::None,
            1 => {
                let (file, sr) = hits.into_iter().next().unwrap_or_default();
                PyModuleResolution::Resolved {
                    file,
                    source_root: Some(sr),
                }
            }
            _ => {
                if target_hint.is_none_or(|t| hits.iter().any(|(f, _)| f == t)) {
                    let paths: Vec<&str> = hits.iter().map(|(f, _)| f.as_str()).collect();
                    PyModuleResolution::Ambiguous(format!(
                        "Python import `{spec}` matches multiple workspace modules ({})",
                        paths.join(", ")
                    ))
                } else {
                    PyModuleResolution::None
                }
            }
        }
    }

    /// True if resolving absolute `new_mod` after replacing `from_norm` with `to_norm` unambiguously hits `to_norm`.
    pub(in crate::refactor) fn post_move_round_trip_ok(
        &self,
        from_norm: &str,
        to_norm: &str,
        new_mod: &str,
    ) -> bool {
        let rel_base = new_mod.replace('.', "/");
        let exists_after = |c: &str| c == to_norm || (c != from_norm && self.py_files.contains(c));
        let mut hits: Vec<String> = Vec::new();
        for sr in &self.source_roots {
            let base = if sr.is_empty() {
                rel_base.clone()
            } else {
                format!("{sr}/{rel_base}")
            };
            for cand in [format!("{base}.py"), format!("{base}/__init__.py")] {
                if exists_after(&cand) && !hits.iter().any(|h| h == &cand) {
                    hits.push(cand);
                }
            }
        }
        hits.len() == 1 && hits.first().map(String::as_str) == Some(to_norm)
    }

    /// True if `target_path` is a package `__init__.py` and `spec` resolves to a submodule nested beneath its folder.
    pub(in crate::refactor) fn is_submodule_of_init(
        &self,
        imp_dir: &str,
        spec: &str,
        target_path: &str,
    ) -> bool {
        let Some(pkg_dir) = target_path.strip_suffix("/__init__.py") else {
            return false;
        };
        let prefix = format!("{pkg_dir}/");
        match self.resolve_module(imp_dir, spec, None) {
            PyModuleResolution::Resolved { file, .. } => {
                file != target_path && file.starts_with(&prefix)
            }
            _ => false,
        }
    }
}

pub(super) fn split_python_from_and_leaf(rel_spec: &str) -> Option<(String, String)> {
    let dots = rel_spec.bytes().take_while(|&b| b == b'.').count();
    let rest = &rel_spec[dots..];
    if rest.is_empty() {
        return None;
    }
    if let Some((parent_tail, leaf)) = rest.rsplit_once('.') {
        Some((
            format!("{}{parent_tail}", &rel_spec[..dots]),
            leaf.to_string(),
        ))
    } else {
        Some((rel_spec[..dots].to_string(), rest.to_string()))
    }
}

fn collect_py_from_items<'a>(
    node: Node<'a>,
    bytes: &'a [u8],
) -> Vec<(Node<'a>, &'a str, Option<&'a str>)> {
    let mut items = Vec::new();
    let mut cur = node.walk();
    if cur.goto_first_child() {
        loop {
            if cur.field_name() == Some("name") {
                let ch = cur.node();
                if ch.kind() == "dotted_name" {
                    items.push((ch, node_text(ch, bytes), None));
                } else if ch.kind() == "aliased_import"
                    && let Some(name) = ch.child_by_field_name("name")
                {
                    let alias = ch.child_by_field_name("alias").map(|a| node_text(a, bytes));
                    items.push((name, node_text(name, bytes), alias));
                }
            }
            if !cur.goto_next_sibling() {
                break;
            }
        }
    }
    items
}

pub(super) fn rewrite_python_imports(
    importer_path: &str,
    root: Node<'_>,
    bytes: &[u8],
    from_norm: &str,
    to_norm: &str,
    py_ctx: &PyWorkspaceCtx,
    conflicts: &mut Vec<RefactorConflict>,
) -> Vec<TextEdit> {
    let mut file_edits = Vec::new();
    let imp_dir = importer_path.rsplit_once('/').map_or("", |(d, _)| d);
    let mut unaliased_dotted: Vec<(String, String)> = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "import_statement" => {
                let mut cur = node.walk();
                for ch in node.children(&mut cur) {
                    let (target_node, is_aliased) = if ch.kind() == "dotted_name" {
                        (ch, false)
                    } else if ch.kind() == "aliased_import"
                        && let Some(nn) = ch.child_by_field_name("name")
                    {
                        (nn, true)
                    } else {
                        continue;
                    };
                    let mtxt = node_text(target_node, bytes);
                    let line = target_node.start_position().row + 1;
                    match py_ctx.resolve_module(imp_dir, mtxt, Some(from_norm)) {
                        PyModuleResolution::Ambiguous(detail) => {
                            conflicts.push(RefactorConflict::at(
                                "ambiguous_import",
                                importer_path,
                                Some(line),
                                detail,
                            ));
                        }
                        PyModuleResolution::Resolved {
                            file,
                            source_root: Some(sr),
                        } if file == from_norm => {
                            match PyWorkspaceCtx::module_name_under_root(to_norm, &sr) {
                                Some(new_mod)
                                    if py_ctx
                                        .post_move_round_trip_ok(from_norm, to_norm, &new_mod) =>
                                {
                                    if !is_aliased && mtxt != new_mod {
                                        unaliased_dotted.push((mtxt.to_string(), new_mod.clone()));
                                    }
                                    file_edits.push(node_text_edit(target_node, bytes, new_mod));
                                }
                                _ => {
                                    conflicts.push(RefactorConflict::at(
                                        "unrewritable_import",
                                        importer_path,
                                        Some(line),
                                        format!(
                                            "cannot rewrite Python import `{mtxt}` for move `{from_norm}` -> `{to_norm}` across source roots"
                                        ),
                                    ));
                                }
                            }
                        }
                        _ if py_ctx.is_submodule_of_init(imp_dir, mtxt, from_norm) => {
                            conflicts.push(RefactorConflict::at(
                                "unrewritable_import",
                                importer_path,
                                Some(line),
                                format!(
                                    "Python import `{mtxt}` references a submodule beneath `{from_norm}` and cannot be safely rewritten"
                                ),
                            ));
                        }
                        _ => {}
                    }
                }
            }
            "import_from_statement" => {
                let Some(mnode) = node.child_by_field_name("module_name") else {
                    continue;
                };
                let mtxt = node_text(mnode, bytes);
                let line = mnode.start_position().row + 1;
                match py_ctx.resolve_module(imp_dir, mtxt, Some(from_norm)) {
                    PyModuleResolution::Ambiguous(detail) => {
                        conflicts.push(RefactorConflict::at(
                            "ambiguous_import",
                            importer_path,
                            Some(line),
                            detail,
                        ));
                        continue;
                    }
                    PyModuleResolution::Resolved { file, source_root } if file == from_norm => {
                        if mtxt.starts_with('.') {
                            if !py_ctx.relative_stays_in_package(imp_dir, to_norm) {
                                conflicts.push(RefactorConflict::at(
                                    "unrewritable_import",
                                    importer_path,
                                    Some(line),
                                    format!(
                                        "relative Python import `from {mtxt} import ...` cannot reach `{to_norm}` outside its top-level package"
                                    ),
                                ));
                            } else {
                                let new_mod_txt = make_python_relative_import(imp_dir, to_norm);
                                file_edits.push(node_text_edit(mnode, bytes, new_mod_txt));
                            }
                        } else if let Some(sr) = source_root {
                            match PyWorkspaceCtx::module_name_under_root(to_norm, &sr) {
                                Some(new_mod)
                                    if py_ctx
                                        .post_move_round_trip_ok(from_norm, to_norm, &new_mod) =>
                                {
                                    file_edits.push(node_text_edit(mnode, bytes, new_mod));
                                }
                                _ => {
                                    conflicts.push(RefactorConflict::at(
                                        "unrewritable_import",
                                        importer_path,
                                        Some(line),
                                        format!(
                                            "cannot rewrite Python import `from {mtxt} import ...` for move `{from_norm}` -> `{to_norm}` across source roots"
                                        ),
                                    ));
                                }
                            }
                        }
                        continue;
                    }
                    _ if py_ctx.is_submodule_of_init(imp_dir, mtxt, from_norm) => {
                        conflicts.push(RefactorConflict::at(
                            "unrewritable_import",
                            importer_path,
                            Some(line),
                            format!(
                                "Python import `from {mtxt} import ...` references a submodule beneath `{from_norm}` and cannot be safely rewritten"
                            ),
                        ));
                        continue;
                    }
                    _ => {}
                }

                // Check `from pkg import old` / `from . import old` where `module_name + item` names `from_norm`.
                let items = collect_py_from_items(node, bytes);
                for (name_node, orig_name, alias_opt) in &items {
                    let combined = if mtxt.ends_with('.') {
                        format!("{mtxt}{orig_name}")
                    } else {
                        format!("{mtxt}.{orig_name}")
                    };
                    let item_line = name_node.start_position().row + 1;
                    match py_ctx.resolve_module(imp_dir, &combined, Some(from_norm)) {
                        PyModuleResolution::Ambiguous(detail) => {
                            conflicts.push(RefactorConflict::at(
                                "ambiguous_import",
                                importer_path,
                                Some(item_line),
                                detail,
                            ));
                        }
                        PyModuleResolution::Resolved { file, source_root } if file == from_norm => {
                            let target_split: Option<(Option<String>, String)> = if mtxt
                                .starts_with('.')
                            {
                                if !py_ctx.relative_stays_in_package(imp_dir, to_norm) {
                                    conflicts.push(RefactorConflict::at(
                                        "unrewritable_import",
                                        importer_path,
                                        Some(item_line),
                                        format!(
                                            "relative Python import `from {mtxt} import {orig_name}` cannot reach `{to_norm}` outside its top-level package"
                                        ),
                                    ));
                                    None
                                } else {
                                    let new_rel = make_python_relative_import(imp_dir, to_norm);
                                    if let Some((nf, nl)) = split_python_from_and_leaf(&new_rel) {
                                        Some((Some(nf), nl))
                                    } else {
                                        conflicts.push(RefactorConflict::at(
                                            "unrewritable_import",
                                            importer_path,
                                            Some(item_line),
                                            format!(
                                                "cannot rewrite `from {mtxt} import {orig_name}` for move to `{to_norm}`"
                                            ),
                                        ));
                                        None
                                    }
                                }
                            } else if let Some(sr) = source_root {
                                match PyWorkspaceCtx::module_name_under_root(to_norm, &sr) {
                                    Some(new_full)
                                        if py_ctx.post_move_round_trip_ok(
                                            from_norm, to_norm, &new_full,
                                        ) =>
                                    {
                                        if let Some((nf, nl)) = new_full.rsplit_once('.') {
                                            Some((Some(nf.to_string()), nl.to_string()))
                                        } else {
                                            Some((None, new_full))
                                        }
                                    }
                                    _ => {
                                        conflicts.push(RefactorConflict::at(
                                            "unrewritable_import",
                                            importer_path,
                                            Some(item_line),
                                            format!(
                                                "cannot rewrite `from {mtxt} import {orig_name}` for move `{from_norm}` -> `{to_norm}` across source roots"
                                            ),
                                        ));
                                        None
                                    }
                                }
                            } else {
                                None
                            };

                            let Some((new_from_opt, new_leaf)) = target_split else {
                                continue;
                            };
                            match new_from_opt {
                                None => {
                                    if items.len() == 1 {
                                        let local_name = alias_opt.unwrap_or(orig_name);
                                        let rep = if local_name == new_leaf {
                                            format!("import {new_leaf}")
                                        } else {
                                            format!("import {new_leaf} as {local_name}")
                                        };
                                        file_edits.push(node_text_edit(node, bytes, rep));
                                    } else {
                                        conflicts.push(RefactorConflict::at(
                                            "unrewritable_import",
                                            importer_path,
                                            Some(item_line),
                                            format!(
                                                "cannot rewrite multi-item `from {mtxt} import ...` when `{from_norm}` moves to top-level `{to_norm}`"
                                            ),
                                        ));
                                    }
                                }
                                Some(new_from) if new_from == mtxt => {
                                    if alias_opt.is_some() {
                                        if new_leaf != *orig_name {
                                            file_edits
                                                .push(node_text_edit(*name_node, bytes, new_leaf));
                                        }
                                    } else if new_leaf != *orig_name {
                                        file_edits.push(node_text_edit(
                                            *name_node,
                                            bytes,
                                            format!("{new_leaf} as {orig_name}"),
                                        ));
                                    }
                                }
                                Some(new_from) => {
                                    if items.len() == 1 {
                                        file_edits.push(node_text_edit(mnode, bytes, new_from));
                                        if alias_opt.is_some() {
                                            if new_leaf != *orig_name {
                                                file_edits.push(node_text_edit(
                                                    *name_node, bytes, new_leaf,
                                                ));
                                            }
                                        } else if new_leaf != *orig_name {
                                            file_edits.push(node_text_edit(
                                                *name_node,
                                                bytes,
                                                format!("{new_leaf} as {orig_name}"),
                                            ));
                                        }
                                    } else {
                                        conflicts.push(RefactorConflict::at(
                                            "unrewritable_import",
                                            importer_path,
                                            Some(item_line),
                                            format!(
                                                "cannot rewrite multi-item `from {mtxt} import ...` when `{orig_name}` moves to package `{new_from}`"
                                            ),
                                        ));
                                    }
                                }
                            }
                        }
                        _ if py_ctx.is_submodule_of_init(imp_dir, &combined, from_norm) => {
                            conflicts.push(RefactorConflict::at(
                                "unrewritable_import",
                                importer_path,
                                Some(item_line),
                                format!(
                                    "Python import `from {mtxt} import {orig_name}` references a submodule beneath `{from_norm}` and cannot be safely rewritten"
                                ),
                            ));
                        }
                        _ => {}
                    }
                }
            }
            _ => {
                let mut cur = node.walk();
                for ch in node.children(&mut cur) {
                    stack.push(ch);
                }
            }
        }
    }
    for (old_dot, new_dot) in unaliased_dotted {
        let root_ident = old_dot.split('.').next().unwrap_or(&old_dot);
        let mut scopes = vec![PyScope {
            kind: PyScopeKind::Lexical,
            shadows_root: false,
            is_global: false,
        }];
        walk_py_dotted_refs(
            root,
            bytes,
            &old_dot,
            &new_dot,
            root_ident,
            &mut scopes,
            &mut file_edits,
        );
    }
    file_edits
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PyScopeKind {
    Lexical,
    ClassBody,
}

#[derive(Clone, Copy)]
struct PyScope {
    kind: PyScopeKind,
    shadows_root: bool,
    is_global: bool,
}

fn py_root_is_shadowed(scopes: &[PyScope]) -> bool {
    let mut crossed_callable_or_comp = false;
    for (idx, scope) in scopes.iter().enumerate().rev() {
        if scope.kind == PyScopeKind::ClassBody {
            if crossed_callable_or_comp {
                continue;
            }
            if scope.shadows_root {
                return true;
            }
            continue;
        }
        if scope.is_global {
            return scopes.first().is_some_and(|m| m.shadows_root);
        }
        if scope.shadows_root {
            return true;
        }
        if idx > 0 {
            crossed_callable_or_comp = true;
        }
    }
    false
}

fn collect_py_target_idents(node: Node<'_>, bytes: &[u8], out: &mut HashSet<String>) {
    match node.kind() {
        "identifier" => {
            out.insert(node_text(node, bytes).to_string());
        }
        "attribute" | "subscript" | "call" | "type" => {}
        "as_pattern" => {
            if let Some(alias) = node.child_by_field_name("alias") {
                collect_py_target_idents(alias, bytes, out);
            }
        }
        "as_pattern_target"
        | "pattern_list"
        | "tuple_pattern"
        | "list_pattern"
        | "list_splat_pattern"
        | "dictionary_splat_pattern"
        | "splat_pattern"
        | "parenthesized_expression" => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                collect_py_target_idents(ch, bytes, out);
            }
        }
        _ => {}
    }
}

fn collect_py_param_idents(node: Node<'_>, bytes: &[u8], out: &mut HashSet<String>) {
    match node.kind() {
        "identifier" => {
            out.insert(node_text(node, bytes).to_string());
        }
        "default_parameter" | "typed_default_parameter" => {
            if let Some(name) = node.child_by_field_name("name") {
                collect_py_target_idents(name, bytes, out);
            }
        }
        "typed_parameter" => {
            let type_child = node.child_by_field_name("type");
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if Some(ch) == type_child {
                    continue;
                }
                collect_py_param_idents(ch, bytes, out);
            }
        }
        "parameters"
        | "lambda_parameters"
        | "list_splat_pattern"
        | "dictionary_splat_pattern"
        | "tuple_pattern"
        | "list_pattern" => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                collect_py_param_idents(ch, bytes, out);
            }
        }
        _ => {}
    }
}

fn collect_py_case_pattern_idents(node: Node<'_>, bytes: &[u8], out: &mut HashSet<String>) {
    match node.kind() {
        "identifier" => {
            let txt = node_text(node, bytes);
            if txt != "_" {
                out.insert(txt.to_string());
            }
        }
        "dotted_name" | "attribute" | "integer" | "float" | "string" | "true" | "false"
        | "none" => {}
        "as_pattern" => {
            if let Some(alias) = node.child_by_field_name("alias") {
                collect_py_target_idents(alias, bytes, out);
            }
            if let Some(first) = node.named_child(0) {
                collect_py_case_pattern_idents(first, bytes, out);
            }
        }
        "class_pattern" => {
            let mut cur = node.walk();
            for (idx, ch) in node.named_children(&mut cur).enumerate() {
                // First child is the class name (value lookup), not a binding target.
                if idx == 0 {
                    continue;
                }
                collect_py_case_pattern_idents(ch, bytes, out);
            }
        }
        "keyword_pattern" => {
            if let Some(val) = node.named_child(1) {
                collect_py_case_pattern_idents(val, bytes, out);
            }
        }
        _ => {
            let mut cur = node.walk();
            for ch in node.named_children(&mut cur) {
                collect_py_case_pattern_idents(ch, bytes, out);
            }
        }
    }
}

fn collect_py_import_shadow_idents(node: Node<'_>, bytes: &[u8], out: &mut HashSet<String>) {
    match node.kind() {
        "import_statement" => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if ch.kind() == "aliased_import"
                    && let Some(alias) = ch.child_by_field_name("alias")
                {
                    out.insert(node_text(alias, bytes).to_string());
                }
            }
        }
        "import_from_statement" => {
            let mut cur = node.walk();
            if cur.goto_first_child() {
                loop {
                    if cur.field_name() == Some("name") {
                        let ch = cur.node();
                        if ch.kind() == "dotted_name" {
                            out.insert(node_text(ch, bytes).to_string());
                        } else if ch.kind() == "aliased_import"
                            && let Some(alias) = ch.child_by_field_name("alias")
                        {
                            out.insert(node_text(alias, bytes).to_string());
                        }
                    }
                    if !cur.goto_next_sibling() {
                        break;
                    }
                }
            }
        }
        _ => {}
    }
}

fn collect_py_scope_bindings(
    body: Node<'_>,
    bytes: &[u8],
    out: &mut HashSet<String>,
    globals: &mut HashSet<String>,
) {
    walk_ast(body, |n| {
        let k = n.kind();
        if n != body && matches!(k, "function_definition" | "class_definition") {
            if let Some(name) = n.child_by_field_name("name") {
                out.insert(node_text(name, bytes).to_string());
            }
            return false;
        }
        if n != body && k == "lambda" {
            return false;
        }
        if n != body
            && matches!(
                k,
                "list_comprehension"
                    | "dictionary_comprehension"
                    | "set_comprehension"
                    | "generator_expression"
            )
        {
            // Walrus `:=` targets inside a comprehension bind in the enclosing scope.
            walk_ast(n, |cn| {
                if matches!(
                    cn.kind(),
                    "function_definition" | "class_definition" | "lambda"
                ) {
                    return false;
                }
                if cn.kind() == "named_expression"
                    && let Some(name) = cn.child_by_field_name("name")
                {
                    collect_py_target_idents(name, bytes, out);
                }
                true
            });
            return false;
        }
        match k {
            "global_statement" => {
                let mut cur = n.walk();
                for ch in n.children(&mut cur) {
                    if ch.kind() == "identifier" {
                        globals.insert(node_text(ch, bytes).to_string());
                    }
                }
            }
            "assignment" | "augmented_assignment" => {
                if let Some(left) = n.child_by_field_name("left") {
                    collect_py_target_idents(left, bytes, out);
                }
            }
            "named_expression" => {
                if let Some(name) = n.child_by_field_name("name") {
                    collect_py_target_idents(name, bytes, out);
                }
            }
            "for_statement" => {
                if let Some(left) = n.child_by_field_name("left") {
                    collect_py_target_idents(left, bytes, out);
                }
            }
            "with_item" => {
                if let Some(pat) = n.named_child(0).filter(|c| c.kind() == "as_pattern") {
                    collect_py_target_idents(pat, bytes, out);
                }
            }
            "except_clause" => {
                let mut prev_was_as = false;
                let mut cur = n.walk();
                for ch in n.children(&mut cur) {
                    if ch.kind() == "as_pattern" {
                        collect_py_target_idents(ch, bytes, out);
                    } else if prev_was_as && ch.kind() == "identifier" {
                        out.insert(node_text(ch, bytes).to_string());
                    }
                    prev_was_as = ch.kind() == "as";
                }
            }
            "case_pattern" => {
                collect_py_case_pattern_idents(n, bytes, out);
                return false;
            }
            "import_statement" | "import_from_statement" => {
                collect_py_import_shadow_idents(n, bytes, out);
                return false;
            }
            _ => {}
        }
        true
    });
}

fn py_import_binds_target_module(node: Node<'_>, bytes: &[u8], from_dot: &str) -> bool {
    if node.kind() != "import_statement" {
        return false;
    }
    let mut cur = node.walk();
    node.children(&mut cur)
        .any(|ch| ch.kind() == "dotted_name" && node_text(ch, bytes) == from_dot)
}

fn py_stmt_shadows_root_at_module_level(stmt: Node<'_>, bytes: &[u8], root_ident: &str) -> bool {
    let mut bound = HashSet::new();
    match stmt.kind() {
        "expression_statement" => {
            if let Some(inner) = stmt.named_child(0)
                && matches!(inner.kind(), "assignment" | "augmented_assignment")
                && let Some(left) = inner.child_by_field_name("left")
            {
                collect_py_target_idents(left, bytes, &mut bound);
            }
        }
        "for_statement" => {
            if let Some(left) = stmt.child_by_field_name("left") {
                collect_py_target_idents(left, bytes, &mut bound);
            }
        }
        "function_definition" | "class_definition" => {
            if let Some(name) = stmt.child_by_field_name("name") {
                bound.insert(node_text(name, bytes).to_string());
            }
        }
        "decorated_definition" => {
            if let Some(def) = stmt.child_by_field_name("definition")
                && let Some(name) = def.child_by_field_name("name")
            {
                bound.insert(node_text(name, bytes).to_string());
            }
        }
        "import_statement" | "import_from_statement" => {
            collect_py_import_shadow_idents(stmt, bytes, &mut bound);
        }
        _ => {}
    }
    bound.contains(root_ident)
}

fn walk_py_dotted_refs(
    node: Node<'_>,
    bytes: &[u8],
    from_dot: &str,
    to_dot: &str,
    root_ident: &str,
    scopes: &mut Vec<PyScope>,
    file_edits: &mut Vec<TextEdit>,
) {
    match node.kind() {
        "import_statement" | "import_from_statement" => {}
        "attribute" if node_text(node, bytes) == from_dot => {
            if !py_root_is_shadowed(scopes) {
                file_edits.push(node_text_edit(node, bytes, to_dot.to_string()));
            }
        }
        "module" => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if py_import_binds_target_module(ch, bytes, from_dot) {
                    scopes[0].shadows_root = false;
                    continue;
                }
                if ch.kind() == "for_statement" {
                    if let Some(right) = ch.child_by_field_name("right") {
                        walk_py_dotted_refs(
                            right, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                        );
                    }
                    if py_stmt_shadows_root_at_module_level(ch, bytes, root_ident) {
                        scopes[0].shadows_root = true;
                    }
                    if let Some(body) = ch.child_by_field_name("body") {
                        walk_py_dotted_refs(
                            body, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                        );
                    }
                    if let Some(alt) = ch.child_by_field_name("alternative") {
                        walk_py_dotted_refs(
                            alt, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                        );
                    }
                    continue;
                }
                if ch.kind() == "with_statement" {
                    let body = ch.child_by_field_name("body");
                    let mut wcur = ch.walk();
                    for wch in ch.children(&mut wcur) {
                        if Some(wch) != body {
                            walk_py_dotted_refs(
                                wch, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                            );
                        }
                    }
                    let mut bound = HashSet::new();
                    walk_ast(ch, |wn| {
                        if Some(wn) == body {
                            return false;
                        }
                        if wn.kind() == "with_item"
                            && let Some(pat) =
                                wn.named_child(0).filter(|c| c.kind() == "as_pattern")
                        {
                            collect_py_target_idents(pat, bytes, &mut bound);
                        }
                        true
                    });
                    if bound.contains(root_ident) {
                        scopes[0].shadows_root = true;
                    }
                    if let Some(body_node) = body {
                        walk_py_dotted_refs(
                            body_node, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                        );
                    }
                    continue;
                }
                walk_py_dotted_refs(ch, bytes, from_dot, to_dot, root_ident, scopes, file_edits);
                if py_stmt_shadows_root_at_module_level(ch, bytes, root_ident) {
                    scopes[0].shadows_root = true;
                }
            }
        }
        "function_definition" => {
            let body = node.child_by_field_name("body");
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if Some(ch) == body {
                    continue;
                }
                walk_py_dotted_refs(ch, bytes, from_dot, to_dot, root_ident, scopes, file_edits);
            }
            if let Some(body_node) = body {
                let mut bindings = HashSet::new();
                let mut globals = HashSet::new();
                if let Some(params) = node.child_by_field_name("parameters") {
                    collect_py_param_idents(params, bytes, &mut bindings);
                }
                collect_py_scope_bindings(body_node, bytes, &mut bindings, &mut globals);
                let is_global = globals.contains(root_ident);
                let shadows_root = !is_global && bindings.contains(root_ident);
                scopes.push(PyScope {
                    kind: PyScopeKind::Lexical,
                    shadows_root,
                    is_global,
                });
                walk_py_dotted_refs(
                    body_node, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                );
                scopes.pop();
            }
        }
        "lambda" => {
            if let Some(params) = node.child_by_field_name("parameters") {
                walk_py_dotted_refs(
                    params, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                );
            }
            if let Some(body_node) = node.child_by_field_name("body") {
                let mut bindings = HashSet::new();
                if let Some(params) = node.child_by_field_name("parameters") {
                    collect_py_param_idents(params, bytes, &mut bindings);
                }
                scopes.push(PyScope {
                    kind: PyScopeKind::Lexical,
                    shadows_root: bindings.contains(root_ident),
                    is_global: false,
                });
                walk_py_dotted_refs(
                    body_node, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                );
                scopes.pop();
            }
        }
        "class_definition" => {
            let body = node.child_by_field_name("body");
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if Some(ch) == body {
                    continue;
                }
                walk_py_dotted_refs(ch, bytes, from_dot, to_dot, root_ident, scopes, file_edits);
            }
            if let Some(body_node) = body {
                let mut bindings = HashSet::new();
                let mut globals = HashSet::new();
                collect_py_scope_bindings(body_node, bytes, &mut bindings, &mut globals);
                let is_global = globals.contains(root_ident);
                let shadows_root = !is_global && bindings.contains(root_ident);
                scopes.push(PyScope {
                    kind: PyScopeKind::ClassBody,
                    shadows_root,
                    is_global,
                });
                walk_py_dotted_refs(
                    body_node, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                );
                scopes.pop();
            }
        }
        "list_comprehension"
        | "dictionary_comprehension"
        | "set_comprehension"
        | "generator_expression" => {
            let mut bindings = HashSet::new();
            let mut first_for_right: Option<Node<'_>> = None;
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if ch.kind() == "for_in_clause" {
                    if first_for_right.is_none() {
                        first_for_right = ch.child_by_field_name("right");
                    }
                    if let Some(left) = ch.child_by_field_name("left") {
                        collect_py_target_idents(left, bytes, &mut bindings);
                    }
                }
            }
            // The outermost iterable expression is evaluated in the enclosing scope.
            if let Some(iter_node) = first_for_right {
                walk_py_dotted_refs(
                    iter_node, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                );
            }
            scopes.push(PyScope {
                kind: PyScopeKind::Lexical,
                shadows_root: bindings.contains(root_ident),
                is_global: false,
            });
            let mut cur2 = node.walk();
            for ch in node.children(&mut cur2) {
                if ch.kind() == "for_in_clause" {
                    if let Some(right) = ch.child_by_field_name("right")
                        && Some(right) != first_for_right
                    {
                        walk_py_dotted_refs(
                            right, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                        );
                    }
                    continue;
                }
                walk_py_dotted_refs(ch, bytes, from_dot, to_dot, root_ident, scopes, file_edits);
            }
            scopes.pop();
        }
        _ => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                walk_py_dotted_refs(ch, bytes, from_dot, to_dot, root_ident, scopes, file_edits);
            }
        }
    }
}

pub(super) fn try_split_grouped_rust_use(
    use_node: Node<'_>,
    arg: Node<'_>,
    ctx: &RustModRewriteCtx<'_>,
    module_aliases: &mut HashSet<String>,
    out: &mut Vec<TextEdit>,
) -> bool {
    if !matches!(arg.kind(), "scoped_use_list" | "use_list") {
        return false;
    }
    let bytes = ctx.bytes;
    let (kept, extracted) = split_rust_use_node(arg, &[], ctx, module_aliases);
    if extracted.is_empty() {
        return false;
    }
    let vis_prefix = use_node
        .children(&mut use_node.walk())
        .find(|c| c.kind() == "visibility_modifier")
        .map(|v| format!("{} ", node_text(v, bytes)))
        .unwrap_or_default();
    let line_start = bytes[..use_node.start_byte()]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |p| p + 1);
    let indent = std::str::from_utf8(&bytes[line_start..use_node.start_byte()])
        .unwrap_or("")
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect::<String>();
    let eol = if bytes.windows(2).any(|w| w == b"\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut lines = Vec::new();
    if let Some(k) = kept {
        lines.push(format!("{vis_prefix}use {k};"));
    }
    for ext in extracted {
        if lines.is_empty() {
            lines.push(format!("{vis_prefix}use {ext};"));
        } else {
            lines.push(format!("{indent}{vis_prefix}use {ext};"));
        }
    }
    out.push(node_text_edit(use_node, bytes, lines.join(eol)));
    true
}

pub(super) fn split_rust_use_node(
    node: Node<'_>,
    prefix: &[String],
    ctx: &RustModRewriteCtx<'_>,
    module_aliases: &mut HashSet<String>,
) -> (Option<String>, Vec<String>) {
    let bytes = ctx.bytes;
    let new_mod_path = || {
        format_rust_mod_replacement(
            &[String::from("crate")],
            &[],
            ctx.new_mod,
            ctx.file_mod,
            ctx.crate_ref,
        )
    };
    let find_split = |segs: &[String]| -> Option<usize> {
        (1..=segs.len()).find(|&split| {
            resolved_matches_mod(
                resolve_rust_segs(&segs[..split], ctx.file_mod, ctx.crate_ref).as_ref(),
                ctx.old_mod,
            )
        })
    };
    let (kept, extracted, _) = rebuild_rust_use_tree(
        node,
        prefix,
        bytes,
        &mut |scope_node, _, cur_prefix, segs| {
            if resolved_matches_mod(
                resolve_rust_segs(segs, ctx.file_mod, ctx.crate_ref).as_ref(),
                ctx.old_mod,
            ) {
                if cur_prefix.is_empty() {
                    return RustUseScopeAction::Replace {
                        kept: Some(node_text(scope_node, bytes).to_string()),
                        extracted: Vec::new(),
                        changed: false,
                    };
                }
                let list_txt = scope_node
                    .child_by_field_name("list")
                    .map(|l| node_text(l, bytes))
                    .unwrap_or("{}");
                return RustUseScopeAction::Replace {
                    kept: None,
                    extracted: vec![format!("{}::{list_txt}", new_mod_path())],
                    changed: true,
                };
            }
            RustUseScopeAction::Descend
        },
        &mut |cur_prefix, leaf| {
            if cur_prefix.is_empty() {
                return None;
            }
            match leaf {
                RustUseLeaf::Alias { segs, alias, .. } => {
                    let split = find_split(&segs)?;
                    let alias = alias.map(|a| node_text(a, bytes)).unwrap_or("");
                    let base = new_mod_path();
                    let path_str = if split < segs.len() {
                        format!("{base}::{}", segs[split..].join("::"))
                    } else {
                        base
                    };
                    Some((None, vec![format!("{path_str} as {alias}")]))
                }
                RustUseLeaf::Glob { segs, .. } => {
                    let split = find_split(&segs)?;
                    let base = new_mod_path();
                    let path_str = if split < segs.len() {
                        format!("{base}::{}::*", segs[split..].join("::"))
                    } else {
                        format!("{base}::*")
                    };
                    Some((None, vec![path_str]))
                }
                RustUseLeaf::Plain { node, segs } if node.kind() != "self" => {
                    let split = find_split(&segs)?;
                    if split == segs.len()
                        && let Some(last) = segs.last()
                    {
                        module_aliases.insert(last.clone());
                    }
                    let base = new_mod_path();
                    let path_str = if split < segs.len() {
                        format!("{base}::{}", segs[split..].join("::"))
                    } else {
                        base
                    };
                    Some((None, vec![path_str]))
                }
                RustUseLeaf::Plain { .. } => None,
            }
        },
    );
    (kept, extracted)
}

pub(super) fn rewrite_rust_use_mod_prefix(
    node: Node<'_>,
    prefix: &[String],
    ctx: &RustModRewriteCtx<'_>,
    module_aliases: &mut HashSet<String>,
    out: &mut Vec<TextEdit>,
) {
    let rewrite_path = |p: Node<'_>, cur_prefix: &[String], out: &mut Vec<TextEdit>| -> bool {
        let mut nodes = Vec::new();
        flatten_rust_path_nodes(p, &mut nodes);
        try_rewrite_rust_nodes_prefix(&nodes, cur_prefix, ctx, out)
    };
    visit_rust_use_tree(
        node,
        prefix,
        ctx.bytes,
        &mut |cur_prefix, visit| match visit {
            RustUseVisit::Scope { path } => !rewrite_path(path, cur_prefix, out),
            RustUseVisit::Leaf(leaf) => {
                match leaf {
                    RustUseLeaf::Alias { path, .. } => {
                        let _ = rewrite_path(path, cur_prefix, out);
                    }
                    RustUseLeaf::Glob { path: Some(p), .. } => {
                        let _ = rewrite_path(p, cur_prefix, out);
                    }
                    RustUseLeaf::Glob { path: None, .. } => {}
                    RustUseLeaf::Plain { node, segs } if node.kind() != "self" => {
                        if resolved_matches_mod(
                            resolve_rust_segs(&segs, ctx.file_mod, ctx.crate_ref).as_ref(),
                            ctx.old_mod,
                        ) && let Some(last) = segs.last()
                        {
                            module_aliases.insert(last.clone());
                        }
                        let _ = rewrite_path(node, cur_prefix, out);
                    }
                    RustUseLeaf::Plain { .. } => {}
                }
                true
            }
        },
    );
}

pub(super) fn rewrite_rust_path_mod_prefix(
    node: Node<'_>,
    ctx: &RustModRewriteCtx<'_>,
    out: &mut Vec<TextEdit>,
) {
    let mut nodes = Vec::new();
    flatten_rust_path_nodes(node, &mut nodes);
    let _ = try_rewrite_rust_nodes_prefix(&nodes, &[], ctx, out);
}

pub(super) fn try_rewrite_rust_nodes_prefix(
    nodes: &[Node<'_>],
    outer_prefix: &[String],
    ctx: &RustModRewriteCtx<'_>,
    out: &mut Vec<TextEdit>,
) -> bool {
    let bytes = ctx.bytes;
    let old_mod = ctx.old_mod;
    let new_mod = ctx.new_mod;
    let file_mod = ctx.file_mod;
    let crate_ref = ctx.crate_ref;
    if nodes.is_empty() {
        return false;
    }
    let local_segs: Vec<String> = nodes
        .iter()
        .map(|n| node_text(*n, bytes).to_string())
        .collect();
    for split in 1..=local_segs.len() {
        let mut combined = outer_prefix.to_vec();
        combined.extend(local_segs[..split].iter().cloned());
        if resolved_matches_mod(
            resolve_rust_segs(&combined, file_mod, crate_ref).as_ref(),
            old_mod,
        ) {
            // Determine replacement path matching the style of the original prefix (`crate::...`, `<pkg>::...`, or bare child inside parent).
            let sb = nodes[0].start_byte();
            let eb = nodes[split - 1].end_byte();
            let old_text = std::str::from_utf8(&bytes[sb..eb])
                .unwrap_or("")
                .to_string();
            let new_text = format_rust_mod_replacement(
                &local_segs[..split],
                outer_prefix,
                new_mod,
                file_mod,
                crate_ref,
            );
            if old_text != new_text {
                out.push(TextEdit {
                    start_byte: sb,
                    end_byte: eb,
                    line: nodes[0].start_position().row + 1,
                    old_text,
                    new_text,
                });
            }
            return true;
        }
    }
    false
}

pub(super) fn format_rust_mod_replacement(
    local_prefix: &[String],
    outer_prefix: &[String],
    new_mod: &RustModPath,
    file_mod: Option<&RustModPath>,
    crate_ref: Option<&RustCrate>,
) -> String {
    if !outer_prefix.is_empty()
        && let Some(fm) = file_mod
        && resolve_rust_segs(outer_prefix, Some(fm), crate_ref)
            .is_some_and(|(src, segs)| src == fm.crate_src_dir && segs.is_empty())
    {
        return new_mod.segments.join("::");
    }
    if local_prefix.first().is_some_and(|s| s == "crate") {
        return format!("crate::{}", new_mod.segments.join("::"));
    }
    if let Some(pkg) = crate_ref.and_then(|c| c.pkg_ident.as_deref())
        && local_prefix.first().is_some_and(|s| s == pkg)
    {
        return format!("{pkg}::{}", new_mod.segments.join("::"));
    }
    if let Some(fm) = file_mod
        && new_mod.segments.len() > fm.segments.len()
        && new_mod.segments[..fm.segments.len()] == fm.segments[..]
    {
        return new_mod.segments[fm.segments.len()..].join("::");
    }
    format!("crate::{}", new_mod.segments.join("::"))
}

// ---------------------------------------------------------------------------
// JS / TS / Python Path Helpers
// ---------------------------------------------------------------------------

pub(super) use crate::ts::strip_quotes;

/// Every static module source of a JS/TS tree, in document order: the string of `import ... from 'x'`, `import 'x'` and of a
/// re-export `export ... from 'x'` / `export * from 'x'`. A plain `export const a = 1` has no `source`. Walks with a
/// `TreeCursor`, so depth costs no stack (`parse_tree` already bounds it, #518).
pub(super) fn js_import_sources(root: Node<'_>) -> Vec<Node<'_>> {
    collect_js_module_strings(root, &[], JsModuleScan::Static)
}

/// The string nodes of dynamic `import("x")` and `require("x")` calls that name their module statically, in document order.
pub(super) fn js_dynamic_import_sources<'t>(root: Node<'t>, bytes: &[u8]) -> Vec<Node<'t>> {
    collect_js_module_strings(root, bytes, JsModuleScan::Dynamic)
}

/// The first argument of dynamic `import(x)` / `require(x)` calls when it is not a plain string literal.
pub(super) fn js_dynamic_opaque_arguments<'t>(root: Node<'t>, bytes: &[u8]) -> Vec<Node<'t>> {
    collect_js_module_strings(root, bytes, JsModuleScan::DynamicOpaque)
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum JsModuleScan {
    Static,
    Dynamic,
    DynamicOpaque,
}

pub(super) fn collect_js_module_strings<'t>(
    root: Node<'t>,
    bytes: &[u8],
    scan: JsModuleScan,
) -> Vec<Node<'t>> {
    let mut out = Vec::new();
    let mut cur = root.walk();
    'walk: loop {
        let node = cur.node();
        let mut descend = true;
        if scan == JsModuleScan::Static
            && matches!(node.kind(), "import_statement" | "export_statement")
        {
            if let Some(src) = node.child_by_field_name("source") {
                out.push(src);
                descend = false;
            }
        } else if scan != JsModuleScan::Static
            && node.kind() == "call_expression"
            && let Some(f) = node.child_by_field_name("function")
            && (f.kind() == "import"
                || (f.kind() == "identifier" && node_text(f, bytes) == "require"))
            && let Some(args) = node.child_by_field_name("arguments")
            && let Some(first) = args.named_child(0)
            && (first.kind() == "string") == (scan == JsModuleScan::Dynamic)
        {
            out.push(first);
        }
        if descend && cur.goto_first_child() {
            continue;
        }
        while !cur.goto_next_sibling() {
            if !cur.goto_parent() {
                break 'walk;
            }
        }
    }
    out
}

/// The specifier that points an importer at `to_file` after the file `spec` named has moved there. A specifier that wrote an
/// extension keeps the one it wrote (`./a.js` stays `.js` when `a.ts` moves), unless the file's own extension is the one written.
pub(super) fn retarget_js_specifier(
    spec: &str,
    wrote_ext: bool,
    from_file: &str,
    to_file: &str,
) -> String {
    if !wrote_ext {
        return strip_js_ext(to_file).to_string();
    }
    let written = &spec[strip_js_ext(spec).len()..];
    if written == &from_file[strip_js_ext(from_file).len()..] {
        to_file.to_string()
    } else {
        format!("{}{written}", strip_js_ext(to_file))
    }
}

pub(super) fn make_relative_specifier(from_dir: &str, target: &str) -> String {
    let from_parts: Vec<&str> = if from_dir.is_empty() {
        vec![]
    } else {
        from_dir.split('/').collect()
    };
    let to_parts: Vec<&str> = target.split('/').collect();
    let mut common = 0;
    while common < from_parts.len()
        && common < to_parts.len()
        && from_parts[common] == to_parts[common]
    {
        common += 1;
    }
    let ups = from_parts.len() - common;
    let mut out = Vec::new();
    if ups == 0 {
        out.push(".");
    } else {
        out.extend(std::iter::repeat_n("..", ups));
    }
    out.extend(to_parts[common..].iter().copied());
    out.join("/")
}

pub(super) fn python_module_name(path: &str) -> String {
    let no_ext = path.strip_suffix(".py").unwrap_or(path);
    let trimmed = no_ext.strip_suffix("/__init__").unwrap_or(no_ext);
    trimmed.replace('/', ".")
}

pub(super) fn resolve_python_from(dir: &str, spec: &str) -> Option<String> {
    resolve_python_from_in_files(dir, spec, |_| false)
}

pub(super) fn resolve_python_from_in_files(
    dir: &str,
    spec: &str,
    mut exists: impl FnMut(&str) -> bool,
) -> Option<String> {
    let base = if !spec.starts_with('.') {
        spec.replace('.', "/")
    } else {
        let dots = spec.bytes().take_while(|&b| b == b'.').count();
        let mut parts: Vec<&str> = if dir.is_empty() {
            vec![]
        } else {
            dir.split('/').collect()
        };
        for _ in 1..dots {
            parts.pop()?;
        }
        let rest = &spec[dots..];
        if !rest.is_empty() {
            parts.extend(rest.split('.'));
        }
        if parts.is_empty() {
            return None;
        }
        parts.join("/")
    };
    let cand_py = format!("{base}.py");
    let cand_init = format!("{base}/__init__.py");
    if exists(&cand_init) && !exists(&cand_py) {
        Some(cand_init)
    } else {
        Some(cand_py)
    }
}

pub(super) fn make_python_relative_import(from_dir: &str, target_py: &str) -> String {
    let from_parts: Vec<&str> = if from_dir.is_empty() {
        vec![]
    } else {
        from_dir.split('/').collect()
    };
    let stripped = target_py.strip_suffix(".py").unwrap_or(target_py);
    let stripped = stripped
        .strip_suffix("/__init__")
        .or_else(|| (stripped == "__init__").then_some(""))
        .unwrap_or(stripped);
    let to_parts: Vec<&str> = if stripped.is_empty() {
        vec![]
    } else {
        stripped.split('/').collect()
    };
    let mut common = 0;
    while common < from_parts.len()
        && common < to_parts.len()
        && from_parts[common] == to_parts[common]
    {
        common += 1;
    }
    let ups = from_parts.len() - common + 1;
    let dots = ".".repeat(ups);
    let tail = to_parts[common..].join(".");
    format!("{dots}{tail}")
}

pub(super) fn apply_text_edits(text: &str, edits: Vec<TextEdit>) -> String {
    let raw = edits
        .into_iter()
        .map(|e| (e.start_byte, e.end_byte, e.new_text))
        .collect();
    apply_raw_replacements(text, raw)
}

pub(super) fn apply_raw_replacements(text: &str, mut edits: Vec<(usize, usize, String)>) -> String {
    if edits.is_empty() {
        return text.to_string();
    }
    edits.sort_by_key(|(s, e, _)| (*s, *e));
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (s, e, rep) in edits {
        if s < cursor || e > text.len() {
            continue;
        }
        out.push_str(&text[cursor..s]);
        out.push_str(&rep);
        cursor = e;
    }
    out.push_str(&text[cursor..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refactor::parse_tree;

    fn rewrite_py(src: &str, from_norm: &str, to_norm: &str) -> String {
        let tree = parse_tree(CodeLang::Python, "app.py", src).unwrap();
        let py_ctx = PyWorkspaceCtx::new(&[from_norm.to_string()]);
        let mut conflicts = Vec::new();
        let edits = rewrite_python_imports(
            "app.py",
            tree.root_node(),
            src.as_bytes(),
            from_norm,
            to_norm,
            &py_ctx,
            &mut conflicts,
        );
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        apply_text_edits(src, edits)
    }

    #[test]
    fn rewrite_python_imports_skips_shadowed_root_and_rewrites_unshadowed() {
        let src = "\
import a.b

top = a.b.run()

def unshadowed():
    return a.b.run()

def shadowed_param(a):
    return a.b()

def sig_uses_outer(a: a.b.T = a.b.DEFAULT) -> a.b.R:
    return a.b()

def outer_shadow(a):
    def inner():
        return a.b()
    return inner()

def outer_global(a):
    def inner():
        global a
        return a.b()
    return inner()

def local_assign():
    a = make_obj()
    return a.b()

def attr_assign():
    a.b.flag = True
    return a.b.run()

f_shadow = lambda a: a.b()
f_default = lambda a=a.b(): a.b()
f_unshadowed = lambda x: a.b(x)

comp_shadow = [a.b() for a in a.b()]
comp_unshadowed = [a.b(x) for x in items]

class C(a.b.Base):
    a = make_obj()
    v = a.b()
    def m(self):
        return a.b()
";
        let got = rewrite_py(src, "a/b.py", "pkg/b.py");
        let expected = "\
import pkg.b

top = pkg.b.run()

def unshadowed():
    return pkg.b.run()

def shadowed_param(a):
    return a.b()

def sig_uses_outer(a: pkg.b.T = pkg.b.DEFAULT) -> pkg.b.R:
    return a.b()

def outer_shadow(a):
    def inner():
        return a.b()
    return inner()

def outer_global(a):
    def inner():
        global a
        return pkg.b()
    return inner()

def local_assign():
    a = make_obj()
    return a.b()

def attr_assign():
    pkg.b.flag = True
    return pkg.b.run()

f_shadow = lambda a: a.b()
f_default = lambda a=pkg.b(): a.b()
f_unshadowed = lambda x: pkg.b(x)

comp_shadow = [a.b() for a in pkg.b()]
comp_unshadowed = [pkg.b(x) for x in items]

class C(pkg.b.Base):
    a = make_obj()
    v = a.b()
    def m(self):
        return pkg.b()
";
        assert_eq!(got, expected);
    }

    #[test]
    fn rewrite_python_imports_handles_with_except_for_and_module_rebind() {
        let src = "\
import a.b

def with_shadow(ctx):
    with ctx() as a:
        return a.b()

def except_shadow():
    try:
        pass
    except Exception as a:
        return a.b()

def for_shadow(xs):
    for a in xs:
        a.b()

before_rebind = a.b.call()
a = a.b.wrap()
after_rebind = a.b()
";
        let got = rewrite_py(src, "a/b.py", "pkg/b.py");
        let expected = "\
import pkg.b

def with_shadow(ctx):
    with ctx() as a:
        return a.b()

def except_shadow():
    try:
        pass
    except Exception as a:
        return a.b()

def for_shadow(xs):
    for a in xs:
        a.b()

before_rebind = pkg.b.call()
a = pkg.b.wrap()
after_rebind = a.b()
";
        assert_eq!(got, expected);
    }
}
