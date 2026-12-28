use super::{
    Lang, MAX_FILE, MAX_FILES, MAX_TOTAL_BYTES, NODE_BUILTINS, PY_STDLIB, RUST_STD, bindings,
    candidates, first, grammar, lang_of, load_tsconfigs, package_of, resolve_js_alias,
    safe_read_repo_bytes, strip_js_ext,
};
use rustc_hash::FxHashSet;
use std::path::Path;
use streaming_iterator::StreamingIterator;
use tree_sitter::{Language, Node, Parser, Query, QueryCursor};

/// The Python distribution that provides an import name, for the names that differ (the rest are
/// the module name, lowercased with `_` and `.` normalized to `-`).
pub fn pypi_name(module: &str) -> String {
    const KNOWN: &[(&str, &str)] = &[
        ("yaml", "pyyaml"),
        ("PIL", "pillow"),
        ("cv2", "opencv-python"),
        ("sklearn", "scikit-learn"),
        ("skimage", "scikit-image"),
        ("bs4", "beautifulsoup4"),
        ("dotenv", "python-dotenv"),
        ("dateutil", "python-dateutil"),
        ("jwt", "pyjwt"),
        ("git", "gitpython"),
        ("attr", "attrs"),
        ("serial", "pyserial"),
        ("OpenSSL", "pyopenssl"),
        ("Crypto", "pycryptodome"),
        ("docx", "python-docx"),
        ("magic", "python-magic"),
    ];
    KNOWN.iter().find(|k| k.0 == module).map_or_else(
        || module.to_lowercase().replace(['_', '.'], "-"),
        |k| k.1.into(),
    )
}

/// Combined Rust query for single-file import detection (`use` and `extern crate`).
pub(super) const RUST_SOURCE_IMPORTS: &str =
    "(use_declaration argument: (_) @imp) (extern_crate_declaration name: (identifier) @ec)";
/// Static JS `import` / `export ... from` query for single-file import detection.
/// Includes the error-recovery shapes for `export ... from "..." with/assert { ... }` (`tree-sitter-javascript` 0.25.0
/// recovers it as a `labeled_statement` labeled `"export"` or a direct `(ERROR "export" ... "from" source: (string) ... "{")`).
pub(super) const JS_STATIC_SOURCE_IMPORTS: &str = concat!(
    "(import_statement source: (string) @s) ",
    "(export_statement source: (string) @s) ",
    "(labeled_statement label: (statement_identifier) @_lbl ",
    "(ERROR \"from\" source: (string) @s \"{\") ",
    "(#eq? @_lbl \"export\")) ",
    "(ERROR \"export\" \"from\" source: (string) @s \"{\")",
);
/// Static TS/TSX `import` / `export ... from` / `import x = require(...)` query for single-file import detection.
/// Includes the error-recovery shapes for `export ... from "..." with/assert { ... }` (`tree-sitter-typescript` 0.23.2
/// recovers it as a `labeled_statement` / `expression_statement` headed by `"export"` or a direct `(ERROR "export" ... "from" source: (string) ... "{")`).
pub(super) const TS_STATIC_SOURCE_IMPORTS: &str = concat!(
    "(import_statement source: (string) @s) ",
    "(export_statement source: (string) @s) ",
    "(import_require_clause source: (string) @s) ",
    "(labeled_statement label: (statement_identifier) @_lbl ",
    "(ERROR \"from\" source: (string) @s \"{\") ",
    "(#eq? @_lbl \"export\")) ",
    "(expression_statement (identifier) @_lbl ",
    "(ERROR \"from\" source: (string) @s \"{\") ",
    "(#eq? @_lbl \"export\")) ",
    "(ERROR \"export\" \"from\" source: (string) @s \"{\")",
);
/// Dynamic JS/TS/TSX `require('...')` and `import('...')` query (run only when prefilter finds hints).
pub(super) const JS_DYNAMIC_SOURCE_IMPORTS: &str = concat!(
    "(call_expression function: (identifier) @f arguments: (arguments) @a) ",
    "(call_expression function: (import) arguments: (arguments) @a)",
);
/// Go `import_spec` path string capture (skips inline comments).
pub(super) const GO_SOURCE_IMPORTS: &str = "(import_spec path: (_) @s)";

/// Unquote a single matching literal quote pair (`"..."`, `'...'`, or `` `...` ``).
pub(super) fn unquote_literal(raw: &str) -> Option<&str> {
    let s = raw.trim();
    let first = s.as_bytes().first().copied()?;
    if matches!(first, b'"' | b'\'' | b'`')
        && s.len() >= 2
        && s.as_bytes().last().copied() == Some(first)
    {
        Some(&s[1..s.len() - 1])
    } else {
        None
    }
}

/// Strip an optional Rust raw identifier prefix (`r#foo` -> `foo`).
pub(super) fn strip_rust_raw(ident: &str) -> &str {
    ident.strip_prefix("r#").unwrap_or(ident)
}

/// Top-level crate roots of a Rust `use` AST node (natively skipping comments and stripping `r#`).
pub(super) fn collect_rust_use_roots(node: Node<'_>, src: &[u8], out: &mut Vec<String>) {
    let mut stack = vec![(node, 0usize)];
    while let Some((cur_node, depth)) = stack.pop() {
        if depth > super::parse::MAX_AST_DEPTH {
            continue;
        }
        match cur_node.kind() {
            "use_list" => {
                let mut cur = cur_node.walk();
                let children: Vec<_> = cur_node.named_children(&mut cur).collect();
                for child in children.into_iter().rev() {
                    stack.push((child, depth + 1));
                }
            }
            "scoped_use_list" => {
                if let Some(path) = cur_node.child_by_field_name("path") {
                    stack.push((path, depth + 1));
                } else if let Some(list) = cur_node.child_by_field_name("list") {
                    stack.push((list, depth + 1));
                }
            }
            "scoped_identifier" => {
                if let Some(target) = cur_node
                    .child_by_field_name("path")
                    .or_else(|| cur_node.child_by_field_name("name"))
                {
                    stack.push((target, depth + 1));
                }
            }
            "use_as_clause" => {
                if let Some(path) = cur_node.child_by_field_name("path") {
                    stack.push((path, depth + 1));
                }
            }
            "use_wildcard" => {
                if let Some(first) = cur_node.named_child(0) {
                    stack.push((first, depth + 1));
                }
            }
            "identifier" | "crate" | "self" | "super" => {
                if let Ok(raw) = cur_node.utf8_text(src) {
                    let clean = strip_rust_raw(raw.trim());
                    if !clean.is_empty() {
                        out.push(clean.to_string());
                    }
                }
            }
            _ => {}
        }
    }
}

/// Extract Python module paths from an `import_statement` or `import_from_statement` AST node.
pub(super) fn collect_python_import_modules(node: Node<'_>, src: &[u8], out: &mut Vec<String>) {
    match node.kind() {
        "import_statement" => {
            let mut cur = node.walk();
            for child in node.named_children(&mut cur) {
                let target = match child.kind() {
                    "dotted_name" => Some(child),
                    "aliased_import" => child.child_by_field_name("name"),
                    _ => None,
                };
                if let Some(n) = target
                    && let Ok(text) = n.utf8_text(src)
                {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        out.push(trimmed.to_string());
                    }
                }
            }
        }
        "import_from_statement" => {
            if let Some(m) = node.child_by_field_name("module_name")
                && let Ok(text) = m.utf8_text(src)
            {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
            }
        }
        _ => {}
    }
}

pub(super) fn is_ident_byte(b: u8, allow_dollar: bool) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || (allow_dollar && b == b'$')
}

pub(super) fn last_import_keyword_end(l: Lang, bytes: &[u8]) -> Option<usize> {
    use std::sync::OnceLock;
    static RUST_AC: OnceLock<Option<aho_corasick::AhoCorasick>> = OnceLock::new();
    static IMPORT_AC: OnceLock<Option<aho_corasick::AhoCorasick>> = OnceLock::new();
    static JS_AC: OnceLock<Option<aho_corasick::AhoCorasick>> = OnceLock::new();

    let (ac, allow_dollar) = match l {
        Lang::Rust => (
            RUST_AC
                .get_or_init(|| aho_corasick::AhoCorasick::new(["use", "extern"]).ok())
                .as_ref()?,
            false,
        ),
        Lang::Python | Lang::Go => (
            IMPORT_AC
                .get_or_init(|| aho_corasick::AhoCorasick::new(["import"]).ok())
                .as_ref()?,
            false,
        ),
        Lang::Js | Lang::Ts | Lang::Tsx => (
            JS_AC
                .get_or_init(|| aho_corasick::AhoCorasick::new(["import", "require", "from"]).ok())
                .as_ref()?,
            true,
        ),
        Lang::Java | Lang::C | Lang::Cpp | Lang::Cobol | Lang::Jcl | Lang::Hlasm => return None,
    };

    let mut last_end = None;
    for m in ac.find_iter(bytes) {
        let s = m.start();
        let e = m.end();
        let prev_ok = s == 0 || !is_ident_byte(bytes[s - 1], allow_dollar);
        let next_ok = e == bytes.len() || !is_ident_byte(bytes[e], allow_dollar);
        if prev_ok && next_ok {
            last_end = Some(e);
        }
    }
    last_end
}

pub(super) fn skip_js_ws_and_comments(bytes: &[u8], mut j: usize) -> usize {
    while j < bytes.len() {
        if bytes[j].is_ascii_whitespace() {
            j += 1;
        } else if bytes.get(j..j + 2) == Some(b"//") {
            j += 2;
            while j < bytes.len() && bytes[j] != b'\n' {
                j += 1;
            }
        } else if bytes.get(j..j + 2) == Some(b"/*") {
            j += 2;
            while j + 1 < bytes.len() && !(bytes[j] == b'*' && bytes[j + 1] == b'/') {
                j += 1;
            }
            j = if j + 1 < bytes.len() {
                j + 2
            } else {
                bytes.len()
            };
        } else {
            break;
        }
    }
    j
}

/// Fast byte prefilter for dynamic JS/TS/TSX `require(...)` or `import(...)` expressions.
pub(super) fn has_js_dynamic_import_hint(bytes: &[u8]) -> bool {
    use std::sync::OnceLock;
    static DYN_AC: OnceLock<Option<aho_corasick::AhoCorasick>> = OnceLock::new();
    let Some(ac) = DYN_AC
        .get_or_init(|| aho_corasick::AhoCorasick::new(["require", "import"]).ok())
        .as_ref()
    else {
        return true;
    };
    ac.find_iter(bytes).any(|m| {
        let s = m.start();
        let e = m.end();
        if s > 0 && is_ident_byte(bytes[s - 1], true) {
            return false;
        }
        if bytes[s..e] == *b"require" {
            e == bytes.len() || !is_ident_byte(bytes[e], true)
        } else {
            bytes.get(skip_js_ws_and_comments(bytes, e)) == Some(&b'(')
        }
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum QuoteKind {
    Single,
    Double,
    Backtick,
    PyTripleSingle,
    PyTripleDouble,
    RustRaw(usize),
}

pub(super) struct LexState {
    depth: usize,
    line_comment: bool,
    block_comment: usize,
    quote: Option<QuoteKind>,
    escape: bool,
    prev_non_cr: u8,
}

impl LexState {
    fn new() -> Self {
        Self {
            depth: 0,
            line_comment: false,
            block_comment: 0,
            quote: None,
            escape: false,
            prev_non_cr: 0,
        }
    }
}

/// Detect a Rust raw string (`r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`) at `i`, returning `(hashes, body_start)`.
pub(super) fn rust_raw_string_start(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    if bytes[i] != b'r' {
        return None;
    }
    let prefix_ok = i == 0
        || !is_ident_byte(bytes[i - 1], false)
        || (matches!(bytes[i - 1], b'b' | b'c') && (i == 1 || !is_ident_byte(bytes[i - 2], false)));
    if !prefix_ok {
        return None;
    }
    let mut j = i + 1;
    let mut hashes = 0usize;
    while j < bytes.len() && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    (bytes.get(j) == Some(&b'"')).then_some((hashes, j + 1))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StepKind {
    CommentOrWs,
    ClosedQuote,
    DelimiterOrToken,
    SemicolonAtZero,
    Newline,
}

/// Advance lexical state by one token/byte starting at `i`, returning `(next_i, kind)`.
pub(super) fn step_lex(
    l: Lang,
    text: &str,
    bytes: &[u8],
    i: usize,
    st: &mut LexState,
) -> (usize, StepKind) {
    let len = bytes.len();
    let b = bytes[i];

    if st.line_comment {
        if b == b'\n' {
            st.line_comment = false;
            return (i + 1, StepKind::Newline);
        }
        if b != b'\r' {
            st.prev_non_cr = b;
        }
        return (i + 1, StepKind::CommentOrWs);
    }

    if st.block_comment > 0 {
        if l == Lang::Rust && b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            st.block_comment += 1;
            return (i + 2, StepKind::CommentOrWs);
        }
        if b == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
            st.block_comment -= 1;
            return (i + 2, StepKind::CommentOrWs);
        }
        return (i + 1, StepKind::CommentOrWs);
    }

    if let Some(q) = st.quote {
        match q {
            QuoteKind::RustRaw(hashes) => {
                if b == b'"'
                    && i + 1 + hashes <= len
                    && bytes[i + 1..i + 1 + hashes].iter().all(|&c| c == b'#')
                {
                    st.quote = None;
                    st.prev_non_cr = b'#';
                    return (i + 1 + hashes, StepKind::ClosedQuote);
                }
                if b != b'\r' {
                    st.prev_non_cr = b;
                }
                return (i + 1, StepKind::CommentOrWs);
            }
            QuoteKind::PyTripleSingle | QuoteKind::PyTripleDouble => {
                let delim = if q == QuoteKind::PyTripleSingle {
                    b'\''
                } else {
                    b'"'
                };
                if st.escape {
                    st.escape = false;
                } else if b == b'\\' {
                    st.escape = true;
                } else if b == delim && i + 3 <= len && bytes[i..i + 3] == [delim, delim, delim] {
                    st.quote = None;
                    st.prev_non_cr = delim;
                    return (i + 3, StepKind::ClosedQuote);
                }
                if b != b'\r' {
                    st.prev_non_cr = b;
                }
                return (i + 1, StepKind::CommentOrWs);
            }
            QuoteKind::Single | QuoteKind::Double | QuoteKind::Backtick => {
                let delim = match q {
                    QuoteKind::Single => b'\'',
                    QuoteKind::Double => b'"',
                    QuoteKind::Backtick => b'`',
                    _ => b'"',
                };
                let allows_escape = !(q == QuoteKind::Backtick && l == Lang::Go);
                if st.escape {
                    st.escape = false;
                } else if allows_escape && b == b'\\' {
                    st.escape = true;
                } else if b == delim {
                    st.quote = None;
                    st.prev_non_cr = delim;
                    return (i + 1, StepKind::ClosedQuote);
                }
                if b != b'\r' {
                    st.prev_non_cr = b;
                }
                return (i + 1, StepKind::CommentOrWs);
            }
        }
    }

    if l == Lang::Python && b == b'#' {
        st.line_comment = true;
        return (i + 1, StepKind::CommentOrWs);
    }
    if l != Lang::Python && b == b'/' && i + 1 < len {
        if bytes[i + 1] == b'/' {
            st.line_comment = true;
            return (i + 2, StepKind::CommentOrWs);
        }
        if bytes[i + 1] == b'*' {
            st.block_comment = 1;
            return (i + 2, StepKind::CommentOrWs);
        }
    }

    if l == Lang::Rust {
        if let Some((hashes, body_start)) = rust_raw_string_start(bytes, i) {
            st.quote = Some(QuoteKind::RustRaw(hashes));
            st.prev_non_cr = b'"';
            return (body_start, StepKind::DelimiterOrToken);
        }
        if b == b'\'' {
            if bytes.get(i + 1) == Some(&b'\\') {
                st.quote = Some(QuoteKind::Single);
                st.escape = true;
                st.prev_non_cr = b'\\';
                return (i + 2, StepKind::DelimiterOrToken);
            }
            if text.is_char_boundary(i + 1)
                && let Some(ch) = text[i + 1..].chars().next()
                && !matches!(ch, '\'' | '\n' | '\r')
                && bytes.get(i + 1 + ch.len_utf8()) == Some(&b'\'')
            {
                st.prev_non_cr = b'\'';
                return (i + 1 + ch.len_utf8() + 1, StepKind::ClosedQuote);
            }
            // Lifetime `'a` or `'_`: never open a character quote.
            st.prev_non_cr = b'\'';
            return (i + 1, StepKind::DelimiterOrToken);
        }
    }

    if l == Lang::Python
        && matches!(b, b'"' | b'\'')
        && i + 3 <= len
        && bytes[i..i + 3] == [b, b, b]
    {
        st.quote = Some(if b == b'\'' {
            QuoteKind::PyTripleSingle
        } else {
            QuoteKind::PyTripleDouble
        });
        st.prev_non_cr = b;
        return (i + 3, StepKind::DelimiterOrToken);
    }

    let kind = match b {
        b'"' => {
            st.quote = Some(QuoteKind::Double);
            StepKind::DelimiterOrToken
        }
        b'\'' => {
            st.quote = Some(QuoteKind::Single);
            StepKind::DelimiterOrToken
        }
        b'`' if !matches!(l, Lang::Rust | Lang::Python) => {
            st.quote = Some(QuoteKind::Backtick);
            StepKind::DelimiterOrToken
        }
        b'(' | b'{' | b'[' => {
            st.depth += 1;
            StepKind::DelimiterOrToken
        }
        b')' | b'}' | b']' => {
            st.depth = st.depth.saturating_sub(1);
            StepKind::DelimiterOrToken
        }
        b';' if st.depth == 0 => StepKind::SemicolonAtZero,
        b'\n' => StepKind::Newline,
        c if c.is_ascii_whitespace() => StepKind::CommentOrWs,
        _ => StepKind::DelimiterOrToken,
    };
    if b != b'\r' {
        st.prev_non_cr = b;
    }
    (i + 1, kind)
}

/// Seed lexical state over `text[..last_end]` and scan forward from `last_end` to a safe statement end,
/// so parsing `&text[..end]` from byte 0 preserves enclosing comment/group/string context and skips trailing code.
pub(super) fn statement_scan_end(l: Lang, text: &str, last_end: usize) -> usize {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut st = LexState::new();
    let mut i = 0usize;
    while i < last_end {
        let (next_i, _) = step_lex(l, text, bytes, i, &mut st);
        i = next_i;
    }
    if i >= len {
        return len;
    }

    let mut saw_token_after_kw = false;
    while i < len {
        let was_line_comment = st.line_comment;
        let prev_non_cr = st.prev_non_cr;
        let (next_i, kind) = step_lex(l, text, bytes, i, &mut st);
        i = next_i;
        match kind {
            StepKind::ClosedQuote | StepKind::DelimiterOrToken => {
                saw_token_after_kw = true;
            }
            StepKind::SemicolonAtZero => break,
            StepKind::Newline if st.depth == 0 && l != Lang::Rust => {
                let py_cont = l == Lang::Python && !was_line_comment && prev_non_cr == b'\\';
                if !py_cont && saw_token_after_kw {
                    break;
                }
            }
            _ => {}
        }
    }

    if i <= len && text.is_char_boundary(i) {
        i
    } else {
        len
    }
}

pub(super) fn import_scan_slice(l: Lang, text: &str) -> &str {
    let Some(last_end) = last_import_keyword_end(l, text.as_bytes()) else {
        return "";
    };
    let end = statement_scan_end(l, text, last_end);
    &text[..end]
}

/// Language tag for an outside (non-relative, non-stdlib, non-builtin) module specifier.
pub(super) fn outside_import_lang(l: Lang, module: &str) -> Option<&'static str> {
    if module.is_empty()
        || module.starts_with(['.', '/', '~', '#'])
        || module.starts_with("@/")
        || module.contains("://")
    {
        return None;
    }
    let head = first(module);
    match l {
        Lang::Rust => (!RUST_STD.contains(&head)).then_some("rust"),
        Lang::Python => (!PY_STDLIB.split(' ').any(|s| s == head)).then_some("python"),
        Lang::Go => module
            .split('/')
            .next()
            .is_some_and(|h| h.contains('.'))
            .then_some("go"),
        Lang::Js | Lang::Ts | Lang::Tsx => (!module.starts_with("node:")
            && !NODE_BUILTINS.split(' ').any(|s| s == head))
        .then_some("javascript"),
        Lang::Java | Lang::C | Lang::Cpp | Lang::Cobol | Lang::Jcl | Lang::Hlasm => None,
    }
}

/// Normalized npm package name from a module specifier (`@org/pkg/sub` -> `@org/pkg`, `react-dom/client` -> `react-dom`).
pub(super) fn npm_package_name(module: &str) -> Option<String> {
    if let Some(rest) = module.strip_prefix('@') {
        let mut parts = rest.splitn(3, '/');
        let scope = parts.next().filter(|s| !s.is_empty())?;
        let name = parts.next().filter(|s| !s.is_empty())?;
        Some(format!("@{scope}/{name}"))
    } else {
        module
            .split('/')
            .next()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }
}

pub(super) struct SourceImportQueries {
    language: Language,
    query: Query,
    dynamic_query: Option<Query>,
}

pub(super) fn source_import_queries(l: Lang) -> Option<&'static SourceImportQueries> {
    use std::sync::OnceLock;
    static RUST: OnceLock<Option<SourceImportQueries>> = OnceLock::new();
    static PYTHON: OnceLock<Option<SourceImportQueries>> = OnceLock::new();
    static GO: OnceLock<Option<SourceImportQueries>> = OnceLock::new();
    static JS: OnceLock<Option<SourceImportQueries>> = OnceLock::new();
    static TS: OnceLock<Option<SourceImportQueries>> = OnceLock::new();
    static TSX: OnceLock<Option<SourceImportQueries>> = OnceLock::new();

    let slot = match l {
        Lang::Rust => &RUST,
        Lang::Python => &PYTHON,
        Lang::Go => &GO,
        Lang::Js => &JS,
        Lang::Ts => &TS,
        Lang::Tsx => &TSX,
        Lang::Java | Lang::C | Lang::Cpp | Lang::Cobol | Lang::Jcl | Lang::Hlasm => return None,
    };
    slot.get_or_init(|| {
        let (language, _, default_imp) = grammar(l)?;
        let query_src = match l {
            Lang::Rust => RUST_SOURCE_IMPORTS,
            Lang::Go => GO_SOURCE_IMPORTS,
            Lang::Js => JS_STATIC_SOURCE_IMPORTS,
            Lang::Ts | Lang::Tsx => TS_STATIC_SOURCE_IMPORTS,
            _ => default_imp,
        };
        let query = Query::new(&language, query_src).ok()?;
        let dynamic_query = if matches!(l, Lang::Js | Lang::Ts | Lang::Tsx) {
            Some(Query::new(&language, JS_DYNAMIC_SOURCE_IMPORTS).ok()?)
        } else {
            None
        };
        Some(SourceImportQueries {
            language,
            query,
            dynamic_query,
        })
    })
    .as_ref()
}

/// Extract external imports from a single source text using the tree-sitter parser and stdlib/builtin filters.
/// Accepted `lang` values: `"rust"`, `"python"`, `"go"`, `"javascript"`, `"typescript"`, `"tsx"`.
/// Returns sorted, deduplicated `(language, package)` pairs (`"typescript"` and `"tsx"` report `"javascript"`).
pub fn imports_in_source(lang: &str, text: &str) -> Vec<(&'static str, String)> {
    let l = match lang {
        "rust" => Lang::Rust,
        "python" => Lang::Python,
        "go" => Lang::Go,
        "javascript" => Lang::Js,
        "typescript" => Lang::Ts,
        "tsx" => Lang::Tsx,
        _ => return Vec::new(),
    };
    let slice = import_scan_slice(l, text);
    if slice.is_empty() {
        return Vec::new();
    }
    let Some(qs) = source_import_queries(l) else {
        return Vec::new();
    };
    thread_local! {
        static TL: std::cell::RefCell<(Parser, Option<Lang>, QueryCursor)> =
            std::cell::RefCell::new((Parser::new(), None, QueryCursor::new()));
    }
    let src = slice.as_bytes();
    let mut modules: Vec<String> = Vec::new();
    let ok = TL.with(|cell| {
        let Ok(mut state) = cell.try_borrow_mut() else {
            return false;
        };
        let (parser, cur_lang, cur) = &mut *state;
        if *cur_lang != Some(l) {
            if parser.set_language(&qs.language).is_err() {
                *cur_lang = None;
                return false;
            }
            *cur_lang = Some(l);
        }
        let Some(tree) = parser.parse(src, None) else {
            return false;
        };
        if super::parse::ast_depth_exceeds(tree.root_node(), super::parse::MAX_AST_DEPTH) {
            return false;
        }
        let mut it = cur.matches(&qs.query, tree.root_node(), src);
        while let Some(m) = it.next() {
            match l {
                Lang::Rust if m.pattern_index == 0 => {
                    for c in m.captures() {
                        collect_rust_use_roots(c.node, src, &mut modules);
                    }
                }
                Lang::Rust => {
                    for c in m.captures() {
                        if let Ok(name) = c.node.utf8_text(src) {
                            let clean = strip_rust_raw(name.trim());
                            if !clean.is_empty() {
                                modules.push(clean.to_string());
                            }
                        }
                    }
                }
                Lang::Python => {
                    for c in m.captures() {
                        collect_python_import_modules(c.node, src, &mut modules);
                    }
                }
                Lang::Go | Lang::Js | Lang::Ts | Lang::Tsx => {
                    for c in m.captures() {
                        if let Ok(raw) = c.node.utf8_text(src)
                            && let Some(spec) = unquote_literal(raw)
                        {
                            modules.push(spec.to_string());
                        }
                    }
                }
                Lang::Java | Lang::C | Lang::Cpp | Lang::Cobol | Lang::Jcl | Lang::Hlasm => {}
            }
        }
        if let Some(dyn_q) = qs.dynamic_query.as_ref()
            && has_js_dynamic_import_hint(src)
        {
            let mut dyn_it = cur.matches(dyn_q, tree.root_node(), src);
            let first_string_arg = |args: Node<'_>| -> Option<String> {
                let mut arg_cur = args.walk();
                let arg = args
                    .named_children(&mut arg_cur)
                    .find(|n| n.kind() != "comment")?;
                if arg.kind() != "string" {
                    return None;
                }
                let raw = arg.utf8_text(src).ok()?;
                unquote_literal(raw).map(str::to_string)
            };
            while let Some(m) = dyn_it.next() {
                if m.pattern_index == 0 {
                    let caps = m.captures();
                    if let [f, a] = caps
                        && f.node.utf8_text(src).ok() == Some("require")
                        && let Some(spec) = first_string_arg(a.node)
                    {
                        modules.push(spec);
                    }
                } else {
                    for c in m.captures() {
                        if let Some(spec) = first_string_arg(c.node) {
                            modules.push(spec);
                        }
                    }
                }
            }
        }
        true
    });
    if !ok {
        return Vec::new();
    }

    let mut out = std::collections::BTreeSet::new();
    for m in modules {
        let Some(tag) = outside_import_lang(l, &m) else {
            continue;
        };
        let pkg = if matches!(l, Lang::Js | Lang::Ts | Lang::Tsx) {
            let Some(name) = npm_package_name(&m) else {
                continue;
            };
            name
        } else {
            package_of(l, &m)
        };
        if !pkg.is_empty() {
            out.insert((tag, pkg));
        }
    }
    out.into_iter().collect()
}

/// The outside packages the project's source imports, as (language, package name as its manager names it), for the stack
/// detector (#304). Standard library and the project's own modules are left out; Java is not covered. Same parser and the
/// same notion of "local" as the code graph.
pub fn imports(root: &Path) -> Vec<(&'static str, String)> {
    import_counts(root).into_iter().map(|(k, _)| k).collect()
}

/// `imports` with how many import statements name each package (one per statement, not per file), so callers can rank libraries.
pub fn import_counts(root: &Path) -> Vec<((&'static str, String), usize)> {
    import_counts_with(root, MAX_FILES, MAX_TOTAL_BYTES)
}

/// `import_counts` with its file and byte caps as arguments: it reads the same files as `parse` would under them, in path
/// order, and stops at the first file that would pass the byte budget (#585).
pub(super) fn import_counts_with(
    root: &Path,
    max_files: usize,
    max_bytes: u64,
) -> Vec<((&'static str, String), usize)> {
    import_counts_with_stats(root, max_files, max_bytes).0
}

/// CommonJS `require("x")`: a call to the identifier `require` whose first argument is a string. The JavaScript, TypeScript
/// and TSX grammars share these node kinds, so the query compiles against each of them.
pub(super) const REQUIRE_QUERY: &str =
    "(call_expression function: (identifier) @f arguments: (arguments . (string) @s))";

/// How much work an import scan did, so a test can check that queries are compiled once per language and files parsed once (#520).
#[derive(Default)]
pub(super) struct ImportScanStats {
    pub(super) imp_queries_compiled: usize,
    pub(super) require_queries_compiled: usize,
    pub(super) parses: usize,
}

/// Package counts keyed by (language, package), as `import_counts` returns them.
pub(super) type ImportCounts = Vec<((&'static str, String), usize)>;
/// A file the import scan reads: its path, language and bytes.
pub(super) type ImportFile = (String, Lang, Vec<u8>);

/// `import_counts_with`, also returning what the scan did.
pub(super) fn import_counts_with_stats(
    root: &Path,
    max_files: usize,
    max_bytes: u64,
) -> (ImportCounts, ImportScanStats) {
    let all = candidates(root);
    let tsconfigs = load_tsconfigs(root, &all);
    let canon_root = std::fs::canonicalize(root).ok();
    let mut clean_dirs = FxHashSet::default();
    let mut bad_dirs = FxHashSet::default();
    let mut files: Vec<ImportFile> = Vec::new();
    let mut js_stems: FxHashSet<String> = FxHashSet::default();
    let mut held: u64 = 0;
    for rel in &all {
        let Some(l) = lang_of(rel).filter(|l| {
            !matches!(
                l,
                Lang::Java | Lang::C | Lang::Cpp | Lang::Cobol | Lang::Jcl | Lang::Hlasm
            )
        }) else {
            continue;
        };
        if files.len() >= max_files {
            break;
        }
        if let Some(b) = safe_read_repo_bytes(
            root,
            canon_root.as_deref(),
            rel,
            MAX_FILE,
            &mut clean_dirs,
            &mut bad_dirs,
        ) {
            let len = b.len() as u64;
            if held.saturating_add(len) > max_bytes {
                break;
            }
            held += len;
            if matches!(l, Lang::Ts | Lang::Tsx | Lang::Js) {
                js_stems.insert(strip_js_ext(rel).to_string());
            }
            files.push((rel.clone(), l, b));
        }
    }
    let stems: FxHashSet<String> = all
        .iter()
        .flat_map(|p| {
            p.split('/')
                .map(|s| s.split('.').next().unwrap_or(s).replace('-', "_"))
        })
        .collect();
    // The project's own names: Rust workspace crates (as code spells them) and the Go module path.
    let own: FxHashSet<String> = all
        .iter()
        .filter(|p| p.ends_with("Cargo.toml") || p.ends_with("go.mod"))
        .filter_map(|p| {
            safe_read_repo_bytes(
                root,
                canon_root.as_deref(),
                p,
                MAX_FILE,
                &mut clean_dirs,
                &mut bad_dirs,
            )
            .and_then(|b| String::from_utf8(b).ok())
        })
        .flat_map(|t| {
            if let Some(name) = super::cargo_package_name(&t) {
                return vec![name];
            }
            t.lines()
                .filter_map(|l| {
                    let l = l.trim();
                    if let Some(m) = l.strip_prefix("module ") {
                        return Some(m.trim().to_string());
                    }
                    let (k, v) = l.split_once('=')?;
                    (k.trim() == "name").then(|| super::strip_quotes(v).replace('-', "_"))
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let mut stats = ImportScanStats::default();
    let mut found: std::collections::BTreeMap<(&'static str, String), usize> = Default::default();
    // One grammar, import query and (for JavaScript and TypeScript) require query per language, compiled before any file is
    // read; files are then taken a language at a time so the parser switches grammar once per language, not once per file.
    let mut by_lang: Vec<(Lang, Vec<&ImportFile>)> = Vec::new();
    for f in &files {
        match by_lang.iter_mut().find(|(l, _)| *l == f.1) {
            Some((_, group)) => group.push(f),
            None => by_lang.push((f.1, vec![f])),
        }
    }
    struct CountQueries {
        language: tree_sitter::Language,
        imp: Query,
        require: Option<Query>,
    }
    fn count_queries(l: Lang) -> Option<(&'static CountQueries, bool)> {
        use std::sync::OnceLock;
        macro_rules! slot {
            ($l:expr) => {{
                static CELL: OnceLock<Option<CountQueries>> = OnceLock::new();
                let mut compiled = false;
                let entry = CELL.get_or_init(|| {
                    compiled = true;
                    let (language, _, imp_src) = grammar($l)?;
                    let imp = Query::new(&language, imp_src).ok()?;
                    let require = matches!($l, Lang::Js | Lang::Ts | Lang::Tsx)
                        .then(|| Query::new(&language, REQUIRE_QUERY).ok())
                        .flatten();
                    Some(CountQueries {
                        language,
                        imp,
                        require,
                    })
                });
                entry.as_ref().map(|q| (q, compiled))
            }};
        }
        match l {
            Lang::Rust => slot!(Lang::Rust),
            Lang::Python => slot!(Lang::Python),
            Lang::Go => slot!(Lang::Go),
            Lang::Js => slot!(Lang::Js),
            Lang::Ts => slot!(Lang::Ts),
            Lang::Tsx => slot!(Lang::Tsx),
            Lang::Java => slot!(Lang::Java),
            Lang::C => slot!(Lang::C),
            Lang::Cpp | Lang::Cobol | Lang::Jcl | Lang::Hlasm => None,
        }
    }
    let mut parser = Parser::new();
    let mut cur = QueryCursor::new();
    for (l, group) in &by_lang {
        let l = *l;
        let Some((cached, compiled)) = count_queries(l) else {
            continue;
        };
        if compiled {
            stats.imp_queries_compiled += 1;
            if matches!(l, Lang::Js | Lang::Ts | Lang::Tsx) {
                stats.require_queries_compiled += 1;
            }
        }
        let q = &cached.imp;
        let require = cached.require.as_ref();
        if parser.set_language(&cached.language).is_err() {
            continue;
        }
        for (rel, _, src) in group {
            stats.parses += 1;
            let Some(tree) = parser.parse(src, None) else {
                continue;
            };
            if super::parse::ast_depth_exceeds(tree.root_node(), super::parse::MAX_AST_DEPTH) {
                continue;
            }
            let mut modules: Vec<String> = Vec::new();
            let mut it = cur.matches(q, tree.root_node(), src.as_slice());
            while let Some(m) = it.next() {
                for c in m.captures() {
                    match l {
                        // The AST extractors skip comments, strip `r#` and read `use {a::B, c::D}` and nested lists.
                        Lang::Rust => collect_rust_use_roots(c.node, src, &mut modules),
                        Lang::Python => collect_python_import_modules(c.node, src, &mut modules),
                        _ => {
                            if let Ok(text) = c.node.utf8_text(src) {
                                modules.extend(bindings(l, text).into_iter().map(|(_, m)| m));
                            }
                        }
                    }
                }
            }
            // CommonJS `require("x")`, read from the same tree.
            if let Some(rq) = &require {
                let mut it = cur.matches(rq, tree.root_node(), src.as_slice());
                while let Some(m) = it.next() {
                    let t: Vec<&str> = m
                        .captures()
                        .iter()
                        .map(|c| c.node.utf8_text(src).unwrap_or(""))
                        .collect();
                    if let [f, s] = t[..]
                        && f == "require"
                    {
                        modules.push(s.trim_matches(['"', '\'', '`']).to_string());
                    }
                }
            }
            for m in modules {
                let Some(name) = outside_import_lang(l, &m) else {
                    continue;
                };
                let head = first(&m);
                let aliased_local = matches!(l, Lang::Ts | Lang::Tsx | Lang::Js)
                    && resolve_js_alias(&tsconfigs, rel, &m, &js_stems).is_some();
                let local_project = aliased_local
                    || stems.contains(&head.replace('-', "_"))
                    || match l {
                        Lang::Rust => own.contains(&head.replace('-', "_")),
                        // `app` owns `app` and `app/x`, not `app-plugin`.
                        Lang::Go => own.iter().any(|o| {
                            m == *o
                                || m.strip_prefix(o.as_str())
                                    .is_some_and(|r| r.starts_with('/'))
                        }),
                        _ => false,
                    };
                if !local_project {
                    *found.entry((name, package_of(l, &m))).or_default() += 1;
                }
            }
        }
    }
    (found.into_iter().collect(), stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_in_source_deep_rust_use_does_not_overflow() {
        let mut src = String::from("use ");
        for _ in 0..600 {
            src.push('{');
        }
        src.push_str("serde::Serialize");
        for _ in 0..600 {
            src.push('}');
        }
        src.push(';');
        let got = imports_in_source("rust", &src);
        assert!(got.is_empty());
    }
}
