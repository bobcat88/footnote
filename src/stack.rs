//! `footnote stack` (#304): which libraries a project uses. Manifests and lockfiles first; when a project has none, the
//! imports in its source (Footnote Code's parser); when that finds nothing, one short question instead of a guess. The
//! result is recorded in Footnote Memory as proof of the selection, and a re-run reports only what changed. Reads files
//! only: no network. When the stack came only from imports it suggests the missing dependency file; `footnote stack write`
//! creates it only with `--yes` and never overwrites one (#305).
use anyhow::{Result, bail};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::OnceLock;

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

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Lib {
    /// `cargo`, `npm`, `pypi` or `go`.
    pub(crate) eco: String,
    pub(crate) name: String,
    pub(crate) version: Option<String>,
    /// True when the version is pinned (a lockfile, `==`, `=`, go.mod), false when it is only the declared range.
    pub(crate) exact: bool,
    /// Where the evidence came from: `manifest`, `import` or `user`.
    pub(crate) source: String,
}

type Libs = BTreeMap<(String, String), Lib>;

const SKIP: &[&str] = &[
    "target",
    "node_modules",
    "dist",
    "build",
    "vendor",
    "venv",
    "__pycache__",
];
const MAX_FILE: u64 = 16 << 20;
const QUESTION: &str = "What is this project: which language (Rust, Python, JavaScript or TypeScript, Go) and is it a web app, a command-line tool or a desktop app?";

impl Lib {
    fn new(eco: &str, name: &str, version: Option<String>, exact: bool, source: &str) -> Lib {
        Lib {
            eco: eco.into(),
            name: name.into(),
            version,
            exact,
            source: source.into(),
        }
    }
    fn json(&self) -> Value {
        json!({"name": self.name, "version": self.version, "exact": self.exact, "ecosystem": self.eco, "source": self.source})
    }
}

fn is_valid_npm_part(part: &str) -> bool {
    !part.is_empty()
        && !part.starts_with('.')
        && !part.ends_with('.')
        && !part.contains("..")
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
}

pub(crate) fn validate_package_name(eco: &str, name: &str) -> std::result::Result<(), String> {
    if name.is_empty() {
        return Err(format!("empty {eco} package name"));
    }
    if name
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '?' | '#' | '\\' | '%'))
    {
        return Err(format!("invalid character in {eco} package name `{name}`"));
    }
    match eco {
        "cargo" => {
            if name.len() <= 256
                && name
                    .bytes()
                    .next()
                    .is_some_and(|b| b.is_ascii_alphanumeric())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            {
                Ok(())
            } else {
                Err(format!("invalid cargo package name `{name}`"))
            }
        }
        "pypi" => {
            if name.len() <= 256
                && !name.contains("..")
                && name
                    .bytes()
                    .next()
                    .is_some_and(|b| b.is_ascii_alphanumeric())
                && name
                    .bytes()
                    .last()
                    .is_some_and(|b| b.is_ascii_alphanumeric())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            {
                Ok(())
            } else {
                Err(format!("invalid pypi package name `{name}`"))
            }
        }
        "npm" => {
            let valid = if name.len() > 214 {
                false
            } else if let Some(rest) = name.strip_prefix('@') {
                rest.split_once('/').is_some_and(|(scope, pkg)| {
                    !pkg.contains('/') && is_valid_npm_part(scope) && is_valid_npm_part(pkg)
                })
            } else {
                !name.contains('/') && is_valid_npm_part(name)
            };
            if valid {
                Ok(())
            } else {
                Err(format!("invalid npm package name `{name}`"))
            }
        }
        "go" => {
            let valid = name.len() <= 512
                && !name.starts_with('/')
                && !name.ends_with('/')
                && name.split('/').all(|seg| {
                    !seg.is_empty()
                        && !seg.starts_with('.')
                        && !seg.ends_with('.')
                        && !seg.starts_with('-')
                        && !seg.contains("..")
                        && seg.bytes().all(|b| {
                            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-')
                        })
                });
            if valid {
                Ok(())
            } else {
                Err(format!("invalid go module path `{name}`"))
            }
        }
        other => Err(format!("unsupported ecosystem `{other}`")),
    }
}

pub(crate) fn validate_exact_version(eco: &str, version: &str) -> std::result::Result<(), String> {
    if version.is_empty() || version.len() > 128 {
        return Err(format!("invalid {eco} version `{version}`"));
    }
    if version.chars().any(|c| {
        c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | '%' | '@')
    }) || version.starts_with('.')
        || version.ends_with('.')
        || version.contains("..")
        || !version
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
    {
        return Err(format!("invalid {eco} version `{version}`"));
    }
    let valid = match eco {
        "pypi" => version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-' | b'!')),
        "cargo" | "npm" | "go" => version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-')),
        other => return Err(format!("unsupported ecosystem `{other}`")),
    };
    if valid {
        Ok(())
    } else {
        Err(format!("invalid {eco} version `{version}`"))
    }
}

fn validate_declared_version(eco: &str, version: &str) -> std::result::Result<(), String> {
    if version.is_empty() || version.len() > 128 {
        return Err(format!("invalid {eco} version requirement `{version}`"));
    }
    if version.chars().any(|c| {
        c.is_control()
            || (c.is_whitespace() && c != ' ')
            || matches!(c, '/' | '\\' | '?' | '#' | '%' | '@')
    }) || version.contains("..")
    {
        return Err(format!("invalid {eco} version requirement `{version}`"));
    }
    match eco {
        "go" => validate_exact_version("go", version),
        "cargo" | "pypi" | "npm" => {
            let valid = version.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'.' | b'_'
                            | b'+'
                            | b'-'
                            | b'^'
                            | b'~'
                            | b'<'
                            | b'>'
                            | b'='
                            | b'!'
                            | b'*'
                            | b','
                            | b'|'
                            | b' '
                    )
            });
            if valid {
                Ok(())
            } else {
                Err(format!("invalid {eco} version requirement `{version}`"))
            }
        }
        other => Err(format!("unsupported ecosystem `{other}`")),
    }
}

pub(crate) fn validate_lib(lib: &Lib) -> std::result::Result<(), String> {
    validate_package_name(&lib.eco, &lib.name)?;
    if let Some(v) = lib.version.as_deref() {
        if lib.exact {
            validate_exact_version(&lib.eco, v)?;
        } else if !v.is_empty() {
            validate_declared_version(&lib.eco, v)?;
        }
    }
    Ok(())
}

fn add(libs: &mut Libs, l: Lib) {
    if validate_lib(&l).is_err() {
        return;
    }
    use std::collections::btree_map::Entry;
    match libs.entry((l.eco.clone(), l.name.clone())) {
        Entry::Vacant(e) => {
            e.insert(l);
        }
        Entry::Occupied(mut e) => {
            let slot = e.get_mut();
            if slot.version.is_none() || (!slot.exact && l.exact) {
                *slot = l;
            }
        }
    }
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
fn toml_lock(text: &str, lock: &mut HashMap<String, Vec<String>>, py: bool) {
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
    for line in text.lines() {
        if line.starts_with("[[package]]") {
            flush(&mut name, &mut version);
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
fn cargo_manifest(text: &str, lock: &HashMap<String, Vec<String>>, libs: &mut Libs) {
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
fn py_requirement(line: &str, lock: &HashMap<String, Vec<String>>, libs: &mut Libs) {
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

fn pyproject(text: &str, lock: &HashMap<String, Vec<String>>, libs: &mut Libs) {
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

fn go_mod(text: &str, libs: &mut Libs) {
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

fn package_json(text: &str, lock: Option<&Value>, libs: &mut Libs) {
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

fn read(path: &Path) -> Option<String> {
    std::fs::metadata(path)
        .ok()
        .filter(|m| m.len() <= MAX_FILE)?;
    std::fs::read_to_string(path).ok()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LockMode {
    WithVersions,
    #[cfg(all(feature = "library", feature = "memory"))]
    NamesOnly,
}

/// Every library the manifests and lockfiles under `root` declare (depth 5; dependency and build folders skipped).
fn from_manifests(root: &Path) -> Libs {
    from_manifests_with(root, LockMode::WithVersions)
}

fn from_manifests_with(root: &Path, mode: LockMode) -> Libs {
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

fn from_imports(root: &Path) -> Libs {
    let mut libs = Libs::new();
    for (lang, pkg) in footnote_code::imports(root) {
        let (eco, name) = match lang {
            "rust" => ("cargo", pkg),
            "python" => ("pypi", footnote_code::pypi_name(&pkg)),
            "go" => ("go", pkg),
            _ => ("npm", pkg),
        };
        add(&mut libs, Lib::new(eco, &name, None, false, "import"));
    }
    libs
}

/// The libraries as they stand: manifests, else imports, plus what the user told (`--library eco:name[@version]`).
fn detect(root: &Path, user: &[String]) -> Result<Libs> {
    let mut libs = from_manifests(root);
    if libs.is_empty() {
        libs = from_imports(root);
    }
    for u in user {
        let Some((eco, rest)) = u
            .split_once(':')
            .filter(|(e, r)| ["cargo", "npm", "pypi", "go"].contains(e) && !r.is_empty())
        else {
            bail!(
                "--library takes <ecosystem>:<name>[@version] with ecosystem cargo, npm, pypi or go, not {u:?}"
            );
        };
        // A scoped npm name starts with `@`; the version follows the last one.
        let (name, version) = match rest.rfind('@').filter(|&i| i > 0) {
            Some(i) => (&rest[..i], Some(rest[i + 1..].to_string())),
            None => (rest, None),
        };
        let exact = version.is_some();
        let lib = Lib::new(eco, name, version, exact, "user");
        if let Err(reason) = validate_lib(&lib) {
            bail!("invalid --library {u:?}: {reason}");
        }
        libs.insert((eco.into(), name.into()), lib);
    }
    Ok(libs)
}

#[cfg(any(feature = "memory", test))]
fn describe(l: &Lib) -> String {
    format!(
        "{} | {} | {} | {} | {}",
        l.eco,
        l.name,
        l.version.as_deref().unwrap_or("-"),
        if l.exact { "exact" } else { "declared" },
        l.source
    )
}

#[cfg(any(feature = "memory", test))]
fn parse_line(line: &str) -> Option<Lib> {
    let p: Vec<&str> = line.split(" | ").collect();
    let [eco, name, version, exact, source] = p[..] else {
        return None;
    };
    Some(Lib {
        eco: eco.into(),
        name: name.into(),
        version: (version != "-").then(|| version.into()),
        exact: exact == "exact",
        source: source.into(),
    })
}

#[cfg(feature = "memory")]
fn diff(before: &Libs, after: &Libs) -> Value {
    let added: Vec<Value> = after
        .iter()
        .filter(|(k, _)| !before.contains_key(*k))
        .map(|(_, l)| l.json())
        .collect();
    let removed: Vec<Value> = before
        .iter()
        .filter(|(k, _)| !after.contains_key(*k))
        .map(|(_, l)| l.json())
        .collect();
    let changed: Vec<Value> = after
        .iter()
        .filter_map(|(k, l)| {
            let b = before.get(k).filter(|b| b.version != l.version)?;
            Some(json!({"name": l.name, "ecosystem": l.eco, "from": b.version, "to": l.version, "exact": l.exact}))
        })
        .collect();
    json!({"added": added, "removed": removed, "changed": changed})
}

/// The recorded stack of this folder: the live memory chunk ids and the libraries their text holds.
#[cfg(feature = "memory")]
fn previous(c: &rusqlite::Connection, scope: &str, root: &str) -> Result<(Vec<i64>, Libs)> {
    let head = format!("Detected stack of {root} (part ");
    let scope_expr = footnote_search::store::MEMORY_SCOPE;
    let public_mem = footnote_search::store::PUBLIC_MEMORY;
    let mut q = c.prepare(&format!(
        "SELECT ch.id, ch.text FROM memories m JOIN sources s ON s.id=m.source_id JOIN chunks ch ON ch.source_id=s.id \
         WHERE {scope_expr}=?1 AND {public_mem} AND s.status='indexed' AND substr(ch.text,1,length(?2))=?2 ORDER BY ch.id",
    ))?;
    let rows = q.query_map(rusqlite::params![scope, head], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    let (mut ids, mut libs) = (vec![], Libs::new());
    for row in rows {
        let (id, text) = row?;
        ids.push(id);
        for l in text.lines().skip(1).filter_map(parse_line) {
            libs.insert((l.eco.clone(), l.name.clone()), l);
        }
    }
    Ok((ids, libs))
}

#[cfg(feature = "memory")]
fn partition_replacement(
    c: &rusqlite::Connection,
    old_ids: &[i64],
    items: &[Value],
) -> Result<(Vec<Value>, Vec<i64>)> {
    let mut old_by_text: HashMap<String, Vec<i64>> = HashMap::new();
    for &id in old_ids {
        let text: Option<String> = rusqlite::OptionalExtension::optional(c.query_row(
            "SELECT ch.text FROM chunks ch JOIN sources s ON s.id=ch.source_id JOIN memories m ON m.source_id=s.id \
             WHERE ch.id=?1 AND s.status='indexed' AND m.kind='fact'",
            [id],
            |r| r.get(0),
        ))?;
        if let Some(t) = text {
            old_by_text.entry(t).or_default().push(id);
        }
    }
    let mut to_remember = Vec::new();
    let mut kept = std::collections::HashSet::new();
    for item in items {
        let text = item["text"].as_str().unwrap_or_default();
        if let Some(&keep_id) = old_by_text.get(text).and_then(|ids| ids.last()) {
            kept.insert(keep_id);
        } else {
            to_remember.push(item.clone());
        }
    }
    let to_forget = old_ids
        .iter()
        .copied()
        .filter(|id| !kept.contains(id))
        .collect();
    Ok((to_remember, to_forget))
}

#[cfg(feature = "memory")]
fn replace_stack(
    db: &Path,
    root_s: &str,
    scope: &str,
    libs: &Libs,
    old_ids: &[i64],
    today: &str,
) -> Result<()> {
    let mut c = crate::app::open(db, true)?;
    let items = memory_items(root_s, scope, libs, today);
    let (to_remember, to_forget) = partition_replacement(&c, old_ids, &items)?;
    let report = if to_remember.is_empty() {
        None
    } else {
        let report = crate::memory::remember(&mut c, &json!(to_remember), &[], "cli")?;
        if report["stored"].as_array().map_or(0, Vec::len) < to_remember.len() {
            bail!("could not store updated stack memory; previous entries were kept");
        }
        Some(report)
    };
    for id in to_forget {
        crate::memory::forget(&mut c, id)?;
    }
    if let Some(report) = report {
        crate::activity::log_save(db, &report);
    }
    Ok(())
}

/// Memory texts of at most 2000 characters each: the header names the folder, one line per library.
#[cfg(feature = "memory")]
fn memory_items(root: &str, scope: &str, libs: &Libs, today: &str) -> Vec<Value> {
    let lines: Vec<String> = libs.values().map(describe).collect();
    let mut parts: Vec<String> = vec![];
    for line in lines {
        match parts.last_mut() {
            Some(p) if p.len() + line.len() < 1800 => {
                p.push('\n');
                p.push_str(&line);
            }
            _ => parts.push(line),
        }
    }
    let n = parts.len();
    parts
        .iter()
        .enumerate()
        .map(|(i, body)| {
            json!({"text": format!("Detected stack of {root} (part {}/{n})\n{body}", i + 1), "kind": "fact", "scope": scope, "observed_at": today})
        })
        .collect()
}

/// The version of an installed package, found on disk without the network: `node_modules/<name>/package.json`, or a
/// `<name>-<version>.dist-info` folder in the project's virtualenv. Unknown is `None` (the file stays unpinned).
fn installed(root: &Path, eco: &str, name: &str) -> Option<String> {
    if eco == "npm" {
        let text = read(&root.join("node_modules").join(name).join("package.json"))?;
        let v: Value = serde_json::from_str(&text).ok()?;
        return v["version"].as_str().map(String::from);
    }
    let prefix = format!("{}-", name.replace('-', "_"));
    for venv in [".venv", "venv"] {
        let lib = root.join(venv).join("lib");
        let sites = std::iter::once(root.join(venv).join("Lib").join("site-packages")).chain(
            std::fs::read_dir(lib)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path().join("site-packages")),
        );
        for site in sites {
            for e in std::fs::read_dir(site).into_iter().flatten().flatten() {
                let n = e
                    .file_name()
                    .to_string_lossy()
                    .to_lowercase()
                    .replace('-', "_");
                if let Some(v) = n
                    .strip_prefix(&prefix)
                    .and_then(|r| r.strip_suffix(".dist-info"))
                {
                    return Some(v.into());
                }
            }
        }
    }
    None
}

/// Folder name as a package name: lowercase letters, digits and `-`.
fn project_name(root: &Path) -> String {
    let n: String = root
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let n = n.trim_matches('-');
    if n.is_empty() { "app".into() } else { n.into() }
}

/// The dependency file a project found only through its imports lacks, one suggestion per ecosystem: the file, its proposed
/// content (null when Footnote cannot write one) and why it helps. Nothing is suggested when a manifest exists.
fn suggestions(root: &Path, libs: &Libs) -> Vec<Value> {
    if !libs.values().any(|l| l.source == "import") || libs.values().any(|l| l.source == "manifest")
    {
        return vec![];
    }
    let why = "A dependency file makes the project reproducible, lets a teammate or CI install the same libraries with one command, and lets Footnote read the exact versions to fetch the right docs.";
    let mut out = vec![];
    for eco in ["pypi", "npm", "go", "cargo"] {
        let names: Vec<&Lib> = libs.values().filter(|l| l.eco == eco).collect();
        if names.is_empty() {
            continue;
        }
        let (file, content, note) = match eco {
            "pypi" => (
                "requirements.txt",
                Some(
                    names
                        .iter()
                        .map(|l| match installed(root, eco, &l.name) {
                            Some(v) => format!("{}=={v}\n", l.name),
                            None => format!("{}\n", l.name),
                        })
                        .collect::<String>(),
                ),
                "Versions are unpinned unless the package is installed in a .venv; pin them with `pip freeze` once it works.",
            ),
            "npm" => {
                let deps: serde_json::Map<String, Value> = names
                    .iter()
                    .map(|l| {
                        let v =
                            installed(root, eco, &l.name).map_or("*".into(), |v| format!("^{v}"));
                        (l.name.clone(), Value::String(v))
                    })
                    .collect();
                let doc =
                    json!({"name": project_name(root), "private": true, "dependencies": deps});
                (
                    "package.json",
                    Some(serde_json::to_string_pretty(&doc).unwrap_or_default() + "\n"),
                    "`*` means any version; `npm install` fills in exact versions and writes a lockfile.",
                )
            }
            "go" => (
                "go.mod",
                Some(format!("module {}\n", project_name(root))),
                "Only the module line: run `go mod tidy` to add the required libraries with versions.",
            ),
            _ => (
                "Cargo.toml",
                None,
                "Footnote does not write Cargo.toml: it needs a package name, edition and targets. Run `cargo init`, then `cargo add <crate>`.",
            ),
        };
        out.push(json!({"ecosystem": eco, "file": file, "exists": root.join(file).exists(), "content": content,
            "reason": why, "note": note}));
    }
    out
}

/// `footnote stack write`: create the suggested dependency files. Without `yes` it only shows them; it never overwrites.
pub fn write(root: &Path, yes: bool) -> Result<Value> {
    let root = std::path::absolute(root)?;
    if !root.is_dir() {
        bail!("{} is not a folder", root.display());
    }
    let libs = detect(&root, &[])?;
    let mut files = vec![];
    for s in suggestions(&root, &libs) {
        let file = s["file"].as_str().unwrap_or_default();
        let (status, content) = match (s["content"].as_str(), s["exists"] == true) {
            (None, _) => ("skipped", None),
            (_, true) => ("exists", None),
            (Some(c), _) if !yes => ("preview", Some(c)),
            (Some(c), _) => {
                use std::io::Write;
                let target = root.join(file);
                footnote_core::no_links(&target)?;
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)?;
                f.write_all(c.as_bytes())?;
                ("written", Some(c))
            }
        };
        files.push(json!({"file": file, "status": status, "content": content, "reason": s["reason"], "note": s["note"]}));
    }
    let wrote = |f: &&Value| f["status"] == "written";
    let mut out = json!({"root": root.to_string_lossy(), "files": files, "written": files.iter().any(|f| wrote(&f))});
    if files.is_empty() {
        out["note"] = json!(
            "Nothing to write: the project already has a manifest, or no library was found in its imports."
        );
    } else if !yes {
        out["next"] = json!(
            "Nothing was written. Run `footnote stack write <path> --yes` to create these files."
        );
    }
    #[cfg(feature = "memory")]
    if out["written"] == true {
        let names: Vec<&str> = files
            .iter()
            .filter(wrote)
            .filter_map(|f| f["file"].as_str())
            .collect();
        let state = crate::state::state_dir()?;
        std::fs::create_dir_all(&state)?;
        let root_s = root.to_string_lossy().to_string();
        let mem_db = crate::status::memory_db(&state)?;
        let mut c = crate::app::open(&mem_db, true)?;
        let today = time::OffsetDateTime::now_utc().date().to_string();
        let report = crate::memory::remember(
            &mut c,
            &json!([{"text": format!("Wrote {} in {root_s} from the project's imports (no dependency file existed).", names.join(", ")),
                "kind": "fact", "scope": crate::hook::project_of(&root_s), "observed_at": today}]),
            &[],
            "cli",
        )?;
        crate::activity::log_save(&mem_db, &report);
        out["recorded"] = json!(true);
    }
    Ok(out)
}

/// The detected libraries as JSON (`name`, `ecosystem`, `source`, ...), for `footnote frame`. Reads files only.
pub(crate) fn detected(root: &Path) -> Result<Vec<Value>> {
    Ok(detect(root, &[])?.values().map(Lib::json).collect())
}

/// The detected libraries as typed structs, without network access.
#[cfg(feature = "library")]
pub(crate) fn detected_libs(root: &Path) -> Result<Vec<Lib>> {
    Ok(detect(root, &[])?.into_values().collect())
}

/// Each `(ecosystem, name)` the project's manifests name; skips lockfiles and source files, so it stays cheap.
#[cfg(all(feature = "library", feature = "memory"))]
pub(crate) fn manifest_libs(root: &Path) -> Vec<(String, String)> {
    from_manifests_with(root, LockMode::NamesOnly)
        .into_keys()
        .collect()
}

/// `footnote stack`. `record`: write the result to Footnote Memory (the CLI); the MCP tool only reads.
pub fn run(root: &Path, user: &[String], record: bool) -> Result<Value> {
    let root = std::path::absolute(root)?;
    if !root.is_dir() {
        bail!("{} is not a folder", root.display());
    }
    let libs = detect(&root, user)?;
    let root_s = root.to_string_lossy().to_string();
    if libs.is_empty() {
        return Ok(
            json!({"root": root_s, "status": "needs_answer", "question": QUESTION, "libraries": [],
            "next": "answer with `footnote stack <path> --library <ecosystem>:<name>[@version]` for what the project uses"}),
        );
    }
    #[cfg(feature = "memory")]
    {
        let state = crate::state::state_dir()?;
        let db = crate::status::memory_db(&state)?;
        let scope = crate::hook::project_of(&root_s);
        let today = time::OffsetDateTime::now_utc().date().to_string();
        let (ids, before) = if db.exists() {
            previous(&crate::app::open(&db, false)?, &scope, &root_s)?
        } else {
            (vec![], Libs::new())
        };
        let mut out = json!({"root": root_s, "project": scope, "count": libs.len()});
        let first = ids.is_empty();
        let changes = diff(&before, &libs);
        let same = changes
            .as_object()
            .is_some_and(|c| c.values().all(|v| v.as_array().is_some_and(Vec::is_empty)));
        if first {
            out["status"] = json!("detected");
            out["libraries"] = libs.values().map(Lib::json).collect();
        } else {
            out["status"] = json!(if same { "unchanged" } else { "changed" });
            out["changes"] = changes;
        }
        out["recorded"] = json!(false);
        let sug = suggestions(&root, &libs);
        if !sug.is_empty() {
            out["suggestion"] = json!(sug);
        }
        if record && (first || !same) {
            std::fs::create_dir_all(&state)?;
            replace_stack(&db, &root_s, &scope, &libs, &ids, &today)?;
            out["recorded"] = json!(true);
        }
        Ok(out)
    }
    #[cfg(not(feature = "memory"))]
    {
        let _ = record;
        Ok(
            json!({"root": root_s, "status": "detected", "count": libs.len(), "recorded": false,
            "libraries": libs.values().map(Lib::json).collect::<Vec<_>>()}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_forms_and_lock_versions() {
        let lock: HashMap<String, Vec<String>> =
            [("serde".to_string(), vec!["1.0.229".to_string()])].into();
        let mut libs = Libs::new();
        cargo_manifest(
            "[workspace.dependencies]\nserde = { version = \"1\", features = [\"derive\"] }\nlocal = { path = \"crates/x\" }\n\
             [dependencies]\nanyhow = \"1\"\nzip = { package = \"zip-rs\", version = \"=2.1.0\" }\nclap.workspace = true\n\
             [dependencies.url]\nversion = \"2\"\n",
            &lock,
            &mut libs,
        );
        let v = |n: &str| {
            let l = &libs[&("cargo".to_string(), n.to_string())];
            (l.version.clone(), l.exact)
        };
        assert_eq!(v("serde"), (Some("1.0.229".into()), true));
        assert_eq!(v("anyhow"), (Some("1".into()), false));
        assert_eq!(v("zip-rs"), (Some("2.1.0".into()), true));
        assert_eq!(v("clap"), (None, false));
        assert_eq!(v("url"), (Some("2".into()), false));
        assert!(!libs.contains_key(&("cargo".to_string(), "local".to_string())));
    }

    #[test]
    fn python_and_go_formats() {
        let mut libs = Libs::new();
        let none = HashMap::new();
        py_requirement(
            "Requests[socks]==2.31.0 ; python_version > '3'",
            &none,
            &mut libs,
        );
        py_requirement("flask>=2.0", &none, &mut libs);
        pyproject(
            "[project]\ndependencies = [\n  \"httpx>=0.27\",\n  \"rich\",\n]\n",
            &none,
            &mut libs,
        );
        go_mod(
            "module x\nrequire (\n\tgithub.com/gin-gonic/gin v1.9.1\n\tgolang.org/x/sys v0.1.0 // indirect\n)\n",
            &mut libs,
        );
        let got: Vec<String> = libs.values().map(describe).collect();
        assert_eq!(
            got,
            [
                "go | github.com/gin-gonic/gin | v1.9.1 | exact | manifest",
                "pypi | flask | >=2.0 | declared | manifest",
                "pypi | httpx | >=0.27 | declared | manifest",
                "pypi | requests | 2.31.0 | exact | manifest",
                "pypi | rich | - | declared | manifest",
            ]
        );
    }

    #[test]
    fn import_names_map_to_packages() {
        for (m, p) in [
            ("cv2", "opencv-python"),
            ("PIL", "pillow"),
            ("yaml", "pyyaml"),
            ("sklearn", "scikit-learn"),
            ("Flask", "flask"),
        ] {
            assert_eq!(footnote_code::pypi_name(m), p);
        }
    }

    #[test]
    fn recorded_lines_parse_back() {
        let l = Lib::new("npm", "@scope/pkg", Some("1.2.3".into()), true, "manifest");
        assert_eq!(parse_line(&describe(&l)), Some(l));
    }

    #[cfg(all(feature = "library", feature = "memory"))]
    #[test]
    fn manifest_libs_names_only_matches_full_manifest_scan() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\n[dependencies]\nserde = \"1\"\ntokio = { version = \"1\", features = [\"full\"] }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("Cargo.lock"),
            "[[package]]\nname = \"serde\"\nversion = \"1.0.229\"\n[[package]]\nname = \"tokio\"\nversion = \"1.45.0\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"dependencies":{"next":"^15.0.0"},"devDependencies":{"vitest":"^3.0.0"}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("package-lock.json"),
            r#"{"packages":{"node_modules/next":{"version":"15.0.2"},"node_modules/vitest":{"version":"3.0.1"}}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("pyproject.toml"),
            "[project]\ndependencies = [\"httpx>=0.27\"]\n",
        )
        .unwrap();
        std::fs::write(
            root.join("uv.lock"),
            "[[package]]\nname = \"httpx\"\nversion = \"0.28.1\"\n",
        )
        .unwrap();
        std::fs::write(root.join("requirements.txt"), "flask==3.0.0\n").unwrap();
        std::fs::write(
            root.join("go.mod"),
            "module example.com/demo\nrequire github.com/gin-gonic/gin v1.9.1\n",
        )
        .unwrap();

        let full_keys: Vec<(String, String)> = from_manifests(root).into_keys().collect();
        assert_eq!(manifest_libs(root), full_keys);
    }

    #[test]
    fn rejects_crafted_manifest_names_and_versions_while_keeping_valid_entries() {
        // Cargo.toml + Cargo.lock
        let mut cargo_lock = HashMap::new();
        toml_lock(
            "[[package]]\nname = \"serde\"\nversion = \"1.0.210\"\n\n[[package]]\nname = \"locked_bad\"\nversion = \"1.0.0/../evil\"\n",
            &mut cargo_lock,
            false,
        );
        let mut cargo_libs = Libs::new();
        let cargo_toml = concat!(
            "[dependencies]\n",
            "serde = \"1\"\n",
            "\"../evil\" = \"1.0.0\"\n",
            "\"serde..evil\" = \"1.0.0\"\n",
            "\"foo/bar\" = \"1.0.0\"\n",
            "\"bad?q=1\" = \"1.0.0\"\n",
            "\"bad#frag\" = \"1.0.0\"\n",
            "\"bad%2f\" = \"1.0.0\"\n",
            "\"bad\\\\x\" = \"1.0.0\"\n",
            "\"bad name\" = \"1.0.0\"\n",
            "\"bad\u{0007}\" = \"1.0.0\"\n",
            "alias = { package = \"../evil\", version = \"1.0.0\" }\n",
            "badver = { version = \"=1.0.0/../../admin?x=1\" }\n",
            "baddecl = { version = \"1.0.0?x=1\" }\n",
            "locked_bad = \"1.0\"\n",
            "[dependencies.\"foo/bar\"]\n",
            "version = \"1.0.0\"\n",
            "[dependencies.okcrate]\n",
            "package = \"../evil\"\n",
            "version = \"1.0.0\"\n",
        );
        cargo_manifest(cargo_toml, &cargo_lock, &mut cargo_libs);
        let cargo_keys: Vec<String> = cargo_libs.keys().map(|(_, n)| n.clone()).collect();
        assert_eq!(cargo_keys, vec!["serde"], "{cargo_libs:?}");

        // package.json + package-lock.json
        let npm_lock: Value = serde_json::json!({
            "packages": {
                "node_modules/@types/node": {"version": "20.11.0"},
                "node_modules/locked-bad": {"version": "1.0.0/../../admin#frag"}
            }
        });
        let pkg_json = serde_json::json!({
            "dependencies": {
                "express": "^4.19.2",
                "@types/node": "^20.0.0",
                "@cloudflare/workers-types": "^4.0.0",
                "lodash.debounce": "^4.0.8",
                "../evil": "1.0.0",
                "foo/bar": "1.0.0",
                "@/pkg": "1.0.0",
                "@scope/": "1.0.0",
                "@scope/pkg/extra": "1.0.0",
                "@../pkg": "1.0.0",
                "@scope/..": "1.0.0",
                "pkg?q=1": "1.0.0",
                "pkg#frag": "1.0.0",
                "pkg%2f": "1.0.0",
                "pkg\\x": "1.0.0",
                "pkg name": "1.0.0",
                "pkg\u{0007}": "1.0.0",
                "badver": "^1.0.0?x=1",
                "locked-bad": "^1.0.0"
            }
        })
        .to_string();
        let mut npm_libs = Libs::new();
        package_json(&pkg_json, Some(&npm_lock), &mut npm_libs);
        let mut npm_keys: Vec<String> = npm_libs.keys().map(|(_, n)| n.clone()).collect();
        npm_keys.sort();
        assert_eq!(
            npm_keys,
            vec![
                "@cloudflare/workers-types",
                "@types/node",
                "express",
                "lodash.debounce"
            ],
            "{npm_libs:?}"
        );

        // pyproject.toml + py_requirement
        let none = HashMap::new();
        let mut py_libs = Libs::new();
        for line in [
            "requests==2.31.0",
            "zope.interface==6.0",
            "../evil==1.0.0",
            "evilpkg/../../evil",
            "evilpkg?x=1",
            "evilpkg#frag",
            "evilpkg\\evil",
            "evilpkg%2f..",
            "badreq1==2.31.0/../evil",
            "badreq2==2.31.0?x=1",
            "badreq3==2.31.0#frag",
            "badreq4==2.31.0\u{0007}",
            "badreq5>=2.0/../evil",
        ] {
            py_requirement(line, &none, &mut py_libs);
        }
        pyproject(
            concat!(
                "[project]\n",
                "dependencies = [\n",
                "  \"httpx>=0.27\",\n",
                "  \"../evil==1.0\",\n",
                "]\n",
                "[tool.poetry.dependencies]\n",
                "python = \"^3.11\"\n",
                "\"../evil\" = \"1.0\"\n",
                "\"foo..bar\" = \"1.0\"\n",
                "badpoetry = \"=1.0?x=1\"\n",
            ),
            &none,
            &mut py_libs,
        );
        let mut py_keys: Vec<String> = py_libs.keys().map(|(_, n)| n.clone()).collect();
        py_keys.sort();
        assert_eq!(
            py_keys,
            vec!["httpx", "requests", "zope-interface"],
            "{py_libs:?}"
        );

        // go.mod
        let mut go_libs = Libs::new();
        go_mod(
            concat!(
                "module example.com/app\n",
                "require (\n",
                "\t// just a comment\n",
                "\tgithub.com/gin-gonic/gin v1.9.1\n",
                "\tgopkg.in/yaml.v3 v3.0.1\n",
                "\tgithub.com/../evil v1.0.0\n",
                "\tgithub.com/./evil v1.0.0\n",
                "\tgithub.com//evil v1.0.0\n",
                "\t/github.com/a/b v1.0.0\n",
                "\tgithub.com/a/b?x=1 v1.0.0\n",
                "\tgithub.com/a/b#frag v1.0.0\n",
                "\tgithub.com/a/b%2f v1.0.0\n",
                "\tgithub.com/a\\b v1.0.0\n",
                "\tgithub.com/c/d1 v1.0.0/../evil\n",
                "\tgithub.com/c/d2 v1.0.0?x=1\n",
                "\tgithub.com/c/d3 v1.0.0#frag\n",
                "\tgithub.com/c/d4 v1.0.0%20\n",
                "\tgithub.com/c/d5 v1.0.0\u{0007}\n",
                ")\n",
            ),
            &mut go_libs,
        );
        let mut go_keys: Vec<String> = go_libs.keys().map(|(_, n)| n.clone()).collect();
        go_keys.sort();
        assert_eq!(
            go_keys,
            vec!["github.com/gin-gonic/gin", "gopkg.in/yaml.v3"],
            "{go_libs:?}"
        );

        // detect --library user inputs
        let tmp = tempfile::tempdir().unwrap();
        for bad in [
            "cargo:../evil",
            "npm:@scope/",
            "npm:../evil",
            "pypi:requests@1.0?x=1",
            "go:github.com/../evil@v1.0.0",
        ] {
            assert!(
                detect(tmp.path(), &[bad.to_string()]).is_err(),
                "expected invalid --library {bad:?} to fail"
            );
        }
        let ok = detect(tmp.path(), &["npm:@types/node@20.11.0".into()]).unwrap();
        let node = &ok[&("npm".into(), "@types/node".into())];
        assert_eq!(node.version.as_deref(), Some("20.11.0"));
        assert!(node.exact);
    }

    #[test]
    fn imports_detect_packages_across_languages_and_write_skips_cargo_and_existing() {
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("script");
        fs::create_dir_all(&p).unwrap();
        fs::write(
            p.join("main.py"),
            "import os, yaml\nimport requests\nfrom helpers import go\nfrom . import sibling\n",
        )
        .unwrap();
        fs::write(p.join("helpers.py"), "def go():\n    pass\n").unwrap();
        fs::write(
            p.join("web.js"),
            "import express from 'express'\nconst _ = require('lodash')\nimport fs from 'node:fs'\nimport p from 'path'\nimport x from './local.js'\nimport s from '@scope/pkg/sub'\n",
        )
        .unwrap();
        fs::write(
            p.join("main.go"),
            "package main\nimport (\n\t\"fmt\"\n\t\"github.com/gin-gonic/gin\"\n)\n",
        )
        .unwrap();
        fs::write(
            p.join("lib.rs"),
            "use std::io;\nuse serde::Deserialize;\nuse crate::x;\n",
        )
        .unwrap();
        let libs = detect(&p, &[]).unwrap();
        let mut got: Vec<String> = libs
            .values()
            .map(|l| {
                assert_eq!((l.source.as_str(), l.version.as_deref()), ("import", None));
                format!("{}:{}", l.eco, l.name)
            })
            .collect();
        got.sort();
        assert_eq!(
            got,
            [
                "cargo:serde",
                "go:github.com/gin-gonic/gin",
                "npm:@scope/pkg",
                "npm:express",
                "npm:lodash",
                "pypi:pyyaml",
                "pypi:requests"
            ]
        );

        // Cargo.toml is skipped with a note; an existing requirements.txt is preserved untouched.
        let app = dir.path().join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("main.rs"), "use serde::Serialize;\nfn main() {}\n").unwrap();
        fs::write(app.join("requirements.txt"), "# nothing yet\n").unwrap();
        fs::write(app.join("a.py"), "import flask\n").unwrap();
        let out = write(&app, true).unwrap();
        let status = |f: &str| {
            out["files"]
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["file"] == f)
                .map(|x| x["status"].clone())
        };
        assert_eq!(status("Cargo.toml"), Some("skipped".into()));
        assert_eq!(status("requirements.txt"), Some("exists".into()));
        assert_eq!(
            fs::read_to_string(app.join("requirements.txt")).unwrap(),
            "# nothing yet\n"
        );
    }

    #[test]
    fn stack_diff_suggestions_and_write_preview() {
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        #[cfg(feature = "memory")]
        {
            let p = dir.path().join("app");
            fs::create_dir_all(&p).unwrap();
            fs::write(
                p.join("Cargo.toml"),
                "[package]\nname = \"app\"\n[dependencies]\nserde = \"1\"\nanyhow = \"1\"\n",
            )
            .unwrap();
            let before = detect(&p, &[]).unwrap();
            let same = diff(&before, &before);
            assert!(
                same.as_object()
                    .unwrap()
                    .values()
                    .all(|v| v.as_array().unwrap().is_empty())
            );

            fs::write(
                p.join("Cargo.toml"),
                "[package]\nname = \"app\"\n[dependencies]\nserde = \"1\"\nurl = \"2\"\n",
            )
            .unwrap();
            let after = detect(&p, &[]).unwrap();
            let changes = diff(&before, &after);
            assert_eq!(changes["added"][0]["name"], "url", "{changes}");
            assert_eq!(changes["removed"][0]["name"], "anyhow", "{changes}");
        }

        let py = dir.path().join("py_app");
        fs::create_dir_all(&py).unwrap();
        fs::write(
            py.join("app.py"),
            "import flask\nimport requests\nimport yaml\nfrom PIL import Image\nimport cv2\nimport os\n",
        )
        .unwrap();
        let py_libs = detect(&py, &[]).unwrap();
        let sug = suggestions(&py, &py_libs);
        assert_eq!(sug[0]["file"], "requirements.txt");
        assert!(sug[0]["reason"].as_str().unwrap().contains("reproducible"));

        let shown = write(&py, false).unwrap();
        assert_eq!(shown["written"], false);
        assert_eq!(shown["files"][0]["status"], "preview");
        let content = shown["files"][0]["content"].as_str().unwrap();
        for pkg in ["flask", "requests", "pyyaml", "pillow", "opencv-python"] {
            assert!(content.lines().any(|l| l == pkg), "{pkg} in {content}");
        }
        assert!(
            !py.join("requirements.txt").exists(),
            "no write without --yes"
        );
    }

    #[cfg(feature = "memory")]
    #[test]
    fn updating_stack_forgets_chunk_id_not_source_id() {
        let dir = tempfile::tempdir().unwrap();
        let mem_db = dir.path().join("memory.db");
        let proj = dir.path().join("demo");
        std::fs::create_dir_all(&proj).unwrap();
        let root_s = proj.to_string_lossy().to_string();
        let scope = crate::hook::project_of(&root_s);

        let unrelated_chunk = {
            let mut c = crate::app::open(&mem_db, true).unwrap();
            let u1 = crate::memory::remember(
                &mut c,
                &serde_json::json!([
                    {"text": "First unrelated note.", "kind": "fact", "scope": scope, "observed_at": "2026-11-26"},
                    {"text": "Revived note shifts chunks.id past sources.id.", "kind": "fact", "scope": scope, "observed_at": "2026-11-26"}
                ]),
                &[],
                "cli",
            )
            .unwrap();
            let u2_chunk = u1["stored"][1]["id"].as_i64().unwrap();
            crate::memory::forget(&mut c, u2_chunk).unwrap();
            // Revive u2 so chunks.id advances while sources.id is reused, then save u3.
            crate::memory::remember(
                &mut c,
                &serde_json::json!([
                    {"text": "Revived note shifts chunks.id past sources.id.", "kind": "fact", "scope": scope, "observed_at": "2026-11-26"}
                ]),
                &[],
                "cli",
            )
            .unwrap();
            let u3 = crate::memory::remember(
                &mut c,
                &serde_json::json!([
                    {"text": "Unrelated memory whose chunk.id matches stack source.id.", "kind": "fact", "scope": scope, "observed_at": "2026-11-26"}
                ]),
                &[],
                "cli",
            )
            .unwrap();
            u3["stored"][0]["id"].as_i64().unwrap()
        };

        let mut initial = Libs::new();
        initial.insert(
            ("cargo".into(), "serde".into()),
            Lib::new("cargo", "serde", Some("1.0.0".into()), true, "manifest"),
        );
        {
            let mut c = crate::app::open(&mem_db, true).unwrap();
            crate::memory::remember(
                &mut c,
                &json!(memory_items(&root_s, &scope, &initial, "2026-11-26")),
                &[],
                "cli",
            )
            .unwrap();
        }

        let (stack_ids, first_chunk_id, first_source_id) = {
            let c = crate::app::open(&mem_db, false).unwrap();
            let (ids, _) = previous(&c, &scope, &root_s).unwrap();
            let (sid, cid): (i64, i64) = c
                .query_row(
                    "SELECT s.id, ch.id FROM sources s JOIN chunks ch ON ch.source_id=s.id WHERE ch.text LIKE 'Detected stack of %' AND s.status='indexed'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            (ids, cid, sid)
        };
        assert_eq!(first_source_id, unrelated_chunk);
        assert_ne!(first_chunk_id, first_source_id);

        let mut updated = initial;
        updated.insert(
            ("cargo".into(), "anyhow".into()),
            Lib::new("cargo", "anyhow", Some("1.0.0".into()), true, "manifest"),
        );
        replace_stack(&mem_db, &root_s, &scope, &updated, &stack_ids, "2026-11-26").unwrap();

        let c = crate::app::open(&mem_db, false).unwrap();
        let status_of = |chunk_id: i64| -> String {
            c.query_row(
                "SELECT s.status FROM sources s JOIN chunks ch ON ch.source_id=s.id WHERE ch.id=?1",
                [chunk_id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(
            status_of(unrelated_chunk),
            "indexed",
            "unrelated memory must not be forgotten"
        );
        assert_eq!(
            status_of(first_chunk_id),
            "deleted",
            "old stack row must be forgotten"
        );
        let (after_ids, after_libs) = previous(&c, &scope, &root_s).unwrap();
        assert_eq!(after_ids.len(), 1);
        assert!(after_libs.contains_key(&("cargo".into(), "anyhow".into())));
    }

    #[cfg(feature = "memory")]
    #[test]
    fn previous_ignores_personal_and_matches_normalized_scope() {
        let dir = tempfile::tempdir().unwrap();
        let mem_db = dir.path().join("memory.db");
        let root_s = "/tmp/demo";
        let scope = "demo";
        let mut c = crate::app::open(&mem_db, true).unwrap();
        let personal_text = format!(
            "Detected stack of {root_s} (part 1/1)\ncargo | secret-crate | 1.0.0 | exact | manifest"
        );
        crate::memory::remember(
            &mut c,
            &json!([{"text": personal_text, "kind": "fact", "scope": "personal", "observed_at": "2026-11-26"}]),
            &[],
            "cli",
        )
        .unwrap();
        let (personal_ids, personal_libs) = previous(&c, "personal", root_s).unwrap();
        assert!(personal_ids.is_empty());
        assert!(personal_libs.is_empty());

        let legacy_text = format!(
            "Detected stack of {root_s} (part 1/1)\ncargo | serde | 1.0.0 | exact | manifest"
        );
        let saved = crate::memory::remember(
            &mut c,
            &json!([{"text": legacy_text, "kind": "fact", "scope": scope, "observed_at": "2026-11-26"}]),
            &[],
            "cli",
        )
        .unwrap();
        let legacy_chunk = saved["stored"][0]["id"].as_i64().unwrap();
        c.execute(
            "UPDATE memories SET scope=' Demo ' WHERE source_id=(SELECT source_id FROM chunks WHERE id=?1)",
            [legacy_chunk],
        )
        .unwrap();

        let (ids, libs) = previous(&c, scope, root_s).unwrap();
        assert_eq!(ids, vec![legacy_chunk]);
        assert!(libs.contains_key(&("cargo".into(), "serde".into())));
    }

    #[cfg(feature = "memory")]
    #[test]
    fn replace_stack_keeps_previous_when_remember_fails() {
        let dir = tempfile::tempdir().unwrap();
        let mem_db = dir.path().join("memory.db");
        let root_s = "/tmp/demo";
        let scope = "demo";

        let mut initial = Libs::new();
        initial.insert(
            ("cargo".into(), "serde".into()),
            Lib::new("cargo", "serde", Some("1.0.0".into()), true, "manifest"),
        );
        replace_stack(&mem_db, root_s, scope, &initial, &[], "2026-11-26").unwrap();

        let old_ids = {
            let c = crate::app::open(&mem_db, false).unwrap();
            previous(&c, scope, root_s).unwrap().0
        };
        assert_eq!(old_ids.len(), 1);

        {
            let c = crate::app::open(&mem_db, true).unwrap();
            c.execute_batch(
                "CREATE TRIGGER fail_chunk_insert BEFORE INSERT ON chunks BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
            )
            .unwrap();
        }

        let mut updated = initial;
        updated.insert(
            ("cargo".into(), "anyhow".into()),
            Lib::new("cargo", "anyhow", Some("1.0.0".into()), true, "manifest"),
        );
        assert!(replace_stack(&mem_db, root_s, scope, &updated, &old_ids, "2026-11-26").is_err());

        let c = crate::app::open(&mem_db, false).unwrap();
        let (after_ids, after_libs) = previous(&c, scope, root_s).unwrap();
        assert_eq!(after_ids, old_ids);
        assert!(after_libs.contains_key(&("cargo".into(), "serde".into())));
        assert!(!after_libs.contains_key(&("cargo".into(), "anyhow".into())));
    }

    #[cfg(feature = "memory")]
    #[test]
    fn replace_stack_keeps_unchanged_part_in_multipart_stack() {
        let dir = tempfile::tempdir().unwrap();
        let mem_db = dir.path().join("memory.db");
        let root_s = "/tmp/big";
        let scope = "big";

        let mut initial = Libs::new();
        for i in 0..45 {
            let name = format!("crate-{i:02}-with-padding");
            initial.insert(
                ("cargo".into(), name.clone()),
                Lib::new("cargo", &name, Some("1.0.0".into()), true, "manifest"),
            );
        }
        assert!(memory_items(root_s, scope, &initial, "2026-11-26").len() >= 2);
        replace_stack(&mem_db, root_s, scope, &initial, &[], "2026-11-26").unwrap();

        let old_ids = {
            let c = crate::app::open(&mem_db, false).unwrap();
            previous(&c, scope, root_s).unwrap().0
        };
        assert_eq!(old_ids.len(), 2);

        let mut updated = initial;
        updated.insert(
            ("cargo".into(), "zz-last-crate".into()),
            Lib::new(
                "cargo",
                "zz-last-crate",
                Some("2.0.0".into()),
                true,
                "manifest",
            ),
        );
        assert_eq!(memory_items(root_s, scope, &updated, "2026-11-26").len(), 2);
        replace_stack(&mem_db, root_s, scope, &updated, &old_ids, "2026-11-26").unwrap();

        let c = crate::app::open(&mem_db, false).unwrap();
        let (after_ids, after_libs) = previous(&c, scope, root_s).unwrap();
        assert_eq!(after_ids.len(), 2);
        assert!(
            after_ids.contains(&old_ids[0]),
            "unchanged part 1/2 must stay indexed"
        );
        assert!(
            !after_ids.contains(&old_ids[1]),
            "changed part 2/2 must be retired"
        );
        assert!(after_libs.contains_key(&("cargo".into(), "crate-00-with-padding".into())));
        assert!(after_libs.contains_key(&("cargo".into(), "zz-last-crate".into())));
    }
}
