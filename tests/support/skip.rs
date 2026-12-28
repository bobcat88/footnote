//! Shared skip helper for tests whose optional fixtures or OS privileges are missing (#1239).
//! Prints `SKIP: <test>: <reason>` to stderr, appends to `FOOTNOTE_SKIP_LOG` when set,
//! and panics when `FOOTNOTE_REQUIRE_FIXTURES=1`.
#![allow(dead_code)]

fn format_skip(reason: &str) -> String {
    let name = std::thread::current()
        .name()
        .map(str::to_owned)
        .unwrap_or_else(|| "<unknown>".to_string());
    format!("SKIP: {name}: {reason}")
}

fn record_skip(line: &str) {
    eprintln!("{line}");
    if let Some(log) = std::env::var_os("FOOTNOTE_SKIP_LOG").filter(|v| !v.is_empty()) {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
        {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// Record a visible skip for the current test, or panic when `FOOTNOTE_REQUIRE_FIXTURES=1`.
pub fn skip(reason: &str) {
    let line = format_skip(reason);
    if std::env::var_os("FOOTNOTE_REQUIRE_FIXTURES").as_deref() == Some(std::ffi::OsStr::new("1")) {
        panic!("{line} (FOOTNOTE_REQUIRE_FIXTURES=1)");
    }
    record_skip(&line);
}

/// Record a visible skip for a test that only applies when an optional fixture is absent.
pub fn skip_when_present(reason: &str) {
    record_skip(&format_skip(reason));
}
