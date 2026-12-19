//! Source-level extractors for environment variables, file I/O, config keys, and HTTP routes.

use super::config::{file_ext, is_cobol_ext, is_config_file, is_jcl_ext};
use super::lex::{
    all_string_literals_in, count_braces, find_call_string_args, first_string_literal,
    parse_rust_enum_variant, parse_rust_fn_name, strip_comments_lang, to_kebab_case,
};
use super::mainframe::{scan_cobol_exec_io, scan_jcl_dd_io};
use super::sql::extract_sql_tables;
use super::{Collector, Direction, IoCategory};
use aho_corasick::AhoCorasick;
use std::sync::OnceLock;

pub(super) fn line_in_ranges(line: usize, ranges: Option<&[(usize, usize)]>) -> bool {
    match ranges {
        None => true,
        Some(rs) => rs.iter().any(|(s, e)| line >= *s && line <= *e),
    }
}

pub(super) fn analyze_source_file(
    text: &str,
    path: &str,
    ranges: Option<&[(usize, usize)]>,
    collector: &mut Collector,
) {
    analyze_source_file_mode(text, path, ranges, collector, false);
}

pub(super) fn analyze_source_file_mode(
    text: &str,
    path: &str,
    ranges: Option<&[(usize, usize)]>,
    collector: &mut Collector,
    routes_and_tables_only: bool,
) {
    let ext = file_ext(path).to_ascii_lowercase();
    if is_cobol_ext(&ext) {
        scan_cobol_exec_io(text, path, ranges, collector);
        return;
    }
    if is_jcl_ext(&ext) {
        if !routes_and_tables_only {
            scan_jcl_dd_io(text, path, ranges, collector);
        }
        return;
    }
    let is_sql_file = ext == "sql";
    let is_rust = ext == "rs";
    let is_py = ext == "py";
    let is_js = matches!(
        ext.as_str(),
        "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs"
    );
    let is_go = ext == "go";
    let is_java = ext == "java";

    let mut in_block_comment = false;
    let mut in_rust_subcommand_enum = false;
    let mut rust_brace_depth: i32 = 0;
    let mut pending_tauri_command = false;

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line =
            strip_comments_lang(raw_line, is_py, is_sql_file, is_rust, &mut in_block_comment);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let in_scope = line_in_ranges(line_no, ranges);

        // Track Rust clap Subcommand enums even across scope boundaries so variants inside scope are caught.
        if is_rust {
            if trimmed.contains("derive(") && trimmed.contains("Subcommand") {
                in_rust_subcommand_enum = true;
                rust_brace_depth = 0;
            } else if in_rust_subcommand_enum {
                let prev_depth = rust_brace_depth;
                rust_brace_depth += count_braces(trimmed);
                if prev_depth == 1
                    && in_scope
                    && let Some(variant) = parse_rust_enum_variant(trimmed)
                {
                    let cli_name = to_kebab_case(variant);
                    collector.add(
                        IoCategory::Routes,
                        &format!("cli:{cli_name}"),
                        Direction::Input,
                        "cli",
                        path,
                        line_no,
                    );
                }
                if prev_depth > 0 && rust_brace_depth <= 0 {
                    in_rust_subcommand_enum = false;
                }
            }

            if trimmed.contains("#[tauri::command") {
                pending_tauri_command = true;
            } else if pending_tauri_command {
                if let Some(fn_name) = parse_rust_fn_name(trimmed) {
                    if in_scope {
                        collector.add(
                            IoCategory::Routes,
                            &format!("tauri:{fn_name}"),
                            Direction::Input,
                            "ipc",
                            path,
                            line_no,
                        );
                    }
                    pending_tauri_command = false;
                } else if !trimmed.starts_with('#') {
                    pending_tauri_command = false;
                }
            }
        }

        if !in_scope {
            continue;
        }

        if is_sql_file {
            extract_sql_tables(trimmed, true, &[], path, line_no, collector);
            continue;
        }

        let lang = LangFlags {
            rust: is_rust,
            js: is_js,
            py: is_py,
            go: is_go,
            java: is_java,
        };
        let literals = all_string_literals_in(trimmed, is_rust);
        if !routes_and_tables_only {
            extract_env_vars(trimmed, lang, path, line_no, collector);
            extract_file_io(trimmed, lang, path, line_no, collector);
            extract_config_refs(trimmed, &literals, path, line_no, collector);
        }
        extract_sql_tables(trimmed, false, &literals, path, line_no, collector);
        extract_routes(trimmed, lang, path, line_no, collector);
    }
}

pub(super) fn is_valid_env_name(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 2 || bytes.len() > 64 {
        return false;
    }
    if !(bytes[0].is_ascii_uppercase() || bytes[0] == b'_') {
        return false;
    }
    let has_letter = bytes.iter().any(u8::is_ascii_uppercase);
    has_letter
        && bytes
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
}

#[derive(Clone, Copy)]
struct LangFlags {
    rust: bool,
    js: bool,
    py: bool,
    go: bool,
    java: bool,
}

#[expect(
    clippy::expect_used,
    reason = "static Aho-Corasick patterns are infallible"
)]
fn extract_env_vars(
    line: &str,
    lang: LangFlags,
    path: &str,
    line_no: usize,
    collector: &mut Collector,
) {
    let LangFlags {
        rust: is_rust,
        js: is_js,
        py: is_py,
        go: is_go,
        java: is_java,
    } = lang;
    // One pass over the line rules out every env marker below (all languages) for most lines.
    static ENV_MARKERS: OnceLock<AhoCorasick> = OnceLock::new();
    let has_marker = ENV_MARKERS
        .get_or_init(|| {
            AhoCorasick::new([
                "env::var(",
                "env::var_os(",
                "option_env!(",
                "env!(",
                "dotenvy::var(",
                "dotenv::var(",
                "env::set_var(",
                ".env(",
                "process.env.",
                "import.meta.env.",
                "Bun.env.",
                "process.env[",
                "Deno.env.get(",
                "Deno.env.set(",
                "os.getenv(",
                "os.environ.get(",
                "environ.get(",
                "os.environ[",
                "environ[",
                "os.putenv(",
                "os.Getenv(",
                "os.LookupEnv(",
                "os.Setenv(",
                "System.getenv(",
            ])
            .expect("static env marker patterns")
        })
        .is_match(line);
    if !has_marker {
        return;
    }
    if is_rust {
        for pat in [
            "env::var(",
            "env::var_os(",
            "option_env!(",
            "env!(",
            "dotenvy::var(",
            "dotenv::var(",
        ] {
            for val in find_call_string_args(line, pat) {
                if is_valid_env_name(val) {
                    collector.add(
                        IoCategory::EnvVars,
                        val,
                        Direction::Input,
                        "env",
                        path,
                        line_no,
                    );
                }
            }
        }
        for pat in ["env::set_var(", ".env("] {
            for val in find_call_string_args(line, pat) {
                if is_valid_env_name(val) {
                    collector.add(
                        IoCategory::EnvVars,
                        val,
                        Direction::Output,
                        "env",
                        path,
                        line_no,
                    );
                }
            }
        }
    }

    if is_js {
        for prefix in ["process.env.", "import.meta.env.", "Bun.env."] {
            let mut rest = line;
            while let Some(pos) = rest.find(prefix) {
                let after = &rest[pos + prefix.len()..];
                let end = after
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(after.len());
                let name = &after[..end];
                if is_valid_env_name(name) {
                    let after_name = after[end..].trim_start();
                    let dir = if after_name.starts_with('=') && !after_name.starts_with("==") {
                        Direction::Output
                    } else {
                        Direction::Input
                    };
                    collector.add(IoCategory::EnvVars, name, dir, "env", path, line_no);
                }
                rest = &after[end..];
            }
        }
        for pat in ["process.env[", "Deno.env.get("] {
            for val in find_call_string_args(line, pat) {
                if is_valid_env_name(val) {
                    collector.add(
                        IoCategory::EnvVars,
                        val,
                        Direction::Input,
                        "env",
                        path,
                        line_no,
                    );
                }
            }
        }
        for val in find_call_string_args(line, "Deno.env.set(") {
            if is_valid_env_name(val) {
                collector.add(
                    IoCategory::EnvVars,
                    val,
                    Direction::Output,
                    "env",
                    path,
                    line_no,
                );
            }
        }
    }

    if is_py {
        for pat in ["os.getenv(", "os.environ.get(", "environ.get("] {
            let mut rest = line;
            let mut offset = 0usize;
            while let Some(pos) = rest.find(pat) {
                let abs_pos = offset + pos;
                let prev_ok = pat != "environ.get("
                    || abs_pos == 0
                    || (!line.as_bytes()[abs_pos - 1].is_ascii_alphanumeric()
                        && line.as_bytes()[abs_pos - 1] != b'_'
                        && line.as_bytes()[abs_pos - 1] != b'.');
                let after = &rest[pos + pat.len()..];
                if prev_ok {
                    let window = &after[..after.floor_char_boundary(after.len().min(256))];
                    if let Some(val) = first_string_literal(window)
                        && is_valid_env_name(val)
                    {
                        collector.add(
                            IoCategory::EnvVars,
                            val,
                            Direction::Input,
                            "env",
                            path,
                            line_no,
                        );
                    }
                }
                offset += pos + pat.len();
                rest = after;
            }
        }
        for pat in ["os.environ[", "environ["] {
            let mut rest = line;
            let mut offset = 0usize;
            while let Some(pos) = rest.find(pat) {
                let abs_pos = offset + pos;
                let prev_ok = pat != "environ["
                    || abs_pos == 0
                    || (!line.as_bytes()[abs_pos - 1].is_ascii_alphanumeric()
                        && line.as_bytes()[abs_pos - 1] != b'_'
                        && line.as_bytes()[abs_pos - 1] != b'.');
                let after = &rest[pos + pat.len()..];
                let window = &after[..after.floor_char_boundary(after.len().min(256))];
                if prev_ok
                    && let Some(val) = first_string_literal(window)
                    && is_valid_env_name(val)
                {
                    let dir = if window
                        .find(']')
                        .map(|i| window[i + 1..].trim_start())
                        .is_some_and(|s| s.starts_with('=') && !s.starts_with("=="))
                    {
                        Direction::Output
                    } else {
                        Direction::Input
                    };
                    collector.add(IoCategory::EnvVars, val, dir, "env", path, line_no);
                }
                offset += pos + pat.len();
                rest = after;
            }
        }
        for val in find_call_string_args(line, "os.putenv(") {
            if is_valid_env_name(val) {
                collector.add(
                    IoCategory::EnvVars,
                    val,
                    Direction::Output,
                    "env",
                    path,
                    line_no,
                );
            }
        }
    }

    if is_go {
        for pat in ["os.Getenv(", "os.LookupEnv("] {
            for val in find_call_string_args(line, pat) {
                if is_valid_env_name(val) {
                    collector.add(
                        IoCategory::EnvVars,
                        val,
                        Direction::Input,
                        "env",
                        path,
                        line_no,
                    );
                }
            }
        }
        for val in find_call_string_args(line, "os.Setenv(") {
            if is_valid_env_name(val) {
                collector.add(
                    IoCategory::EnvVars,
                    val,
                    Direction::Output,
                    "env",
                    path,
                    line_no,
                );
            }
        }
    }

    if is_java {
        for val in find_call_string_args(line, "System.getenv(") {
            if is_valid_env_name(val) {
                collector.add(
                    IoCategory::EnvVars,
                    val,
                    Direction::Input,
                    "env",
                    path,
                    line_no,
                );
            }
        }
    }
}

fn looks_like_file_literal(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty()
        || t.len() > 160
        || t.starts_with("http://")
        || t.starts_with("https://")
        || t.contains('\n')
        || t.contains('\r')
        || t.contains('{')
        || t.contains('}')
        || t.contains(' ')
        || t == "."
        || t == ".."
    {
        return false;
    }
    // Must contain a path separator or file extension.
    t.contains('/') || t.contains('\\') || (t.contains('.') && t.len() >= 3)
}

fn check_file_calls(
    line: &str,
    patterns: &[&str],
    dir: Direction,
    detail: &str,
    path: &str,
    line_no: usize,
    collector: &mut Collector,
) {
    for pat in patterns {
        if !line.contains(pat) {
            continue;
        }
        let direct = find_call_string_args(line, pat);
        let mut emitted = false;
        for lit in direct {
            if looks_like_file_literal(lit) {
                collector.add(IoCategory::Files, lit, dir, detail, path, line_no);
                emitted = true;
            }
        }
        // Handle joined paths like `fs::read_to_string(dir.join("data/report.csv"))`.
        if !emitted && line.contains(".join(") {
            for lit in find_call_string_args(line, ".join(") {
                if looks_like_file_literal(lit) {
                    collector.add(IoCategory::Files, lit, dir, detail, path, line_no);
                }
            }
        }
    }
}

#[expect(
    clippy::expect_used,
    reason = "static Aho-Corasick patterns are infallible"
)]
fn extract_file_io(
    line: &str,
    lang: LangFlags,
    path: &str,
    line_no: usize,
    collector: &mut Collector,
) {
    let LangFlags {
        rust: is_rust,
        js: is_js,
        py: is_py,
        go: is_go,
        java: is_java,
    } = lang;
    // One pass over the line rules out every file call marker below (all languages) for most lines.
    static FILE_MARKERS: OnceLock<AhoCorasick> = OnceLock::new();
    let has_marker = FILE_MARKERS
        .get_or_init(|| {
            AhoCorasick::new([
                "fs::read_to_string(",
                "fs::read(",
                "File::open(",
                "include_str!(",
                "include_bytes!(",
                "fs::write(",
                "File::create(",
                "fs::append(",
                "fs::remove_file(",
                "readFileSync(",
                "readFile(",
                "createReadStream(",
                "Bun.file(",
                "writeFileSync(",
                "writeFile(",
                "appendFileSync(",
                "appendFile(",
                "createWriteStream(",
                "open(",
                "read_text(",
                "read_bytes(",
                "write_text(",
                "write_bytes(",
                "os.ReadFile(",
                "os.Open(",
                "ioutil.ReadFile(",
                "os.WriteFile(",
                "os.Create(",
                "ioutil.WriteFile(",
                "Files.readString(",
                "Files.readAllBytes(",
                "FileInputStream(",
                "FileReader(",
                "Files.writeString(",
                "Files.write(",
                "FileOutputStream(",
                "FileWriter(",
            ])
            .expect("static file marker patterns")
        })
        .is_match(line);
    if !has_marker {
        return;
    }
    if is_rust {
        check_file_calls(
            line,
            &[
                "fs::read_to_string(",
                "fs::read(",
                "File::open(",
                "include_str!(",
                "include_bytes!(",
            ],
            Direction::Input,
            "read",
            path,
            line_no,
            collector,
        );
        check_file_calls(
            line,
            &[
                "fs::write(",
                "File::create(",
                "fs::append(",
                "fs::remove_file(",
            ],
            Direction::Output,
            "write",
            path,
            line_no,
            collector,
        );
    }

    if is_js {
        check_file_calls(
            line,
            &[
                "readFileSync(",
                "readFile(",
                "createReadStream(",
                "Bun.file(",
            ],
            Direction::Input,
            "read",
            path,
            line_no,
            collector,
        );
        check_file_calls(
            line,
            &[
                "writeFileSync(",
                "writeFile(",
                "appendFileSync(",
                "appendFile(",
                "createWriteStream(",
            ],
            Direction::Output,
            "write",
            path,
            line_no,
            collector,
        );
    }

    if is_py {
        // `open("file.csv", "w")` vs `open("file.csv", "r")`
        if line.contains("open(") {
            let mut rest = line;
            while let Some(pos) = rest.find("open(") {
                let prev_ok = pos == 0
                    || (!rest.as_bytes()[pos - 1].is_ascii_alphanumeric()
                        && rest.as_bytes()[pos - 1] != b'_');
                let after = &rest[pos + 5..];
                let window = &after[..after.floor_char_boundary(after.len().min(256))];
                let call_args = window.find(')').map_or(window, |end| &window[..end]);
                if prev_ok
                    && let Some(lit) = first_string_literal(call_args)
                    && looks_like_file_literal(lit)
                {
                    let is_write = all_string_literals_in(call_args, false)
                        .into_iter()
                        .skip(1)
                        .any(|lit| {
                            !lit.is_empty()
                                && lit.len() <= 4
                                && lit.bytes().all(|b| {
                                    matches!(b, b'r' | b'w' | b'a' | b'x' | b'b' | b't' | b'+')
                                })
                                && lit.bytes().any(|b| matches!(b, b'w' | b'a' | b'x' | b'+'))
                        });
                    let (dir, det) = if is_write {
                        (Direction::Output, "write")
                    } else {
                        (Direction::Input, "read")
                    };
                    collector.add(IoCategory::Files, lit, dir, det, path, line_no);
                }
                rest = after;
            }
        }
        if line.contains("read_text(") || line.contains("read_bytes(") {
            for lit in find_call_string_args(line, "Path(") {
                if looks_like_file_literal(lit) {
                    collector.add(
                        IoCategory::Files,
                        lit,
                        Direction::Input,
                        "read",
                        path,
                        line_no,
                    );
                }
            }
        }
        if line.contains("write_text(") || line.contains("write_bytes(") {
            for lit in find_call_string_args(line, "Path(") {
                if looks_like_file_literal(lit) {
                    collector.add(
                        IoCategory::Files,
                        lit,
                        Direction::Output,
                        "write",
                        path,
                        line_no,
                    );
                }
            }
        }
    }

    if is_go {
        check_file_calls(
            line,
            &["os.ReadFile(", "os.Open(", "ioutil.ReadFile("],
            Direction::Input,
            "read",
            path,
            line_no,
            collector,
        );
        check_file_calls(
            line,
            &["os.WriteFile(", "os.Create(", "ioutil.WriteFile("],
            Direction::Output,
            "write",
            path,
            line_no,
            collector,
        );
    }

    if is_java {
        check_file_calls(
            line,
            &[
                "Files.readString(",
                "Files.readAllBytes(",
                "FileInputStream(",
                "FileReader(",
            ],
            Direction::Input,
            "read",
            path,
            line_no,
            collector,
        );
        check_file_calls(
            line,
            &[
                "Files.writeString(",
                "Files.write(",
                "FileOutputStream(",
                "FileWriter(",
            ],
            Direction::Output,
            "write",
            path,
            line_no,
            collector,
        );
    }
}

fn is_valid_config_key(s: &str) -> bool {
    let t = s.trim();
    if t.len() < 2 || t.len() > 80 {
        return false;
    }
    t.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && t.chars().any(|c| c.is_ascii_alphabetic())
}

/// Config key reads (input) and writes (output): call prefixes whose first string argument is a key.
const CONFIG_READ_CALLS: [&str; 11] = [
    "config.get(",
    "settings.get(",
    "get_config(",
    "read_config(",
    "viper.Get(",
    "viper.GetString(",
    "viper.GetInt(",
    "viper.GetBool(",
    "product_settings(",
    "config[",
    "settings[",
];
const CONFIG_WRITE_CALLS: [&str; 4] = ["config.set(", "settings.set(", "set_config(", "viper.Set("];

fn extract_config_refs(
    line: &str,
    literals: &[&str],
    path: &str,
    line_no: usize,
    collector: &mut Collector,
) {
    // One pass over the line rules out the 15 call prefixes below, which almost no line contains.
    static CONFIG_CALLS: OnceLock<AhoCorasick> = OnceLock::new();
    #[expect(
        clippy::expect_used,
        reason = "static Aho-Corasick patterns are infallible"
    )]
    let has_call = CONFIG_CALLS
        .get_or_init(|| {
            AhoCorasick::new(CONFIG_READ_CALLS.iter().chain(&CONFIG_WRITE_CALLS))
                .expect("static config call patterns")
        })
        .is_match(line);
    if has_call {
        for (pats, dir) in [
            (&CONFIG_READ_CALLS[..], Direction::Input),
            (&CONFIG_WRITE_CALLS[..], Direction::Output),
        ] {
            for pat in pats {
                for key in find_call_string_args(line, pat) {
                    if is_valid_config_key(key) {
                        collector.add(IoCategory::Config, key, dir, "config_key", path, line_no);
                    }
                }
            }
        }
    }
    // Explicit config filenames referenced in code literals.
    for &lit in literals {
        if looks_like_file_literal(lit) && is_config_file(lit) {
            let dir = if line.contains("write") || line.contains("create") || line.contains("save")
            {
                Direction::Output
            } else {
                Direction::Input
            };
            collector.add(IoCategory::Config, lit, dir, "config_file", path, line_no);
        }
    }
}

fn looks_like_route_path(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() || t.len() > 160 || t.contains(char::is_whitespace) {
        return false;
    }
    t.starts_with('/')
}

fn looks_like_route_or_url(s: &str, dir: Direction) -> bool {
    if looks_like_route_path(s) {
        return true;
    }
    let t = s.trim();
    dir == Direction::Output
        && !t.is_empty()
        && t.len() <= 160
        && !t.contains(char::is_whitespace)
        && (t.starts_with("http://") || t.starts_with("https://"))
}

fn record_http_route(
    method: Option<&str>,
    route_path: &str,
    dir: Direction,
    path: &str,
    line_no: usize,
    collector: &mut Collector,
) {
    if !looks_like_route_or_url(route_path, dir) {
        return;
    }
    let (name, detail) = match method {
        Some(m) => (format!("{m} {route_path}"), format!("http:{m}")),
        None => (route_path.to_string(), "http".to_string()),
    };
    collector.add(IoCategory::Routes, &name, dir, &detail, path, line_no);
}

#[expect(
    clippy::expect_used,
    reason = "static Aho-Corasick patterns are infallible"
)]
fn extract_routes(
    line: &str,
    lang: LangFlags,
    path: &str,
    line_no: usize,
    collector: &mut Collector,
) {
    let LangFlags {
        rust: is_rust,
        js: is_js,
        py: is_py,
        go: is_go,
        java: is_java,
    } = lang;
    // One pass over the line rules out every route marker below (all languages) for most lines.
    static ROUTE_MARKERS: OnceLock<AhoCorasick> = OnceLock::new();
    let has_marker = ROUTE_MARKERS
        .get_or_init(|| {
            AhoCorasick::new([
                ".route(",
                "#[get(",
                "#[post(",
                "#[put(",
                "#[delete(",
                "#[patch(",
                ".get(",
                ".post(",
                ".put(",
                ".delete(",
                ".patch(",
                ".command(",
                "add_parser(",
                "HandleFunc(",
                ".GET(",
                ".POST(",
                ".PUT(",
                ".DELETE(",
                ".PATCH(",
                ".Get(",
                ".Post(",
                ".Put(",
                ".Delete(",
                "@GetMapping(",
                "@PostMapping(",
                "@PutMapping(",
                "@DeleteMapping(",
                "@PatchMapping(",
                "@RequestMapping(",
                "@Path(",
                "fetch(",
                "reqwest::get(",
                "http.Get(",
            ])
            .expect("static route marker patterns")
        })
        .is_match(line);
    if !has_marker {
        return;
    }
    if is_rust {
        // Axum / generic `.route("/path", get(...))`
        if line.contains(".route(") {
            for r in find_call_string_args(line, ".route(") {
                let method = if line.contains("post(") {
                    Some("POST")
                } else if line.contains("put(") {
                    Some("PUT")
                } else if line.contains("delete(") {
                    Some("DELETE")
                } else if line.contains("patch(") {
                    Some("PATCH")
                } else if line.contains("get(") {
                    Some("GET")
                } else {
                    None
                };
                record_http_route(method, r, Direction::Input, path, line_no, collector);
            }
        }
        // Actix / Rocket attributes `#[get("/path")]`
        for (attr, method) in [
            ("#[get(", "GET"),
            ("#[post(", "POST"),
            ("#[put(", "PUT"),
            ("#[delete(", "DELETE"),
            ("#[patch(", "PATCH"),
        ] {
            for r in find_call_string_args(line, attr) {
                record_http_route(Some(method), r, Direction::Input, path, line_no, collector);
            }
        }
    }

    if is_js {
        for (pat, method) in [
            (".get(", Some("GET")),
            (".post(", Some("POST")),
            (".put(", Some("PUT")),
            (".delete(", Some("DELETE")),
            (".patch(", Some("PATCH")),
            (".route(", None),
        ] {
            if !line.contains(pat) {
                continue;
            }
            for r in find_call_string_args(line, pat) {
                // Outbound axios/client vs inbound express/hono/fastify route.
                let is_outbound =
                    line.contains("axios.") || line.contains("client.") || line.contains("http.");
                let dir = if is_outbound {
                    Direction::Output
                } else {
                    Direction::Input
                };
                record_http_route(method, r, dir, path, line_no, collector);
            }
        }
        for val in find_call_string_args(line, ".command(") {
            if is_valid_config_key(val) {
                collector.add(
                    IoCategory::Routes,
                    &format!("cli:{val}"),
                    Direction::Input,
                    "cli",
                    path,
                    line_no,
                );
            }
        }
    }

    if is_py {
        for (pat, method) in [
            (".get(", Some("GET")),
            (".post(", Some("POST")),
            (".put(", Some("PUT")),
            (".delete(", Some("DELETE")),
            (".patch(", Some("PATCH")),
            (".route(", None),
        ] {
            if !line.contains(pat) {
                continue;
            }
            for r in find_call_string_args(line, pat) {
                let is_outbound = line.contains("requests.")
                    || line.contains("httpx.")
                    || line.contains("client.");
                let dir = if is_outbound {
                    Direction::Output
                } else {
                    Direction::Input
                };
                record_http_route(method, r, dir, path, line_no, collector);
            }
        }
        for val in find_call_string_args(line, "add_parser(") {
            if is_valid_config_key(val) {
                collector.add(
                    IoCategory::Routes,
                    &format!("cli:{val}"),
                    Direction::Input,
                    "cli",
                    path,
                    line_no,
                );
            }
        }
    }

    if is_go {
        for (pat, method) in [
            ("HandleFunc(", None),
            (".GET(", Some("GET")),
            (".POST(", Some("POST")),
            (".PUT(", Some("PUT")),
            (".DELETE(", Some("DELETE")),
            (".PATCH(", Some("PATCH")),
            (".Get(", Some("GET")),
            (".Post(", Some("POST")),
            (".Put(", Some("PUT")),
            (".Delete(", Some("DELETE")),
        ] {
            if !line.contains(pat) {
                continue;
            }
            for r in find_call_string_args(line, pat) {
                record_http_route(method, r, Direction::Input, path, line_no, collector);
            }
        }
    }

    if is_java {
        for (pat, method) in [
            ("@GetMapping(", Some("GET")),
            ("@PostMapping(", Some("POST")),
            ("@PutMapping(", Some("PUT")),
            ("@DeleteMapping(", Some("DELETE")),
            ("@PatchMapping(", Some("PATCH")),
            ("@RequestMapping(", None),
            ("@Path(", None),
        ] {
            for r in find_call_string_args(line, pat) {
                record_http_route(method, r, Direction::Input, path, line_no, collector);
            }
        }
    }

    // Outbound HTTP URLs via fetch/reqwest/requests/http.Get across languages.
    for pat in ["fetch(", "reqwest::get(", "http.Get("] {
        for url in find_call_string_args(line, pat) {
            if (url.starts_with("http://") || url.starts_with("https://") || url.starts_with('/'))
                && !url.contains(char::is_whitespace)
            {
                collector.add(
                    IoCategory::Routes,
                    url,
                    Direction::Output,
                    "http_client",
                    path,
                    line_no,
                );
            }
        }
    }
}
