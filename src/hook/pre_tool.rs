#[cfg(feature = "library")]
use super::workspace::{product_enabled, sanitize_doc_site};
use super::{
    Event, Settings,
    budget::{
        MemoryFitPolicy, MemoryLineStyle, TurnAllocator, TurnSection, build_recall_query,
        clean_path_candidate, extract_task_signals, passes_floors, recall_relevance_prob,
        strip_cwd_prefix,
    },
    context,
    daemon::recall,
    delivery::{
        SharedDeliverySync, TurnIntent, load_session, merge_impact_shown, resolve_turn_state,
        safe_session_id, session_path,
    },
    git::project_of,
    note_recall_outcome,
    post_tool::has_memory_tag,
};
use anyhow::Result;
use serde_json::{Value, json};
#[cfg(feature = "library")]
use std::fs;
use std::path::Path;

pub(super) const TOOL_MOMENT_LIMIT: usize = 3;
pub(super) const TOOL_MOMENT_DEPENDENTS_LIMIT: usize = 6;
#[cfg(feature = "library")]
pub(super) const JIT_DOCS_MAX_FILE_BYTES: u64 = 256 * 1024;
#[cfg(feature = "library")]
pub(super) const JIT_DOCS_MAX_SITES: usize = 4;
#[cfg(feature = "library")]
pub(super) const JIT_DOCS_MAX_CHARS: usize = 240;
#[cfg(feature = "library")]
pub(super) const JIT_DOCS_SCORE: f64 = 0.80;

#[cfg(feature = "library")]
pub(super) fn jit_pypi_name(module: &str) -> String {
    match module {
        "yaml" => "pyyaml",
        "PIL" => "pillow",
        "cv2" => "opencv-python",
        "sklearn" => "scikit-learn",
        "skimage" => "scikit-image",
        "bs4" => "beautifulsoup4",
        "dotenv" => "python-dotenv",
        "dateutil" => "python-dateutil",
        "jwt" => "pyjwt",
        "git" => "gitpython",
        "attr" => "attrs",
        "serial" => "pyserial",
        "OpenSSL" => "pyopenssl",
        "Crypto" => "pycryptodome",
        "docx" => "python-docx",
        "magic" => "python-magic",
        other => return other.to_ascii_lowercase().replace(['_', '.'], "-"),
    }
    .to_string()
}

#[cfg(feature = "library")]
pub(super) fn normalize_npm_specifier(raw: &str) -> Option<String> {
    let spec = raw.trim();
    if spec.is_empty()
        || spec.starts_with('.')
        || spec.starts_with('/')
        || spec.starts_with("node:")
        || spec.contains("://")
    {
        return None;
    }
    let pkg = if let Some(rest) = spec.strip_prefix('@') {
        let mut parts = rest.splitn(3, '/');
        let scope = parts.next().filter(|s| !s.is_empty())?;
        let name = parts.next().filter(|s| !s.is_empty())?;
        format!("@{scope}/{name}")
    } else {
        spec.split('/')
            .next()
            .filter(|s| !s.is_empty())?
            .to_string()
    };
    const NODE_BUILTINS: &[&str] = &[
        "assert",
        "async_hooks",
        "buffer",
        "child_process",
        "cluster",
        "console",
        "constants",
        "crypto",
        "dgram",
        "diagnostics_channel",
        "dns",
        "domain",
        "events",
        "fs",
        "http",
        "http2",
        "https",
        "inspector",
        "module",
        "net",
        "os",
        "path",
        "perf_hooks",
        "process",
        "punycode",
        "querystring",
        "readline",
        "repl",
        "stream",
        "string_decoder",
        "sys",
        "test",
        "timers",
        "tls",
        "trace_events",
        "tty",
        "url",
        "util",
        "v8",
        "vm",
        "wasi",
        "worker_threads",
        "zlib",
    ];
    (!NODE_BUILTINS.contains(&pkg.as_str())).then_some(pkg)
}

#[cfg(feature = "library")]
pub(super) fn parse_rust_imports(
    text: &str,
    out: &mut std::collections::BTreeSet<(String, String)>,
) {
    static USE_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static BRACE_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static EXTERN_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();

    #[expect(clippy::expect_used, reason = "static regex literal is infallible")]
    let use_re = USE_RE.get_or_init(|| {
        regex::Regex::new(
            r"^(?:pub(?:\([^)]*\))?\s+)?use\s+(?:::\s*)?([A-Za-z_][A-Za-z0-9_]*)\s*(?:::|;)",
        )
        .expect("valid rust use regex")
    });
    #[expect(clippy::expect_used, reason = "static regex literal is infallible")]
    let brace_re = BRACE_RE.get_or_init(|| {
        regex::Regex::new(r"([A-Za-z_][A-Za-z0-9_]*)\s*::").expect("valid rust brace regex")
    });
    #[expect(clippy::expect_used, reason = "static regex literal is infallible")]
    let extern_re = EXTERN_RE.get_or_init(|| {
        regex::Regex::new(r"^(?:pub(?:\([^)]*\))?\s+)?extern\s+crate\s+([A-Za-z_][A-Za-z0-9_]*)")
            .expect("valid rust extern regex")
    });

    const RUST_STD: &[&str] = &[
        "std",
        "core",
        "alloc",
        "proc_macro",
        "test",
        "crate",
        "self",
        "super",
    ];
    let mut in_use_brace = false;
    for raw in text.lines() {
        let line = raw.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(c) = extern_re.captures(line) {
            let name = c[1].to_ascii_lowercase();
            if !RUST_STD.contains(&name.as_str()) {
                out.insert(("cargo".into(), name));
            }
            continue;
        }
        if let Some(c) = use_re.captures(line) {
            let name = c[1].to_ascii_lowercase();
            if !RUST_STD.contains(&name.as_str()) {
                out.insert(("cargo".into(), name));
            }
            continue;
        }
        if line.starts_with("use {")
            || line.starts_with("pub use {")
            || (line.starts_with("pub(") && line.contains("use {"))
        {
            in_use_brace = true;
        }
        if in_use_brace {
            for c in brace_re.captures_iter(line) {
                let name = c[1].to_ascii_lowercase();
                if !RUST_STD.contains(&name.as_str()) {
                    out.insert(("cargo".into(), name));
                }
            }
            if line.contains(';') {
                in_use_brace = false;
            }
        }
    }
}

#[cfg(feature = "library")]
#[expect(clippy::expect_used, reason = "static regex literal is infallible")]
pub(super) fn parse_python_imports(
    text: &str,
    out: &mut std::collections::BTreeSet<(String, String)>,
) {
    static FROM_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let from_re = FROM_RE.get_or_init(|| {
        regex::Regex::new(r"^from\s+([A-Za-z_][A-Za-z0-9_]*)(?:\.[A-Za-z0-9_.]*)?\s+import\b")
            .expect("valid python from regex")
    });
    const PY_STD: &[&str] = &[
        "__future__",
        "abc",
        "argparse",
        "asyncio",
        "base64",
        "builtins",
        "codecs",
        "collections",
        "concurrent",
        "contextlib",
        "copy",
        "csv",
        "dataclasses",
        "datetime",
        "decimal",
        "email",
        "enum",
        "errno",
        "fnmatch",
        "fractions",
        "functools",
        "getpass",
        "glob",
        "gzip",
        "hashlib",
        "hmac",
        "html",
        "http",
        "importlib",
        "inspect",
        "io",
        "itertools",
        "json",
        "locale",
        "logging",
        "math",
        "multiprocessing",
        "os",
        "pathlib",
        "pickle",
        "platform",
        "queue",
        "random",
        "re",
        "secrets",
        "shutil",
        "signal",
        "socket",
        "sqlite3",
        "ssl",
        "stat",
        "statistics",
        "string",
        "struct",
        "subprocess",
        "sys",
        "tarfile",
        "tempfile",
        "textwrap",
        "threading",
        "time",
        "traceback",
        "types",
        "typing",
        "unittest",
        "urllib",
        "uuid",
        "warnings",
        "weakref",
        "xml",
        "zipfile",
    ];
    let push_py = |raw_mod: &str, out: &mut std::collections::BTreeSet<(String, String)>| {
        let top = raw_mod
            .trim()
            .split(|c: char| c == '.' || c.is_ascii_whitespace())
            .next()
            .unwrap_or("");
        if !top.is_empty()
            && !PY_STD.contains(&top)
            && top.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            out.insert(("pypi".into(), jit_pypi_name(top)));
        }
    };
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(c) = from_re.captures(line) {
            push_py(&c[1], out);
        } else if let Some(rest) = line.strip_prefix("import")
            && rest.chars().next().is_some_and(char::is_whitespace)
        {
            for item in rest.split(',') {
                let first = item.split_whitespace().next().unwrap_or("");
                push_py(first, out);
            }
        }
    }
}

#[cfg(feature = "library")]
#[expect(clippy::expect_used, reason = "static regex literals are infallible")]
pub(super) fn parse_js_imports(text: &str, out: &mut std::collections::BTreeSet<(String, String)>) {
    static FROM_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static SIDE_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static CALL_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();

    let from_re = FROM_RE.get_or_init(|| {
        regex::Regex::new(r#"\bfrom\s+['"]([^'"]+)['"]"#).expect("valid js from regex")
    });
    let side_re = SIDE_RE.get_or_init(|| {
        regex::Regex::new(r#"(?m)^\s*import\s+['"]([^'"]+)['"]"#).expect("valid js import regex")
    });
    let call_re = CALL_RE.get_or_init(|| {
        regex::Regex::new(r#"\b(?:require|import)\s*\(\s*['"]([^'"]+)['"]\s*\)"#)
            .expect("valid js call regex")
    });

    for re in [from_re, side_re, call_re] {
        for c in re.captures_iter(text) {
            if let Some(pkg) = normalize_npm_specifier(&c[1]) {
                out.insert(("npm".into(), pkg));
            }
        }
    }
}

#[cfg(feature = "library")]
#[expect(clippy::expect_used, reason = "static regex literal is infallible")]
pub(super) fn parse_go_imports(text: &str, out: &mut std::collections::BTreeSet<(String, String)>) {
    static STR_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let str_re = STR_RE
        .get_or_init(|| regex::Regex::new(r#"["`]([^"`]+)["`]"#).expect("valid go str regex"));
    let push_go = |path: &str, out: &mut std::collections::BTreeSet<(String, String)>| {
        let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let Some(host) = segs.first() else {
            return;
        };
        if !host.contains('.') {
            return;
        }
        let candidate =
            if matches!(*host, "github.com" | "gitlab.com" | "bitbucket.org") && segs.len() >= 3 {
                segs[2]
            } else {
                segs.last().copied().unwrap_or("")
            };
        let clean = candidate
            .split('.')
            .next()
            .unwrap_or(candidate)
            .to_ascii_lowercase();
        if !clean.is_empty() {
            out.insert(("go".into(), clean));
        }
    };
    let mut in_block = false;
    for raw in text.lines() {
        let line = raw.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if in_block {
            if line.starts_with(')') {
                in_block = false;
                continue;
            }
            if let Some(c) = str_re.captures(line) {
                push_go(&c[1], out);
            }
        } else if let Some(rest) = line.strip_prefix("import")
            && rest.chars().next().is_some_and(char::is_whitespace)
        {
            let rest = rest.trim();
            if rest.starts_with('(') {
                in_block = !rest.contains(')');
                for c in str_re.captures_iter(rest) {
                    push_go(&c[1], out);
                }
            } else if let Some(c) = str_re.captures(rest) {
                push_go(&c[1], out);
            }
        }
    }
}

#[cfg(feature = "library")]
pub(super) fn extract_file_imports_from_text(ext: &str, text: &str) -> Vec<(String, String)> {
    let mut out = std::collections::BTreeSet::new();
    match ext {
        "rs" => parse_rust_imports(text, &mut out),
        "py" | "pyi" => parse_python_imports(text, &mut out),
        "go" => parse_go_imports(text, &mut out),
        _ => parse_js_imports(text, &mut out),
    }
    out.into_iter().take(64).collect()
}

#[cfg(feature = "library")]
fn is_import_ext(ext: &str) -> bool {
    matches!(
        ext,
        "rs" | "py" | "pyi" | "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" | "go"
    )
}

#[cfg(feature = "library")]
pub(super) fn extract_file_imports(path: &Path) -> Vec<(String, String)> {
    use std::io::Read;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if !is_import_ext(&ext) {
        return Vec::new();
    }
    if footnote_core::no_links(path).is_err() {
        return Vec::new();
    }
    let Ok(file) = fs::File::open(path) else {
        return Vec::new();
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if file
        .take(JIT_DOCS_MAX_FILE_BYTES)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Vec::new();
    }
    extract_file_imports_from_text(&ext, &String::from_utf8_lossy(&bytes))
}

/// Anchored memories for an edited file, in scope and not yet shown: the unfiltered count (for the skip reason) and the
/// rows to show. Opens `memory.db` read-only, so it can run on its own thread.
fn anchored_memories_for_edit(
    db: &Path,
    anchor: &str,
    project: &str,
    shown: &[i64],
) -> Result<(usize, Vec<Value>)> {
    let conn = crate::app::open(db, false)?;
    let mut list = crate::memory::anchored_in_scope(
        &conn,
        std::slice::from_ref(&anchor.to_string()),
        Some(project),
        10,
    )?;
    list.retain(|m| is_non_personal_in_scope(m, project));
    let raw_count = list.len();
    list.retain(|m| m["id"].as_i64().is_some_and(|id| !shown.contains(&id)));
    list.truncate(TOOL_MOMENT_LIMIT);
    Ok((raw_count, list))
}

#[cfg(feature = "library")]
pub(super) fn probe_jit_doc_hints_with_text(
    state: &Path,
    cwd: &Path,
    anchor: &str,
    already_shown: &[String],
    cached_text: Option<&str>,
) -> Vec<String> {
    if !product_enabled(state, "library") {
        return Vec::new();
    }
    let entries = crate::docs::entries(state);
    if entries.is_empty() {
        return Vec::new();
    }
    let file_path = Path::new(anchor);
    let target = if file_path.is_absolute() {
        file_path.to_path_buf()
    } else {
        cwd.join(anchor)
    };
    let imports = if let Some(text) = cached_text {
        let ext = target
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if is_import_ext(&ext) {
            extract_file_imports_from_text(&ext, text)
        } else {
            Vec::new()
        }
    } else {
        extract_file_imports(&target)
    };
    if imports.is_empty() {
        return Vec::new();
    }
    crate::docs::ready_direct_sites_from(state, &entries, &imports, already_shown)
        .into_iter()
        .take(JIT_DOCS_MAX_SITES)
        .collect()
}

#[cfg(feature = "library")]
pub(super) fn format_jit_doc_hint(anchor: &str, sites: &[String]) -> Option<(String, Vec<String>)> {
    let prefix = format!("Cached Library docs for {anchor} imports: ");
    let suffix = " (use footnote_recall(all=true))";
    let max_inner = JIT_DOCS_MAX_CHARS.saturating_sub(prefix.len() + suffix.len());
    let mut kept = Vec::new();
    let mut inner_len = 0usize;
    for raw in sites {
        let Some(clean) = sanitize_doc_site(raw) else {
            continue;
        };
        if kept.iter().any(|s: &String| s.eq_ignore_ascii_case(&clean)) {
            continue;
        }
        let sep = if kept.is_empty() { 0 } else { 2 };
        if inner_len + sep + clean.len() <= max_inner {
            inner_len += sep + clean.len();
            kept.push(clean);
        } else {
            break;
        }
    }
    if kept.is_empty() {
        return None;
    }
    let line = format!("{prefix}{}{suffix}", kept.join(", "));
    Some((line, kept))
}

pub(super) fn hook_tool_name(event: &Value) -> &str {
    event["tool_name"]
        .as_str()
        .or_else(|| event["toolName"].as_str())
        .or_else(|| event["toolCall"]["name"].as_str())
        .unwrap_or("")
}

pub(super) fn hook_tool_input(event: &Value) -> Option<&serde_json::Map<String, Value>> {
    event
        .get("tool_input")
        .or_else(|| event.get("toolInput"))
        .or_else(|| event.get("toolCall").and_then(|tc| tc.get("args")))
        .and_then(Value::as_object)
}

pub(super) fn is_edit_tool(tool: &str) -> bool {
    crate::run::is_known_edit_tool(tool)
}

pub(super) fn is_shell_tool(tool: &str) -> bool {
    matches!(
        tool.to_ascii_lowercase().as_str(),
        "bash"
            | "powershell"
            | "shell"
            | "run_command"
            | "run_shell_command"
            | "command"
            | "terminal"
    )
}

pub(super) fn is_create_issue_tool(tool: &str) -> bool {
    let low = tool.to_ascii_lowercase();
    low == "create_issue" || low.ends_with("__create_issue") || low.ends_with(".create_issue")
}

pub(super) fn is_non_personal_in_scope(m: &Value, project: &str) -> bool {
    let project_norm = crate::memory::normalize_scope(project);
    if project_norm.is_empty() || project_norm == "personal" {
        return false;
    }
    let scope = m["scope"]
        .as_str()
        .map(crate::memory::normalize_scope)
        .unwrap_or_default();
    scope != "personal" && (scope == "global" || scope == project_norm)
}

pub(super) fn merge_tool_context(
    e: &Event,
    lean_out: Option<Value>,
    text: String,
) -> Option<Value> {
    if text.is_empty() {
        return lean_out;
    }
    let Some(mut v) = lean_out else {
        return context(e, text);
    };
    if e.agy {
        if e.name == "PreToolUse" {
            if let Some(obj) = v.as_object_mut() {
                obj.entry("decision").or_insert_with(|| json!("allow"));
                let merged = match obj
                    .get("reason")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    Some(existing) => format!("{existing}\n{text}"),
                    None => text,
                };
                obj.insert("reason".to_string(), json!(merged));
            }
        } else if !matches!(e.name.as_str(), "PostToolUse" | "PostToolUseFailure") {
            v["injectSteps"] = json!([{"systemMessage": {"systemMessage": text}}]);
        }
    } else if let Some(out) = v["hookSpecificOutput"].as_object_mut() {
        out.insert("additionalContext".to_string(), json!(text));
    } else {
        return context(e, text);
    }
    Some(v)
}

pub(super) fn extract_edit_path(
    input: &serde_json::Map<String, Value>,
    cwd: &str,
) -> Option<String> {
    let raw = [
        "file_path",
        "filePath",
        "path",
        "Path",
        "TargetFile",
        "target_file",
    ]
    .into_iter()
    .find_map(|k| input.get(k).and_then(Value::as_str))
    .map(str::trim)
    .filter(|s| !s.is_empty())?;
    edit_anchor(raw, cwd)
}

/// A tool's file path as a repo-relative anchor (`src/hook.rs`), from an absolute or relative path.
pub(super) fn edit_anchor(raw: &str, cwd: &str) -> Option<String> {
    let cwd_norm = cwd.trim().replace('\\', "/");
    let cwd_norm = cwd_norm.trim_end_matches('/');
    clean_path_candidate(raw, cwd_norm).or_else(|| {
        let norm = raw.replace('\\', "/");
        let rel = strip_cwd_prefix(&norm, cwd_norm);
        footnote_memory::anchor(&rel).filter(|a| !a.ends_with('/'))
    })
}

/// One replaced text in an edit: `(old, new)`, and whether every occurrence is replaced.
pub(super) type EditChunk = (String, Option<String>, bool);

/// What an edit tool call changes in one file, read from its input before the edit lands (#417).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum EditChange {
    /// Texts replaced in place (`Edit`, `MultiEdit`, Antigravity `replace_file_content`, an `apply_patch` update).
    Replace(Vec<EditChunk>),
    /// The file's whole new content (`Write`, `write_file`, `write_to_file`).
    Rewrite(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PlannedEdit {
    pub(super) anchor: String,
    pub(super) change: Option<EditChange>,
}

pub(super) fn input_str<'a>(
    obj: &'a serde_json::Map<String, Value>,
    keys: &[&str],
) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_str))
}

pub(super) fn edit_chunk(obj: &serde_json::Map<String, Value>) -> Option<EditChunk> {
    let old = input_str(
        obj,
        &[
            "old_string",
            "oldString",
            "old_str",
            "Target",
            "TargetContent",
            "target_content",
        ],
    )?;
    let new = input_str(
        obj,
        &[
            "new_string",
            "newString",
            "new_str",
            "Replacement",
            "ReplacementContent",
            "replacement_content",
        ],
    );
    let all = ["replace_all", "replaceAll", "AllowMultiple"]
        .iter()
        .any(|k| obj.get(*k).and_then(Value::as_bool) == Some(true));
    Some((old.to_string(), new.map(str::to_string), all))
}

/// The files an edit tool call changes and how, from its input: Claude Code `Edit` / `MultiEdit` / `Write`, Antigravity
/// `edit_file` (`Path`, `Target`, `Replacement`) and `write_file` (`Path`, `Content`, `Overwrite` or `Append`) plus the
/// older `replace_file_content` / `multi_replace_file_content` / `write_to_file`, and Codex `apply_patch` (the patch
/// text in `command`). A path without readable old or new text keeps `change: None`.
pub(super) fn planned_edits(input: &serde_json::Map<String, Value>, cwd: &str) -> Vec<PlannedEdit> {
    if let Some(patch) = input_str(input, &["command", "input", "patch"])
        .filter(|p| p.trim_start().starts_with("*** Begin Patch"))
    {
        return parse_apply_patch(patch, cwd);
    }
    let Some(anchor) = extract_edit_path(input, cwd) else {
        return vec![];
    };
    let mut chunks: Vec<EditChunk> = edit_chunk(input).into_iter().collect();
    for key in ["edits", "ReplacementChunks", "replacement_chunks"] {
        for item in input
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(chunk) = item.as_object().and_then(edit_chunk) {
                chunks.push(chunk);
            }
        }
    }
    // Antigravity `write_file` sends `Append` as a bool or a string: appending changes no existing definition.
    let append = input
        .get("Append")
        .is_some_and(|v| v.as_bool() == Some(true) || v.as_str() == Some("true"));
    let change = if append {
        None
    } else if chunks.is_empty() {
        input_str(
            input,
            &["content", "Content", "CodeContent", "file_text", "contents"],
        )
        .map(|c| EditChange::Rewrite(c.to_string()))
    } else {
        Some(EditChange::Replace(chunks))
    };
    vec![PlannedEdit { anchor, change }]
}

/// The updated files of a Codex `apply_patch` envelope, each hunk as `(old, new)` text: context and `-` lines on the
/// old side, context and `+` lines on the new side. Added files have no old text and report nothing.
// shortcut: a deleted file (`*** Delete File:`) is skipped, not reported with all its definitions; add it if agents
// delete shared code through patches.
pub(super) fn parse_apply_patch(patch: &str, cwd: &str) -> Vec<PlannedEdit> {
    struct Hunks<'a> {
        anchor: String,
        chunks: Vec<EditChunk>,
        old: Vec<&'a str>,
        new: Vec<&'a str>,
    }
    impl Hunks<'_> {
        fn flush(&mut self) {
            if !self.old.is_empty() {
                self.chunks
                    .push((self.old.join("\n"), Some(self.new.join("\n")), false));
            }
            self.old.clear();
            self.new.clear();
        }
        fn finish(mut self) -> PlannedEdit {
            self.flush();
            let change = (!self.chunks.is_empty()).then_some(EditChange::Replace(self.chunks));
            PlannedEdit {
                anchor: self.anchor,
                change,
            }
        }
    }
    let mut out = Vec::new();
    let mut current: Option<Hunks<'_>> = None;
    for line in patch.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(path) = line.strip_prefix("*** Update File: ") {
            out.extend(current.take().map(Hunks::finish));
            current = edit_anchor(path.trim(), cwd).map(|anchor| Hunks {
                anchor,
                chunks: Vec::new(),
                old: Vec::new(),
                new: Vec::new(),
            });
        } else if line.starts_with("*** Move to: ") || line.starts_with("*** End of File") {
            // The hunks still belong to the file being updated.
        } else if line.starts_with("*** ") {
            out.extend(current.take().map(Hunks::finish));
        } else if let Some(h) = current.as_mut() {
            if line.starts_with("@@") {
                h.flush();
            } else if let Some(rest) = line.strip_prefix('-') {
                h.old.push(rest);
            } else if let Some(rest) = line.strip_prefix('+') {
                h.new.push(rest);
            } else {
                let rest = line.strip_prefix(' ').unwrap_or(line);
                h.old.push(rest);
                h.new.push(rest);
            }
        }
    }
    out.extend(current.take().map(Hunks::finish));
    out
}

/// Most impact lines one edit adds (#417): the highest radius first.
#[cfg(feature = "code")]
pub(super) const TOOL_MOMENT_IMPACT_LIMIT: usize = 3;
/// Impact line hashes remembered per session.
pub(super) const IMPACT_SHOWN_CAP: usize = 64;

/// Collect changed ranges and optional cached anchor text across planned edits using guarded reads.
#[cfg(feature = "code")]
type OwnedEditSite = (String, String, Vec<footnote_code::LineRange>);

/// The edit anchor as a code-graph path relative to the project root, or `None` for a file outside it (an absolute
/// path such as a linked worktree, or `../`): such a file cannot be in this project's graph (#602).
#[cfg(feature = "code")]
fn code_graph_anchor(anchor: &str) -> Option<String> {
    footnote_code::normalize_rel_path(anchor).ok()
}

#[cfg(feature = "code")]
fn collect_edit_sites(
    cwd: &Path,
    primary_anchor: &str,
    plans: &[PlannedEdit],
) -> (Vec<OwnedEditSite>, Option<String>) {
    let mut owned = Vec::new();
    let mut primary_text: Option<String> = None;
    for plan in plans {
        let Some(change) = &plan.change else {
            continue;
        };
        // A file outside the project is not in its graph (#602).
        let Some(rel) = code_graph_anchor(&plan.anchor) else {
            continue;
        };
        // A new file has no callers yet; a FIFO, device, symlink, ignored or oversized file is not read.
        let Some(current) = footnote_code::radius::read_source(cwd, &rel) else {
            continue;
        };
        if primary_text.is_none() && rel == primary_anchor {
            primary_text = Some(current.clone());
        }
        let ranges = match change {
            EditChange::Replace(chunks) => {
                let pick = |all: bool| -> Vec<(&str, Option<&str>)> {
                    chunks
                        .iter()
                        .filter(|c| c.2 == all)
                        .map(|(o, n, _)| (o.as_str(), n.as_deref()))
                        .collect()
                };
                let mut r = footnote_code::replacement_ranges(&current, &pick(false), false);
                r.extend(footnote_code::replacement_ranges(
                    &current,
                    &pick(true),
                    true,
                ));
                r
            }
            EditChange::Rewrite(new) => footnote_code::changed_ranges(&current, new),
        };
        if !ranges.is_empty() {
            owned.push((rel, current, ranges));
        }
    }
    (owned, primary_text)
}

/// Evaluate definition impact radius on pre-collected edit sites using an open code-graph reader.
#[cfg(feature = "code")]
fn edit_impact_from_owned(
    conn: &rusqlite::Connection,
    owned: &[OwnedEditSite],
    shown: &[String],
) -> (Vec<(String, String)>, Vec<String>) {
    use footnote_code::EditSite;
    if owned.is_empty() {
        return (vec![], vec![]);
    }
    let sites: Vec<EditSite<'_>> = owned
        .iter()
        .map(|(path, current, ranges)| EditSite {
            path,
            ranges,
            current: Some(current),
        })
        .collect();
    let Ok(impact) = footnote_code::edit_impact_in(conn, &sites) else {
        return (vec![], vec![]);
    };
    let mapped: Vec<String> = owned
        .iter()
        .map(|(path, _, _)| path.replace('\\', "/"))
        .filter(|p| !impact.unmapped.contains(p))
        .collect();
    (unshown_impact_lines(&impact.symbols, shown), mapped)
}

#[cfg(feature = "code")]
struct DaemonImpactReply {
    lines: Vec<(String, String)>,
    mapped: Vec<String>,
    deps: Vec<String>,
}

#[cfg(feature = "code")]
fn daemon_edit_impact(
    state: &Path,
    mem_db: &Path,
    cwd: &str,
    anchor: &str,
    owned: &[OwnedEditSite],
    shown: &[String],
) -> Option<DaemonImpactReply> {
    // The daemon rejects a path outside the project root: do not send a request bound to fail (#602).
    let anchor = code_graph_anchor(anchor)?;
    let sites: Vec<Value> = owned
        .iter()
        .take(32)
        .map(|(path, _, ranges)| {
            let pairs: Vec<[i64; 2]> = ranges.iter().take(64).map(|r| [r.start, r.count]).collect();
            json!({ "path": path, "ranges": pairs })
        })
        .collect();
    let args = json!({
        "root": cwd,
        "anchor": anchor,
        "dependents_limit": TOOL_MOMENT_DEPENDENTS_LIMIT + 1,
        "sites": sites,
    });
    let reply = super::daemon::call_running_daemon(
        state,
        mem_db,
        "footnote_edit_impact",
        &args,
        std::time::Duration::from_millis(250),
    )?;
    let raw_lines = reply["impact_lines"].as_array()?;
    let raw_mapped = reply["mapped"].as_array()?;
    let raw_deps = reply["dependents"].as_array()?;
    let lines: Vec<(String, String)> = raw_lines
        .iter()
        .filter_map(|pair| {
            let arr = pair.as_array()?;
            let line = arr.first()?.as_str()?.to_string();
            let key = arr.get(1)?.as_str()?.to_string();
            (!shown.contains(&key)).then_some((line, key))
        })
        .take(TOOL_MOMENT_IMPACT_LIMIT)
        .collect();
    let mapped: Vec<String> = raw_mapped
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let deps: Vec<String> = raw_deps
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    Some(DaemonImpactReply {
        lines,
        mapped,
        deps,
    })
}

/// The first `TOOL_MOMENT_IMPACT_LIMIT` impact lines not yet shown, each with its 16-hex hash: lines already in the
/// context are skipped before the limit, so they never hide the next definitions (#417).
#[cfg(feature = "code")]
pub(super) fn unshown_impact_lines(
    symbols: &[footnote_code::SymbolImpact],
    shown: &[String],
) -> Vec<(String, String)> {
    symbols
        .iter()
        .filter(|s| s.capped || s.counts.has_external_caller)
        .map(|s| {
            let line = s.line();
            let key = footnote_core::hash(line.as_bytes())[..16].to_string();
            (line, key)
        })
        .filter(|(_, key)| !shown.contains(key))
        .take(TOOL_MOMENT_IMPACT_LIMIT)
        .collect()
}

pub(super) fn shell_tokens(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if c == '\\'
                && q == '"'
                && let Some(escaped) = chars.next()
            {
                cur.push(escaped);
            } else {
                cur.push(c);
            }
        } else if c == '"' || c == '\'' {
            quote = Some(c);
        } else if c.is_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub(super) fn extract_gh_issue_create_query(cmd: &str) -> Option<String> {
    let tokens = shell_tokens(cmd);
    let pos = tokens.windows(3).position(|w| {
        let bin = w[0]
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        (bin == "gh" || bin == "gh.exe") && w[1] == "issue" && w[2] == "create"
    })?;
    let rest = &tokens[pos + 3..];
    let mut parts = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        let t = &rest[i];
        if matches!(t.as_str(), "&&" | "||" | ";" | "|") {
            break;
        }
        if matches!(t.as_str(), "-t" | "--title" | "-b" | "--body") {
            if let Some(val) = rest.get(i + 1) {
                parts.push(val.clone());
                i += 2;
                continue;
            }
        } else if let Some(val) = t
            .strip_prefix("--title=")
            .or_else(|| t.strip_prefix("--body="))
        {
            parts.push(val.to_string());
        } else if !t.starts_with('-') && parts.is_empty() {
            parts.push(t.clone());
        }
        i += 1;
    }
    let query = parts.join(" ").trim().to_string();
    (!query.is_empty()).then_some(query)
}

pub(super) fn extract_create_issue_query(input: &serde_json::Map<String, Value>) -> Option<String> {
    let title = input
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let body = input
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let combined = match (title.is_empty(), body.is_empty()) {
        (true, true) => return None,
        (false, true) => title.to_string(),
        (true, false) => body.to_string(),
        (false, false) => format!("{title} {body}"),
    };
    Some(combined)
}

pub(super) fn handle_pre_tool_use(
    state: &Path,
    s: &Settings,
    e: &Event,
    event: &Value,
) -> Result<Option<Value>> {
    let lean_out = crate::run::pre_tool_use_hook(event);
    let tool = hook_tool_name(event);
    let Some(input) = hook_tool_input(event) else {
        return Ok(lean_out);
    };
    let project = project_of(&e.cwd);
    if project.is_empty() || project == "personal" {
        return Ok(lean_out);
    }
    let dir = state.join("memory-hook");
    let session_id = safe_session_id(&e.session);
    let path = session_path(&dir, &e.session);
    let db = s.db(state);

    if is_edit_tool(tool) {
        let plans = planned_edits(input, &e.cwd);
        let Some(anchor) =
            extract_edit_path(input, &e.cwd).or_else(|| plans.first().map(|p| p.anchor.clone()))
        else {
            return Ok(lean_out);
        };
        let mut st = load_session(&path);
        let ceiling = s.host_turn_budget();
        let intent = TurnIntent::from_tool_event(e, &st);
        if resolve_turn_state(Some(&st), &intent, ceiling, ceiling).effective_budget == 0 {
            if s.activity {
                crate::state::ensure_private_dir(&dir)?;
                note_recall_outcome(
                    s,
                    &dir,
                    "tool_moment_skip",
                    &project,
                    &session_id,
                    &[],
                    Some("budget_full"),
                    0,
                );
            }
            return Ok(lean_out);
        }
        // The anchored-memory read runs beside the daemon round trip and the doc-hint probe below instead of ahead of
        // them: each was a serial wait on the edit's critical path (#612). Same rows, same `shown` filter.
        let memory_job = db.is_file().then(|| {
            let (db, anchor, project, shown) = (
                db.clone(),
                anchor.clone(),
                project.clone(),
                st.shown.clone(),
            );
            std::thread::spawn(move || anchored_memories_for_edit(&db, &anchor, &project, &shown))
        });
        // The impact radius of the edited definitions replaces the file-level dependents line; a file with no
        // definition on the edited lines (or not in the graph, or changed since indexing) keeps that line (#417).
        // Prefer the warm daemon pool when a resident daemon is running, falling back to a single local reader (#592, #597).
        // A file outside the project (another repo, a linked worktree) skips the code graph entirely (#602).
        #[cfg(feature = "code")]
        let graph_anchor = code_graph_anchor(&anchor);
        #[cfg(feature = "code")]
        let code_db = graph_anchor
            .as_ref()
            .and_then(|_| crate::app::code_db_in(state, Path::new(&e.cwd)).ok())
            .filter(|p| p.is_file());
        #[cfg(feature = "code")]
        let (impact_lines, impact_mapped, dependents, cached_anchor_text) =
            if let (Some(db_path), Some(rel_anchor)) = (code_db.as_ref(), graph_anchor.as_ref()) {
                let (owned, cached_text) =
                    collect_edit_sites(Path::new(&e.cwd), rel_anchor, &plans);
                let via_daemon = if s.resident {
                    daemon_edit_impact(state, &db, &e.cwd, rel_anchor, &owned, &st.impact_shown)
                } else {
                    None
                };
                if let Some(reply) = via_daemon {
                    (reply.lines, reply.mapped, reply.deps, cached_text)
                } else {
                    let conn = footnote_code::open_reader(db_path).ok();
                    let (lines, mapped) = conn.as_ref().map_or_else(
                        || (vec![], vec![]),
                        |c| edit_impact_from_owned(c, &owned, &st.impact_shown),
                    );
                    let deps = conn
                        .as_ref()
                        .filter(|_| !mapped.contains(rel_anchor))
                        .and_then(|c| {
                            footnote_code::file_dependents_in(
                                c,
                                rel_anchor,
                                TOOL_MOMENT_DEPENDENTS_LIMIT + 1,
                            )
                            .ok()
                        })
                        .unwrap_or_default();
                    (lines, mapped, deps, cached_text)
                }
            } else {
                (vec![], vec![], vec![], None)
            };
        #[cfg(not(feature = "code"))]
        let (impact_lines, impact_mapped, dependents, cached_anchor_text) = {
            let impact_lines: Vec<(String, String)> = vec![];
            let impact_mapped: Vec<String> = vec![];
            let dependents: Vec<String> = vec![];
            let cached_anchor_text: Option<String> = None;
            (impact_lines, impact_mapped, dependents, cached_anchor_text)
        };
        #[cfg(all(feature = "code", not(feature = "library")))]
        let _ = cached_anchor_text;
        #[cfg(not(all(feature = "library", not(feature = "code"))))]
        let _ = &cached_anchor_text;
        let dependents_line = if !dependents.is_empty() {
            let shown_deps: Vec<&str> = dependents
                .iter()
                .take(TOOL_MOMENT_DEPENDENTS_LIMIT)
                .map(String::as_str)
                .collect();
            let more = if dependents.len() > TOOL_MOMENT_DEPENDENTS_LIMIT {
                ", …"
            } else {
                ""
            };
            let line = format!(
                "Code-graph dependents of {anchor}: {}{more}",
                shown_deps.join(", ")
            );
            let key = footnote_core::hash(line.as_bytes())[..16].to_string();
            (!st.impact_shown.contains(&key)).then_some((line, key))
        } else {
            None
        };
        #[cfg(feature = "library")]
        let mut doc_hints = probe_jit_doc_hints_with_text(
            state,
            Path::new(&e.cwd),
            &anchor,
            &st.docs_shown,
            cached_anchor_text.as_deref(),
        );
        #[cfg(not(feature = "library"))]
        let mut doc_hints: Vec<String> = vec![];

        let (raw_count, mut memories) = match memory_job {
            Some(job) => job
                .join()
                .map_err(|_| anyhow::anyhow!("anchored-memory read panicked"))??,
            None => (0, vec![]),
        };
        if memories.is_empty()
            && dependents_line.is_none()
            && doc_hints.is_empty()
            && impact_lines.is_empty()
        {
            if s.activity {
                crate::state::ensure_private_dir(&dir)?;
                note_recall_outcome(
                    s,
                    &dir,
                    "tool_moment_skip",
                    &project,
                    &session_id,
                    &[],
                    Some(
                        if raw_count > 0 || !impact_mapped.is_empty() || !dependents.is_empty() {
                            "already_shown"
                        } else {
                            "no_match"
                        },
                    ),
                    0,
                );
            }
            return Ok(lean_out);
        }

        // Open SharedDeliverySync only when there is at least one candidate to arbitrate (#592).
        crate::state::ensure_private_dir(&dir)?;
        let sync = SharedDeliverySync::open(&dir, &mut st, e, &project, &db, false);
        memories.retain(|m| m["id"].as_i64().is_some_and(|id| !st.shown.contains(&id)));
        doc_hints.retain(|site| !st.docs_shown.iter().any(|s| s.eq_ignore_ascii_case(site)));
        if memories.is_empty()
            && dependents_line.is_none()
            && doc_hints.is_empty()
            && impact_lines.is_empty()
        {
            note_recall_outcome(
                s,
                &dir,
                "tool_moment_skip",
                &project,
                &session_id,
                &[],
                Some("already_shown"),
                0,
            );
            return Ok(lean_out);
        }

        let mut alloc = TurnAllocator::new(ceiling);
        alloc.set_compact_join();
        alloc.set_title(
            TurnSection::ToolMemories,
            format!("Anchored memories for {anchor}"),
        );
        for (idx, m) in memories.into_iter().enumerate() {
            let fit = if s.pointer_packing && idx >= s.recall_full_top_k.min(TOOL_MOMENT_LIMIT) {
                MemoryFitPolicy::PointerOnly
            } else {
                MemoryFitPolicy::FullOrPointer
            };
            alloc.push_memory(
                TurnSection::ToolMemories,
                0.92 - (idx as f64) * 0.03,
                idx,
                m,
                MemoryLineStyle::ShortRecall,
                fit,
            );
        }
        if let Some((line, _)) = &dependents_line {
            alloc.push_block(TurnSection::CodeDependents, 0.85, 0, line.clone());
        }
        for (rank, (line, _)) in impact_lines.iter().enumerate() {
            alloc.push_block(
                TurnSection::CodeDependents,
                0.85 - (rank as f64) * 0.01,
                rank,
                line.clone(),
            );
        }
        #[cfg(feature = "library")]
        let doc_hint_sites =
            if let Some((line, emitted_sites)) = format_jit_doc_hint(&anchor, &doc_hints) {
                alloc.push_block(TurnSection::DocHints, JIT_DOCS_SCORE, 0, line);
                emitted_sites
            } else {
                Vec::new()
            };
        #[cfg(not(feature = "library"))]
        let doc_hint_sites: Vec<String> = Vec::new();
        let allocated = sync.allocate_and_commit(
            &dir,
            &path,
            &mut st,
            &db,
            &intent,
            ceiling,
            ceiling,
            alloc,
            &doc_hint_sites,
            false,
            |st, allocated| {
                let mut delivered: Vec<String> = impact_lines
                    .iter()
                    .filter(|(line, _)| allocated.text.contains(line.as_str()))
                    .map(|(_, key)| key.clone())
                    .collect();
                if let Some((line, key)) = &dependents_line
                    && allocated.text.contains(line.as_str())
                {
                    delivered.push(key.clone());
                }
                merge_impact_shown(&mut st.impact_shown, &delivered);
            },
        )?;
        if allocated.text.is_empty() {
            note_recall_outcome(
                s,
                &dir,
                "tool_moment_skip",
                &project,
                &session_id,
                &[],
                Some("budget_full"),
                0,
            );
            return Ok(lean_out);
        }
        let hit_ids: Vec<Value> = allocated
            .memories
            .iter()
            .map(|(_, m, _)| m["id"].clone())
            .collect();
        note_recall_outcome(
            s,
            &dir,
            "tool_moment",
            &project,
            &session_id,
            &hit_ids,
            Some("file_edit"),
            hit_ids.len(),
        );
        return Ok(merge_tool_context(e, lean_out, allocated.text));
    }

    let issue_query = if is_shell_tool(tool) {
        input
            .get("command")
            .or_else(|| input.get("CommandLine"))
            .and_then(Value::as_str)
            .and_then(extract_gh_issue_create_query)
    } else if is_create_issue_tool(tool) {
        extract_create_issue_query(input)
    } else {
        None
    };

    if let Some(query) = issue_query {
        if !db.exists() {
            return Ok(lean_out);
        }
        crate::state::ensure_private_dir(&dir)?;
        let mut st = load_session(&path);
        let ceiling = s.host_turn_budget();
        let intent = TurnIntent::from_tool_event(e, &st);
        if resolve_turn_state(Some(&st), &intent, ceiling, ceiling).effective_budget == 0 {
            note_recall_outcome(
                s,
                &dir,
                "tool_moment_skip",
                &project,
                &session_id,
                &[],
                Some("budget_full"),
                0,
            );
            return Ok(lean_out);
        }
        let sync = SharedDeliverySync::open(&dir, &mut st, e, &project, &db, false);
        let signals = extract_task_signals(&query, &e.cwd);
        let recall_q = build_recall_query(&query, &signals);
        let mut hits = recall(s, &db, &project, &recall_q, &signals.anchors, 12)?;
        let mut raw_count = 0usize;
        let mut picked = Vec::new();
        if let Some(list) = hits["memories"].as_array_mut() {
            list.retain(|m| {
                is_non_personal_in_scope(m, &project)
                    && passes_floors(m, s.effective_cos_floor(), s.inject_floor)
            });
            raw_count = list.len();
            list.retain(|m| m["id"].as_i64().is_some_and(|id| !st.shown.contains(&id)));
            list.sort_by_key(|m| !has_memory_tag(m, "locked"));
            list.truncate(TOOL_MOMENT_LIMIT);
            picked = list.clone();
        }
        if picked.is_empty() {
            note_recall_outcome(
                s,
                &dir,
                "tool_moment_skip",
                &project,
                &session_id,
                &[],
                Some(if raw_count > 0 {
                    "already_shown"
                } else {
                    "no_match"
                }),
                0,
            );
            return Ok(lean_out);
        }
        let mut alloc = TurnAllocator::new(ceiling);
        alloc.set_title(
            TurnSection::ToolMemories,
            "Relevant decisions and memories for issue",
        );
        for (idx, m) in picked.into_iter().enumerate() {
            let score = if has_memory_tag(&m, "locked") {
                0.95 - (idx as f64) * 0.01
            } else {
                recall_relevance_prob(&m, idx)
            };
            let fit = if s.pointer_packing && idx >= s.recall_full_top_k.min(TOOL_MOMENT_LIMIT) {
                MemoryFitPolicy::PointerOnly
            } else {
                MemoryFitPolicy::FullOrPointer
            };
            alloc.push_memory(
                TurnSection::ToolMemories,
                score,
                idx,
                m,
                MemoryLineStyle::ShortRecall,
                fit,
            );
        }
        let allocated = sync.allocate_and_commit(
            &dir,
            &path,
            &mut st,
            &db,
            &intent,
            ceiling,
            ceiling,
            alloc,
            &[],
            false,
            |_, _| {},
        )?;
        if allocated.memories.is_empty() {
            note_recall_outcome(
                s,
                &dir,
                "tool_moment_skip",
                &project,
                &session_id,
                &[],
                Some("budget_full"),
                0,
            );
            return Ok(lean_out);
        }
        let hit_ids: Vec<Value> = allocated
            .memories
            .iter()
            .map(|(_, m, _)| m["id"].clone())
            .collect();
        let anchor_hits = allocated
            .memories
            .iter()
            .filter(|(_, m, _)| m["match"] == "anchor")
            .count();
        note_recall_outcome(
            s,
            &dir,
            "tool_moment",
            &project,
            &session_id,
            &hit_ids,
            Some("issue_create"),
            anchor_hits,
        );
        return Ok(merge_tool_context(e, lean_out, allocated.text));
    }

    Ok(lean_out)
}

#[cfg(all(test, feature = "code"))]
mod edit_impact_scope_tests {
    use super::*;

    #[test]
    fn code_graph_anchor_rejects_files_outside_the_project() {
        for raw in [
            r"C:\other\foo.rs",
            "C:/Users/me/worktrees/app/src/App.jsx",
            "/tmp/foo.rs",
            "../outside.rs",
            r"..\outside.rs",
            "src/../../outside.rs",
        ] {
            assert_eq!(code_graph_anchor(raw), None, "{raw}");
        }
    }

    #[test]
    fn code_graph_anchor_normalizes_in_repo_files() {
        assert_eq!(
            code_graph_anchor("src/lib.rs").as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(
            code_graph_anchor(r"./src\lib.rs").as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(
            code_graph_anchor(&edit_anchor(r".\src\hook\pre_tool.rs", "D:/repo").unwrap())
                .as_deref(),
            Some("src/hook/pre_tool.rs")
        );
    }

    #[test]
    fn edit_outside_cwd_never_reaches_the_daemon() {
        let dir = tempfile::tempdir().unwrap();
        // A pid file makes `call_running_daemon` dial; an out-of-project anchor must return before it does.
        std::fs::write(dir.path().join("daemon.pid"), "1").unwrap();
        let mem_db = dir.path().join("memory.db");
        let cwd = "D:/repo";
        for raw in [r"C:\other\foo.rs", "/tmp/foo.rs", "../outside.rs"] {
            let anchor = edit_anchor(raw, cwd).unwrap_or_else(|| raw.to_string());
            let started = std::time::Instant::now();
            assert!(daemon_edit_impact(dir.path(), &mem_db, cwd, &anchor, &[], &[]).is_none());
            assert!(
                started.elapsed() < std::time::Duration::from_millis(50),
                "{raw}"
            );
        }
    }

    #[test]
    fn collect_edit_sites_skips_files_outside_the_project() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "fn a() {}\nfn b() {}\n").unwrap();
        let change = Some(EditChange::Replace(vec![(
            "fn a() {}".into(),
            Some("fn a() { 1; }".into()),
            false,
        )]));
        let plans = vec![
            PlannedEdit {
                anchor: r"./src\lib.rs".into(),
                change: change.clone(),
            },
            PlannedEdit {
                anchor: r"C:\other\lib.rs".into(),
                change,
            },
        ];
        let (owned, text) = collect_edit_sites(dir.path(), "src/lib.rs", &plans);
        assert_eq!(owned.len(), 1);
        assert_eq!(owned[0].0, "src/lib.rs");
        assert_eq!(text.as_deref(), Some("fn a() {}\nfn b() {}\n"));
    }
}
