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

fn is_regular_non_link(meta: &std::fs::Metadata) -> bool {
    let ft = meta.file_type();
    if !ft.is_file() || ft.is_symlink() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    true
}

fn record_skip(line: &str) {
    eprintln!("{line}");
    if let Some(log) = std::env::var_os("FOOTNOTE_SKIP_LOG").filter(|v| !v.is_empty()) {
        use std::io::Write;
        let path = std::path::Path::new(&log);
        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) => {
                eprintln!(
                    "SKIP LOG ERROR: FOOTNOTE_SKIP_LOG {} must be a pre-created regular file: {e}",
                    path.display()
                );
                return;
            }
        };
        if !is_regular_non_link(&meta) {
            eprintln!(
                "SKIP LOG ERROR: FOOTNOTE_SKIP_LOG {} is not a regular file (refusing symlink/reparse point/special file)",
                path.display()
            );
            return;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.append(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let mut f = match opts.open(path) {
            Ok(f) => f,
            Err(e) => {
                eprintln!(
                    "SKIP LOG ERROR: failed to open FOOTNOTE_SKIP_LOG {}: {e}",
                    path.display()
                );
                return;
            }
        };
        match f.metadata() {
            Ok(opened_meta) if is_regular_non_link(&opened_meta) => {}
            Ok(_) => {
                eprintln!(
                    "SKIP LOG ERROR: FOOTNOTE_SKIP_LOG {} changed to a non-regular file or link",
                    path.display()
                );
                return;
            }
            Err(e) => {
                eprintln!(
                    "SKIP LOG ERROR: failed to inspect opened FOOTNOTE_SKIP_LOG {}: {e}",
                    path.display()
                );
                return;
            }
        }
        if let Err(e) = writeln!(f, "{line}") {
            eprintln!(
                "SKIP LOG ERROR: failed to write FOOTNOTE_SKIP_LOG {}: {e}",
                path.display()
            );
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
    let name = std::thread::current()
        .name()
        .map(str::to_owned)
        .unwrap_or_else(|| "<unknown>".to_string());
    record_skip(&format!("SKIP-NA: {name}: {reason}"));
}
