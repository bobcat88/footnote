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
fn cargo_test_failures_come_back_as_sections_newest_first() {
    let state = TempDir::new().unwrap();
    let id = store(state.path(), "cargo-test", CARGO_LOG);
    let (v, bytes) = search(state.path(), &id, &["panicked at"]);
    let c = content(&v);
    assert_eq!(v["blocks"], 4, "{v}");
    assert_eq!(v["matches"], 4, "{v}");
    assert!(v["next_skip"].is_null(), "{v}");
    // One section per failing test, the last failure of the log first.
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
    // The whole section is there, backtrace included, and the passing tests are not.
    assert!(
        c.contains("index out of bounds: the len is 3 but the index is 3"),
        "{c}"
    );
    assert!(c.contains("footnote_search::fuse::reciprocal_rank"), "{c}");
    assert!(!c.contains("... ok"), "{c}");

    let plain = output(state.path(), &[&id]);
    assert!(
        bytes * 2 < plain.stdout.len(),
        "{bytes} vs {}",
        plain.stdout.len()
    );
}

#[test]
fn rows_are_in_descending_line_order_across_blocks() {
    let state = TempDir::new().unwrap();
    let id = store(state.path(), "cargo-test", CARGO_LOG);
    let (v, _) = search(state.path(), &id, &["... FAILED"]);
    assert_eq!(v["blocks"], 4, "{v}");
    let rows = row_numbers(content(&v));
    assert_eq!(rows.len(), 4);
    assert!(rows.windows(2).all(|w| w[0] > w[1]), "{rows:?}");
}

#[test]
fn pytest_failure_sections_keep_their_traceback() {
    let state = TempDir::new().unwrap();
    let id = store(state.path(), "tests", PYTEST_LOG);
    let (v, bytes) = search(state.path(), &id, &["KeyError"]);
    let c = content(&v);
    assert!(c.contains("== pytest-failure"), "{c}");
    assert!(c.contains("test_table_merge_cells"), "{c}");
    assert!(c.contains("Traceback (most recent call last):"), "{c}");
    assert!(c.contains("RuntimeError: cell dropped after 0.03s"), "{c}");
    // The next failure and the summary are not part of the block.
    assert!(!c.contains("short test summary info"), "{c}");

    let (v, _) = search(
        state.path(),
        &id,
        &["AssertionError|ConfigError", "--regex"],
    );
    assert!(v["regex"].as_bool().unwrap(), "{v}");
    let c = content(&v);
    assert!(c.contains("test_unknown_key_is_rejected"), "{c}");
    assert!(c.contains("test_pdf_page_provenance[scan-5]"), "{c}");

    let plain = output(state.path(), &[&id]);
    assert!(
        bytes < plain.stdout.len(),
        "{bytes} vs {}",
        plain.stdout.len()
    );
}

#[test]
fn a_panic_repeated_many_times_is_one_block_with_a_count() {
    let state = TempDir::new().unwrap();
    let id = store(state.path(), "generic", REPEATED_LOG);
    let (v, bytes) = search(state.path(), &id, &["panicked at"]);
    let c = content(&v);
    assert_eq!(v["matches"], 15, "{v}");
    assert_eq!(v["blocks"], 2, "{v}");
    // The 14 repeats of the first panic (thread ids, addresses, hashes and times differ) come first, as one.
    assert!(c.starts_with("== rust-panic x14 (first at line"), "{c}");
    assert_eq!(c.matches("src/queue/lease.rs:88:21").count(), 2, "{c}"); // the heading line and the backtrace frame
    assert!(
        c.contains("lease table corrupt: expected 3 rows, found 4"),
        "{c}"
    );
    assert!(
        c.find("lease.rs:88:21:").unwrap() < c.find("lease.rs:131:17:").unwrap(),
        "{c}"
    );
    // The dated log lines around the panic are not swallowed into it.
    assert!(!c.contains("INFO  worker"), "{c}");

    let plain = output(state.path(), &[&id]);
    assert!(
        bytes * 4 < plain.stdout.len(),
        "{bytes} vs {}",
        plain.stdout.len()
    );
}

#[test]
fn no_match_returns_nothing() {
    let state = TempDir::new().unwrap();
    let id = store(state.path(), "cargo-test", CARGO_LOG);
    let (v, _) = search(state.path(), &id, &["no such text anywhere"]);
    assert_eq!(v["blocks"], 0, "{v}");
    assert_eq!(v["matches"], 0, "{v}");
    assert_eq!(v["returned_blocks"], 0, "{v}");
    assert_eq!(content(&v), "");
    assert!(v["next_skip"].is_null(), "{v}");
}

#[test]
fn the_secret_scan_still_applies() {
    let state = TempDir::new().unwrap();
    // Output with a credential is never stored, so there is nothing to search.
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

    // A credential that got into the store some other way is not returned either, by any line of it.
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
}

#[test]
fn text_over_the_store_cap_is_refused() {
    let state = TempDir::new().unwrap();
    plant(
        state.path(),
        "h-0123456789ab",
        &"panicked at x\n".repeat(8 * 1024 * 1024 / 14 + 10),
    );
    let out = output(state.path(), &["h-0123456789ab", "--search", "panicked"]);
    assert!(!out.status.success(), "{out:?}");
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(all.contains("8 MiB store cap"), "{all}");
}

#[test]
fn a_result_is_capped_and_the_next_page_follows_with_skip() {
    let state = TempDir::new().unwrap();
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
    // Newest first: the page opens on the last line of the log.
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
fn search_does_not_combine_with_the_slicing_options() {
    let state = TempDir::new().unwrap();
    let out = output(
        state.path(),
        &["h-0123456789ab", "--search", "x", "--grep", "y"],
    );
    assert!(!out.status.success(), "{out:?}");
    let out = output(state.path(), &["h-0123456789ab", "--regex"]);
    assert!(!out.status.success(), "{out:?}");
}
