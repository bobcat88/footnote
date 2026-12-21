//! Path validation, shell/TOML/YAML quoting, PATH edits, and config snippet builders.
use anyhow::{Context, Result, bail};
use footnote_core::portable;
use serde_json::{Value, json};
use std::path::Path;

/// `portable`, refusing a path that no config file, command line or scheduled task can carry safely: a line break or
/// NUL ends the line a profile, TOML or YAML file is read by (CWE-74/78, #201).
pub(super) fn checked(path: &Path) -> Result<String> {
    let p = portable(path);
    if let Some(c) = p.chars().find(|c| matches!(c, '\n' | '\r' | '\0')) {
        let what = match c {
            '\n' => "a newline",
            '\r' => "a carriage return",
            _ => "a NUL character",
        };
        bail!(
            "refusing the path {p:?}: it contains {what}, which cannot be stored safely in a config file, hook command or scheduled task"
        );
    }
    Ok(p)
}

/// A TOML basic string and YAML double-quoted scalar for `s`, quotes included. Both accept `\"`, `\\`, `\n`, `\r`, `\t`
/// and `\uXXXX`; every control character (C0, DEL, C1), the Unicode line separators and the two non-characters are
/// escaped too, so a value can never end its line or string early. Ordinary text is written unchanged.
pub(super) fn quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control()
                || matches!(c, '\u{2028}' | '\u{2029}' | '\u{fffe}' | '\u{ffff}') =>
            {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A POSIX shell word for `s`: single-quoted, so nothing in it is special; an embedded `'` becomes `'\''`.
pub(super) fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// A character that can stay unquoted in a shell word (a `~` only after the first character, where it is not a home folder;
/// no `,`, which PowerShell reads as an array).
pub(super) fn is_bare_char(i: usize, c: char) -> bool {
    c.is_alphanumeric() || "/._-:+@=%".contains(c) || (c == '~' && i > 0)
}

/// The characters PowerShell reads as a single quote: each ends a single-quoted string, and two in a row write one back.
pub(super) const PS_SINGLE_QUOTES: [char; 5] =
    ['\'', '\u{2018}', '\u{2019}', '\u{201a}', '\u{201b}'];

/// Whether `s` is literal inside double quotes in bash, PowerShell and cmd: none of `"`, `$`, backtick, `\` and `!` is in it,
/// nor a curly double quote, which PowerShell ends a double-quoted string at.
pub(super) fn is_double_quote_safe(s: &str) -> bool {
    !s.contains(['"', '$', '`', '\\', '!', '\u{201c}', '\u{201d}', '\u{201e}'])
}

/// The `export PATH=...` line that prepends `dir` (still `$PATH`-expandable), and the marker that tells it is already in a profile.
/// A folder with nothing special in it keeps the long-standing `export PATH="dir:$PATH"` form; any other is single-quoted.
#[cfg(any(not(windows), test))]
pub(super) fn posix_path_line(dir: &str) -> (String, String) {
    if is_double_quote_safe(dir) {
        (
            dir.to_string(),
            format!("export PATH=\"{dir}:$PATH\" # footnote\n"),
        )
    } else {
        let word = sh_quote(dir);
        let line = format!("export PATH={word}:\"$PATH\" # footnote\n");
        (word, line)
    }
}

/// Refuse a folder the shell would split into two `PATH` entries: `:` separates them, and no quoting inside `PATH=...` can
/// stop that, so the folder would never land on `PATH` (#322).
#[cfg(any(not(windows), test))]
pub(super) fn posix_path_entry(dir: &str) -> Result<()> {
    if dir.contains(':') {
        bail!(
            "refusing the folder {dir:?} for PATH: it contains ':', which separates PATH entries, so the shell would split it in two; move Footnote to a folder without one"
        );
    }
    Ok(())
}

/// Refuse a folder the Windows user `PATH` would split into two entries: `;` separates them and cannot be escaped, so
/// the folder would never land on `PATH` (#323).
#[cfg(any(windows, test))]
pub(super) fn windows_path_entry(dir: &str) -> Result<()> {
    if dir.contains(';') {
        bail!(
            "refusing the folder {dir:?} for PATH: it contains ';', which separates PATH entries, so Windows would split it in two; move Footnote to a folder without one"
        );
    }
    Ok(())
}

/// The Task Scheduler `/tr` command line: the daemon, quoted for the Windows command-line rules. A Windows path cannot
/// hold a `"`, so one is refused instead of escaped; no shell reads this line, so `$`, `;`, `&` and `|` are literal.
#[cfg(any(windows, test))]
pub(super) fn windows_task_command(exe: &Path, db: &Path) -> Result<String> {
    let (exe, db) = (checked(exe)?, checked(db)?);
    for p in [&exe, &db] {
        if p.contains('"') {
            bail!(
                "refusing the path {p:?}: a double quote cannot be quoted in a Windows command line"
            );
        }
    }
    Ok(format!(
        "\"{exe}\" --db \"{db}\" serve --mcp --daemon --idle-seconds {}",
        crate::daemon::DEFAULT_IDLE_SECONDS
    ))
}

pub(super) fn command(db: &Path) -> Result<Value> {
    let exe = std::env::current_exe().context("locate this executable")?;
    Ok(json!({
        "command": portable(&exe),
        "args": ["--db", portable(db), "mcp"],
    }))
}

/// The `[mcp_servers.<name>]` table (Codex and Grok `config.toml`) that starts `exe --db <db> mcp`.
pub(super) fn codex_block(name: &str, exe: &Path, db: &Path) -> Result<String> {
    Ok(format!(
        "\n[mcp_servers.{name}]\ncommand = {}\nargs = [\"--db\", {}, \"mcp\"]\n",
        quoted(&checked(exe)?),
        quoted(&checked(db)?)
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TomlStringState {
    None,
    BasicMultiline,
    LiteralMultiline,
}

#[derive(Debug, PartialEq, Eq)]
struct TomlTableHeader {
    keys: Vec<String>,
    is_array: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct TomlLine<'a> {
    raw: &'a str,
    start: usize,
    table_header: Option<TomlTableHeader>,
}

fn is_mcp_server_table(keys: &[String], name: &str) -> bool {
    keys.len() >= 2 && keys[0] == "mcp_servers" && keys[1] == name
}

fn count_consecutive_byte(bytes: &[u8], start: usize, needle: u8) -> usize {
    let mut n = 0;
    while start + n < bytes.len() && bytes[start + n] == needle {
        n += 1;
    }
    n
}

fn parse_toml_unicode_escape(
    s: &str,
    pos: &mut usize,
    digits: usize,
    line_no: usize,
) -> Result<char> {
    let end = pos.saturating_add(digits);
    let hex = s
        .get(*pos..end)
        .filter(|h| h.len() == digits && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .with_context(|| format!("TOML line {line_no}: invalid unicode escape in quoted key"))?;
    let code = u32::from_str_radix(hex, 16)
        .with_context(|| format!("TOML line {line_no}: invalid unicode escape in quoted key"))?;
    *pos = end;
    char::from_u32(code)
        .with_context(|| format!("TOML line {line_no}: invalid unicode scalar in quoted key"))
}

fn parse_toml_basic_key(s: &str, pos: &mut usize, line_no: usize) -> Result<String> {
    if s[*pos..].starts_with("\"\"\"") {
        bail!("TOML line {line_no}: multiline basic string is not valid as a table key");
    }
    *pos += 1; // consume opening '"'
    let mut key = String::new();
    while let Some(ch) = s[*pos..].chars().next() {
        *pos += ch.len_utf8();
        match ch {
            '"' => return Ok(key),
            '\\' => {
                let esc = s[*pos..].chars().next().with_context(|| {
                    format!("TOML line {line_no}: unterminated escape in quoted key")
                })?;
                *pos += esc.len_utf8();
                match esc {
                    '"' => key.push('"'),
                    '\\' => key.push('\\'),
                    'b' => key.push('\u{0008}'),
                    't' => key.push('\t'),
                    'n' => key.push('\n'),
                    'f' => key.push('\u{000C}'),
                    'r' => key.push('\r'),
                    'u' => key.push(parse_toml_unicode_escape(s, pos, 4, line_no)?),
                    'U' => key.push(parse_toml_unicode_escape(s, pos, 8, line_no)?),
                    other => {
                        bail!("TOML line {line_no}: invalid escape '\\{other}' in quoted key")
                    }
                }
            }
            c => key.push(c),
        }
    }
    bail!("TOML line {line_no}: unterminated basic quoted key in table header")
}

fn parse_toml_literal_key(s: &str, pos: &mut usize, line_no: usize) -> Result<String> {
    if s[*pos..].starts_with("'''") {
        bail!("TOML line {line_no}: multiline literal string is not valid as a table key");
    }
    *pos += 1; // consume opening '\''
    let start = *pos;
    let Some(rel_end) = s[start..].find('\'') else {
        bail!("TOML line {line_no}: unterminated literal quoted key in table header");
    };
    let key = s[start..start + rel_end].to_string();
    *pos = start + rel_end + 1;
    Ok(key)
}

fn parse_toml_table_header(trimmed: &str, line_no: usize) -> Result<TomlTableHeader> {
    let (is_array, mut pos) = if trimmed.starts_with("[[") {
        (true, 2)
    } else {
        (false, 1)
    };
    let bytes = trimmed.as_bytes();
    let mut keys = Vec::new();
    loop {
        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
            pos += 1;
        }
        if pos >= bytes.len() {
            bail!("TOML line {line_no}: malformed table header");
        }
        let seg = match bytes[pos] {
            b'"' => parse_toml_basic_key(trimmed, &mut pos, line_no)?,
            b'\'' => parse_toml_literal_key(trimmed, &mut pos, line_no)?,
            _ => {
                let start = pos;
                while pos < bytes.len()
                    && (bytes[pos].is_ascii_alphanumeric() || matches!(bytes[pos], b'_' | b'-'))
                {
                    pos += 1;
                }
                if pos == start {
                    bail!("TOML line {line_no}: malformed key in table header");
                }
                trimmed[start..pos].to_string()
            }
        };
        keys.push(seg);
        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
            pos += 1;
        }
        if pos >= bytes.len() {
            bail!("TOML line {line_no}: unterminated table header");
        }
        match bytes[pos] {
            b'.' => pos += 1,
            b']' => break,
            _ => bail!("TOML line {line_no}: unexpected character in table header"),
        }
    }
    pos += 1; // consume first ']'
    if is_array {
        if pos >= bytes.len() || bytes[pos] != b']' {
            bail!("TOML line {line_no}: expected ']]' to close array-of-tables header");
        }
        pos += 1;
    }
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
        pos += 1;
    }
    if pos < bytes.len() && bytes[pos] != b'#' {
        bail!("TOML line {line_no}: trailing tokens after table header");
    }
    Ok(TomlTableHeader { keys, is_array })
}

fn scan_toml_line_strings(line: &str, state: &mut TomlStringState, line_no: usize) -> Result<()> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match *state {
            TomlStringState::BasicMultiline => {
                let b = bytes[i];
                if b == b'\\' {
                    // Line-ending backslash trims trailing whitespace and the newline without
                    // escaping the first character of the next line.
                    if bytes[i + 1..].iter().all(|c| matches!(c, b' ' | b'\t')) {
                        break;
                    }
                    i += 1;
                    if let Some(ch) = line[i..].chars().next() {
                        i += ch.len_utf8();
                    }
                } else if b == b'"' {
                    let run = count_consecutive_byte(bytes, i, b'"');
                    if (3..=5).contains(&run) {
                        i += run;
                        *state = TomlStringState::None;
                    } else if run >= 6 {
                        bail!(
                            "TOML line {line_no}: too many consecutive quotes in multiline basic string"
                        );
                    } else {
                        i += run;
                    }
                } else if let Some(ch) = line[i..].chars().next() {
                    i += ch.len_utf8();
                }
            }
            TomlStringState::LiteralMultiline => {
                if bytes[i] == b'\'' {
                    let run = count_consecutive_byte(bytes, i, b'\'');
                    if (3..=5).contains(&run) {
                        i += run;
                        *state = TomlStringState::None;
                    } else if run >= 6 {
                        bail!(
                            "TOML line {line_no}: too many consecutive quotes in multiline literal string"
                        );
                    } else {
                        i += run;
                    }
                } else if let Some(ch) = line[i..].chars().next() {
                    i += ch.len_utf8();
                }
            }
            TomlStringState::None => match bytes[i] {
                b'#' => break,
                b'"' => {
                    if line[i..].starts_with("\"\"\"") {
                        i += 3;
                        *state = TomlStringState::BasicMultiline;
                    } else {
                        i += 1;
                        let mut closed = false;
                        while i < bytes.len() {
                            match bytes[i] {
                                b'\\' => {
                                    i += 1;
                                    let Some(ch) = line[i..].chars().next() else {
                                        bail!(
                                            "TOML line {line_no}: unterminated single-line basic string"
                                        );
                                    };
                                    i += ch.len_utf8();
                                }
                                b'"' => {
                                    i += 1;
                                    closed = true;
                                    break;
                                }
                                _ => {
                                    if let Some(ch) = line[i..].chars().next() {
                                        i += ch.len_utf8();
                                    }
                                }
                            }
                        }
                        if !closed {
                            bail!("TOML line {line_no}: unterminated single-line basic string");
                        }
                    }
                }
                b'\'' => {
                    if line[i..].starts_with("'''") {
                        i += 3;
                        *state = TomlStringState::LiteralMultiline;
                    } else {
                        i += 1;
                        let Some(rel_end) = line[i..].find('\'') else {
                            bail!("TOML line {line_no}: unterminated single-line literal string");
                        };
                        i += rel_end + 1;
                    }
                }
                _ => {
                    if let Some(ch) = line[i..].chars().next() {
                        i += ch.len_utf8();
                    }
                }
            },
        }
    }
    Ok(())
}

fn scan_toml_lines(text: &str) -> Result<Vec<TomlLine<'_>>> {
    let mut lines = Vec::new();
    let mut state = TomlStringState::None;
    let mut offset = 0;
    for (idx, raw) in text.split_inclusive('\n').enumerate() {
        let line_no = idx + 1;
        let no_lf = raw.strip_suffix('\n').unwrap_or(raw);
        let content = no_lf.strip_suffix('\r').unwrap_or(no_lf);
        let table_header = if state == TomlStringState::None {
            let trimmed = content.trim_start_matches([' ', '\t']);
            if trimmed.starts_with('[') {
                Some(parse_toml_table_header(trimmed, line_no)?)
            } else {
                scan_toml_line_strings(content, &mut state, line_no)?;
                None
            }
        } else {
            scan_toml_line_strings(content, &mut state, line_no)?;
            None
        };
        lines.push(TomlLine {
            raw,
            start: offset,
            table_header,
        });
        offset += raw.len();
    }
    match state {
        TomlStringState::None => Ok(lines),
        TomlStringState::BasicMultiline => {
            bail!("unterminated multiline basic string in TOML config")
        }
        TomlStringState::LiteralMultiline => {
            bail!("unterminated multiline literal string in TOML config")
        }
    }
}

pub(super) fn has_toml_table(text: &str, name: &str) -> Result<bool> {
    let lines = scan_toml_lines(text)?;
    Ok(lines.iter().any(|line| {
        line.table_header
            .as_ref()
            .is_some_and(|h| is_mcp_server_table(&h.keys, name))
    }))
}

pub(super) fn toml_table_matches(text: &str, name: &str, expected_block: &str) -> Result<bool> {
    let lines = scan_toml_lines(text)?;
    let target = expected_block.replace("\r\n", "\n");
    let target = target.trim();
    let mut exact_count = 0usize;
    let mut exact_span: Option<(usize, usize)> = None;
    let mut active_exact_start: Option<usize> = None;

    for line in &lines {
        if let Some(ref header) = line.table_header {
            if let Some(start) = active_exact_start.take() {
                exact_span = Some((start, line.start));
            }
            if !header.is_array
                && header.keys.len() == 2
                && header.keys[0] == "mcp_servers"
                && header.keys[1] == name
            {
                exact_count += 1;
                active_exact_start = Some(line.start);
            }
        }
    }
    if let Some(start) = active_exact_start {
        exact_span = Some((start, text.len()));
    }
    if exact_count != 1 {
        return Ok(false);
    }
    let Some((start, end)) = exact_span else {
        return Ok(false);
    };
    let section = text[start..end].replace("\r\n", "\n");
    Ok(section.trim() == target)
}

/// A quote character together with a character that expands has no word both shells read alike: bash's `'\''` is not
/// PowerShell's `''`. That word is quoted for bash and the user is told to set `GROK_SHELL=bash` (#322).
pub(super) fn shell_word(path: &Path, warnings: &mut Vec<String>) -> Result<String> {
    let p = checked(path)?;
    if p.chars().enumerate().all(|(i, c)| is_bare_char(i, c)) {
        return Ok(p);
    }
    let double_quotable = is_double_quote_safe(&p);
    if p.contains(' ') && double_quotable {
        return Ok(format!("\"{p}\""));
    }
    if !p.contains(PS_SINGLE_QUOTES) {
        return Ok(sh_quote(&p));
    }
    if double_quotable {
        return Ok(format!("\"{p}\""));
    }
    warnings.push(format!(
        "{p} contains a quote and a character that expands in double quotes: the hook command is quoted for bash, which PowerShell reads differently; Grok runs hooks under PowerShell, so set GROK_SHELL=bash for it"
    ));
    Ok(sh_quote(&p))
}

#[cfg(all(windows, test))]
pub(super) fn norm_win_dir(s: &str) -> &str {
    let t = s.trim();
    if t.len() > 3 {
        t.trim_end_matches(['\\', '/'])
    } else {
        t
    }
}

#[cfg(all(windows, test))]
pub(super) fn merge_windows_path_entries(existing: &str, dir: &str) -> Option<String> {
    let target = norm_win_dir(dir);
    let already = existing
        .split(';')
        .filter(|p| !p.trim().is_empty())
        .any(|p| norm_win_dir(p).eq_ignore_ascii_case(target));
    if already {
        return None;
    }
    let base = existing.trim_end_matches(';');
    if base.is_empty() {
        Some(dir.to_string())
    } else {
        Some(format!("{base};{dir}"))
    }
}

/// `footnote install --add-to-path`: add the folder containing this binary to the user's `PATH`
/// Drop a TOML table and its sub-tables (`[mcp_servers.<name>]`, `[mcp_servers.<name>.env]`).
pub(super) fn without_toml_table(text: &str, name: &str) -> Result<Option<String>> {
    let lines = scan_toml_lines(text)?;
    let mut out = String::new();
    let (mut skipping, mut found) = (false, false);
    for line in lines {
        if let Some(h) = line.table_header {
            skipping = is_mcp_server_table(&h.keys, name);
            found |= skipping;
        }
        if !skipping {
            out.push_str(line.raw);
        }
    }
    Ok(found.then(|| out.trim_end().to_string() + "\n"))
}

pub(super) fn without_legacy_rtk_rule(text: &str) -> Option<String> {
    static LEGACY_RTK_RULE: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(
        || {
            regex::Regex::new(concat!(
                r"(?m)^(?:# RTK is mandatory for [^\r\n]+\. It is installed under\r?\n",
                r"# [^\r\n]+ and already present in Codex's\r?\n",
                r"# inherited PATH, but the elevated Windows sandbox cannot execute it directly\.\r?\n)?",
                r"prefix_rule\([ \t]*\r?\n",
                r#"[ \t]+pattern[ \t]*=[ \t]*\["rtk"\],[ \t]*\r?\n"#,
                r#"[ \t]+decision[ \t]*=[ \t]*"allow",[ \t]*\r?\n"#,
                r#"[ \t]+justification[ \t]*=[ \t]*"RTK is the required command wrapper for local development tasks",[ \t]*\r?\n"#,
                r"(?:[ \t]+[^\r\n]*\r?\n)*\)[ \t]*(?:\r?\n|\z)",
            ))
            .ok()
        },
    );
    let matched = LEGACY_RTK_RULE.as_ref()?.find(text)?;
    Some(format!(
        "{}{}",
        &text[..matched.start()],
        &text[matched.end()..]
    ))
}
