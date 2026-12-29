use super::*;

fn has_git_diff_hunk(raw: &str) -> bool {
    raw.lines()
        .skip_while(|line| !line.starts_with("diff --git "))
        .any(|line| line.starts_with("@@ "))
}

pub(super) fn filter_git(subcommand: Option<&str>, raw: &str) -> String {
    if subcommand == Some("status-machine") {
        return raw.to_string();
    }
    let collapsed = collapse_line_ending_warnings(raw);
    let raw = collapsed.as_str();
    match subcommand {
        Some("push" | "pull" | "fetch" | "clone") => filter_git_transfer(raw),
        Some("status") => filter_git_status(raw),
        Some("log") if has_git_diff_hunk(raw) => filter_git_diff(raw),
        Some("log") => filter_git_log(raw),
        Some("diff" | "show") => filter_git_diff(raw),
        None if (raw.starts_with("diff --git ") || raw.starts_with("commit "))
            && has_git_diff_hunk(raw) =>
        {
            filter_git_diff(raw)
        }
        _ => filter_generic(raw),
    }
}

/// Git prints one `warning: in the working copy of 'x', LF will be replaced by CRLF …` line per file on Windows; two or
/// more become one line naming the first files.
pub(super) fn collapse_line_ending_warnings(raw: &str) -> String {
    let file_of = |line: &str| {
        let rest = line.strip_prefix("warning: in the working copy of '")?;
        let (file, tail) = rest.split_once("', ")?;
        (tail.contains("will be replaced by") && tail.ends_with("the next time Git touches it"))
            .then_some(file.to_string())
    };
    let files: Vec<String> = raw.lines().filter_map(file_of).collect();
    if files.len() < 2 {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut said = false;
    for line in raw.lines() {
        if file_of(line).is_some() {
            if !said {
                let shown: Vec<&str> = files.iter().take(5).map(String::as_str).collect();
                let more = files.len().saturating_sub(5);
                out.push_str(&format!(
                    "warning: Git will change line endings in {} files the next time it touches them: {}{}",
                    files.len(),
                    shown.join(", "),
                    if more > 0 { format!(" and {more} more") } else { String::new() }
                ));
                out.push('\n');
                said = true;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// `git push/pull/fetch/clone` keep their ref updates, summaries and errors; object-counting progress, `remote:`
/// banners (such as the link to open a pull request) and `hint:` advice go.
pub(super) fn filter_git_transfer(raw: &str) -> String {
    const PROGRESS: &[&str] = &[
        "Enumerating objects",
        "Counting objects",
        "Compressing objects",
        "Writing objects",
        "Receiving objects",
        "Resolving deltas",
        "Unpacking objects",
        "Delta compression",
        "Total ",
    ];
    let mut out = String::with_capacity(raw.len());
    for line in raw.lines() {
        let line = line.rsplit('\r').next().unwrap_or(line);
        let low = line.to_ascii_lowercase();
        let alarming = ["error", "fatal", "rejected", "denied", "failed", "warning"]
            .iter()
            .any(|w| low.contains(w));
        if let Some(rest) = line.strip_prefix("remote: ")
            && (!alarming || PROGRESS.iter().any(|p| rest.starts_with(p)))
        {
            continue;
        }
        if line == "remote:" || line.starts_with("hint: ") || line == "hint:" {
            continue;
        }
        if PROGRESS.iter().any(|p| line.starts_with(p)) {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

pub(super) fn filter_git_status(raw: &str) -> String {
    let mut out = Vec::new();
    let mut section = "";
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("(use \"git ") {
            continue;
        }
        if trimmed.starts_with("On branch ")
            || trimmed.starts_with("HEAD detached")
            || trimmed.starts_with("Your branch ")
            || trimmed.starts_with("nothing to commit")
            || trimmed.starts_with("You have unmerged paths")
        {
            out.push(trimmed.to_string());
            continue;
        }
        if trimmed == "Changes to be committed:" {
            section = "staged";
            continue;
        }
        if trimmed == "Changes not staged for commit:" {
            section = "unstaged";
            continue;
        }
        if trimmed == "Untracked files:" {
            section = "untracked";
            continue;
        }
        if trimmed == "Unmerged paths:" {
            section = "conflict";
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("modified:") {
            let code = if section == "staged" { "M " } else { " M" };
            out.push(format!("{code} {}", rest.trim()));
        } else if let Some(rest) = trimmed.strip_prefix("new file:") {
            out.push(format!("A  {}", rest.trim()));
        } else if let Some(rest) = trimmed.strip_prefix("deleted:") {
            let code = if section == "staged" { "D " } else { " D" };
            out.push(format!("{code} {}", rest.trim()));
        } else if let Some(rest) = trimmed.strip_prefix("renamed:") {
            out.push(format!("R  {}", rest.trim()));
        } else if let Some(rest) = trimmed.strip_prefix("both modified:") {
            out.push(format!("UU {}", rest.trim()));
        } else if trimmed.starts_with("no changes added")
            || trimmed.starts_with("nothing added to commit")
        {
            // git's closing hint: dropped, and never read as an untracked file.
        } else if section == "untracked" && line.starts_with(char::is_whitespace) {
            out.push(format!("?? {trimmed}"));
        } else {
            out.push(trimmed.to_string());
        }
    }
    if out.is_empty() {
        raw.to_string()
    } else {
        out.join("\n")
    }
}

pub(super) fn filter_git_log(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    if !lines.iter().any(|l| l.starts_with("commit ")) {
        return filter_generic(raw);
    }
    let mut out = Vec::new();
    let mut sha = String::new();
    let mut author = String::new();
    let mut date = String::new();
    let mut subject = String::new();
    let flush = |out: &mut Vec<String>,
                 sha: &mut String,
                 author: &mut String,
                 date: &mut String,
                 subject: &mut String| {
        if !sha.is_empty() {
            let short = &sha[..sha.floor_char_boundary(8)];
            let a = author.split('<').next().unwrap_or(author).trim();
            out.push(format!("{short} {date} [{a}] {subject}"));
            sha.clear();
            author.clear();
            date.clear();
            subject.clear();
        }
    };
    for line in lines {
        if let Some(rest) = line.strip_prefix("commit ") {
            flush(&mut out, &mut sha, &mut author, &mut date, &mut subject);
            sha = rest.split_whitespace().next().unwrap_or("").to_string();
        } else if let Some(rest) = line.strip_prefix("Author:") {
            author = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("Date:") {
            // Keep compact date (drop timezone noise when standard git date).
            let tokens: Vec<&str> = rest.split_whitespace().collect();
            date = if tokens.len() >= 5 {
                format!("{} {} {}", tokens[1], tokens[2], tokens[4])
            } else {
                rest.trim().to_string()
            };
        } else if line.starts_with("Merge:") {
            continue;
        } else if subject.is_empty() && !line.trim().is_empty() {
            subject = line.trim().to_string();
        } else if line.contains("files changed") || line.contains("file changed") {
            flush(&mut out, &mut sha, &mut author, &mut date, &mut subject);
            out.push(format!("  {}", line.trim()));
        }
    }
    flush(&mut out, &mut sha, &mut author, &mut date, &mut subject);
    if out.is_empty() {
        raw.to_string()
    } else {
        out.join("\n")
    }
}

fn is_git_commit_header(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("commit ") else {
        return false;
    };
    let (hash, tail) = rest.split_once(' ').unwrap_or((rest, ""));
    let is_hash = (7..=64).contains(&hash.len()) && hash.bytes().all(|b| b.is_ascii_hexdigit());
    let tail = tail.trim_start();
    is_hash && (tail.is_empty() || tail.starts_with('('))
}

pub(super) fn filter_git_diff(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    let mut out = Vec::new();
    let mut in_patch = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let is_commit = is_git_commit_header(line);
        if is_commit {
            in_patch = false;
        } else if line.starts_with("diff --") || line.starts_with("@@ ") {
            in_patch = true;
        }
        if line.starts_with("index ")
            || line.starts_with("old mode ")
            || line.starts_with("new mode ")
        {
            i += 1;
            continue;
        }
        // Keep headers, hunk markers, additions/deletions, conflict markers verbatim.
        let is_header = line.starts_with("diff --git ")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("@@ ")
            || line.starts_with("Binary files ")
            || line.starts_with("new file mode ")
            || line.starts_with("deleted file mode ")
            || line.starts_with("rename from ")
            || line.starts_with("rename to ");
        let is_change = (line.starts_with('+') && !line.starts_with("+++ "))
            || (line.starts_with('-') && !line.starts_with("--- "))
            || line.starts_with("<<<<<<<")
            || line.starts_with("=======")
            || line.starts_with(">>>>>>>");

        if is_commit || is_header || is_change {
            out.push(line);
        } else if in_patch && line.starts_with(' ') {
            // Preserve 1 line of adjacent unchanged context around any edit as byte-exact anchor.
            let prev_change = i > 0 && is_diff_edit_line(lines[i - 1]);
            let next_change = i + 1 < lines.len() && is_diff_edit_line(lines[i + 1]);
            if prev_change || next_change {
                out.push(line);
            }
        } else if !line.is_empty() {
            out.push(line);
        }
        i += 1;
    }
    if out.is_empty() {
        raw.to_string()
    } else {
        out.join("\n")
    }
}

pub(super) fn is_diff_edit_line(line: &str) -> bool {
    (line.starts_with('+') && !line.starts_with("+++ "))
        || (line.starts_with('-') && !line.starts_with("--- "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_log_patch_routes_to_diff_filter_and_preserves_hunks() {
        let raw = "\
commit abcdef1234567890abcdef1234567890abcdef12
Author: Alice <alice@example.com>
Date:   Mon Dec 28 10:00:00 2026 +0000

    Fix widget alignment

diff --git a/src/widget.rs b/src/widget.rs
index 1111111..2222222 100644
--- a/src/widget.rs
+++ b/src/widget.rs
@@ -1,5 +1,5 @@
 fn draw() {
     setup();
-    align_left();
+    align_center();
     finish();
 }
";
        let out = filter_git(Some("log"), raw);
        assert!(
            out.contains("diff --git a/src/widget.rs b/src/widget.rs"),
            "{out}"
        );
        assert!(out.contains("@@ -1,5 +1,5 @@"), "{out}");
        assert!(out.contains("-    align_left();"), "{out}");
        assert!(out.contains("+    align_center();"), "{out}");
        assert!(out.contains("     setup();"), "{out}");
        assert!(out.contains("     finish();"), "{out}");
        assert!(!out.contains(" fn draw() {"), "{out}");
        assert!(!out.contains("index 1111111..2222222"), "{out}");
    }

    #[test]
    fn git_log_patch_multiple_commits_preserve_indented_subjects_and_bodies() {
        let raw = "\
commit abcdef1234567890abcdef1234567890abcdef12
Author: Alice <alice@example.com>
Date:   Mon Dec 28 10:00:00 2026 +0000

    Fix widget alignment

    First commit body detail.

diff --git a/src/widget.rs b/src/widget.rs
index 1111111..2222222 100644
--- a/src/widget.rs
+++ b/src/widget.rs
@@ -1,5 +1,5 @@
 fn draw() {
     setup();
-    align_left();
+    align_center();
     finish();
 }

commit 1234567890abcdef1234567890abcdef12345678 (HEAD -> main)
Author: Bob <bob@example.com>
Date:   Mon Dec 28 11:00:00 2026 +0000

    Refactor token parser

    Second commit body line one.
    Second commit body line two.

diff --git a/src/parser.rs b/src/parser.rs
index 3333333..4444444 100644
--- a/src/parser.rs
+++ b/src/parser.rs
@@ -1,5 +1,5 @@
 fn parse() {
     init();
-    read_old();
+    read_new();
     done();
 }
";
        let out = filter_git(Some("log"), raw);
        assert!(
            out.contains("commit abcdef1234567890abcdef1234567890abcdef12"),
            "{out}"
        );
        assert!(out.contains("    Fix widget alignment"), "{out}");
        assert!(out.contains("    First commit body detail."), "{out}");
        assert!(
            out.contains("commit 1234567890abcdef1234567890abcdef12345678 (HEAD -> main)"),
            "{out}"
        );
        assert!(out.contains("    Refactor token parser"), "{out}");
        assert!(out.contains("    Second commit body line one."), "{out}");
        assert!(out.contains("    Second commit body line two."), "{out}");
        assert!(out.contains("-    align_left();"), "{out}");
        assert!(out.contains("+    align_center();"), "{out}");
        assert!(out.contains("-    read_old();"), "{out}");
        assert!(out.contains("+    read_new();"), "{out}");
        assert!(out.contains("     setup();"), "{out}");
        assert!(out.contains("     finish();"), "{out}");
        assert!(out.contains("     init();"), "{out}");
        assert!(out.contains("     done();"), "{out}");
        assert!(!out.contains(" fn draw() {"), "{out}");
        assert!(!out.contains(" fn parse() {"), "{out}");
        assert!(!out.contains("index 1111111..2222222"), "{out}");
        assert!(!out.contains("index 3333333..4444444"), "{out}");
    }
}
