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

pub(super) fn strip_toml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (i, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double && ch == '\\' {
            escaped = true;
        } else if ch == '"' && !in_single {
            in_double = !in_double;
        } else if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '#' && !in_single && !in_double {
            return &line[..i];
        }
    }
    line
}

pub(super) fn toml_table_header(line: &str) -> Option<&str> {
    let t = strip_toml_comment(line).trim();
    if t.starts_with("[[") {
        return None;
    }
    t.strip_prefix('[')?.strip_suffix(']').map(str::trim)
}

pub(super) fn has_toml_table(text: &str, name: &str) -> bool {
    let exact = format!("mcp_servers.{name}");
    let prefix = format!("mcp_servers.{name}.");
    text.lines()
        .any(|line| toml_table_header(line).is_some_and(|h| h == exact || h.starts_with(&prefix)))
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
pub(super) fn without_toml_table(text: &str, name: &str) -> Option<String> {
    let table = format!("mcp_servers.{name}");
    let sub = format!("mcp_servers.{name}.");
    let mut out = String::new();
    let (mut skipping, mut found) = (false, false);
    for line in text.split_inclusive('\n') {
        if let Some(h) = toml_table_header(line) {
            skipping = h == table || h.starts_with(&sub);
            found |= skipping;
        } else if line.trim_start().starts_with("[[") {
            skipping = false;
        }
        if !skipping {
            out.push_str(line);
        }
    }
    found.then(|| out.trim_end().to_string() + "\n")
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
