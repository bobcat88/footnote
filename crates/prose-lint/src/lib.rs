//! `footnote prose-lint`: the word-level tells of machine-written prose in Markdown and text files.
//! No external dependencies; the built-in rules are compiled into the binary (`build.rs`).

mod config;
mod engine;
mod facts;
mod markdown;
mod output;
mod pattern;
mod profile;
mod rulefile;
mod tokens;
mod toml;

#[cfg(test)]
mod tests;

pub use engine::{Finding, Linter};
pub use output::Format;
pub use pattern::Severity;

use config::Settings;
use rulefile::{RuleFile, sanitize};
use std::path::{Path, PathBuf};

/// Largest document read; bigger files are refused rather than held in memory.
const MAX_DOCUMENT: u64 = 8 * 1024 * 1024;

/// What a command prints and exits with.
#[derive(Debug)]
pub struct Report {
    pub stdout: String,
    /// 1 when a `FAIL` finding is present.
    pub code: i32,
}

impl Report {
    fn ok(stdout: String) -> Self {
        Report { stdout, code: 0 }
    }
}

#[derive(Debug)]
pub struct Check {
    pub paths: Vec<PathBuf>,
    pub profile: Option<String>,
    pub packs: Vec<PathBuf>,
    /// The previous revision of the single checked file.
    pub against: Option<PathBuf>,
    pub max_words: Option<usize>,
    pub format: Format,
    /// Read the user and repository config files.
    pub config: bool,
}

/// Load a rule pack and run its fixtures: every rule needs a text it flags and one it leaves alone.
fn load_pack(path: &Path) -> Result<RuleFile, String> {
    let fail = |what: String| format!("{}: {what}", sanitize(&path.display().to_string()));
    let pack = rulefile::parse(&config::read_small(path)?).map_err(fail)?;
    for loaded in &pack.rules {
        let id = &loaded.rule.id;
        if loaded.rule.patterns.is_empty() {
            return Err(fail(format!("{id}: `phrases` is empty")));
        }
        if loaded.positive.is_empty() || loaded.negative.is_empty() {
            return Err(fail(format!(
                "{id}: needs `positive` and `negative` fixtures"
            )));
        }
        let mut linter = Linter::new(profile::find("general")?);
        let copy = rulefile::LoadedRule {
            rule: loaded.rule.clone(),
            positive: Vec::new(),
            negative: Vec::new(),
        };
        // Also refuses an id a built-in rule already has.
        linter.add_rules(vec![copy]).map_err(fail)?;
        let flags = |text: &str| linter.lint(text, "").iter().any(|f| f.id == *id);
        for (n, text) in loaded.positive.iter().enumerate() {
            if !flags(text) {
                return Err(fail(format!(
                    "{id}: positive fixture {} is not flagged",
                    n + 1
                )));
            }
        }
        for (n, text) in loaded.negative.iter().enumerate() {
            if flags(text) {
                return Err(fail(format!("{id}: negative fixture {} is flagged", n + 1)));
            }
        }
    }
    Ok(pack)
}

fn settings(read_files: bool) -> Result<Settings, String> {
    let mut settings = Settings::default();
    if read_files {
        if let Some(path) = config::user_config().filter(|p| p.is_file()) {
            settings.apply(&path, false)?;
        }
        let repository = std::env::current_dir()
            .ok()
            .and_then(|dir| config::repo_config(&dir));
        if let Some(path) = repository {
            settings.apply(&path, true)?;
        }
    }
    Ok(settings)
}

fn linter(check: &Check) -> Result<Linter, String> {
    let settings = settings(check.config)?;
    let name = check.profile.as_deref().or(settings.profile.as_deref());
    let mut profile = profile::find(name.unwrap_or("general"))?;
    if let Some(max) = check.max_words.or(settings.max_words) {
        profile.max_words = max;
    }
    let mut linter = Linter::new(profile);
    linter.disabled = settings.disable;
    for path in settings.packs.iter().chain(&check.packs) {
        linter.add_rules(load_pack(path)?.rules)?;
    }
    Ok(linter)
}

fn document_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            ["md", "mdx", "txt"]
                .iter()
                .any(|x| e.eq_ignore_ascii_case(x))
        })
}

/// A file as given, or a folder's Markdown and text files; hidden entries and `node_modules` are skipped.
fn files(path: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let fail = |e: std::io::Error| format!("{}: {e}", sanitize(&path.display().to_string()));
    if !std::fs::metadata(path).map_err(fail)?.is_dir() {
        out.push(path.to_path_buf());
        return Ok(());
    }
    let mut entries = std::fs::read_dir(path)
        .map_err(fail)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(fail)?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        let kind = entry.file_type().map_err(fail)?;
        if kind.is_dir() {
            files(&entry.path(), out)?;
        } else if kind.is_file() && document_name(&name) {
            out.push(entry.path());
        }
    }
    Ok(())
}

fn read_document(path: &Path) -> Result<String, String> {
    let bytes = config::read_bounded(path, MAX_DOCUMENT, "larger than 8 MiB")?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn check(check: &Check) -> Result<Report, String> {
    let linter = linter(check)?;
    let mut targets = Vec::new();
    for path in &check.paths {
        files(path, &mut targets)?;
    }
    if check.against.is_some() && targets.len() != 1 {
        return Err("--against compares exactly one file with its previous revision".to_owned());
    }
    let mut findings = Vec::new();
    for path in &targets {
        let source = read_document(path)?;
        let name = sanitize(&path.display().to_string());
        let doc = markdown::parse(&source);
        findings.extend(linter.lint_document(&source, &doc, &name));
        if let Some(old) = &check.against {
            let before = read_document(old)?;
            let previous = markdown::parse(&before);
            let name = sanitize(&old.display().to_string());
            let mut dropped = facts::compare(&before, &previous, &doc, &name);
            linter.settle(&previous, &mut dropped);
            // A `stet` in the revision accepts a change too; it names the rule, not an old line.
            dropped.retain(|f| !doc.stets.iter().any(|s| engine::names(&s.rule, &f.id)));
            findings.extend(dropped);
        }
    }
    let fail = findings.iter().any(|f| f.severity == Severity::Fail);
    Ok(Report {
        stdout: output::render(&findings, check.format),
        code: i32::from(fail),
    })
}

/// The writing rules of one profile, short enough to put in an agent's context.
pub fn brief(name: Option<&str>) -> Result<Report, String> {
    let profile = profile::find(name.unwrap_or("general"))?;
    let length = match profile.max_words {
        0 => "Keep entries tight".to_owned(),
        n => format!("Keep sentences under {n} words"),
    };
    Ok(Report::ok(format!(
        "Write plainly ({} profile).\n\
         - Lead with the point. Name the mechanism or the number, not the feeling.\n\
         - One idea per sentence, active voice, one term per thing. {length}.\n\
         - Use plain words: not delve, leverage, seamless, pivotal, unlock, enhance.\n\
         - Cut filler (\"in order to\", \"it is worth noting\"), chatbot phrases and stacked hedges.\n\
         - No \"not just X, but Y\", no \"plays a key role\", no trailing \", highlighting...\".\n\
         - Name sources; never \"experts argue\". State what is unknown.\n\
         - No em dashes, curly quotes or emoji in headings and bullets.\n\
         - Avoid repeated lists of three and bold labels on every bullet.\n\
         Check: footnote prose-lint check --profile {} <files>\n",
        profile.name, profile.name
    )))
}

pub fn explain(id: &str, packs: &[PathBuf]) -> Result<Report, String> {
    let mut linter = Linter::new(profile::find("general")?);
    for path in packs {
        linter.add_rules(load_pack(path)?.rules)?;
    }
    let text: Vec<String> = linter
        .rule(id)
        .map(|r| {
            format!(
                "{} ({}, verb: {})\n{}\nBad:  {}\nGood: {}\nKeep one on purpose: <!-- stet {}: reason -->\n",
                r.id,
                r.severity.name(),
                r.verb,
                r.message,
                r.bad,
                r.good,
                r.id
            )
        })
        .collect();
    if text.is_empty() {
        return Err(format!("unknown rule id `{}`", sanitize(id)));
    }
    Ok(Report::ok(text.join("\n")))
}

pub fn pack_test(path: &Path) -> Result<Report, String> {
    let pack = load_pack(path)?;
    let (name, count) = (pack.name, pack.rules.len());
    Linter::new(profile::find("general")?).add_rules(pack.rules)?;
    Ok(Report::ok(format!(
        "pack {name} ok: {count} rules, every fixture passes\n"
    )))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod read_tests {
    use super::{MAX_DOCUMENT, read_document};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "footnote-prose-lint-lib-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn read_document_bounds_at_max_plus_one() {
        let dir = TempDir::new("doc-bound");
        let max_len = usize::try_from(MAX_DOCUMENT).unwrap();
        let exact = dir.0.join("exact.md");
        fs::write(&exact, vec![b'a'; max_len]).unwrap();
        assert_eq!(read_document(&exact).unwrap().len(), max_len);

        let over = dir.0.join("over.md");
        fs::write(&over, vec![b'a'; max_len + 1]).unwrap();
        let err = read_document(&over).unwrap_err();
        assert!(err.contains("larger than 8 MiB"), "unexpected error: {err}");
    }

    #[test]
    fn read_document_rejects_directory() {
        let dir = TempDir::new("doc-dir");
        let sub = dir.0.join("subdir");
        fs::create_dir(&sub).unwrap();
        assert!(read_document(&sub).is_err());
    }
}
