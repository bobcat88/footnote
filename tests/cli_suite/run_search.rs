//! Integration tests for `footnote output <id> --search` (#644): error blocks, newest first, repeats counted once.
use assert_cmd::cargo::cargo_bin_cmd;
use serde_json::Value;
use std::{fs, path::Path};
use tempfile::TempDir;

const CARGO_LOG: &str = include_str!("../fixtures/lean-search/cargo-test-failures.txt");
const PYTEST_LOG: &str = include_str!("../fixtures/lean-search/pytest-traceback.txt");
const REPEATED_LOG: &str = include_str!("../fixtures/lean-search/repeated-panic.txt");

/// Run a fixture through `footnote run --stdin` so the handle is stored the way the hook stores it.
fn store(state: &Path, family: &str, log: &str) -> String {
    let out = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state)
        .args(["run", "--stdin", "--family", family])
        .write_stdin(log.to_string())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    text.split("footnote output ")
        .nth(1)
        .unwrap_or_else(|| panic!("no handle in:\n{text}"))
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}

/// Put text straight into the handle store, as a test of what the search does with whatever is there.
fn plant(state: &Path, id: &str, text: &str) {
    let dir = state.join("outputs");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(format!("{id}.txt")), text).unwrap();
}

fn output(state: &Path, args: &[&str]) -> std::process::Output {
    cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state)
        .arg("output")
        .args(args)
        .output()
        .unwrap()
}

fn search(state: &Path, id: &str, args: &[&str]) -> (Value, usize) {
    let mut a = vec![id, "--search"];
    a.extend_from_slice(args);
    let out = output(state, &a);
    assert!(out.status.success(), "{out:?}");
    (
        serde_json::from_slice(&out.stdout).unwrap(),
        out.stdout.len(),
    )
}

fn content(v: &Value) -> &str {
    v["content"].as_str().unwrap()
}

/// Line numbers of the `N: text` rows of a result, in the order returned.
fn row_numbers(c: &str) -> Vec<usize> {
    c.lines()
        .filter(|l| !l.starts_with("=="))
        .filter_map(|l| l.split_once(": ")?.0.parse().ok())
        .collect()
}

#[test]
fn search_sections_pytest_repeats_empty_and_pagination() {
    let state = TempDir::new().unwrap();

    // 1. Cargo test failures: sections newest first, descending rows, and empty match.
    let cargo_id = store(state.path(), "cargo-test", CARGO_LOG);
    let (v, bytes) = search(state.path(), &cargo_id, &["panicked at"]);
    let c = content(&v);
    assert_eq!(v["blocks"], 4, "{v}");
    assert_eq!(v["matches"], 4, "{v}");
    assert!(v["next_skip"].is_null(), "{v}");
    let order: Vec<usize> = [
        "query::tests::phrase_with_gap stdout",
        "index::tests::reopen_after_crash stdout",
        "fuse::tests::reciprocal_rank_is_stable stdout",
        "rank::tests::exact_title_ranks_first stdout",
    ]
    .iter()
    .map(|name| {
        c.find(name)
            .unwrap_or_else(|| panic!("{name} missing:\n{c}"))
    })
    .collect();
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{c}");
    assert!(c.contains("== test-output, newest at lines"), "{c}");
    assert!(
        c.contains("index out of bounds: the len is 3 but the index is 3"),
        "{c}"
    );
    assert!(c.contains("footnote_search::fuse::reciprocal_rank"), "{c}");
    assert!(!c.contains("... ok"), "{c}");
    let plain = output(state.path(), &[&cargo_id]);
    assert!(
        bytes * 2 < plain.stdout.len(),
        "{bytes} vs {}",
        plain.stdout.len()
    );

    let (desc, _) = search(state.path(), &cargo_id, &["... FAILED"]);
    assert_eq!(desc["blocks"], 4, "{desc}");
    let rows = row_numbers(content(&desc));
    assert_eq!(rows.len(), 4);
    assert!(rows.windows(2).all(|w| w[0] > w[1]), "{rows:?}");

    let (empty, _) = search(state.path(), &cargo_id, &["no such text anywhere"]);
    assert_eq!(empty["blocks"], 0, "{empty}");
    assert_eq!(empty["matches"], 0, "{empty}");
    assert_eq!(empty["returned_blocks"], 0, "{empty}");
    assert_eq!(content(&empty), "");
    assert!(empty["next_skip"].is_null(), "{empty}");

    // 2. Pytest failure sections keep tracebacks + `--regex` support.
    let pytest_id = store(state.path(), "tests", PYTEST_LOG);
    let (v, bytes) = search(state.path(), &pytest_id, &["KeyError"]);
    let c = content(&v);
    assert!(c.contains("== pytest-failure"), "{c}");
    assert!(c.contains("test_table_merge_cells"), "{c}");
    assert!(c.contains("Traceback (most recent call last):"), "{c}");
    assert!(c.contains("RuntimeError: cell dropped after 0.03s"), "{c}");
    assert!(!c.contains("short test summary info"), "{c}");

    let (v, _) = search(
        state.path(),
        &pytest_id,
        &["AssertionError|ConfigError", "--regex"],
    );
    assert!(v["regex"].as_bool().unwrap(), "{v}");
    let c = content(&v);
    assert!(c.contains("test_unknown_key_is_rejected"), "{c}");
    assert!(c.contains("test_pdf_page_provenance[scan-5]"), "{c}");
    let plain = output(state.path(), &[&pytest_id]);
    assert!(
        bytes < plain.stdout.len(),
        "{bytes} vs {}",
        plain.stdout.len()
    );

    // 3. Repeated panics deduplicate into one counted block.
    let rep_id = store(state.path(), "generic", REPEATED_LOG);
    let (v, bytes) = search(state.path(), &rep_id, &["panicked at"]);
    let c = content(&v);
    assert_eq!(v["matches"], 15, "{v}");
    assert_eq!(v["blocks"], 2, "{v}");
    assert!(c.starts_with("== rust-panic x14 (first at line"), "{c}");
    assert_eq!(c.matches("src/queue/lease.rs:88:21").count(), 2, "{c}");
    assert!(
        c.contains("lease table corrupt: expected 3 rows, found 4"),
        "{c}"
    );
    assert!(
        c.find("lease.rs:88:21:").unwrap() < c.find("lease.rs:131:17:").unwrap(),
        "{c}"
    );
    assert!(!c.contains("INFO  worker"), "{c}");
    let plain = output(state.path(), &[&rep_id]);
    assert!(
        bytes * 4 < plain.stdout.len(),
        "{bytes} vs {}",
        plain.stdout.len()
    );

    // 4. Result capping and `--skip` pagination walk all 120 blocks newest first.
    let mut log = String::new();
    for i in 0..120 {
        log.push_str(&format!(
            "error: step {i:03} failed: {}\n",
            "detail ".repeat(40)
        ));
    }
    plant(state.path(), "h-0123456789ab", &log);
    let (first, bytes) = search(state.path(), "h-0123456789ab", &["failed"]);
    assert_eq!(first["blocks"], 120, "{first}");
    assert!(bytes < 20 * 1024, "{bytes}");
    let next = first["next_skip"].as_u64().unwrap();
    assert!(next > 0 && next < 120, "{first}");
    assert!(content(&first).contains("step 119 failed"), "{first}");

    let mut seen = next as usize;
    let mut skip = next;
    loop {
        let (page, _) = search(
            state.path(),
            "h-0123456789ab",
            &["failed", "--skip", &skip.to_string()],
        );
        seen += page["returned_blocks"].as_u64().unwrap() as usize;
        assert!(content(&page).contains("failed"), "{page}");
        match page["next_skip"].as_u64() {
            Some(n) => skip = n,
            None => break,
        }
    }
    assert_eq!(seen, 120);
}

#[test]
fn search_enforces_secret_scan_store_cap_and_flag_conflicts() {
    let state = TempDir::new().unwrap();

    // 1. Output with a credential is never stored, so there is nothing to search.
    let mut log = String::from(CARGO_LOG);
    log.push_str("error: auth failed with token ghp_1234567890abcdef1234567890abcdef\n");
    let out = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state.path())
        .args(["run", "--stdin", "--family", "cargo-test"])
        .write_stdin(log.clone())
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(!text.contains("footnote output h-"), "{text}");
    assert!(
        !state.path().join("outputs").exists()
            || fs::read_dir(state.path().join("outputs"))
                .unwrap()
                .next()
                .is_none()
    );

    // 2. A credential planted in the store is never returned.
    plant(state.path(), "h-0123456789ab", &log);
    let out = output(state.path(), &["h-0123456789ab", "--search", "panicked at"]);
    assert!(!out.status.success(), "{out:?}");
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(all.contains("looks like a credential"), "{all}");
    assert!(
        !all.contains("ghp_") && !all.contains("panicked at crates"),
        "{all}"
    );

    // 3. Text over the 8 MiB store cap is refused.
    plant(
        state.path(),
        "h-0123456789ac",
        &"panicked at x\n".repeat(8 * 1024 * 1024 / 14 + 10),
    );
    let out = output(state.path(), &["h-0123456789ac", "--search", "panicked"]);
    assert!(!out.status.success(), "{out:?}");
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(all.contains("8 MiB store cap"), "{all}");

    // 4. Flag conflict smoke check (full flag matrix also in src/cli.rs).
    let bad = output(
        state.path(),
        &["h-0123456789ab", "--search", "x", "--grep", "y"],
    );
    assert!(!bad.status.success(), "{bad:?}");
}
