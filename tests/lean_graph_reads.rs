#![cfg(feature = "code")]

//! Lean C1: graph-first code reads integration tests, security guards, telemetry,
//! and reproducible paired comparison benchmark (#46).

use assert_cmd::Command;
use footnote_code::{
    BodyMode, GuardReason, MAX_SOURCE_FILE_BYTES, PreEditTracker, ReadOptions, compare_paired,
    graph_read, lookup_with_stats, outline_bounded, safe_read_source,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn run_footnote(state: &Path, args: &[&str]) -> Value {
    let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .args(args)
        .output()
        .expect("spawn footnote");
    assert!(
        out.status.success(),
        "footnote {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid json from footnote")
}

fn mcp_call(state: &Path, db: &Path, tool: &str, arguments: Value) -> Value {
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": tool,
            "arguments": arguments,
        }
    });
    let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .arg("--db")
        .arg(db)
        .args(["serve", "--mcp"])
        .write_stdin(format!("{req}\n"))
        .output()
        .expect("spawn footnote serve --mcp");
    assert!(
        out.status.success(),
        "mcp failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf-8 stdout");
    let line = stdout.lines().next().expect("json-rpc response line");
    let resp: Value = serde_json::from_str(line).expect("json-rpc response");
    assert!(resp.get("error").is_none(), "protocol error: {resp}");
    resp["result"].clone()
}

fn mcp_json(result: &Value) -> Value {
    assert_ne!(result["isError"], true, "unexpected tool error: {result}");
    let text = result["content"][0]["text"]
        .as_str()
        .expect("mcp text content");
    serde_json::from_str(text).expect("tool payload json")
}

/// Build a deterministic multi-language fixture repository (Rust + TypeScript + Python + TOML)
/// with large 550-650 line modules and cross-file call chains for both MCP tests and the paired benchmark.
fn build_fixture_repo(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("web")).unwrap();
    fs::create_dir_all(root.join("services")).unwrap();
    fs::create_dir_all(root.join("api")).unwrap();
    fs::create_dir_all(root.join("config")).unwrap();

    // Large Rust billing module (~580 lines) with distinct helpers, `validate`, `compute_fee`, `apply_discount`.
    let mut billing = String::from("// Billing core module.\n\n");
    for i in 0..42 {
        billing.push_str(&format!(
            "pub fn ledger_pad_{i}(amount: i64) -> i64 {{\n\
             \x20   let adjusted = amount.saturating_add({i});\n\
             \x20   let clamped = adjusted.max(0);\n\
             \x20   // Billing ledger padding helper {i} for realistic module size.\n\
             \x20   let fee_floor = clamped / 100;\n\
             \x20   let subtotal = clamped + fee_floor;\n\
             \x20   let rounded = (subtotal + 4) / 5 * 5;\n\
             \x20   rounded\n\
             }}\n\n"
        ));
    }
    billing.push_str(
        "pub fn round_cents(raw: i64) -> i64 {\n\
         \x20   (raw + 50) / 100\n\
         }\n\n\
         pub fn validate(amount: i64) -> bool {\n\
         \x20   amount > 0 && amount <= 10_000_000\n\
         }\n\n\
         pub fn compute_fee(amount: i64, rate_bps: i64) -> i64 {\n\
         \x20   if !validate(amount) {\n\
         \x20       return 0;\n\
         \x20   }\n\
         \x20   round_cents(amount * rate_bps)\n\
         }\n\n\
         pub fn apply_discount(total: i64, pct: i64) -> i64 {\n\
         \x20   let bounded = pct.clamp(0, 50);\n\
         \x20   let cut = round_cents(total * bounded);\n\
         \x20   total.saturating_sub(cut)\n\
         }\n\n",
    );
    for i in 42..62 {
        billing.push_str(&format!(
            "pub fn ledger_tail_{i}(value: i64) -> i64 {{\n\
             \x20   let base = value.saturating_sub({i});\n\
             \x20   let floored = base.max(0);\n\
             \x20   let scaled = floored * 2;\n\
             \x20   let capped = scaled.min(1_000_000);\n\
             \x20   capped\n\
             }}\n\n"
        ));
    }
    fs::write(root.join("src/billing.rs"), billing).unwrap();

    // Second Rust module defining `validate` (for qualified disambiguation tests) and calling `compute_fee`.
    let mut auth = String::from("// Auth module.\n\n");
    for i in 0..35 {
        auth.push_str(&format!(
            "pub fn session_pad_{i}(token_len: usize) -> bool {{\n\
             \x20   let min_len = 16 + ({i} % 4);\n\
             \x20   let max_len = 256 + {i};\n\
             \x20   token_len >= min_len && token_len <= max_len\n\
             }}\n\n"
        ));
    }
    auth.push_str(
        "pub fn validate(token: &str) -> bool {\n\
         \x20   token.len() >= 16 && token.is_ascii()\n\
         }\n",
    );
    fs::write(root.join("src/auth.rs"), auth).unwrap();

    // Rust callers of `compute_fee` and `apply_discount`.
    let mut invoice = String::from("use crate::billing::{compute_fee, apply_discount};\n\n");
    for i in 0..25 {
        invoice.push_str(&format!(
            "pub fn invoice_note_{i}(id: u64) -> u64 {{\n\
             \x20   id.wrapping_mul(31).wrapping_add({i})\n\
             }}\n\n"
        ));
    }
    invoice.push_str(
        "pub fn build_invoice(amount: i64) -> i64 {\n\
         \x20   let fee = compute_fee(amount, 250);\n\
         \x20   apply_discount(amount + fee, 10)\n\
         }\n",
    );
    fs::write(root.join("src/invoice.rs"), invoice).unwrap();

    let mut checkout = String::from("use crate::billing::compute_fee;\n\n");
    for i in 0..25 {
        checkout.push_str(&format!(
            "pub fn cart_weight_{i}(items: i64) -> i64 {{\n\
             \x20   items.saturating_mul(2).saturating_add({i})\n\
             }}\n\n"
        ));
    }
    checkout.push_str(
        "pub fn checkout_total(amount: i64) -> i64 {\n\
         \x20   amount + compute_fee(amount, 300)\n\
         }\n",
    );
    fs::write(root.join("src/checkout.rs"), checkout).unwrap();

    // Small Rust helper file (<= 150 lines) to test small-file `file_slice` mode.
    fs::write(
        root.join("src/tiny.rs"),
        "pub fn ping() -> &'static str {\n    \"pong\"\n}\n",
    )
    .unwrap();

    // Large TypeScript formatting & router modules (~550 lines each).
    let mut ts_fmt = String::from("// Currency formatting helpers.\n\n");
    for i in 0..45 {
        ts_fmt.push_str(&format!(
            "export function padLabel{i}(code: string): string {{\n\
             \x20 const clean = code.trim().toUpperCase();\n\
             \x20 const prefix = \"FMT_{i}_\";\n\
             \x20 const suffix = clean.length > 0 ? clean : \"USD\";\n\
             \x20 return prefix + suffix;\n\
             }}\n\n"
        ));
    }
    ts_fmt.push_str(
        "export function normalizeCode(code: string): string {\n\
         \x20 return code.trim().toUpperCase();\n\
         }\n\n\
         export function formatCurrency(cents: number, code: string): string {\n\
         \x20 const unit = normalizeCode(code);\n\
         \x20 return `${unit} ${(cents / 100).toFixed(2)}`;\n\
         }\n",
    );
    fs::write(root.join("web/format.ts"), ts_fmt).unwrap();

    let mut ts_router =
        String::from("import { formatCurrency } from './format';\n\n// HTTP route handlers.\n\n");
    for i in 0..55 {
        ts_router.push_str(&format!(
            "export function handleRoute{i}(reqId: string): string {{\n\
             \x20 const tag = \"route_{i}\";\n\
             \x20 const safeId = reqId.trim();\n\
             \x20 const key = `${{tag}}:${{safeId}}`;\n\
             \x20 return key;\n\
             }}\n\n"
        ));
    }
    ts_router.push_str(
        "export function verifySignature(sig: string): boolean {\n\
         \x20 return sig.length >= 32;\n\
         }\n\n\
         export function handleWebhook(sig: string, cents: number): string {\n\
         \x20 if (!verifySignature(sig)) {\n\
         \x20   return 'rejected';\n\
         \x20 }\n\
         \x20 return formatCurrency(cents, 'eur');\n\
         }\n\n\
         export function dispatchIncoming(sig: string, cents: number): string {\n\
         \x20 return handleWebhook(sig, cents);\n\
         }\n",
    );
    fs::write(root.join("web/router.ts"), ts_router).unwrap();

    let mut ts_checkout = String::from("import { formatCurrency } from './format';\n\n");
    for i in 0..25 {
        ts_checkout.push_str(&format!(
            "export function badge{i}(n: number): string {{\n\
             \x20 return `item-${{n + {i}}}`;\n\
             }}\n\n"
        ));
    }
    ts_checkout.push_str(
        "export function renderReceipt(cents: number): string {\n\
         \x20 return formatCurrency(cents, 'usd');\n\
         }\n",
    );
    fs::write(root.join("web/checkout.ts"), ts_checkout).unwrap();

    // Large Python service module (~540 lines) + API caller module.
    let mut py_orders = String::from("\"\"\"Order processing service.\"\"\"\n\n");
    for i in 0..55 {
        py_orders.push_str(&format!(
            "def audit_step_{i}(order_id: int) -> int:\n\
             \x20   checksum = (order_id * 17 + {i}) % 997\n\
             \x20   scaled = checksum + {i}\n\
             \x20   bounded = max(0, scaled)\n\
             \x20   return bounded\n\n"
        ));
    }
    py_orders.push_str(
        "def reserve_stock(sku: str, qty: int) -> bool:\n\
         \x20   return bool(sku) and qty > 0\n\n\
         def charge_card(cents: int) -> bool:\n\
         \x20   return cents > 0\n\n\
         def process_order(sku: str, qty: int, cents: int) -> bool:\n\
         \x20   if not reserve_stock(sku, qty):\n\
         \x20       return False\n\
         \x20   return charge_card(cents)\n\n\
         def refund_payment(tx_id: str, cents: int) -> str:\n\
         \x20   if cents <= 0:\n\
         \x20       return 'noop'\n\
         \x20   return f'refund:{tx_id}:{cents}'\n",
    );
    fs::write(root.join("services/orders.py"), py_orders).unwrap();

    let mut py_routes = String::from("from services.orders import process_order\n\n");
    for i in 0..25 {
        py_routes.push_str(&format!(
            "def health_probe_{i}() -> str:\n\
             \x20   return 'ok-{i}'\n\n"
        ));
    }
    py_routes.push_str(
        "def submit_order_endpoint(sku: str, qty: int, cents: int) -> bool:\n\
         \x20   return process_order(sku, qty, cents)\n",
    );
    fs::write(root.join("api/routes.py"), py_routes).unwrap();

    // Unindexed TOML config file (control task: leaves normal Read/Grep/Glob in charge).
    fs::write(
        root.join("config/settings.toml"),
        "[billing]\nmax_retries = 3\ntimeout_ms = 2500\ncurrency = \"EUR\"\n",
    )
    .unwrap();
}

/// Index `root` into `db` with Footnote Code's tree-sitter pass (no external compiler binary needed).
fn index_fixture_treesitter(root: &Path, db: &Path) {
    let out = footnote_code::index(root, db).expect("index fixture");
    assert!(
        out["files"].as_u64().unwrap_or(0) >= 8,
        "expected >= 8 indexed files: {out}"
    );
}

#[test]
fn mcp_graph_first_read_symbol_outline_slice_fallback_and_telemetry() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    build_fixture_repo(&repo);

    let root_str = repo.to_string_lossy().into_owned();
    run_footnote(&state, &["code-index", &root_str]);
    let mem_db = state.join("memory.db");

    // 1. Single graph-first symbol read: body + callers + callees in one call.
    let sym = mcp_json(&mcp_call(
        &state,
        &mem_db,
        "footnote_code",
        json!({"op": "read", "target": "compute_fee", "root": root_str}),
    ));
    assert_eq!(sym["mode"], "symbol", "{sym}");
    let hit = &sym["symbols"][0];
    assert_eq!(hit["path"], "src/billing.rs", "{sym}");
    assert!(
        hit["body"]
            .as_str()
            .unwrap()
            .contains("round_cents(amount * rate_bps)"),
        "expected full body in single call: {sym}"
    );
    let caller_names: BTreeSet<&str> = hit["callers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["name"].as_str())
        .collect();
    assert!(
        caller_names.contains("build_invoice") && caller_names.contains("checkout_total"),
        "expected cross-file callers: {sym}"
    );
    let callee_names: BTreeSet<&str> = hit["callees"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["name"].as_str())
        .collect();
    assert!(
        callee_names.contains("validate") && callee_names.contains("round_cents"),
        "expected callees: {sym}"
    );

    // 2. Qualified symbol disambiguation (`billing::validate` vs `auth::validate`).
    let qualified = mcp_json(&mcp_call(
        &state,
        &mem_db,
        "footnote_code",
        json!({"op": "read", "target": "billing::validate", "root": root_str}),
    ));
    let qsyms = qualified["symbols"].as_array().unwrap();
    assert_eq!(
        qsyms.len(),
        1,
        "should disambiguate to billing: {qualified}"
    );
    assert_eq!(qsyms[0]["path"], "src/billing.rs");
    assert!(qsyms[0]["body"].as_str().unwrap().contains("10_000_000"));

    // 3. Large indexed file -> compact outline FIRST before any slice is read.
    let large = mcp_json(&mcp_call(
        &state,
        &mem_db,
        "footnote_code",
        json!({"op": "read", "target": "src/billing.rs", "root": root_str}),
    ));
    assert_eq!(large["mode"], "outline_first", "{large}");
    assert!(
        large["body"].is_null(),
        "must not dump full file body: {large}"
    );
    assert!(
        large["total_lines"].as_u64().unwrap() > 400,
        "expected > 400 lines: {large}"
    );
    assert!(
        large["outline"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s.as_str().unwrap_or("").contains("compute_fee")),
        "{large}"
    );

    // 3b. `op: "outline"` keeps structured `symbols` with live line/byte metadata.
    let structured_outline = mcp_json(&mcp_call(
        &state,
        &mem_db,
        "footnote_code",
        json!({"op": "outline", "target": "src/billing.rs", "root": root_str, "limit": 100}),
    ));
    assert_eq!(structured_outline["indexed"], true);
    assert!(structured_outline["total_lines"].as_u64().unwrap() > 400);
    assert!(
        structured_outline["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["name"] == "compute_fee")
    );

    // 4. Small indexed file -> outline + bounded body in one call.
    let small = mcp_json(&mcp_call(
        &state,
        &mem_db,
        "footnote_code",
        json!({"op": "read", "target": "src/tiny.rs", "root": root_str}),
    ));
    assert_eq!(small["mode"], "file_slice", "{small}");
    assert!(small["body"].as_str().unwrap().contains("pong"), "{small}");

    // 5. Explicit slice `path:start-end` -> bounded source + enclosing symbols.
    let start_line = hit["lines"][0].as_u64().unwrap();
    let end_line = hit["lines"][1].as_u64().unwrap();
    let slice = mcp_json(&mcp_call(
        &state,
        &mem_db,
        "footnote_code",
        json!({"op": "read", "target": format!("src/billing.rs:{start_line}-{end_line}"), "root": root_str}),
    ));
    assert_eq!(slice["mode"], "slice", "{slice}");
    assert!(
        slice["body"]
            .as_str()
            .unwrap()
            .contains("pub fn compute_fee"),
        "{slice}"
    );
    assert!(
        slice["enclosing_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["name"] == "compute_fee"),
        "{slice}"
    );

    // 6. Unindexed file and unknown symbol -> clean fallback leaving Read/Grep/Glob available.
    let unindexed = mcp_json(&mcp_call(
        &state,
        &mem_db,
        "footnote_code",
        json!({"op": "read", "target": "config/settings.toml", "root": root_str}),
    ));
    assert_eq!(unindexed["mode"], "fallback", "{unindexed}");
    assert_eq!(unindexed["indexed"], false);
    assert!(unindexed["body"].is_null());

    let missing_sym = mcp_json(&mcp_call(
        &state,
        &mem_db,
        "footnote_code",
        json!({"op": "read", "target": "definitely_missing_sym", "root": root_str}),
    ));
    assert_eq!(missing_sym["mode"], "fallback", "{missing_sym}");
    assert_eq!(missing_sym["indexed"], false);

    // 7. Verify privacy-safe Lean telemetry written to isolated `<state>/usage/lean.jsonl`.
    let lean_log = fs::read_to_string(state.join("usage/lean.jsonl"))
        .expect("usage/lean.jsonl should be created");
    let rows: Vec<Value> = lean_log
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid jsonl row"))
        .collect();
    assert!(
        rows.len() >= 6,
        "expected >= 6 lean_code telemetry rows, got {}",
        rows.len()
    );
    assert!(rows.iter().all(|r| r["tool"] == "footnote_code"));
    assert!(
        rows.iter()
            .any(|r| r["mode"] == "symbol" && r["before"].as_u64().unwrap() > 0)
    );
    assert!(
        rows.iter()
            .any(|r| r["mode"] == "outline_first" && r["outline_first"] == true)
    );
    assert!(
        rows.iter()
            .any(|r| r["mode"] == "fallback" && r["fallback"] == true)
    );
    // Privacy check: no source code snippets or repo file paths leaked into lean.jsonl.
    assert!(!lean_log.contains("compute_fee"));
    assert!(!lean_log.contains("round_cents"));
    assert!(!lean_log.contains("billing.rs"));

    // 8. Opt-out: `usage.lean_log = false` suppresses new telemetry rows.
    let count_before = rows.len();
    fs::write(state.join("usage.json"), r#"{"lean_log": false}"#).unwrap();
    let _ = mcp_json(&mcp_call(
        &state,
        &mem_db,
        "footnote_code",
        json!({"op": "read", "target": "compute_fee", "root": root_str}),
    ));
    let count_after = fs::read_to_string(state.join("usage/lean.jsonl"))
        .unwrap()
        .lines()
        .count();
    assert_eq!(
        count_after, count_before,
        "usage.lean_log=false must not append new rows"
    );
}

#[test]
fn body_slice_caps_enforced_for_long_functions() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("code.db");
    fs::create_dir_all(repo.join("src")).unwrap();

    let mut long_fn = String::from("pub fn mega_fn(mut x: i64) -> i64 {\n");
    for i in 0..190 {
        long_fn.push_str(&format!("    x += {i};\n"));
    }
    long_fn.push_str("    x\n}\n");
    fs::write(repo.join("src/long.rs"), long_fn).unwrap();
    footnote_code::index(&repo, &db).unwrap();

    let (v, _) = graph_read(&db, &repo, "mega_fn", ReadOptions::default()).unwrap();
    let sym = &v["symbols"][0];
    assert_eq!(sym["body_cut_at"], 150, "{sym}");
    assert_eq!(sym["body"].as_str().unwrap().lines().count(), 150);

    // Tight byte cap truncates cleanly without panicking.
    let tight = ReadOptions {
        max_body_bytes: 128,
        ..ReadOptions::default()
    };
    let (v_tight, _) = graph_read(&db, &repo, "mega_fn", tight).unwrap();
    let sym_tight = &v_tight["symbols"][0];
    assert_eq!(sym_tight["body_truncated_bytes"], true, "{sym_tight}");
    assert!(sym_tight["body"].as_str().unwrap().len() <= 128);
}

#[test]
fn source_guards_refuse_traversal_symlink_oversized_and_binary_files() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let outside = dir.path().join("outside");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(
        outside.join("secret.rs"),
        "pub fn secret_key() -> &'static str { \"TOP_SECRET_VALUE\" }\n",
    )
    .unwrap();

    // Create an oversized file (> 4 MiB) and a binary file inside the repo.
    let huge = vec![b'x'; (MAX_SOURCE_FILE_BYTES as usize) + 64];
    fs::write(repo.join("src/huge.rs"), huge).unwrap();
    fs::write(repo.join("src/bin.rs"), b"pub fn bad() {}\0\x00\x01").unwrap();

    // Create a symlink (Unix) or directory junction (Windows, requires no admin rights).
    let link_dir = repo.join("linked");
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link_dir)
            .arg(&outside)
            .status()
            .expect("create windows directory junction");
        assert!(status.success(), "mklink /J failed");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, &link_dir).expect("create unix symlink");
    }

    // Direct safe_read_source checks.
    assert_eq!(
        safe_read_source(&repo, "../outside/secret.rs").unwrap_err(),
        GuardReason::PathEscape
    );
    assert_eq!(
        safe_read_source(&repo, "linked/secret.rs").unwrap_err(),
        GuardReason::Symlink
    );
    assert_eq!(
        safe_read_source(&repo, "src/huge.rs").unwrap_err(),
        GuardReason::FileTooLarge
    );
    assert_eq!(
        safe_read_source(&repo, "src/bin.rs").unwrap_err(),
        GuardReason::BinaryFile
    );

    // Crafted SQLite graph referencing traversal, symlink, oversized, and binary paths:
    // symbol lookup must NEVER disclose any guarded file contents and must report `body_error`.
    let db = dir.path().join("code.db");
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch(
        "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE files(id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, sha256 TEXT NOT NULL);
         CREATE TABLE symbols(id INTEGER PRIMARY KEY, scip TEXT NOT NULL UNIQUE, name TEXT NOT NULL, kind TEXT NOT NULL,
           signature TEXT NOT NULL, file_id INTEGER REFERENCES files(id), line INTEGER, end_line INTEGER);
         CREATE TABLE refs(symbol_id INTEGER NOT NULL, file_id INTEGER NOT NULL, line INTEGER NOT NULL, caller_id INTEGER, origin TEXT NOT NULL);
         CREATE TABLE guesses(symbol_id INTEGER NOT NULL, file_id INTEGER NOT NULL, line INTEGER NOT NULL, caller_id INTEGER, rule TEXT NOT NULL);",
    )
    .unwrap();
    c.execute(
        "INSERT INTO meta VALUES('root', ?1), ('origin', 'resolved')",
        [repo.to_string_lossy()],
    )
    .unwrap();
    c.execute_batch(
        "INSERT INTO files(id, path, sha256) VALUES
            (1, '../outside/secret.rs', 'a'),
            (2, 'linked/secret.rs', 'b'),
            (3, 'src/huge.rs', 'c'),
            (4, 'src/bin.rs', 'd');
         INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
            (10, 's1', 'escape_sym', 'function', 'fn escape_sym()', 1, 1, 1),
            (11, 's2', 'link_sym', 'function', 'fn link_sym()', 2, 1, 1),
            (12, 's3', 'huge_sym', 'function', 'fn huge_sym()', 3, 1, 1),
            (13, 's4', 'bin_sym', 'function', 'fn bin_sym()', 4, 1, 1);",
    )
    .unwrap();
    drop(c);

    let opts = ReadOptions {
        body: BodyMode::Full,
        ..ReadOptions::default()
    };
    for (sym, expected_code) in [
        ("escape_sym", "path_outside_root"),
        ("link_sym", "symlink_refused"),
        ("huge_sym", "file_too_large"),
        ("bin_sym", "binary_file"),
    ] {
        let (v, _) = lookup_with_stats(&db, &repo, sym, opts).unwrap();
        let entry = &v["symbols"][0];
        assert!(
            entry["body"].is_null(),
            "{sym} must not expose body: {entry}"
        );
        assert_eq!(entry["body_error"], expected_code, "{entry}");
        assert!(
            !v.to_string().contains("TOP_SECRET_VALUE"),
            "secret leaked in {v}"
        );
    }

    // Direct graph_read on traversal and symlinked file paths must fail closed.
    assert!(graph_read(&db, &repo, "../outside/secret.rs", opts).is_err());
    assert!(graph_read(&db, &repo, "linked/secret.rs", opts).is_err());
    assert!(graph_read(&db, &repo, "linked/secret.rs:1-1", opts).is_err());
    assert!(outline_bounded(&db, &repo, "../outside/secret.rs", 50).is_err());
}

/// Deterministic helper representing a repo-wide Grep turn in the bare arm.
fn bare_grep(root: &Path, needle: &str) -> (Vec<(String, usize, String)>, usize) {
    let mut hits = Vec::new();
    let mut bytes = 0usize;
    let mut files = Vec::new();
    collect_files(root, root, &mut files);
    files.sort();
    for rel in files {
        let text = fs::read_to_string(root.join(&rel)).unwrap_or_default();
        for (idx, line) in text.lines().enumerate() {
            if line.contains(needle) {
                let row = format!("{rel}:{}:{}", idx + 1, line.trim());
                bytes += row.len() + 1;
                hits.push((rel.clone(), idx + 1, line.to_string()));
            }
        }
    }
    (hits, bytes)
}

/// Deterministic helper representing a whole-file `Read` turn in the bare arm.
fn bare_read_whole(root: &Path, rel: &str) -> (String, usize) {
    let text = fs::read_to_string(root.join(rel)).expect("read file");
    let bytes = text.len();
    (text, bytes)
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            collect_files(root, &p, out);
        } else if p.is_file() {
            let rel = p
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            out.push(rel);
        }
    }
}

/// Extract a function body from raw source text starting at a 1-based definition line (used by bare arm).
fn extract_fn_body_from_text(text: &str, start_line: usize, is_python: bool) -> (usize, String) {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    if is_python {
        let mut end = start_line;
        for (i, line) in lines.iter().enumerate().skip(start_line - 1) {
            if i > start_line - 1 && !line.trim().is_empty() && !line.starts_with(' ') {
                break;
            }
            if !line.trim().is_empty() || i == start_line - 1 {
                end = i + 1;
            }
            out.push(*line);
        }
        while out.last().is_some_and(|l| l.trim().is_empty()) {
            out.pop();
        }
        return (end, out.join("\n"));
    }
    let mut depth = 0i32;
    let mut opened = false;
    let mut end = start_line;
    for (i, line) in lines.iter().enumerate().skip(start_line - 1) {
        out.push(*line);
        end = i + 1;
        for ch in line.chars() {
            if ch == '{' {
                depth += 1;
                opened = true;
            } else if ch == '}' {
                depth -= 1;
            }
        }
        if opened && depth == 0 {
            break;
        }
    }
    (end, out.join("\n"))
}

/// Find enclosing function name for a 1-based line in raw file text (used by bare arm).
fn bare_enclosing_fn(text: &str, target_line: usize) -> Option<String> {
    let mut current: Option<String> = None;
    for (idx, line) in text.lines().enumerate() {
        let ln = idx + 1;
        if ln > target_line {
            break;
        }
        let t = line.trim();
        for prefix in ["pub fn ", "fn ", "export function ", "function ", "def "] {
            if let Some(rest) = t.strip_prefix(prefix) {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !name.is_empty() {
                    current = Some(name);
                }
            }
        }
    }
    current
}

#[derive(Debug, PartialEq, Eq)]
struct TaskAnswer {
    file: String,
    body_contains: String,
    callers: BTreeSet<String>,
    callees: BTreeSet<String>,
}

/// Reproducible paired comparison benchmark for Issue #46:
/// Compares bare (Read/Grep/Glob) vs graph-first (`footnote_code` `op: "read"`) across 8 realistic
/// multi-language pre-edit tasks (Rust, TypeScript, Python + unindexed TOML control).
///
/// Run with `-- --nocapture` to print the full per-task paired table.
#[test]
fn paired_benchmark_graph_first_reads_reduces_tokens_and_turns() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("code.db");
    let log_path = dir.path().join("lean_c1_tasks.jsonl");
    build_fixture_repo(&repo);
    index_fixture_treesitter(&repo, &db);

    let opts = ReadOptions::default();
    let mut bare_results = Vec::new();
    let mut graph_results = Vec::new();

    // Helper for symbol-centered tasks (find body + cross-file callers + callees before editing).
    struct SymbolTask<'a> {
        id: &'a str,
        graph_target: &'a str,
        def_grep: &'a str,
        call_grep: &'a str,
        expected_file: &'a str,
        body_marker: &'a str,
        expected_callers: &'a [&'a str],
        expected_callees: &'a [&'a str],
        is_python: bool,
    }

    let symbol_tasks = [
        SymbolTask {
            id: "T1_rust_compute_fee",
            graph_target: "compute_fee",
            def_grep: "fn compute_fee(",
            call_grep: "compute_fee(",
            expected_file: "src/billing.rs",
            body_marker: "round_cents(amount * rate_bps)",
            expected_callers: &["build_invoice", "checkout_total"],
            expected_callees: &["round_cents", "validate"],
            is_python: false,
        },
        SymbolTask {
            id: "T2_rust_qualified_validate",
            graph_target: "billing::validate",
            def_grep: "fn validate(",
            call_grep: "validate(",
            expected_file: "src/billing.rs",
            body_marker: "amount <= 10_000_000",
            expected_callers: &["compute_fee"],
            expected_callees: &[],
            is_python: false,
        },
        SymbolTask {
            id: "T3_rust_apply_discount",
            graph_target: "apply_discount",
            def_grep: "fn apply_discount(",
            call_grep: "apply_discount(",
            expected_file: "src/billing.rs",
            body_marker: "total.saturating_sub(cut)",
            expected_callers: &["build_invoice"],
            expected_callees: &["round_cents"],
            is_python: false,
        },
        SymbolTask {
            id: "T4_ts_format_currency",
            graph_target: "formatCurrency",
            def_grep: "function formatCurrency(",
            call_grep: "formatCurrency(",
            expected_file: "web/format.ts",
            body_marker: "normalizeCode(code)",
            expected_callers: &["handleWebhook", "renderReceipt"],
            expected_callees: &["normalizeCode"],
            is_python: false,
        },
        SymbolTask {
            id: "T5_ts_handle_webhook",
            graph_target: "handleWebhook",
            def_grep: "function handleWebhook(",
            call_grep: "handleWebhook(",
            expected_file: "web/router.ts",
            body_marker: "verifySignature(sig)",
            expected_callers: &["dispatchIncoming"],
            expected_callees: &["formatCurrency", "verifySignature"],
            is_python: false,
        },
        SymbolTask {
            id: "T6_py_process_order",
            graph_target: "process_order",
            def_grep: "def process_order(",
            call_grep: "process_order(",
            expected_file: "services/orders.py",
            body_marker: "charge_card(cents)",
            expected_callers: &["submit_order_endpoint"],
            expected_callees: &["charge_card", "reserve_stock"],
            is_python: true,
        },
    ];

    for task in symbol_tasks {
        let want_callers: BTreeSet<String> = task
            .expected_callers
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let want_callees: BTreeSet<String> = task
            .expected_callees
            .iter()
            .map(|s| (*s).to_string())
            .collect();

        // --- Bare arm: Grep def -> Read whole def file -> Grep callers -> Read caller files -> Edit ---
        let mut bare = PreEditTracker::new(task.id, "bare");
        let (def_hits, def_grep_bytes) = bare_grep(&repo, task.def_grep);
        bare.record_search(def_grep_bytes);
        let def_hit = def_hits
            .iter()
            .find(|(p, _, _)| p == task.expected_file)
            .expect("bare arm finds definition");
        let (def_text, def_file_bytes) = bare_read_whole(&repo, &def_hit.0);
        bare.record_file_read(def_file_bytes);
        let (_, bare_body) = extract_fn_body_from_text(&def_text, def_hit.1, task.is_python);

        let (call_hits, call_grep_bytes) = bare_grep(&repo, task.call_grep);
        bare.record_search(call_grep_bytes);
        let mut bare_callers = BTreeSet::new();
        let mut read_caller_files = BTreeSet::new();
        for (path, line, raw_line) in &call_hits {
            if raw_line.contains(task.def_grep) {
                continue;
            }
            let text = if path == &def_hit.0 {
                def_text.clone()
            } else {
                if read_caller_files.insert(path.clone()) {
                    let (t, bytes) = bare_read_whole(&repo, path);
                    bare.record_file_read(bytes);
                    t
                } else {
                    fs::read_to_string(repo.join(path)).unwrap()
                }
            };
            if let Some(enclosing) = bare_enclosing_fn(&text, *line)
                && want_callers.contains(&enclosing)
            {
                bare_callers.insert(enclosing);
            }
        }
        let bare_callees: BTreeSet<String> = want_callees
            .iter()
            .filter(|c| bare_body.contains(c.as_str()))
            .cloned()
            .collect();
        bare.record_first_edit();
        let bare_answer = TaskAnswer {
            file: def_hit.0.clone(),
            body_contains: task.body_marker.to_string(),
            callers: bare_callers,
            callees: bare_callees,
        };
        let bare_ok = bare_answer.file == task.expected_file
            && bare_body.contains(task.body_marker)
            && bare_answer.callers == want_callers
            && bare_answer.callees == want_callees;
        let bare_m = bare.finish(bare_ok);
        bare_m.append_telemetry_jsonl(&log_path).unwrap();

        // --- Graph-first arm: single `graph_read` call -> Edit ---
        let mut graph = PreEditTracker::new(task.id, "graph");
        let (v, stats) = graph_read(&db, &repo, task.graph_target, opts).unwrap();
        graph.record_graph_read(&stats);
        let sym = &v["symbols"][0];
        let g_file = sym["path"].as_str().unwrap_or_default().to_string();
        let g_body = sym["body"].as_str().unwrap_or_default();
        let g_callers: BTreeSet<String> = sym["callers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["name"].as_str().map(String::from))
            .collect();
        let g_callees: BTreeSet<String> = sym["callees"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["name"].as_str().map(String::from))
            .collect();
        graph.record_first_edit();
        let graph_answer = TaskAnswer {
            file: g_file,
            body_contains: task.body_marker.to_string(),
            callers: g_callers,
            callees: g_callees,
        };
        let graph_ok = graph_answer.file == task.expected_file
            && g_body.contains(task.body_marker)
            && graph_answer.callers == want_callers
            && graph_answer.callees == want_callees;
        assert_eq!(
            bare_answer, graph_answer,
            "answer parity failed on {}",
            task.id
        );
        let graph_m = graph.finish(graph_ok);
        graph_m.append_telemetry_jsonl(&log_path).unwrap();

        bare_results.push(bare_m);
        graph_results.push(graph_m);
    }

    // --- T7: Large file exploration where symbol name is discovered via outline-first, then sliced ---
    {
        let task_id = "T7_py_outline_then_slice";
        let target_file = "services/orders.py";
        let marker = "f'refund:{tx_id}:{cents}'";

        // Bare arm: Grep for "refund" -> Read whole 540-line services/orders.py -> Edit.
        let mut bare = PreEditTracker::new(task_id, "bare");
        let (hits, g_bytes) = bare_grep(&repo, "refund");
        bare.record_search(g_bytes);
        let (_, r_bytes) = bare_read_whole(&repo, target_file);
        bare.record_file_read(r_bytes);
        let bare_ok = hits
            .iter()
            .any(|(p, _, l)| p == target_file && l.contains("refund_payment"))
            && fs::read_to_string(repo.join(target_file))
                .unwrap()
                .contains(marker);
        bare.record_first_edit();
        let bare_m = bare.finish(bare_ok);
        bare_m.append_telemetry_jsonl(&log_path).unwrap();

        // Graph-first arm: outline_first on `services/orders.py` -> slice `services/orders.py:start-end` -> Edit.
        let mut graph = PreEditTracker::new(task_id, "graph");
        let (outline, outline_stats) = graph_read(&db, &repo, target_file, opts).unwrap();
        assert_eq!(outline["mode"], "outline_first", "{outline}");
        graph.record_graph_read(&outline_stats);
        let refund_entry = outline["outline"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s.as_str())
            .find(|line| line.contains("refund"))
            .expect("refund symbol in compact outline");
        let range = refund_entry
            .split_whitespace()
            .next()
            .expect("line range prefix");
        let slice_target = format!("{target_file}:{range}");
        let (slice, slice_stats) = graph_read(&db, &repo, &slice_target, opts).unwrap();
        assert_eq!(slice["mode"], "slice", "{slice}");
        graph.record_graph_read(&slice_stats);
        let graph_ok = slice["body"].as_str().unwrap_or("").contains(marker);
        graph.record_first_edit();
        let graph_m = graph.finish(graph_ok);
        graph_m.append_telemetry_jsonl(&log_path).unwrap();

        bare_results.push(bare_m);
        graph_results.push(graph_m);
    }

    // --- T8: Control task on unindexed TOML config (clean fallback to normal Read) ---
    {
        let task_id = "T8_unindexed_toml_fallback";
        let target_file = "config/settings.toml";
        let marker = "max_retries = 3";

        let mut bare = PreEditTracker::new(task_id, "bare");
        let (text, r_bytes) = bare_read_whole(&repo, target_file);
        bare.record_file_read(r_bytes);
        bare.record_first_edit();
        let bare_m = bare.finish(text.contains(marker));
        bare_m.append_telemetry_jsonl(&log_path).unwrap();

        let mut graph = PreEditTracker::new(task_id, "graph");
        let (probe, probe_stats) = graph_read(&db, &repo, target_file, opts).unwrap();
        assert_eq!(probe["mode"], "fallback");
        graph.record_graph_read(&probe_stats);
        // Falls back cleanly to normal Read!
        let (text_g, r_bytes_g) = bare_read_whole(&repo, target_file);
        graph.record_file_read(r_bytes_g);
        graph.record_first_edit();
        let graph_m = graph.finish(text_g.contains(marker));
        graph_m.append_telemetry_jsonl(&log_path).unwrap();

        bare_results.push(bare_m);
        graph_results.push(graph_m);
    }

    let report = compare_paired(&bare_results, &graph_results).expect("paired report");

    println!("\n=== Lean C1 Paired Comparison Benchmark (Issue #46) ===");
    println!("| Task | Bare bytes (tok) | Graph bytes (tok) | Bare turns | Graph turns | Parity |");
    println!("|---|---:|---:|---:|---:|---|");
    for t in &report.tasks {
        println!(
            "| {} | {} ({}) | {} ({}) | {} | {} | {}/{} |",
            t.task_id,
            t.bare_bytes,
            t.bare_tokens,
            t.graph_bytes,
            t.graph_tokens,
            t.bare_turns,
            t.graph_turns,
            if t.bare_success { "ok" } else { "fail" },
            if t.graph_success { "ok" } else { "fail" }
        );
    }
    println!(
        "TOTAL: bytes {} -> {} (-{:.1}%), tokens {} -> {} (-{:.1}%), turns {} -> {} (-{:.1}%), success {}/{} vs {}/{}",
        report.bare_total_bytes,
        report.graph_total_bytes,
        report.bytes_reduction_pct,
        report.bare_total_tokens,
        report.graph_total_tokens,
        report.tokens_reduction_pct,
        report.bare_total_turns,
        report.graph_total_turns,
        report.turns_reduction_pct,
        report.bare_successes,
        report.tasks.len(),
        report.graph_successes,
        report.tasks.len(),
    );

    // Verify all three Issue #46 acceptance gates.
    assert!(
        report.lower_tokens,
        "graph-first read+search tokens must be lower than bare arm"
    );
    assert!(
        report.lower_turns,
        "graph-first turns before first edit must be lower than bare arm"
    );
    assert!(
        report.success_unchanged,
        "task success must remain unchanged"
    );
    assert!(report.all_gates_passed, "all Issue #46 gates must pass");
    assert_eq!(report.bare_successes, 8);
    assert_eq!(report.graph_successes, 8);
    assert!(
        report.tokens_reduction_pct >= 70.0,
        "expected >= 70% token reduction on paired suite, got {:.1}%",
        report.tokens_reduction_pct
    );
    assert!(
        report.turns_reduction_pct >= 50.0,
        "expected >= 50% turn reduction on paired suite, got {:.1}%",
        report.turns_reduction_pct
    );

    // Verify per-task JSONL telemetry file recorded all 16 arm runs with zero source leaks.
    let raw_log = fs::read_to_string(&log_path).unwrap();
    let lines: Vec<Value> = raw_log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 16);
    assert!(!raw_log.contains("round_cents"));
    assert!(!raw_log.contains("billing.rs"));
}
