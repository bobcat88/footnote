// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Shared code-module resolver: manifest-first discovery, transparent source-root peeling,
//! and auto-disambiguated display labels.
//!
//! Used by `code-map`, `code-impact`, `impact_diff`, and workspace/index block counts so every
//! surface agrees on real module boundaries instead of colliding on boilerplate `src` folders.

use crate::ts;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

/// Manifest files whose containing folder marks a package/module boundary (zero execution).
pub const MANIFEST_FILES: &[&str] = &[
    "Cargo.toml",
    "package.json",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "settings.gradle",
    "settings.gradle.kts",
    "module-info.java",
    "pyproject.toml",
    "go.mod",
    "CMakeLists.txt",
];

/// Multi-segment Java/Kotlin source roots (longest first).
const JAVA_SOURCE_ROOTS: &[&[&str]] = &[
    &["src", "main", "java"],
    &["src", "main", "kotlin"],
    &["src", "test", "java"],
    &["src", "test", "kotlin"],
    &["src", "java"],
];

/// Boilerplate source-root folder prefixes peeled inside modules (longest first).
const SOURCE_ROOTS: &[&[&str]] = &[
    &["src", "main", "java"],
    &["src", "main", "kotlin"],
    &["src", "test", "java"],
    &["src", "test", "kotlin"],
    &["src", "java"],
    &["src"],
    &["lib"],
    &["pkg"],
    &["app"],
];

const SKIP_DIRS: &[&str] = &[
    ".git",
    ".footnote",
    "target",
    "node_modules",
    "dist",
    "build",
    "out",
    "vendor",
    ".venv",
    "venv",
    "__pycache__",
    ".gradle",
    ".idea",
    ".vscode",
    ".next",
    "coverage",
];

const MAX_SCAN_DEPTH: usize = 6;
const MAX_SCAN_DIRS: usize = 4096;

/// Resolved module identity with a stable repo-relative `id` and a human-readable `display_name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleInfo {
    pub id: String,
    pub display_name: String,
}

/// Raw folder slicing: the first `depth` folder segments of `path`, or `"."` at repo root.
#[must_use]
pub fn raw_block(path: &str, depth: usize) -> String {
    let parts: Vec<&str> = path.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
    let dirs = &parts[..parts.len().saturating_sub(1)];
    if dirs.is_empty() {
        ".".into()
    } else {
        dirs[..depth.min(dirs.len())].join("/")
    }
}

/// Single-path module block resolution with transparent source-root peeling and no disk I/O.
///
/// Sub-project paths such as `libs/alpha/src/lib.rs`, `site/src/index.js`, and
/// `billing/src/main/java/com/example/billing/App.java` resolve to `libs/alpha`, `site`, and
/// `billing` rather than `<module>/src`. Root-level `src/app.rs` stays `src` and
/// `src/hook/workspace.rs` stays `src/hook` at `depth = 2`.
#[must_use]
pub fn module_block(path: &str, depth: usize) -> String {
    let parts: Vec<&str> = path.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
    let dirs = &parts[..parts.len().saturating_sub(1)];
    if dirs.is_empty() {
        return ".".into();
    }
    if let Some((idx, _len)) = find_submodule_source_root(dirs)
        && idx > 0
    {
        return dirs[..idx].join("/");
    }
    dirs[..depth.min(dirs.len())].join("/")
}

/// Find a source-root prefix inside `dirs`.
/// Returns `(start_index, segment_len)` when matched.
///
/// - Multi-segment Java/Kotlin source roots match at any index (including 0).
/// - Single-segment source roots (`src`, `lib`, `pkg`, `app`) only match at `index > 0`, and
///   only peel `src` (or any root when `dirs[0]` is not already `src`) so `src/lib/foo.rs` and
///   `src/app/routes.rs` keep their module paths intact.
fn find_submodule_source_root(dirs: &[&str]) -> Option<(usize, usize)> {
    for (i, _) in dirs.iter().enumerate() {
        for root in JAVA_SOURCE_ROOTS {
            if dirs[i..].starts_with(root) {
                return Some((i, root.len()));
            }
        }
        if i == 0 {
            continue;
        }
        for root in SOURCE_ROOTS {
            if root.len() > 1 {
                continue;
            }
            if dirs[i..].starts_with(root) && (root[0] == "src" || dirs[0] != "src") {
                return Some((i, root.len()));
            }
        }
    }
    None
}

/// Strip a trailing source-root suffix from a manifest directory (e.g. `module-info.java` inside
/// `billing/src/main/java` maps its module root to `billing`).
fn strip_trailing_source_root(dir: &str) -> String {
    let segs: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
    for root in SOURCE_ROOTS {
        if segs.len() >= root.len() && segs[segs.len() - root.len()..] == **root {
            return segs[..segs.len() - root.len()].join("/");
        }
    }
    segs.join("/")
}

/// Compute auto-disambiguated display names for a set of module IDs.
///
/// Each ID starts with its last path segment. Whenever two or more IDs collide on the same label,
/// each colliding member adds one parent segment until labels are distinct (or no more segments
/// remain). Thus `a/core` and `b/core` become `a/core` and `b/core`, and `foo/src` and `bar/src`
/// become `foo/src` and `bar/src` rather than bare colliding `"src"`.
#[must_use]
pub fn disambiguate_display_names(
    ids: impl IntoIterator<Item = String>,
) -> HashMap<String, String> {
    let unique: Vec<String> = ids
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let segs: Vec<Vec<&str>> = unique
        .iter()
        .map(|id| {
            if id == "." {
                vec!["."]
            } else {
                id.split('/').filter(|s| !s.is_empty()).collect()
            }
        })
        .collect();
    let mut take: Vec<usize> = segs.iter().map(|s| usize::from(!s.is_empty())).collect();

    let label_of = |i: usize, take: &[usize]| -> String {
        let s = &segs[i];
        if s.is_empty() {
            return ".".into();
        }
        let n = take[i].min(s.len());
        s[s.len() - n..].join("/")
    };

    loop {
        let mut by_label: HashMap<String, Vec<usize>> = HashMap::new();
        for i in 0..unique.len() {
            by_label.entry(label_of(i, &take)).or_default().push(i);
        }
        let mut expanded = false;
        for group in by_label.values() {
            if group.len() < 2 {
                continue;
            }
            for &i in group {
                if take[i] < segs[i].len() {
                    take[i] += 1;
                    expanded = true;
                }
            }
        }
        if !expanded {
            break;
        }
    }

    let labels: Vec<String> = (0..unique.len()).map(|i| label_of(i, &take)).collect();
    unique.into_iter().zip(labels).collect()
}

/// Resolves repo-relative file paths to stable module IDs and disambiguated display names.
#[derive(Debug, Clone)]
pub struct ModuleResolver {
    /// Non-empty normalized manifest directories, sorted longest-first so nested manifests win.
    manifest_roots: Vec<String>,
    /// Folder depth for fallback slicing when no manifest or source-root matches.
    depth: usize,
}

impl ModuleResolver {
    /// Build a resolver by scanning `root` safely (read-only, no symlinks, zero execution) for
    /// known manifest files.
    #[must_use]
    pub fn from_root(root: &Path, depth: usize) -> Self {
        let ig = ts::load_footnote_ignore(root);
        let mut found: HashSet<String> = HashSet::new();
        let mut stack: Vec<(std::path::PathBuf, String, usize)> =
            vec![(root.to_path_buf(), String::new(), 0)];
        let mut visited = 0usize;

        while let Some((abs, rel, level)) = stack.pop() {
            if visited >= MAX_SCAN_DIRS {
                break;
            }
            visited += 1;
            let Ok(entries) = std::fs::read_dir(&abs) else {
                continue;
            };
            let mut has_module_info = false;
            let mut has_other_manifest = false;
            let mut subdirs: Vec<(std::path::PathBuf, String)> = Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if footnote_core::is_link_meta(&meta) {
                    continue;
                }
                let name = entry.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                if meta.is_file() {
                    if name_str == "module-info.java" {
                        has_module_info = true;
                    } else if MANIFEST_FILES.contains(&name_str) {
                        has_other_manifest = true;
                    }
                } else if meta.is_dir() && level < MAX_SCAN_DEPTH {
                    if SKIP_DIRS.contains(&name_str) {
                        continue;
                    }
                    let child_rel = if rel.is_empty() {
                        name_str.to_string()
                    } else {
                        format!("{rel}/{name_str}")
                    };
                    if ts::is_ignored_rel(&ig, &format!("{child_rel}/")) {
                        continue;
                    }
                    subdirs.push((path, child_rel));
                }
            }
            if (has_module_info || has_other_manifest) && !rel.is_empty() {
                let normalized = if has_module_info && !has_other_manifest {
                    strip_trailing_source_root(&rel)
                } else {
                    rel.clone()
                };
                if !normalized.is_empty() {
                    found.insert(normalized);
                }
            }
            for (p, r) in subdirs {
                stack.push((p, r, level + 1));
            }
        }

        Self::from_manifest_roots(found, depth)
    }

    /// Build a resolver from explicit repo-relative manifest directories (useful for tests).
    #[must_use]
    pub fn from_manifest_roots(roots: impl IntoIterator<Item = String>, depth: usize) -> Self {
        let mut manifest_roots: Vec<String> = roots
            .into_iter()
            .map(|r| r.replace('\\', "/").trim_matches('/').to_string())
            .filter(|r| !r.is_empty() && r != ".")
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        manifest_roots.sort_by(|a, b| {
            b.matches('/')
                .count()
                .cmp(&a.matches('/').count())
                .then(b.len().cmp(&a.len()))
                .then(a.cmp(b))
        });
        Self {
            manifest_roots,
            depth: depth.max(1),
        }
    }

    /// Build a resolver using only path-based source-root peeling (no manifest scan).
    #[must_use]
    pub fn path_only(depth: usize) -> Self {
        Self {
            manifest_roots: Vec::new(),
            depth: depth.max(1),
        }
    }

    /// Resolve a single path without cross-file common-package-prefix peeling.
    #[must_use]
    pub fn resolve_one(&self, path: &str) -> String {
        let norm = path.replace('\\', "/");
        for mr in &self.manifest_roots {
            if norm.len() > mr.len()
                && norm.starts_with(mr.as_str())
                && norm.as_bytes()[mr.len()] == b'/'
            {
                return mr.clone();
            }
        }
        module_block(&norm, self.depth)
    }

    /// Resolve a batch of repo-relative paths to:
    /// - `path_to_id`: maps each normalized path to its stable module ID
    /// - `display_names`: maps each unique module ID to its auto-disambiguated display label
    ///
    /// Root-level Java/Kotlin source roots (`src/main/java/...`, `src/test/java/...`, etc.) also
    /// peel their longest common package prefix across sibling files so single-project Java repos
    /// surface real packages (`billing`, `orders`) instead of collapsing to `src` or `com/example`.
    #[must_use]
    pub fn resolve_all(
        &self,
        paths: &[String],
    ) -> (HashMap<String, String>, HashMap<String, String>) {
        let mut path_to_id: HashMap<String, String> = HashMap::with_capacity(paths.len());
        // root_java_prefix -> list of (norm_path, remaining_dir_segments_after_source_root)
        let mut java_groups: HashMap<String, Vec<(String, Vec<String>)>> = HashMap::new();

        for raw in paths {
            let norm = raw.replace('\\', "/");
            if let Some(mr) = self.manifest_roots.iter().find(|mr| {
                norm.len() > mr.len()
                    && norm.starts_with(mr.as_str())
                    && norm.as_bytes()[mr.len()] == b'/'
            }) {
                path_to_id.insert(norm, mr.clone());
                continue;
            }

            let parts: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
            let dirs = &parts[..parts.len().saturating_sub(1)];
            if dirs.is_empty() {
                path_to_id.insert(norm, ".".into());
                continue;
            }

            if let Some((idx, len)) = find_submodule_source_root(dirs) {
                if idx == 0 {
                    let src_root = dirs[..len].join("/");
                    let rest: Vec<String> = dirs[len..].iter().map(|s| (*s).to_string()).collect();
                    java_groups.entry(src_root).or_default().push((norm, rest));
                    continue;
                }
                let id = dirs[..idx].join("/");
                path_to_id.insert(norm, id);
                continue;
            }

            let id = dirs[..self.depth.min(dirs.len())].join("/");
            path_to_id.insert(norm, id);
        }

        // Pass 2: peel longest common package prefix inside each root-level Java/Kotlin source root.
        for (src_root, items) in java_groups {
            let common_len = longest_common_prefix_len(&items);
            for (norm, rest) in items {
                let id = if rest.len() > common_len {
                    format!("{src_root}/{}", rest[..common_len + 1].join("/"))
                } else if !rest.is_empty() {
                    format!("{src_root}/{}", rest.join("/"))
                } else {
                    src_root.clone()
                };
                path_to_id.insert(norm, id);
            }
        }

        let display_names = disambiguate_display_names(path_to_id.values().cloned());
        (path_to_id, display_names)
    }
}

fn longest_common_prefix_len(items: &[(String, Vec<String>)]) -> usize {
    let Some((_, first)) = items.first() else {
        return 0;
    };
    if items.len() == 1 {
        // With a single package tree like `com/example/billing`, peel down to the leaf package.
        return first.len().saturating_sub(1);
    }
    let mut len = first.len();
    for (_, segs) in &items[1..] {
        let mut matched = 0;
        while matched < len && matched < segs.len() && first[matched] == segs[matched] {
            matched += 1;
        }
        len = matched;
        if len == 0 {
            break;
        }
    }
    len
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_project_workspace_peels_src_and_disambiguates() {
        let resolver =
            ModuleResolver::from_manifest_roots(vec!["libs/alpha".into(), "libs/beta".into()], 2);
        let paths = vec![
            "libs/alpha/src/index.ts".into(),
            "libs/alpha/src/util.ts".into(),
            "libs/beta/src/index.ts".into(),
        ];
        let (map, labels) = resolver.resolve_all(&paths);
        assert_eq!(map["libs/alpha/src/index.ts"], "libs/alpha");
        assert_eq!(map["libs/beta/src/index.ts"], "libs/beta");
        assert_eq!(labels["libs/alpha"], "alpha");
        assert_eq!(labels["libs/beta"], "beta");
    }

    #[test]
    fn single_project_java_peels_source_root_and_common_package() {
        let resolver = ModuleResolver::path_only(2);
        let paths = vec![
            "src/main/java/com/example/billing/BillingService.java".into(),
            "src/main/java/com/example/billing/repo/InvoiceRepo.java".into(),
            "src/main/java/com/example/orders/OrderService.java".into(),
        ];
        let (map, labels) = resolver.resolve_all(&paths);
        let billing_id = &map["src/main/java/com/example/billing/BillingService.java"];
        let billing_repo_id = &map["src/main/java/com/example/billing/repo/InvoiceRepo.java"];
        let orders_id = &map["src/main/java/com/example/orders/OrderService.java"];
        assert_eq!(billing_id, billing_repo_id);
        assert_ne!(billing_id, orders_id);
        assert_eq!(labels[billing_id], "billing");
        assert_eq!(labels[orders_id], "orders");
    }

    #[test]
    fn multi_module_java_resolves_to_module_names_not_src() {
        let resolver = ModuleResolver::path_only(2);
        let paths = vec![
            "billing/src/main/java/com/example/billing/BillingService.java".into(),
            "orders/src/main/java/com/example/orders/OrderService.java".into(),
        ];
        let (map, labels) = resolver.resolve_all(&paths);
        assert_eq!(
            map["billing/src/main/java/com/example/billing/BillingService.java"],
            "billing"
        );
        assert_eq!(
            map["orders/src/main/java/com/example/orders/OrderService.java"],
            "orders"
        );
        assert_eq!(labels["billing"], "billing");
        assert_eq!(labels["orders"], "orders");
    }

    #[test]
    fn colliding_leaf_names_are_disambiguated() {
        let labels = disambiguate_display_names(vec![
            "foo/src".into(),
            "bar/src".into(),
            "a/core".into(),
            "b/core".into(),
            "unique/worker".into(),
        ]);
        assert_eq!(labels["foo/src"], "foo/src");
        assert_eq!(labels["bar/src"], "bar/src");
        assert_eq!(labels["a/core"], "a/core");
        assert_eq!(labels["b/core"], "b/core");
        assert_eq!(labels["unique/worker"], "worker");
    }

    #[test]
    fn footnote_style_repo_has_no_colliding_bare_src_cards() {
        let resolver =
            ModuleResolver::from_manifest_roots(vec!["site".into(), "crates/code".into()], 2);
        let paths = vec![
            "src/app.rs".into(),
            "src/hook/workspace.rs".into(),
            "site/src/index.js".into(),
            "crates/code/src/lib.rs".into(),
        ];
        let (map, labels) = resolver.resolve_all(&paths);
        assert_eq!(map["src/app.rs"], "src");
        assert_eq!(map["src/hook/workspace.rs"], "src/hook");
        assert_eq!(map["site/src/index.js"], "site");
        assert_eq!(map["crates/code/src/lib.rs"], "crates/code");
        assert_eq!(labels["src"], "src");
        assert_eq!(labels["src/hook"], "hook");
        assert_eq!(labels["site"], "site");
        assert_eq!(labels["crates/code"], "code");
    }

    #[test]
    fn from_root_discovers_manifests_and_strips_module_info_source_root() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("billing/src/main/java/com/acme/billing")).unwrap();
        std::fs::write(dir.path().join("billing/pom.xml"), "<project/>").unwrap();
        std::fs::write(
            dir.path().join("billing/src/main/java/module-info.java"),
            "module billing {}",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("libs/alpha/src")).unwrap();
        std::fs::write(
            dir.path().join("libs/alpha/Cargo.toml"),
            "[package]\nname = \"alpha\"\n",
        )
        .unwrap();

        let resolver = ModuleResolver::from_root(dir.path(), 2);
        assert_eq!(
            resolver.resolve_one("billing/src/main/java/com/acme/billing/App.java"),
            "billing"
        );
        assert_eq!(resolver.resolve_one("libs/alpha/src/lib.rs"), "libs/alpha");
    }

    #[test]
    fn module_block_keeps_src_submodules_intact() {
        assert_eq!(module_block("src/lib/util.rs", 2), "src/lib");
        assert_eq!(module_block("src/app/routes.rs", 2), "src/app");
        assert_eq!(module_block("src/app.rs", 2), "src");
        assert_eq!(module_block("site/src/index.js", 2), "site");
        assert_eq!(module_block("app/src/main.rs", 2), "app");
        assert_eq!(module_block("build.rs", 2), ".");
    }

    #[test]
    fn from_root_keeps_app_and_lib_packages_separate() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("packages/app/src")).unwrap();
        std::fs::write(
            dir.path().join("packages/app/package.json"),
            r#"{"name":"@acme/app"}"#,
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("packages/lib/src")).unwrap();
        std::fs::write(
            dir.path().join("packages/lib/package.json"),
            r#"{"name":"@acme/lib"}"#,
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("app/src")).unwrap();
        std::fs::write(
            dir.path().join("app/package.json"),
            r#"{"name":"root-app"}"#,
        )
        .unwrap();

        let resolver = ModuleResolver::from_root(dir.path(), 2);
        let paths = vec![
            "packages/app/src/index.ts".into(),
            "packages/lib/src/index.ts".into(),
            "app/src/main.ts".into(),
        ];
        let (map, labels) = resolver.resolve_all(&paths);
        assert_eq!(map["packages/app/src/index.ts"], "packages/app");
        assert_eq!(map["packages/lib/src/index.ts"], "packages/lib");
        assert_eq!(map["app/src/main.ts"], "app");
        assert_ne!(
            resolver.resolve_one("packages/app/src/index.ts"),
            resolver.resolve_one("packages/lib/src/index.ts")
        );
        assert_eq!(labels["packages/app"], "packages/app");
        assert_eq!(labels["packages/lib"], "lib");
        assert_eq!(labels["app"], "app");
    }

    #[test]
    fn from_root_does_not_strip_source_root_when_other_manifest_coexists_with_module_info() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("services/app")).unwrap();
        std::fs::write(
            dir.path().join("services/app/module-info.java"),
            "module app {}",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("services/app/Cargo.toml"),
            "[package]\nname = \"app\"\n",
        )
        .unwrap();

        let resolver = ModuleResolver::from_root(dir.path(), 2);
        assert_eq!(
            resolver.resolve_one("services/app/src/main.rs"),
            "services/app"
        );
    }

    #[test]
    fn import_cycle_between_packages_app_and_lib_stays_distinct() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("packages/app")).unwrap();
        std::fs::write(
            dir.path().join("packages/app/package.json"),
            r#"{"name":"@acme/app"}"#,
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("packages/lib")).unwrap();
        std::fs::write(
            dir.path().join("packages/lib/package.json"),
            r#"{"name":"@acme/lib"}"#,
        )
        .unwrap();

        let resolver = ModuleResolver::from_root(dir.path(), 2);
        let edges = [
            ("packages/app/index.ts", "packages/lib/index.ts"),
            ("packages/lib/index.ts", "packages/app/index.ts"),
        ];
        let mut cross_module_edges = BTreeSet::new();
        for (src, dst) in edges {
            let from = resolver.resolve_one(src);
            let to = resolver.resolve_one(dst);
            if from != to {
                cross_module_edges.insert((from, to));
            }
        }
        assert_eq!(
            cross_module_edges,
            BTreeSet::from([
                ("packages/app".to_string(), "packages/lib".to_string()),
                ("packages/lib".to_string(), "packages/app".to_string()),
            ])
        );
    }
}
