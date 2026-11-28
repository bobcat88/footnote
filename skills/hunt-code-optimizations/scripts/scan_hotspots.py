#!/usr/bin/env python3
"""Static hotspot scanner (v5) for Footnote Rust, Python, and JS/React codebases.

Scans production code (skipping tests, examples, benches, #[cfg(...test...)] blocks,
and vendored sqlite3 C bindings by default) for performance, layout, SQLite/Tantivy/IPC,
algorithmic/SIMD, robustness (UTF-8 slicing, critical error drops, unbounded caches),
and cross-file duplication / cross-crate seam smells.
"""

from __future__ import annotations

import argparse
import json
import re
from collections import Counter, defaultdict
from dataclasses import asdict, dataclass
from pathlib import Path


EXCLUDED_PARTS = {
    "target",
    ".git",
    ".venv",
    "node_modules",
    "dist",
    "artifacts",
    "libsqlite3-sys-patch",
}

TEST_DIR_PARTS = {"tests", "examples", "benches"}

PATTERN_RULES: list[tuple[str, str, re.Pattern[str], bool]] = [
    ("O1_regex", "Regex::new (verify OnceLock)", re.compile(r"\b(?:regex::)?Regex::new\s*\("), False),
    ("O1_sql", "dynamic prepare(&format!(...))", re.compile(r"\.prepare\s*\(\s*&?\s*format!\s*\("), False),
    ("O1_sql", "uncached Connection::prepare", re.compile(r"\.prepare\s*\("), False),
    ("O1_sql", "raw conn/tx SQL query/exec in loop", re.compile(r"\b(?:tx|c|conn|db)\.?(?:execute|query_row|query_map|query)\s*\("), True),
    ("O1_sql", "SQL query/exec in loop", re.compile(r"\.(?:prepare|prepare_cached|execute|query_row|query_map|query)\s*\("), True),
    ("O1_io", "canonicalize(root) on path helper", re.compile(r"fs::canonicalize\s*\(\s*(?:root|abs_root|base)\b"), False),
    ("O1_io", "fs/process syscall in loop", re.compile(r"(?:std::fs::(?:canonicalize|metadata|symlink_metadata|read_to_string|read_dir|read|write)|Command::new|no_links|sync_all)\s*\("), True),
    ("O1_io", "sync_all / fsync call", re.compile(r"\.sync_all\s*\("), False),
    ("O1_io", "Command::new spawn", re.compile(r"Command::new\s*\("), False),
    ("O1_env", "std::env::var lookup", re.compile(r"std::env::var(?:_os)?\s*\("), False),
    ("O1_fmt", "write! hex formatting loop", re.compile(r'write!\s*\([^,]+,\s*"[^"]*\{[^}]*:0?2[xX]\}'), False),
    ("O2_alloc", "case-folding alloc inside filter/retain", re.compile(r"\.(?:retain|filter)\s*\([^)]*\.to_(?:ascii_)?lowercase\("), False),
    ("O2_alloc", "sort_by_key with alloc", re.compile(r"\.sort_by_key\s*\([^)]*(?:\.to_(?:ascii_)?lowercase\(|format!\s*\()"), False),
    ("O2_alloc", "collect::<Vec>()[..] or .join()", re.compile(r"\.collect::<Vec<[^>]*>>\s*\(\s*\)\s*(?:\[|\.join\s*\()"), False),
    ("O2_alloc", "to_ascii_lowercase().as_str() literal check", re.compile(r"\.to_ascii_lowercase\(\)\s*\.as_str\(\)"), False),
    ("O2_alloc", "split_whitespace().collect().join() chain", re.compile(r"\.split_whitespace\(\)\s*\.collect::<Vec<[^>]*>>\s*\(\s*\)\s*\.join\("), False),
    ("O2_layout", "nested Vec<Vec<num>> allocation", re.compile(r"\bVec<\s*Vec<\s*(?:f64|f32|u8|i8)\b"), False),
    ("O3_ipc", "unbuffered writeln! on stream/out", re.compile(r"\bwriteln!\s*\(\s*(?:out|stream|stdout)\b"), False),
    ("O3_sync", "per-item Mutex<Option<_>> vec", re.compile(r"\.map\s*\([^)]*Mutex::new\s*\(\s*None\s*\)"), False),
    ("O3_ts", "QueryCursor::new() in loop", re.compile(r"\bQueryCursor::new\s*\("), True),
    ("O3_tantivy", "Tantivy STORED | FAST field (verify .doc() calls)", re.compile(r"\bSTORED\s*\|\s*FAST\b|\bFAST\s*\|\s*STORED\b"), False),
    ("O3_sql", "bulk PRAGMA synchronous=OFF (check cache_size)", re.compile(r"PRAGMA\s+synchronous\s*=\s*OFF"), False),
    ("O4_json", "serde_json::Value DOM parse in loop", re.compile(r"serde_json::from_(?:str|slice)::<Value>"), True),
    ("O4_simd", "naive .windows(N).any() byte scan (use memchr::memmem)", re.compile(r"\.windows\s*\(\s*\d+\s*\)\s*\.any\s*\("), False),
    ("O4_zstd", "zstd::decode_all full buffer (stream via Decoder)", re.compile(r"\bzstd::decode_all\s*\("), False),
    ("O4_crypto", "cipher/HMAC key expansion (check ctx cache)", re.compile(r"(?:Aes256::new|hmac::Key::new|Encryptor::<Aes256>::new|Decryptor::<Aes256>::new)\s*\("), False),
    ("O6_utf8", "raw slice &[..n] (verify UTF-8 char boundary)", re.compile(r"&\s*[A-Za-z_][A-Za-z0-9_]*\s*\[\s*\.\.\s*[A-Za-z_0-9]+\s*\]"), False),
    ("O6_drop_io", "silent let _ = on write/flush/commit/rename/sync", re.compile(r"^\s*let\s+_\s*=.*\.(?:write(?:_all)?|flush|commit|rename|sync_all|sync_data|unlock)\s*\("), False),
    ("O6_unbounded_cache", "unbounded global Mutex<HashMap> cache (check eviction)", re.compile(r"(?:OnceLock|LazyLock)<\s*Mutex<\s*HashMap<"), False),
    ("O6_box_leak_raii", "Box::leak/from_raw manual lifetime (prefer Arc/RAII)", re.compile(r"\bBox::(?:leak|from_raw)\s*\("), False),
    ("O6_unwrap_peek", "peek().is_some() before unwrap (prefer if let Some)", re.compile(r"\.peek\(\)\.is_some\(\)"), False),
    ("O8_discarded_key", "call(...)[key] may discard expensive multi-branch result", re.compile(r'\b[a-z_][a-z0-9_:]*\s*\([^)]*\)\s*\[\s*"[a-z_]+"\s*\]'), False),
    ("O8_loop_to_vec", "serde_json::to_vec/to_string inside loop", re.compile(r"serde_json::to_(?:vec|string)(?:_pretty)?\s*\("), True),
    ("O8_seam_db_open", "DB/config helper called inside loop (check hoisted Connection/Config)", re.compile(r"\b(?:product_settings|load_footnote_ignore|semantic::identity|footnote_code::(?:outline|lookup))\s*\("), True),
    ("O2_alloc", "alloc/clone in loop", re.compile(r"(?:\.clone\(\)|\.to_string\(\)|\.to_lowercase\(\)|\.to_uppercase\(\)|\.to_ascii_lowercase\(\)|format!\s*\(|\.collect::<Vec)"), True),
    ("O2_json", "serde_json::Value / json! usage", re.compile(r"(?:serde_json::Value\b|serde_json::json!\s*\()"), False),
    ("O6_panic", "unwrap/expect in prod code", re.compile(r"\.(?:unwrap|expect)\s*\("), False),
    ("O6_drop", "silent let _ = discard", re.compile(r"^\s*let\s+_\s*="), False),
    ("O2_sig", "immutable &Vec/&String/&PathBuf param", re.compile(r"\bfn\s+[A-Za-z0-9_]+\s*(?:<[^>]*>)?\s*\([^)]*&\s*(?!mut\b)(?:Vec<|String\b|PathBuf\b)"), False),
]

PY_RULES: list[tuple[str, str, re.Pattern[str], bool]] = [
    ("O1_py", "O(N^2) sum/join generator in loop", re.compile(r"\b(?:sum|''.join)\s*\(.+\bfor\b"), True),
    ("O1_py", "re.compile in function/loop", re.compile(r"\bre\.compile\s*\("), True),
    ("O1_py", "session.get_inputs()/outputs() in loop", re.compile(r"\.get_(?:inputs|outputs)\s*\("), True),
    ("O2_py", ".encode() inside loop", re.compile(r"\.encode\s*\("), True),
]

JS_RULES: list[tuple[str, str, re.Pattern[str], bool]] = [
    ("O1_js", "new RegExp inside function/loop", re.compile(r"\bnew\s+RegExp\s*\("), False),
    ("O2_js", "JSON.stringify in helper/render", re.compile(r"\bJSON\.stringify\s*\("), False),
    ("O2_js", ".map(String) array alloc", re.compile(r"\.map\s*\(\s*String\s*\)"), False),
]

FN_START_RE = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+([A-Za-z0-9_]+)\b")
MULTI_BOOL_RE = re.compile(r"\bfn\s+([A-Za-z0-9_]+)\s*(?:<[^>]*>)?\s*\(([^)]*)\)")
LOOP_START_RE = re.compile(r"\b(?:for\s+.+\s+in\s+|while\s+|loop\s*\{)")
CFG_TEST_RE = re.compile(r"#\s*\[\s*cfg\s*\([^]]*\btest\b")
ONCE_LOCK_RE = re.compile(r"(?:OnceLock|LazyLock)::new|get_or_init")
UNINIT_CONTAINER_RE = re.compile(r"\b(?:Vec|HashMap|HashSet|BTreeMap|BTreeSet|String)::new\s*\(\s*\)")
SPLIT_SLASH_RE = re.compile(r"\.split\s*\(\s*'/'\s*\)")
SYMLINK_META_RE = re.compile(r"(?:std::fs::)?symlink_metadata\s*\(")

UTF8_SLICE_RE = re.compile(r"&\s*([A-Za-z_][A-Za-z0-9_]*)\s*\[\s*\.\.\s*([A-Za-z_0-9]+)\s*\]")
BYTE_BUF_NAMES = {
    "buf", "bytes", "raw", "data", "hits", "parts", "digest", "derived", "digits",
    "slice", "arr", "vec", "vals", "rows", "items", "out", "src", "dst",
    "key", "iv", "mac", "salt", "hmac", "page", "block",
}
PRIV_FN_RE = re.compile(r"^\s*(?:async\s+)?fn\s+([a-z][a-z0-9_]{5,})\s*(?:<|\()")
GENERIC_FN_NAMES = {
    "default", "new", "run", "parse", "open", "load", "read", "write", "search",
    "index", "status", "helper", "format", "encode", "decode", "render", "verify",
    "check", "build", "clean", "close", "flush", "reset", "clear", "count",
    "insert", "update", "delete", "remove", "create", "fetch", "query", "handle",
    "dispatch", "execute", "process", "extract", "collect", "validate", "resolve",
    "normalize",
}


@dataclass
class Finding:
    crate: str
    file: str
    line: int
    category: str
    label: str
    snippet: str


def infer_crate(rel_path: str) -> str:
    parts = Path(rel_path).parts
    if len(parts) >= 2 and parts[0] == "crates":
        return f"footnote-{parts[1]}"
    if len(parts) >= 3 and parts[0] == "apps" and parts[1] == "launcher":
        return "footnote-launcher-ui" if parts[2] == "src" else "footnote-launcher"
    if parts and parts[0] == "src":
        return "footnote-bin"
    if parts and parts[0] == "tools":
        return "tools-py"
    return "other"


def strip_line_comment(line: str) -> str:
    in_str = False
    escaped = False
    i = 0
    while i < len(line):
        ch = line[i]
        if escaped:
            escaped = False
            i += 1
            continue
        if ch == "\\" and in_str:
            escaped = True
            i += 1
            continue
        if ch == '"':
            in_str = not in_str
            i += 1
            continue
        if not in_str and ch == "/" and i + 1 < len(line) and line[i + 1] == "/":
            return line[:i]
        i += 1
    return line


def count_braces_outside_strings(text: str) -> tuple[int, int]:
    opens = 0
    closes = 0
    in_str = False
    escaped = False
    for ch in text:
        if escaped:
            escaped = False
            continue
        if ch == "\\" and in_str:
            escaped = True
            continue
        if ch == '"':
            in_str = not in_str
            continue
        if not in_str:
            if ch == "{":
                opens += 1
            elif ch == "}":
                closes += 1
    return opens, closes


def iter_prod_rust_lines(text: str):
    """Yield (line_no, raw_line, code, opens, closes, brace_depth) for non-test lines."""
    brace_depth = 0
    skip_cfg_test = False
    pending_cfg_test = False
    test_start_depth = 0
    in_block_comment = False

    for idx, raw_line in enumerate(text.splitlines(), start=1):
        line = raw_line
        if in_block_comment:
            if "*/" in line:
                line = line.split("*/", 1)[1]
                in_block_comment = False
            else:
                continue
        while "/*" in line:
            before, after = line.split("/*", 1)
            if "*/" in after:
                line = before + " " + after.split("*/", 1)[1]
            else:
                line = before
                in_block_comment = True
                break

        code = strip_line_comment(line)
        opens, closes = count_braces_outside_strings(code)

        if not skip_cfg_test and CFG_TEST_RE.search(code):
            pending_cfg_test = True

        if pending_cfg_test:
            if opens > 0:
                skip_cfg_test = True
                pending_cfg_test = False
                test_start_depth = brace_depth
            elif ";" in code:
                pending_cfg_test = False
            brace_depth += opens - closes
            if skip_cfg_test and brace_depth <= test_start_depth:
                skip_cfg_test = False
            continue

        if skip_cfg_test:
            brace_depth += opens - closes
            if brace_depth <= test_start_depth:
                skip_cfg_test = False
            continue

        yield idx, raw_line, code, opens, closes, brace_depth
        brace_depth += opens - closes


def scan_rust_text(text: str, rel_path: str) -> tuple[list[Finding], list[dict]]:
    findings: list[Finding] = []
    long_fns: list[dict] = []
    crate = infer_crate(rel_path)
    lines = text.splitlines()

    loop_depths: list[int] = []
    fn_stack: list[tuple[str, int, int]] = []
    recent_split_slash_loop_end = -10

    for idx, raw_line, code, opens, closes, brace_depth in iter_prod_rust_lines(text):
        fn_match = FN_START_RE.match(code)
        if fn_match and ";" not in code.split("{", 1)[0]:
            fn_stack.append((fn_match.group(1), idx, brace_depth))

        mb = MULTI_BOOL_RE.search(code)
        if mb:
            params = mb.group(2)
            bool_count = len(re.findall(r":\s*bool\b", params))
            if bool_count >= 2:
                findings.append(
                    Finding(
                        crate=crate,
                        file=rel_path,
                        line=idx,
                        category="O7_api",
                        label=f"multi-bool signature ({bool_count} bools)",
                        snippet=raw_line.strip()[:120],
                    )
                )

        if LOOP_START_RE.search(code) and opens > 0:
            loop_depths.append(brace_depth)
            if SPLIT_SLASH_RE.search(code):
                recent_split_slash_loop_end = idx + 25

        in_loop = len(loop_depths) > 0

        if not in_loop and idx <= recent_split_slash_loop_end and SYMLINK_META_RE.search(code):
            findings.append(
                Finding(
                    crate=crate,
                    file=rel_path,
                    line=idx,
                    category="O1_io",
                    label="duplicate symlink_metadata after path split('/') loop",
                    snippet=raw_line.strip()[:120],
                )
            )

        for cat, label, pat, need_loop in PATTERN_RULES:
            if need_loop and not in_loop:
                continue
            if pat.search(code):
                if label.startswith("Regex::new"):
                    window = "\n".join(lines[max(0, idx - 3) : min(len(lines), idx + 1)])
                    if ONCE_LOCK_RE.search(window):
                        continue
                if label == "uncached Connection::prepare" and re.search(r"\.prepare\s*\(\s*&?\s*format!\s*\(", code):
                    continue
                if label == "SQL query/exec in loop" and re.search(r"\b(?:tx|c|conn|db)\.?(?:execute|query_row|query_map|query)\s*\(", code):
                    continue
                if label == "silent let _ = discard" and re.search(r"\.(?:write(?:_all)?|flush|commit|rename|sync_all|sync_data|unlock)\s*\(", code):
                    continue
                if cat == "O6_utf8":
                    m = UTF8_SLICE_RE.search(code)
                    if m and m.group(1).lower() in BYTE_BUF_NAMES:
                        continue
                    window = "\n".join(lines[max(0, idx - 3) : min(len(lines), idx + 2)])
                    if any(
                        g in window
                        for g in (
                            "is_char_boundary",
                            "floor_char_boundary",
                            "as_bytes",
                            "bytes[",
                            "buf[",
                            "slice[",
                            "data[",
                            ".find(",
                            ".rfind(",
                        )
                    ):
                        continue
                findings.append(
                    Finding(
                        crate=crate,
                        file=rel_path,
                        line=idx,
                        category=cat,
                        label=label,
                        snippet=raw_line.strip()[:120],
                    )
                )

        if ".sort_by(" in code:
            lookahead = "\n".join(lines[idx : min(len(lines), idx + 4)])
            if ".truncate(" in lookahead:
                findings.append(
                    Finding(
                        crate=crate,
                        file=rel_path,
                        line=idx,
                        category="O4_algo",
                        label="sort_by() before .truncate() (use select_nth_unstable_by)",
                        snippet=raw_line.strip()[:120],
                    )
                )

        if UNINIT_CONTAINER_RE.search(code) and "let mut " in code:
            lookahead = "\n".join(lines[idx : min(len(lines), idx + 4)])
            if LOOP_START_RE.search(lookahead):
                findings.append(
                    Finding(
                        crate=crate,
                        file=rel_path,
                        line=idx,
                        category="O2_cap",
                        label="let mut Container::new() before loop (check with_capacity)",
                        snippet=raw_line.strip()[:120],
                    )
                )

        after_depth = brace_depth + opens - closes

        while loop_depths and after_depth <= loop_depths[-1]:
            loop_depths.pop()
            if idx <= recent_split_slash_loop_end:
                recent_split_slash_loop_end = idx + 10

        while fn_stack and after_depth <= fn_stack[-1][2] and closes > 0:
            fname, fstart, _ = fn_stack.pop()
            flen = idx - fstart + 1
            if flen >= 120:
                long_fns.append(
                    {"crate": crate, "file": rel_path, "fn": fname, "start": fstart, "end": idx, "lines": flen}
                )

    return findings, long_fns


def find_duplicate_private_fns(rust_sources: list[tuple[str, str]]) -> list[Finding]:
    """Flag non-generic private fn names duplicated across >= 2 files in the same crate."""
    by_crate_fn: dict[tuple[str, str], list[tuple[str, int]]] = defaultdict(list)
    for rel_path, text in rust_sources:
        crate = infer_crate(rel_path)
        seen_in_file: set[str] = set()
        for idx, _raw_line, code, _opens, _closes, _depth in iter_prod_rust_lines(text):
            m = PRIV_FN_RE.match(code)
            if not m:
                continue
            fn_name = m.group(1)
            if fn_name in GENERIC_FN_NAMES or fn_name in seen_in_file:
                continue
            seen_in_file.add(fn_name)
            by_crate_fn[(crate, fn_name)].append((rel_path, idx))

    findings: list[Finding] = []
    for (crate, fn_name), occs in sorted(by_crate_fn.items()):
        if len(occs) < 2:
            continue
        all_files = [f for f, _ln in occs]
        for rel_path, idx in occs[1:]:
            others = ", ".join(f for f in all_files if f != rel_path)
            findings.append(
                Finding(
                    crate=crate,
                    file=rel_path,
                    line=idx,
                    category="O7_dup_fn",
                    label="duplicate private fn across files in same crate",
                    snippet=f"fn {fn_name} also in {others}"[:120],
                )
            )
    return findings


def scan_python_text(text: str, rel_path: str) -> list[Finding]:
    findings: list[Finding] = []
    crate = infer_crate(rel_path)
    loop_indents: list[int] = []
    for idx, raw in enumerate(text.splitlines(), start=1):
        stripped = raw.lstrip()
        if not stripped or stripped.startswith("#"):
            continue
        indent = len(raw) - len(stripped)
        while loop_indents and indent <= loop_indents[-1]:
            loop_indents.pop()
        if re.match(r"^(?:for|while)\b.+:\s*$", stripped):
            loop_indents.append(indent)
            continue
        in_loop = len(loop_indents) > 0
        for cat, label, pat, need_loop in PY_RULES:
            if need_loop and not in_loop:
                continue
            if pat.search(stripped):
                findings.append(
                    Finding(crate=crate, file=rel_path, line=idx, category=cat, label=label, snippet=stripped[:120])
                )
    return findings


def scan_js_text(text: str, rel_path: str) -> list[Finding]:
    findings: list[Finding] = []
    crate = infer_crate(rel_path)
    for idx, raw in enumerate(text.splitlines(), start=1):
        code = raw.split("//", 1)[0].strip()
        if not code:
            continue
        for cat, label, pat, _ in JS_RULES:
            if pat.search(code):
                findings.append(
                    Finding(crate=crate, file=rel_path, line=idx, category=cat, label=label, snippet=code[:120])
                )
    return findings


def is_test_path(p: Path) -> bool:
    if any(part in TEST_DIR_PARTS for part in p.parts):
        return True
    name = p.name
    return name.endswith("_tests.rs") or name.endswith("_test.rs") or name.startswith("test_") or ".test." in name


def iter_source_files(root: Path, include_tests: bool = False) -> tuple[list[Path], list[Path], list[Path]]:
    rust_files: list[Path] = []
    py_files: list[Path] = []
    js_files: list[Path] = []

    for base in [root / "src", root / "crates", root / "apps" / "launcher" / "src-tauri" / "src"]:
        if not base.exists():
            continue
        for p in sorted(base.rglob("*.rs")):
            if any(part in EXCLUDED_PARTS for part in p.parts):
                continue
            if not include_tests and is_test_path(p):
                continue
            rust_files.append(p)

    tools_dir = root / "tools"
    if tools_dir.exists():
        for p in sorted(tools_dir.rglob("*.py")):
            if any(part in EXCLUDED_PARTS for part in p.parts):
                continue
            if not include_tests and is_test_path(p):
                continue
            py_files.append(p)

    ui_dir = root / "apps" / "launcher" / "src"
    if ui_dir.exists():
        for ext in ("*.js", "*.jsx", "*.ts", "*.tsx"):
            for p in sorted(ui_dir.rglob(ext)):
                if any(part in EXCLUDED_PARTS for part in p.parts):
                    continue
                if not include_tests and is_test_path(p):
                    continue
                js_files.append(p)

    return rust_files, py_files, js_files


def run_scan(root: Path, include_tests: bool = False) -> dict:
    all_findings: list[Finding] = []
    all_long_fns: list[dict] = []
    file_counts: Counter[str] = Counter()
    rust_sources: list[tuple[str, str]] = []

    rust_files, py_files, js_files = iter_source_files(root, include_tests=include_tests)

    for path in rust_files:
        rel = path.relative_to(root).as_posix()
        text = path.read_text(encoding="utf-8", errors="replace")
        rust_sources.append((rel, text))
        findings, long_fns = scan_rust_text(text, rel)
        all_findings.extend(findings)
        all_long_fns.extend(long_fns)
        file_counts[infer_crate(rel)] += 1

    all_findings.extend(find_duplicate_private_fns(rust_sources))

    for path in py_files:
        rel = path.relative_to(root).as_posix()
        text = path.read_text(encoding="utf-8", errors="replace")
        all_findings.extend(scan_python_text(text, rel))
        file_counts[infer_crate(rel)] += 1

    for path in js_files:
        rel = path.relative_to(root).as_posix()
        text = path.read_text(encoding="utf-8", errors="replace")
        all_findings.extend(scan_js_text(text, rel))
        file_counts[infer_crate(rel)] += 1

    by_crate_cat: dict[str, Counter[str]] = defaultdict(Counter)
    by_file_score: Counter[str] = Counter()
    for f in all_findings:
        by_crate_cat[f.crate][f.label] += 1
        by_file_score[f.file] += 1

    all_long_fns.sort(key=lambda x: x["lines"], reverse=True)
    return {
        "files_scanned": dict(file_counts),
        "total_findings": len(all_findings),
        "by_crate": {k: dict(v.most_common()) for k, v in sorted(by_crate_cat.items())},
        "top_files": by_file_score.most_common(25),
        "long_functions": all_long_fns[:40],
        "findings": [asdict(f) for f in all_findings],
    }


def render_markdown(report: dict) -> str:
    lines: list[str] = [
        "# Footnote Static Hotspot Scan (v5)",
        "",
        f"Total production findings (excluding tests/examples/benches & `#[cfg(...test...)]`): **{report['total_findings']}**",
        "",
        "## Files Scanned per Area",
        "| Crate / Area | Source Files |",
        "|---|---:|",
    ]
    for crate, cnt in sorted(report["files_scanned"].items()):
        lines.append(f"| `{crate}` | {cnt} |")

    lines.extend(["", "## Top 25 Hotspot Files", "| File | Findings |", "|---|---:|"])
    for file, cnt in report["top_files"]:
        lines.append(f"| `{file}` | {cnt} |")

    lines.extend(["", "## Findings by Area & Rule"])
    for crate, counts in report["by_crate"].items():
        lines.append(f"### `{crate}`")
        for label, cnt in counts.items():
            lines.append(f"- **{label}**: {cnt}")

    lines.extend(["", "## Largest Functions (>= 120 lines)", "| Crate | Function | Location | Lines |", "|---|---|---|---:|"])
    for fn in report["long_functions"]:
        lines.append(f"| `{fn['crate']}` | `{fn['fn']}` | `{fn['file']}:{fn['start']}-{fn['end']}` | {fn['lines']} |")

    lines.extend(["", "## Detailed Highlights (High-Signal Categories)"])
    high_cats = {
        "O1_regex", "O1_sql", "O1_io", "O1_env", "O1_fmt", "O1_py", "O1_js",
        "O2_js", "O2_sig", "O2_cap", "O2_layout",
        "O3_ipc", "O3_sync", "O3_ts", "O3_tantivy", "O3_sql",
        "O4_json", "O4_simd", "O4_zstd", "O4_crypto", "O4_algo",
        "O6_panic", "O6_drop_io", "O6_utf8",
        "O6_unbounded_cache", "O6_box_leak_raii", "O6_unwrap_peek",
        "O7_api", "O7_dup_fn",
        "O8_discarded_key", "O8_loop_to_vec", "O8_seam_db_open",
    }
    grouped: dict[str, list[dict]] = defaultdict(list)
    high_labels = {
        "case-folding alloc inside filter/retain",
        "sort_by_key with alloc",
        "collect::<Vec>()[..] or .join()",
        "to_ascii_lowercase().as_str() literal check",
        "split_whitespace().collect().join() chain",
    }
    for item in report["findings"]:
        if item["category"] in high_cats or item["label"] in high_labels:
            grouped[item["crate"]].append(item)

    for crate, items in sorted(grouped.items()):
        lines.append(f"### `{crate}` ({len(items)} high-signal items)")
        for item in items[:90]:
            lines.append(f"- `{item['file']}:{item['line']}` [{item['label']}] `{item['snippet']}`")
        if len(items) > 90:
            lines.append(f"- ... ({len(items) - 90} more in JSON output)")

    return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description="Scan Footnote Rust/Python/JS code for optimization hotspots.")
    parser.add_argument("--root", default=".", help="Repository root path")
    parser.add_argument("--out", help="Optional Markdown report path")
    parser.add_argument("--json-out", help="Optional JSON report path")
    parser.add_argument("--include-tests", action="store_true", help="Also scan tests/examples/benches")
    args = parser.parse_args()

    root = Path(args.root).resolve()
    report = run_scan(root, include_tests=args.include_tests)
    md = render_markdown(report)

    if args.out:
        out_path = Path(args.out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(md, encoding="utf-8")
    else:
        print(md)

    if args.json_out:
        json_path = Path(args.json_out)
        json_path.parent.mkdir(parents=True, exist_ok=True)
        json_path.write_text(json.dumps(report, indent=2), encoding="utf-8")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
