use assert_cmd::Command;
use serde_json::Value;
use std::{fs, path::Path, time::Duration};

fn run_footnote(state: &Path, args: &[&str]) -> (bool, Value) {
    let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .env("PATH", state.join("empty-path"))
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args(args)
        .timeout(Duration::from_secs(120))
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON ({e}): stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status.success(), v)
}

#[test]
fn cli_code_unsafe_and_code_boundaries_on_c_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();

    fs::write(repo.join("api.h"), "int helper(int x);\n").unwrap();
    fs::write(
        repo.join("api.c"),
        "#include \"api.h\"\n#include <stdlib.h>\n#include <string.h>\n\n\
         int helper(int x) {\n    return x + 1;\n}\n\n\
         int risky(char *dst, const char *src) {\n    \
             void *p = malloc(16);\n    \
             strcpy(dst, src);\n    \
             free(p);\n    \
             return 0;\n\
         }\n",
    )
    .unwrap();
    fs::write(
        repo.join("client.c"),
        "#include \"api.h\"\n\nint main(void) {\n    return helper(1);\n}\n",
    )
    .unwrap();

    let root = repo.to_str().unwrap();
    let (idx_ok, idx) = run_footnote(&state, &["code-index", root]);
    assert!(idx_ok, "{idx}");

    let (unsafe_ok, unsafe_report) = run_footnote(&state, &["code-unsafe", "--root", root]);
    assert!(unsafe_ok, "{unsafe_report}");
    assert!(
        unsafe_report["total_functions"].as_u64().unwrap() >= 3,
        "{unsafe_report}"
    );
    assert!(
        unsafe_report["total_unsafe_patterns"].as_u64().unwrap() >= 3,
        "{unsafe_report}"
    );
    let hotspots = unsafe_report["hotspots"].as_array().unwrap();
    assert_eq!(hotspots[0]["name"], "risky", "{unsafe_report}");
    assert_eq!(hotspots[0]["counts"]["manual_alloc"], 2, "{unsafe_report}");
    assert_eq!(
        hotspots[0]["counts"]["unbounded_str_mem"], 1,
        "{unsafe_report}"
    );

    let (bound_ok, bound_report) = run_footnote(
        &state,
        &["code-boundaries", "--root", root, "--migrated", "client.c"],
    );
    assert!(bound_ok, "{bound_report}");
    let exports = bound_report["header_exports"].as_array().unwrap();
    assert!(
        exports.iter().any(|e| e["symbol_name"] == "helper"),
        "{bound_report}"
    );
    let calls = bound_report["boundary_calls"].as_array().unwrap();
    assert!(
        calls.iter().any(|c| {
            c["direction"] == "migrated_to_unmigrated"
                && c["caller_file"] == "client.c"
                && c["callee_symbol"] == "helper"
                && c["callee_file"] == "api.c"
        }),
        "{bound_report}"
    );
}
