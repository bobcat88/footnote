//! Manifest and lockfile parsers for `footnote stack`, and the scan that runs them. Reads files only; nothing is stored.

use super::{Lib, Libs, add, validate_package_name};
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

const SKIP: &[&str] = &[
    "target",
    "node_modules",
    "dist",
    "build",
    "vendor",
    "venv",
    "__pycache__",
];

#[expect(clippy::expect_used, reason = "static regex literal is infallible")]
fn version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"\bversion\s*=\s*"([^"]*)""#).expect("valid version regex"))
}

#[expect(clippy::expect_used, reason = "static regex literal is infallible")]
fn package_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"\bpackage\s*=\s*"([^"]*)""#).expect("valid package regex"))
}

#[expect(clippy::expect_used, reason = "static regex literal is infallible")]
fn path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"\bpath\s*="#).expect("valid path regex"))
}

/// Strip a trailing TOML `#` comment outside quotes.
fn strip_toml_comment(line: &str) -> &str {
    let (mut in_double, mut in_single, mut escape) = (false, false, false);
    for (i, ch) in line.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return line[..i].trim_end(),
                _ => {}
            }
        }
    }
    line
}

#[expect(clippy::expect_used, reason = "static regex literal is infallible")]
fn string_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#""([^"]+)""#).expect("valid quoted-string regex"))
}

/// `name`'s version: the one lockfile entry when there is exactly one, else the declared requirement (pinned when it is `=x`).
fn pin(
    lock: &HashMap<String, Vec<String>>,
    name: &str,
    spec: Option<&str>,
) -> (Option<String>, bool) {
    if let Some([v]) = lock.get(name).map(Vec::as_slice) {
        return (Some(v.clone()), true);
    }
    let Some(s) = spec.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, false);
    };
    match s.strip_prefix("==").or_else(|| s.strip_prefix('=')) {
        Some(v) if !v.contains(['*', ',', ' ']) => (Some(v.trim().into()), true),
        _ => (Some(s.into()), false),
    }
}

/// `[[package]]` blocks of Cargo.lock, poetry.lock and uv.lock: name -> versions.
pub(super) fn toml_lock(text: &str, lock: &mut HashMap<String, Vec<String>>, py: bool) {
    let (mut name, mut version) = (None, None);
    let mut flush = |n: &mut Option<String>, v: &mut Option<String>| {
        if let (Some(n), Some(v)) = (n.take(), v.take()) {
            let n = if py { py_name(&n) } else { n };
            let e = lock.entry(n).or_default();
            if !e.contains(&v) {
                e.push(v);
            }
        }
    };
    let mut in_package = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == "[[package]]" {
            flush(&mut name, &mut version);
            in_package = true;
        } else if trimmed.starts_with('[') {
            flush(&mut name, &mut version);
            in_package = false;
        } else if !in_package {
            continue;
        } else if let Some(v) = line.strip_prefix("name = ") {
            name = Some(v.trim().trim_matches('"').into());
        } else if let Some(v) = line.strip_prefix("version = ") {
            version = Some(v.trim().trim_matches('"').into());
        }
    }
    flush(&mut name, &mut version);
}

fn quoted(s: &str) -> Option<&str> {
    let a = s.find('"')? + 1;
    Some(&s[a..a + s[a..].find('"')?])
}

/// Dependencies of one Cargo.toml: `[dependencies]`-style sections (any prefix: dev-, build-, workspace., target.*) in the
/// short form, the inline-table form and the `[dependencies.name]` table form. Path-only dependencies are the project's own.
pub(super) fn cargo_manifest(text: &str, lock: &HashMap<String, Vec<String>>, libs: &mut Libs) {
    let version_re = version_re();
    let package_re = package_re();
    let path_re = path_re();
    let mut section = String::new();
    // Table form: name, version, package, is a path dependency.
    let mut table: Option<(String, Option<String>, Option<String>, bool)> = None;
    let emit = |name: &str, spec: Option<&str>, libs: &mut Libs| {
        let (version, exact) = pin(lock, name, spec);
        add(libs, Lib::new("cargo", name, version, exact, "manifest"));
    };
    let flush = |t: &mut Option<(String, Option<String>, Option<String>, bool)>,
                 libs: &mut Libs| {
        if let Some((name, ver, pkg, path)) = t.take()
            && !(path && ver.is_none())
        {
            emit(pkg.as_deref().unwrap_or(&name), ver.as_deref(), libs);
        }
    };
    for line in text
        .lines()
        .map(strip_toml_comment)
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        if let Some(h) = line.strip_prefix('[') {
            flush(&mut table, libs);
            section = h.trim_end_matches(']').trim_matches('[').to_string();
            let mut parts = section.rsplitn(2, '.');
            let (last, before) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            if before.ends_with("dependencies") {
                table = Some((last.trim_matches('"').into(), None, None, false));
            }
            continue;
        }
        if let Some(t) = table.as_mut() {
            if let Some((k, v)) = line.split_once('=') {
                match k.trim() {
                    "version" => t.1 = quoted(v).map(String::from),
                    "package" => t.2 = quoted(v).map(String::from),
                    "path" => t.3 = true,
                    _ => {}
                }
            }
            continue;
        }
        let last = section.rsplit('.').next().unwrap_or("");
        if !last.ends_with("dependencies") {
            continue;
        }
        let Some((key, v)) = line.split_once('=') else {
            continue;
        };
        let raw_key = key.trim();
        let (name, subkey) =
            if raw_key.starts_with('"') && raw_key.ends_with('"') && raw_key.len() >= 2 {
                (&raw_key[1..raw_key.len() - 1], None)
            } else if let Some((inner, rest)) =
                raw_key.strip_prefix('"').and_then(|s| s.split_once('"'))
            {
                (inner, rest.trim_start().strip_prefix('.').map(|s| s.trim()))
            } else if let Some((n, rest)) = raw_key.split_once('.') {
                (n.trim(), Some(rest.trim()))
            } else {
                (raw_key, None)
            };
        if name.is_empty() {
            continue;
        }
        if let Some(sub) = subkey {
            match sub {
                "version" => {
                    if let Some(spec) = quoted(v) {
                        emit(name, Some(spec), libs);
                    }
                }
                "workspace" => emit(name, None, libs),
                "path" | "features" | "optional" | "default-features" | "package" | "git"
                | "branch" | "tag" | "rev" | "registry" => {}
                _ => {}
            }
            continue;
        }
        if v.trim_start().starts_with('{') {
            let ver = version_re.captures(v).map(|c| c[1].to_string());
            if path_re.is_match(v) && ver.is_none() {
                continue;
            }
            let pkg = package_re.captures(v).map(|c| c[1].to_string());
            emit(pkg.as_deref().unwrap_or(name), ver.as_deref(), libs);
        } else if let Some(spec) = quoted(v) {
            emit(name, Some(spec), libs);
        } else {
            emit(name, None, libs); // `name.workspace = true`
        }
    }
    flush(&mut table, libs);
}

fn py_name(n: &str) -> String {
    n.to_lowercase().replace(['_', '.'], "-")
}

/// One PEP 508 requirement (`requests[socks]>=2.0 ; python_version<"4"`): name and its version requirement.
pub(super) fn py_requirement(line: &str, lock: &HashMap<String, Vec<String>>, libs: &mut Libs) {
    let line = line
        .split(';')
        .next()
        .unwrap_or("")
        .split(" #")
        .next()
        .unwrap_or("")
        .trim();
    let end = line
        .find(|c: char| !(c.is_ascii_alphanumeric() || "_.-".contains(c)))
        .unwrap_or(line.len());
    let (raw_name, rest) = line.split_at(end);
    if raw_name.is_empty() || line.contains("://") || line.contains(" @ ") {
        return; // a URL or VCS requirement: no registry name to document
    }
    if validate_package_name("pypi", raw_name).is_err() {
        return;
    }
    let mut rest = rest.trim_start();
    if let Some(after_open) = rest.strip_prefix('[') {
        let Some((_, after_close)) = after_open.split_once(']') else {
            return;
        };
        rest = after_close.trim_start();
    }
    let rest = rest.trim();
    if !rest.is_empty() && !rest.starts_with(['=', '!', '<', '>', '~']) {
        return;
    }
    let name = py_name(raw_name);
    let (version, exact) = pin(lock, &name, Some(rest));
    add(libs, Lib::new("pypi", &name, version, exact, "manifest"));
}

pub(super) fn pyproject(text: &str, lock: &HashMap<String, Vec<String>>, libs: &mut Libs) {
    let (mut section, mut in_array) = (String::new(), false);
    let string_re = string_re();
    let version_re = version_re();
    for line in text
        .lines()
        .map(strip_toml_comment)
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        if in_array {
            for c in string_re.captures_iter(line.split(']').next().unwrap_or("")) {
                py_requirement(&c[1], lock, libs);
            }
            in_array = !line.contains(']');
        } else if line.starts_with('[') {
            section = line.trim_matches(['[', ']']).to_string();
        } else if section == "project"
            && let Some(rest) = line
                .strip_prefix("dependencies")
                .and_then(|r| r.trim_start().strip_prefix('='))
        {
            for c in string_re.captures_iter(rest.split(']').next().unwrap_or("")) {
                py_requirement(&c[1], lock, libs);
            }
            in_array = !rest.contains(']');
        } else if section.starts_with("tool.poetry")
            && section.ends_with("dependencies")
            && let Some((k, v)) = line.split_once('=')
            && k.trim() != "python"
        {
            let raw_name = k.trim().trim_matches('"');
            if validate_package_name("pypi", raw_name).is_err() {
                continue;
            }
            let name = py_name(raw_name);
            let spec = if v.trim_start().starts_with('{') {
                version_re.captures(v).map(|c| c[1].to_string())
            } else {
                quoted(v).map(String::from)
            };
            let (version, exact) = pin(lock, &name, spec.as_deref());
            add(libs, Lib::new("pypi", &name, version, exact, "manifest"));
        }
    }
}

pub(super) fn go_mod(text: &str, libs: &mut Libs) {
    let mut block = false;
    for line in text.lines().map(str::trim) {
        let spec = if block {
            if line.starts_with(')') {
                block = false;
                continue;
            }
            line
        } else if let Some(r) = line.strip_prefix("require") {
            let r = r.trim();
            if r.starts_with('(') {
                block = true;
                continue;
            }
            r
        } else {
            continue;
        };
        if spec.is_empty() || spec.starts_with("//") || spec.contains("// indirect") {
            continue;
        }
        let mut w = spec.split_whitespace();
        if let (Some(name), Some(v)) = (w.next(), w.next()) {
            add(libs, Lib::new("go", name, Some(v.into()), true, "manifest"));
        }
    }
}

pub(super) fn package_json(text: &str, lock: Option<&Value>, libs: &mut Libs) {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return;
    };
    for kind in ["dependencies", "devDependencies", "optionalDependencies"] {
        for (name, spec) in v[kind].as_object().into_iter().flatten() {
            let spec = spec.as_str().unwrap_or("");
            if ["file:", "link:", "workspace:"]
                .iter()
                .any(|p| spec.starts_with(p))
            {
                continue; // the project's own packages
            }
            let locked = lock.and_then(|l| {
                l["packages"][format!("node_modules/{name}")]["version"]
                    .as_str()
                    .or_else(|| l["dependencies"][name]["version"].as_str())
            });
            let (version, exact) = match locked {
                Some(v) => (Some(v.to_string()), true),
                None => (Some(spec.to_string()).filter(|s| !s.is_empty()), false),
            };
            add(libs, Lib::new("npm", name, version, exact, "manifest"));
        }
    }
}

pub(super) fn read(path: &Path) -> Option<String> {
    let bytes = footnote_core::bounded_read(path).ok()?;
    String::from_utf8(bytes).ok()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LockMode {
    WithVersions,
    #[cfg(all(feature = "library", feature = "memory"))]
    NamesOnly,
}

/// Every library the manifests and lockfiles under `root` declare (depth 5; dependency and build folders skipped).
pub(super) fn from_manifests(root: &Path) -> Libs {
    from_manifests_with(root, LockMode::WithVersions)
}

pub(super) fn from_manifests_with(root: &Path, mode: LockMode) -> Libs {
    let read_locks = mode == LockMode::WithVersions;
    let walk = walkdir::WalkDir::new(root)
        .max_depth(5)
        .into_iter()
        .filter_entry(|e| {
            let n = e.file_name().to_string_lossy();
            e.depth() == 0
                || !(e.file_type().is_dir() && (n.starts_with('.') || SKIP.contains(&n.as_ref())))
        });
    let (mut cargo_lock, mut py_lock) = (HashMap::new(), HashMap::new());
    let mut npm_lock: Option<Value> = None;
    let mut manifests = Vec::new();
    for e in walk.flatten().filter(|e| e.file_type().is_file()) {
        let name = e.file_name().to_string_lossy().to_string();
        if ["Cargo.lock", "poetry.lock", "uv.lock", "package-lock.json"].contains(&name.as_str()) {
            if read_locks && let Some(text) = read(e.path()) {
                match name.as_str() {
                    "Cargo.lock" => toml_lock(&text, &mut cargo_lock, false),
                    "package-lock.json" if npm_lock.is_none() => {
                        npm_lock = serde_json::from_str(&text).ok()
                    }
                    "package-lock.json" => {}
                    _ => toml_lock(&text, &mut py_lock, true),
                }
            }
            continue;
        }
        if ["Cargo.toml", "package.json", "pyproject.toml", "go.mod"].contains(&name.as_str())
            || (name.starts_with("requirements") && name.ends_with(".txt"))
        {
            manifests.push((name, e.path().to_path_buf()));
        }
    }
    let mut libs = Libs::new();
    for (name, path) in manifests {
        let Some(text) = read(&path) else { continue };
        match name.as_str() {
            "Cargo.toml" => cargo_manifest(&text, &cargo_lock, &mut libs),
            "package.json" => package_json(&text, npm_lock.as_ref(), &mut libs),
            "pyproject.toml" => pyproject(&text, &py_lock, &mut libs),
            "go.mod" => go_mod(&text, &mut libs),
            _ => {
                for l in text.lines().map(str::trim) {
                    if !l.is_empty() && !l.starts_with(['#', '-']) {
                        py_requirement(l, &py_lock, &mut libs);
                    }
                }
            }
        }
    }
    libs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_lock_ignores_subtables_and_trailing_tables() {
        let text = concat!(
            "name = \"preamble\"\n",
            "version = \"0.0.0\"\n",
            "[[package]]\n",
            "name = \"serde\"\n",
            "version = \"1.0.210\"\n",
            "[package.metadata]\n",
            "name = \"wrong\"\n",
            "version = \"9.9.9\"\n",
            "[[package]]\n",
            "name = \"anyhow\"\n",
            "version = \"1.0.86\"\n",
            "[metadata]\n",
            "name = \"trailing\"\n",
            "version = \"0.0.1\"\n",
        );
        let mut lock = HashMap::new();
        toml_lock(text, &mut lock, false);
        assert_eq!(lock.get("serde"), Some(&vec!["1.0.210".to_string()]));
        assert_eq!(lock.get("anyhow"), Some(&vec!["1.0.86".to_string()]));
        assert!(!lock.contains_key("preamble"));
        assert!(!lock.contains_key("wrong"));
        assert!(!lock.contains_key("trailing"));
    }
}
