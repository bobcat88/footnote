use super::*;

const RUST_A: &str = r#"pub fn total_a(values: &[i64]) -> i64 {
    let mut sum = 0;
    let mut count = 0;
    for value in values {
        if *value > 0 {
            sum += *value;
            count += 1;
        }
    }
    if count == 0 {
        return 0;
    }
    sum / count
}
"#;

/// `RUST_A` with its parameter and locals renamed.
const RUST_B: &str = r#"pub fn total_b(items: &[i64]) -> i64 {
    let mut acc = 0;
    let mut hits = 0;
    for item in items {
        if *item > 0 {
            acc += *item;
            hits += 1;
        }
    }
    if hits == 0 {
        return 0;
    }
    acc / hits
}
"#;

fn audit(files: &[(&str, &str)], opts: AuditOptions) -> AuditReport {
    let dir = tempfile::tempdir().unwrap();
    for (rel, text) in files {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    code_audit(dir.path(), opts).unwrap()
}

fn default_audit(files: &[(&str, &str)]) -> AuditReport {
    audit(files, AuditOptions::default())
}

fn of_kind<'a>(report: &'a AuditReport, kind: &str) -> Vec<&'a Finding> {
    report.findings.iter().filter(|f| f.kind == kind).collect()
}

fn paths(finding: &Finding) -> Vec<&str> {
    finding
        .occurrences
        .iter()
        .map(|s| s.path.as_str())
        .collect()
}

#[test]
fn renamed_params_and_locals_match_in_rust() {
    let report = default_audit(&[("src/a.rs", RUST_A), ("src/b.rs", RUST_B)]);
    let groups = of_kind(&report, "duplicate_function");
    assert_eq!(groups.len(), 1, "{report:?}");
    assert_eq!(paths(groups[0]), ["src/a.rs", "src/b.rs"]);
    assert_eq!(
        groups[0].occurrences[0].name.as_deref(),
        Some("total_a"),
        "the name is reported, but not compared"
    );
    assert!(groups[0].tokens >= DEFAULT_MIN_FUNCTION_TOKENS);
    assert!(of_kind(&report, "repeated_block").is_empty());
}

#[test]
fn renamed_params_and_locals_match_in_other_languages() {
    let cases: [(&str, &str, &str); 5] = [
        (
            "a.ts",
            "export function totalA(values: number[]): number {\n  let sum = 0;\n  let count = 0;\n  for (const value of values) {\n    if (value > 0) {\n      sum += value;\n      count += 1;\n    }\n  }\n  if (count === 0) {\n    return 0;\n  }\n  return sum / count;\n}\n",
            "export function totalB(items: number[]): number {\n  let acc = 0;\n  let hits = 0;\n  for (const item of items) {\n    if (item > 0) {\n      acc += item;\n      hits += 1;\n    }\n  }\n  if (hits === 0) {\n    return 0;\n  }\n  return acc / hits;\n}\n",
        ),
        (
            "a.py",
            "def total_a(values):\n    total = 0\n    count = 0\n    for value in values:\n        if value > 0:\n            total += value\n            count += 1\n    if count == 0:\n        return 0\n    return total / count\n",
            "def total_b(items):\n    acc = 0\n    hits = 0\n    for item in items:\n        if item > 0:\n            acc += item\n            hits += 1\n    if hits == 0:\n        return 0\n    return acc / hits\n",
        ),
        (
            "a.go",
            "package main\n\nfunc TotalA(values []int) int {\n\tsum := 0\n\tcount := 0\n\tfor _, value := range values {\n\t\tif value > 0 {\n\t\t\tsum += value\n\t\t\tcount++\n\t\t}\n\t}\n\tif count == 0 {\n\t\treturn 0\n\t}\n\treturn sum / count\n}\n",
            "package main\n\nfunc TotalB(items []int) int {\n\tacc := 0\n\thits := 0\n\tfor _, item := range items {\n\t\tif item > 0 {\n\t\t\tacc += item\n\t\t\thits++\n\t\t}\n\t}\n\tif hits == 0 {\n\t\treturn 0\n\t}\n\treturn acc / hits\n}\n",
        ),
        (
            "Totals.java",
            "class Totals {\n    static int totalA(int[] values) {\n        int sum = 0;\n        int count = 0;\n        for (int value : values) {\n            if (value > 0) {\n                sum += value;\n                count++;\n            }\n        }\n        if (count == 0) {\n            return 0;\n        }\n        return sum / count;\n    }\n}\n",
            "class Totals {\n    static int totalB(int[] items) {\n        int acc = 0;\n        int hits = 0;\n        for (int item : items) {\n            if (item > 0) {\n                acc += item;\n                hits++;\n            }\n        }\n        if (hits == 0) {\n            return 0;\n        }\n        return acc / hits;\n    }\n}\n",
        ),
        (
            "a.c",
            "int total_a(int limit, int scale) {\n    int sum = 0;\n    int count = 0;\n    for (int i = 0; i < limit; i++) {\n        if (i > scale) {\n            sum += i * scale;\n            count += 1;\n        }\n    }\n    if (count == 0) {\n        return 0;\n    }\n    return sum / count;\n}\n",
            "int total_b(int cap, int factor) {\n    int acc = 0;\n    int hits = 0;\n    for (int k = 0; k < cap; k++) {\n        if (k > factor) {\n            acc += k * factor;\n            hits += 1;\n        }\n    }\n    if (hits == 0) {\n        return 0;\n    }\n    return acc / hits;\n}\n",
        ),
    ];
    for (name_a, text_a, text_b) in cases {
        let other = format!("b.{}", name_a.rsplit('.').next().unwrap());
        let report = default_audit(&[(name_a, text_a), (other.as_str(), text_b)]);
        let groups = of_kind(&report, "duplicate_function");
        assert_eq!(groups.len(), 1, "{name_a}: {report:?}");
        assert_eq!(groups[0].occurrences.len(), 2, "{name_a}");
    }
}

#[test]
fn different_logic_is_not_a_duplicate() {
    let other = RUST_B.replace("acc / hits", "acc * hits");
    let report = default_audit(&[("src/a.rs", RUST_A), ("src/b.rs", other.as_str())]);
    assert!(
        of_kind(&report, "duplicate_function").is_empty(),
        "{report:?}"
    );
}

#[test]
fn test_code_is_skipped_by_default() {
    let in_module = format!(
        "#[cfg(test)]\nmod tests {{\n    use super::*;\n\n{}\n}}\n",
        RUST_B.replace('\n', "\n    ")
    );
    let files = [
        ("src/lib.rs", RUST_A),
        ("src/more.rs", in_module.as_str()),
        ("tests/integration.rs", RUST_B),
        ("src/attr.rs", "#[test]\nfn t() {}\n"),
    ];
    let report = default_audit(&files);
    assert!(
        of_kind(&report, "duplicate_function").is_empty(),
        "test code is compared only with --include-tests: {report:?}"
    );

    let report = audit(
        &files,
        AuditOptions {
            include_tests: true,
            ..AuditOptions::default()
        },
    );
    let groups = of_kind(&report, "duplicate_function");
    assert_eq!(groups.len(), 1, "{report:?}");
    assert_eq!(groups[0].occurrences.len(), 3);
}

#[test]
fn python_and_go_test_functions_are_skipped() {
    let py_body = "    total = 0\n    count = 0\n    for value in values:\n        if value > 0:\n            total += value\n            count += 1\n    if count == 0:\n        return 0\n    return total / count\n";
    let py = format!(
        "def test_total_a(values):\n{py_body}\ndef test_total_b(items):\n{}",
        py_body
            .replace("values", "items")
            .replace("value", "item")
            .replace("total", "acc")
            .replace("count", "hits")
    );
    let go = "package main\n\nimport \"testing\"\n\nfunc TestTotal(t *testing.T) {\n\tsum := 0\n\tcount := 0\n\tfor _, value := range values {\n\t\tif value > 0 {\n\t\t\tsum += value\n\t\t\tcount++\n\t\t}\n\t}\n\tif count == 0 {\n\t\tt.Fatal(sum)\n\t}\n}\n";
    let files = [
        ("test_totals.py", py.as_str()),
        ("totals_test.go", go),
        ("pkg/x.go", go),
    ];
    let report = default_audit(&files);
    assert!(
        of_kind(&report, "duplicate_function").is_empty(),
        "{report:?}"
    );
}

#[test]
fn thresholds_decide_what_is_compared() {
    let short = "fn a(x: i64) -> i64 {\n    let y = x + 1;\n    y * 2\n}\n";
    let short_b = "fn b(p: i64) -> i64 {\n    let q = p + 1;\n    q * 2\n}\n";
    let files = [("src/a.rs", short), ("src/b.rs", short_b)];
    let report = default_audit(&files);
    assert!(
        of_kind(&report, "duplicate_function").is_empty(),
        "a body under {DEFAULT_MIN_FUNCTION_TOKENS} tokens is not compared: {report:?}"
    );

    let report = audit(
        &files,
        AuditOptions {
            min_function_tokens: 5,
            ..AuditOptions::default()
        },
    );
    assert_eq!(
        of_kind(&report, "duplicate_function").len(),
        1,
        "{report:?}"
    );
}

/// Statements repeated in two functions that differ elsewhere: the block is reported, the functions are not.
const SHARED_BLOCK: &str = "    let mut rows = Vec::new();\n    for record in source.iter() {\n        if record.active {\n            rows.push(record.value * 2);\n        }\n    }\n    rows.sort();\n    rows.dedup();\n";

fn block_files() -> (String, String) {
    let first = format!(
        "pub fn first(source: &Source) -> Vec<i64> {{\n{SHARED_BLOCK}    rows.truncate(3);\n    rows\n}}\n"
    );
    let second = format!(
        "pub fn second(source: &Source) -> usize {{\n{SHARED_BLOCK}    let total = rows.len();\n    total + 7\n}}\n"
    );
    (first, second)
}

#[test]
fn repeated_blocks_are_found_by_hash() {
    let (first, second) = block_files();
    let report = default_audit(&[
        ("src/first.rs", first.as_str()),
        ("src/second.rs", second.as_str()),
    ]);
    assert!(
        of_kind(&report, "duplicate_function").is_empty(),
        "{report:?}"
    );
    let blocks = of_kind(&report, "repeated_block");
    assert_eq!(blocks.len(), 1, "{report:?}");
    assert_eq!(paths(blocks[0]), ["src/first.rs", "src/second.rs"]);
    assert!(
        blocks[0].tokens >= DEFAULT_MIN_BLOCK_TOKENS,
        "{}",
        blocks[0].tokens
    );
    let first_site = &blocks[0].occurrences[0];
    assert!(first_site.end_line - first_site.line + 1 >= DEFAULT_MIN_BLOCK_LINES);
}

#[test]
fn block_thresholds_apply_to_tokens_and_lines() {
    let (first, second) = block_files();
    let files = [
        ("src/first.rs", first.as_str()),
        ("src/second.rs", second.as_str()),
    ];
    let strict = audit(
        &files,
        AuditOptions {
            min_block_tokens: 10_000,
            ..AuditOptions::default()
        },
    );
    assert!(of_kind(&strict, "repeated_block").is_empty());
    let one_line = audit(
        &files,
        AuditOptions {
            min_block_lines: 500,
            ..AuditOptions::default()
        },
    );
    assert!(of_kind(&one_line, "repeated_block").is_empty());
}

#[test]
fn duplicate_functions_do_not_also_report_their_blocks() {
    let report = default_audit(&[("src/a.rs", RUST_A), ("src/b.rs", RUST_B)]);
    assert_eq!(report.findings.len(), 1, "{report:?}");
}

#[test]
fn suppression_with_a_reason_leaves_the_item_out() {
    let allowed = format!(
        "// footnote-allow(duplicate): the two tables are generated and must stay separate\n{RUST_B}"
    );
    let report = default_audit(&[("src/a.rs", RUST_A), ("src/b.rs", allowed.as_str())]);
    assert!(
        of_kind(&report, "duplicate_function").is_empty(),
        "{report:?}"
    );
    assert!(report.invalid_suppressions.is_empty());
}

#[test]
fn suppression_without_a_reason_is_reported_and_ignored() {
    for directive in [
        "// footnote-allow(duplicate)",
        "// footnote-allow(duplicate):   ",
        "/* footnote-allow(duplicate): */",
    ] {
        let flagged = format!("{directive}\n{RUST_B}");
        let report = default_audit(&[("src/a.rs", RUST_A), ("src/b.rs", flagged.as_str())]);
        assert_eq!(
            of_kind(&report, "duplicate_function").len(),
            1,
            "{directive}: {report:?}"
        );
        assert_eq!(
            report.invalid_suppressions,
            vec![InvalidSuppression {
                path: "src/b.rs".to_string(),
                line: 1
            }],
            "{directive}"
        );
    }
}

#[test]
fn suppression_attaches_to_js_export_statements() {
    let body = "(values) {\n  let sum = 0;\n  let count = 0;\n  for (const value of values) {\n    if (value > 0) {\n      sum += value;\n      count += 1;\n    }\n  }\n  if (count === 0) {\n    return 0;\n  }\n  return sum / count;\n}\n";
    let plain = format!("export function totalA{body}");
    let cases = [
        format!("// footnote-allow(duplicate): generated export\nexport function totalB{body}"),
        format!("// footnote-allow(duplicate): generated default\nexport default function{body}"),
        format!(
            "// footnote-allow(duplicate): generated arrow\nexport const totalB = (values) =>{}",
            body.trim_start_matches("(values)")
        ),
    ];
    for allowed in cases {
        let report = default_audit(&[("a.js", plain.as_str()), ("b.js", allowed.as_str())]);
        assert!(
            of_kind(&report, "duplicate_function").is_empty(),
            "{allowed}: {report:?}"
        );
        assert!(report.invalid_suppressions.is_empty(), "{report:?}");
    }

    let invalid = format!("// footnote-allow(duplicate)\nexport function totalB{body}");
    let report = default_audit(&[("a.js", plain.as_str()), ("b.js", invalid.as_str())]);
    assert_eq!(
        of_kind(&report, "duplicate_function").len(),
        1,
        "{report:?}"
    );
    assert_eq!(
        report.invalid_suppressions,
        vec![InvalidSuppression {
            path: "b.js".to_string(),
            line: 1,
        }],
        "{report:?}"
    );
}

#[test]
fn stable_ids_survive_line_shifts_and_renames() {
    let before = default_audit(&[("src/a.rs", RUST_A), ("src/b.rs", RUST_B)]);
    let shifted_b = format!(
        "// moved down by a comment and a blank line\n\n{}",
        RUST_B.replace("total_b", "renamed_later")
    );
    let shifted_a = format!("\n\n{RUST_A}");
    let after = default_audit(&[
        ("src/a.rs", shifted_a.as_str()),
        ("src/b.rs", shifted_b.as_str()),
    ]);
    assert_eq!(before.findings.len(), 1);
    assert_eq!(after.findings.len(), 1);
    assert_eq!(before.findings[0].id, after.findings[0].id);
    assert_ne!(
        before.findings[0].occurrences[0].line,
        after.findings[0].occurrences[0].line
    );
    assert!(before.findings[0].id.starts_with("dup-fn-"));
}

#[test]
fn stable_block_ids_and_output_order_are_deterministic() {
    let (first, second) = block_files();
    let files = [
        ("src/first.rs", first.as_str()),
        ("src/second.rs", second.as_str()),
    ];
    let one = serde_json::to_string(&default_audit(&files)).unwrap();
    let two = serde_json::to_string(&default_audit(&files)).unwrap();
    assert_eq!(one, two);
    let report = default_audit(&files);
    assert!(report.findings[0].id.starts_with("dup-block-"));
}

#[test]
fn cfg_not_test_code_is_audited() {
    let dir = tempfile::tempdir().unwrap();
    let body = "(a: u32) -> u32 { let b = a + 1; let c = b * 2; let d = c - a; d + b + c + a }";
    std::fs::write(
        dir.path().join("lib.rs"),
        format!("#[cfg(not(test))]\nfn one{body}\n#[cfg(not(test))]\nfn two{body}\n"),
    )
    .unwrap();
    let report = code_audit(dir.path(), AuditOptions::default()).unwrap();
    assert_eq!(report.findings.len(), 1);
}

/// An enum-to-string table: five literal arms, long enough to be compared with any other body.
const TABLE: &str = r#"impl Alpha {
    pub fn name(&self) -> &'static str {
        match self {
            Self::One => "one",
            Self::Two => "two",
            Self::Three => "three",
            Self::Four => "four",
            Self::Five => "five",
        }
    }
}
"#;

/// The same table for another enum.
const TABLE_BETA: &str = r#"impl Beta {
    pub fn name(&self) -> &'static str {
        match self {
            Self::One => "one",
            Self::Two => "two",
            Self::Three => "three",
            Self::Four => "four",
            Self::Five => "five",
        }
    }
}
"#;

/// A `match` whose arms are arithmetic, not literals: a real repeated body.
const ARITHMETIC_MATCH: &str = r#"impl Alpha {
    pub fn weight(&self) -> i64 {
        match self {
            Self::One => 1 + 1,
            Self::Two => 2 + 2,
            Self::Three => 3 + 3,
            Self::Four => 4 + 4,
            Self::Five => 5 + 5,
        }
    }
}
"#;

#[test]
fn enum_to_string_tables_are_not_duplicates_but_other_matches_are() {
    let report = default_audit(&[
        ("src/alpha.rs", TABLE),
        ("src/beta.rs", TABLE_BETA),
        ("src/gamma.rs", ARITHMETIC_MATCH),
        ("src/delta.rs", ARITHMETIC_MATCH),
    ]);
    let groups = of_kind(&report, "duplicate_function");
    assert_eq!(groups.len(), 1, "{report:?}");
    assert_eq!(paths(groups[0]), ["src/delta.rs", "src/gamma.rs"]);
}

/// Cognitive complexity 9: `if` 1, `for` 2, nested `if` 3, `&&` 1, `else if` 1, `else` 1.
const CLASSIFY: &str = r#"pub fn classify(v: i64, w: i64) -> i64 {
    let mut total = 0;
    if v > 0 {
        for i in 0..v {
            if i > w && v < w {
                total += i;
            }
        }
    } else if w > 0 {
        total = w;
    } else {
        total = -1;
    }
    total
}
"#;

#[test]
fn complex_functions_above_the_threshold_are_reported_with_their_score() {
    let files = [("src/cx.rs", CLASSIFY)];
    let report = audit(
        &files,
        AuditOptions {
            max_complexity: 8,
            ..AuditOptions::default()
        },
    );
    assert_eq!(report.complex_functions.len(), 1, "{report:?}");
    let f = &report.complex_functions[0];
    assert_eq!(
        (f.id.as_str(), f.line, f.score),
        ("complex:src/cx.rs::classify#1", 1, 9)
    );
    assert!(default_audit(&files).complex_functions.is_empty());
}

#[test]
fn a_run_of_one_boolean_operator_scores_once() {
    // `a && b && c || a` is one `&&` run and one `||` run.
    let report = audit(
        &[(
            "src/m.rs",
            "pub fn mixed(a: bool, b: bool, c: bool) -> bool {\n    a && b && c || a\n}\n",
        )],
        AuditOptions {
            max_complexity: 1,
            ..AuditOptions::default()
        },
    );
    assert_eq!(report.complex_functions.len(), 1, "{report:?}");
    assert_eq!(report.complex_functions[0].score, 2);
}

#[test]
fn python_if_elif_else_scores_three() {
    let report = audit(
        &[(
            "src/branch.py",
            "def branch(a, b):\n    if a:\n        pass\n    elif b:\n        pass\n    else:\n        pass\n",
        )],
        AuditOptions {
            max_complexity: 1,
            ..AuditOptions::default()
        },
    );
    assert_eq!(report.complex_functions.len(), 1, "{report:?}");
    assert_eq!(report.complex_functions[0].score, 3);
}

#[test]
fn import_cycles_between_two_and_three_modules_are_reported() {
    let two = default_audit(&[
        (
            "alpha/a.js",
            "import { b } from '../beta/b.js';\nexport const a = 1;\n",
        ),
        (
            "beta/b.js",
            "import { a } from '../alpha/a.js';\nexport const b = 1;\n",
        ),
    ]);
    assert_eq!(two.import_cycles.len(), 1, "{two:?}");
    assert_eq!(two.import_cycles[0].modules, ["alpha", "beta", "alpha"]);
    assert_eq!(two.import_cycles[0].id, "cycle:alpha,beta");

    let three = default_audit(&[
        (
            "alpha/a.js",
            "import { b } from '../beta/b.js';\nexport const a = 1;\n",
        ),
        (
            "beta/b.js",
            "import { c } from '../gamma/c.js';\nexport const b = 1;\n",
        ),
        (
            "gamma/c.js",
            "import { a } from '../alpha/a.js';\nexport const c = 1;\n",
        ),
    ]);
    assert_eq!(three.import_cycles.len(), 1, "{three:?}");
    assert_eq!(
        three.import_cycles[0].modules,
        ["alpha", "beta", "gamma", "alpha"]
    );

    let chain = default_audit(&[
        (
            "alpha/a.js",
            "import { b } from '../beta/b.js';\nexport const a = 1;\n",
        ),
        ("beta/b.js", "export const b = 1;\n"),
    ]);
    assert!(chain.import_cycles.is_empty(), "{chain:?}");
}

#[test]
fn parent_child_edges_are_ignored_in_import_cycles() {
    assert!(is_ancestor_module(".", "simulator"));
    assert!(is_ancestor_module("src", "src/hook"));
    assert!(!is_ancestor_module("src", "src"));
    assert!(!is_ancestor_module("src", "src2"));
    assert!(!is_ancestor_module("src/hook", "src/mcp"));

    // Rust crate root (`src`) <-> submodule (`src/hook`).
    let rust_files = [
        (
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("src/main.rs", "mod cli;\nmod hook;\nfn main() {}\n"),
        (
            "src/cli.rs",
            "use crate::hook::run;\npub fn helper() { run(); }\n",
        ),
        (
            "src/hook/mod.rs",
            "use crate::cli::helper;\npub fn run() { helper(); }\n",
        ),
    ];
    let rust_dir = tempfile::tempdir().unwrap();
    write_files(rust_dir.path(), &rust_files);
    let rust_paths = vec![
        "src/main.rs".to_string(),
        "src/cli.rs".to_string(),
        "src/hook/mod.rs".to_string(),
    ];
    let raw_rust = import_edges(rust_dir.path(), &rust_paths);
    assert!(
        raw_rust
            .get("src/cli.rs")
            .is_some_and(|t| t.contains("src/hook/mod.rs")),
        "expected src -> src/hook edge: {raw_rust:?}"
    );
    assert!(
        raw_rust
            .get("src/hook/mod.rs")
            .is_some_and(|t| t.contains("src/cli.rs")),
        "expected src/hook -> src edge: {raw_rust:?}"
    );
    let rust_report = code_audit(rust_dir.path(), AuditOptions::default()).unwrap();
    assert!(rust_report.import_cycles.is_empty(), "{rust_report:?}");

    // Repo root (`.`) <-> top-level folder (`simulator`).
    let js_files = [
        (
            "app.js",
            "import { sim } from './simulator/sim.js';\nexport const cfg = 1;\nsim();\n",
        ),
        (
            "simulator/sim.js",
            "import { cfg } from '../app.js';\nexport function sim() { return cfg; }\n",
        ),
    ];
    let js_dir = tempfile::tempdir().unwrap();
    write_files(js_dir.path(), &js_files);
    let js_paths = vec!["app.js".to_string(), "simulator/sim.js".to_string()];
    let raw_js = import_edges(js_dir.path(), &js_paths);
    assert!(
        raw_js
            .get("app.js")
            .is_some_and(|t| t.contains("simulator/sim.js")),
        "expected root -> simulator edge: {raw_js:?}"
    );
    assert!(
        raw_js
            .get("simulator/sim.js")
            .is_some_and(|t| t.contains("app.js")),
        "expected simulator -> root edge: {raw_js:?}"
    );
    let js_report = code_audit(js_dir.path(), AuditOptions::default()).unwrap();
    assert!(js_report.import_cycles.is_empty(), "{js_report:?}");

    // True sibling cycle (`src/hook` <-> `src/mcp`) stays reported even when `src` connects to both.
    let sibling_report = default_audit(&[
        (
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "src/main.rs",
            "mod cli;\nmod hook;\nmod mcp;\nfn main() {}\n",
        ),
        (
            "src/cli.rs",
            "use crate::hook::run;\nuse crate::mcp::serve;\npub fn helper() { run(); serve(); }\n",
        ),
        (
            "src/hook/mod.rs",
            "use crate::cli::helper;\nuse crate::mcp::serve;\npub fn run() { helper(); serve(); }\n",
        ),
        (
            "src/mcp/mod.rs",
            "use crate::cli::helper;\nuse crate::hook::run;\npub fn serve() { helper(); run(); }\n",
        ),
    ]);
    assert_eq!(sibling_report.import_cycles.len(), 1, "{sibling_report:?}");
    assert_eq!(sibling_report.import_cycles[0].id, "cycle:src/hook,src/mcp");
    assert_eq!(
        sibling_report.import_cycles[0].modules,
        ["src/hook", "src/mcp", "src/hook"]
    );
}

fn write_files(root: &std::path::Path, files: &[(&str, &str)]) {
    for (rel, text) in files {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

fn git(root: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "user.name=audit",
            "-c",
            "user.email=audit@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A repository whose first commit holds `base`, with `head` written over it afterwards.
fn repo_with(base: &[(&str, &str)], head: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    write_files(dir.path(), base);
    git(dir.path(), &["init", "-q"]);
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-q", "-m", "base"]);
    write_files(dir.path(), head);
    dir
}

#[test]
fn code_audit_since_leaves_out_what_the_base_already_reports() {
    let base = [
        ("src/a.rs", RUST_A),
        ("src/b.rs", RUST_B),
        ("src/cx.rs", CLASSIFY),
    ];
    let dir = repo_with(&base, &[]);
    let opts = AuditOptions {
        max_complexity: 8,
        ..AuditOptions::default()
    };
    let report = code_audit_since(dir.path(), "HEAD", opts).unwrap();
    assert!(
        report.findings.is_empty()
            && report.complex_functions.is_empty()
            && report.import_cycles.is_empty(),
        "{report:?}"
    );
    assert_eq!(report.pre_existing, 2);
    assert_eq!(report.base.as_deref(), Some("HEAD"));
}

#[test]
fn code_audit_since_reports_new_and_worse_findings() {
    let base = [("src/a.rs", RUST_A), ("src/b.rs", RUST_B)];
    // `c.rs` adds a third copy of the base pair (worse); `d.rs` and `e.rs` are a new pair.
    let dir = repo_with(
        &base,
        &[
            ("src/c.rs", RUST_A),
            ("src/d.rs", RUST_C),
            ("src/e.rs", RUST_C),
        ],
    );
    let report = code_audit_since(dir.path(), "HEAD", AuditOptions::default()).unwrap();
    assert_eq!(report.findings.len(), 2, "{report:?}");
    assert_eq!(report.pre_existing, 0);
    let sites: Vec<Vec<&str>> = report.findings.iter().map(paths).collect();
    assert!(
        sites
            .iter()
            .any(|p| p.len() == 3 && p.contains(&"src/c.rs")),
        "{sites:?}"
    );
    assert!(sites.contains(&vec!["src/d.rs", "src/e.rs"]), "{sites:?}");
}

#[test]
fn code_audit_since_rejects_a_base_that_is_an_option() {
    let dir = repo_with(&[("src/a.rs", RUST_A)], &[]);
    assert!(code_audit_since(dir.path(), "--output=x", AuditOptions::default()).is_err());
}

#[test]
fn code_audit_since_drops_shifted_pre_existing_invalid_suppressions() {
    let base_file = format!("// footnote-allow(duplicate)\n{RUST_A}");
    let shifted_file = format!("\n\n// shifted down\n// footnote-allow(duplicate)\n{RUST_A}");
    let dir = repo_with(&[("src/a.rs", base_file.as_str())], &[]);
    write_files(dir.path(), &[("src/a.rs", shifted_file.as_str())]);
    let report = code_audit_since(dir.path(), "HEAD", AuditOptions::default()).unwrap();
    assert!(report.invalid_suppressions.is_empty(), "{report:?}");
    assert_eq!(report.counts.invalid_suppressions, 0);
    assert_eq!(report.pre_existing, 1);

    let extra_file =
        format!("// footnote-allow(duplicate)\n{RUST_A}\n// footnote-allow(duplicate)\n{RUST_B}");
    write_files(dir.path(), &[("src/a.rs", extra_file.as_str())]);
    let report = code_audit_since(dir.path(), "HEAD", AuditOptions::default()).unwrap();
    assert_eq!(report.invalid_suppressions.len(), 1, "{report:?}");
    assert_eq!(report.counts.invalid_suppressions, 1);
    assert_eq!(report.pre_existing, 1);
}

/// `RUST_C` is a second body, long enough to be compared, with no overlap with `RUST_A` or `RUST_B`.
const RUST_C: &str = r#"pub fn spread(values: &[i64]) -> i64 {
    let mut low = i64::MAX;
    let mut high = i64::MIN;
    for value in values {
        low = low.min(*value);
        high = high.max(*value);
    }
    high - low
}
"#;

/// A wrapper (`outer`) and the short helper it forwards to (`inner`), which has no other caller.
const FORWARDER: &str = r#"fn inner(a: i32, b: i32) -> i32 {
    a * b
}

fn outer(a: i32, b: i32) -> i32 {
    inner(a, b)
}
"#;

/// A short private helper with one call, made by a public function.
const ONE_CALLER: &str = r#"fn helper(x: u32) -> u32 {
    let doubled = x * 2;
    doubled + 1
}

pub fn run(v: u32) -> u32 {
    let base = v + 3;
    helper(base)
}
"#;

/// Names of the hints of `kind`.
fn hinted(report: &AuditReport, kind: &str) -> Vec<String> {
    report
        .hints
        .iter()
        .filter(|h| h.kind == kind)
        .map(|h| h.name.clone())
        .collect()
}

#[test]
fn pass_through_wrapper_is_a_hint_naming_its_callee() {
    let report = default_audit(&[("src/w.rs", FORWARDER)]);
    let wrapper = report
        .hints
        .iter()
        .find(|h| h.kind == "pass_through_wrapper")
        .unwrap_or_else(|| panic!("{report:?}"));
    assert_eq!(
        (
            wrapper.name.as_str(),
            wrapper.line,
            wrapper.end_line,
            wrapper.callee.as_deref()
        ),
        ("outer", 5, 7, Some("inner"))
    );
    let helper = report
        .hints
        .iter()
        .find(|h| h.kind == "single_caller_helper")
        .unwrap_or_else(|| panic!("{report:?}"));
    let caller = helper.caller.as_ref().unwrap();
    assert_eq!(
        (helper.name.as_str(), caller.path.as_str(), caller.line),
        ("inner", "src/w.rs", 6)
    );
    assert_eq!(report.hints.len(), 2, "{report:?}");
    assert!(
        report.findings.is_empty() && report.complex_functions.is_empty(),
        "{report:?}"
    );
}

#[test]
fn wrappers_that_add_logic_or_leave_the_api_are_not_hints() {
    let not_wrappers = [
        "fn outer(a: i32, b: i32) -> i32 { inner(b, a) }",
        "fn outer(a: i32, b: i32) -> i32 { inner(a + 1, b) }",
        "fn outer(a: i32, b: i32) -> i32 { inner(a, b, 0) }",
        "fn outer(a: i32, b: i32) -> i32 { inner(a, &b) }",
        "fn outer(a: i32, b: i32) -> i32 { let c = a; inner(c, b) }",
        "fn outer(a: i32, b: i32) -> i32 { inner(a, b).max(0) }",
        "fn outer(a: i32, b: i32) -> i32 { outer(a, b) }",
        "fn outer(a: i32, b: i32) -> i32 { self.outer(a, b) }",
        "pub fn outer(a: i32, b: i32) -> i32 { inner(a, b) }",
        "#[tauri::command]\nfn outer(a: i32, b: i32) -> i32 { inner(a, b) }",
    ];
    for body in not_wrappers {
        let text = format!("fn inner(a: i32, b: i32) -> i32 {{ a * b }}\n{body}\n");
        let report = default_audit(&[("src/w.rs", text.as_str())]);
        assert!(
            hinted(&report, "pass_through_wrapper").is_empty(),
            "{body}: {report:?}"
        );
    }
}

#[test]
fn trait_impl_methods_get_no_wrapper_hint() {
    let text = "trait Run {\n    fn go(&self, a: i32) -> i32;\n}\nstruct S;\nimpl Run for S {\n    fn go(&self, a: i32) -> i32 {\n        inner(a)\n    }\n}\nfn inner(a: i32) -> i32 {\n    a\n}\n";
    let report = default_audit(&[("src/t.rs", text)]);
    assert!(
        hinted(&report, "pass_through_wrapper").is_empty(),
        "{report:?}"
    );
}

#[test]
fn abstraction_directive_with_a_reason_leaves_a_wrapper_out() {
    let allowed = FORWARDER.replace(
        "fn outer",
        "// footnote-allow(abstraction): kept as the named entry point\nfn outer",
    );
    let report = default_audit(&[("src/w.rs", allowed.as_str())]);
    assert!(
        hinted(&report, "pass_through_wrapper").is_empty(),
        "{report:?}"
    );
    assert!(report.invalid_suppressions.is_empty(), "{report:?}");

    let unexplained = FORWARDER.replace("fn outer", "// footnote-allow(abstraction)\nfn outer");
    let report = default_audit(&[("src/w.rs", unexplained.as_str())]);
    assert_eq!(hinted(&report, "pass_through_wrapper"), vec!["outer"]);
    assert_eq!(
        report.invalid_suppressions,
        vec![InvalidSuppression {
            path: "src/w.rs".to_string(),
            line: 5
        }]
    );
}

#[test]
fn a_short_helper_with_one_call_is_a_hint_at_that_call() {
    let report = default_audit(&[("src/h.rs", ONE_CALLER)]);
    let helper = report
        .hints
        .iter()
        .find(|h| h.kind == "single_caller_helper")
        .unwrap_or_else(|| panic!("{report:?}"));
    assert_eq!(
        (helper.name.as_str(), helper.line, helper.end_line),
        ("helper", 1, 4)
    );
    let caller = helper.caller.as_ref().unwrap();
    assert_eq!((caller.path.as_str(), caller.line), ("src/h.rs", 8));
    assert_eq!(report.hints.len(), 1, "{report:?}");
    assert!(report.findings.is_empty(), "{report:?}");
}

#[test]
fn a_helper_with_any_other_use_is_not_single_caller() {
    let cases = [
        // Called twice.
        "fn helper(x: u32) -> u32 { x + 1 }\npub fn run(v: u32) -> u32 { helper(v) + helper(2) }\n",
        // Passed as a value.
        "fn helper(x: u32) -> u32 { x + 1 }\npub fn run(v: Vec<u32>) -> Vec<u32> { v.into_iter().map(helper).collect() }\n",
        // Called from a test module in the same file.
        "fn helper(x: u32) -> u32 { x + 1 }\npub fn run(v: u32) -> u32 { helper(v) }\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn checks() { assert_eq!(helper(1), 2); }\n}\n",
        // A framework entry point (attributed).
        "#[tauri::command]\nfn helper(x: u32) -> u32 { x + 1 }\npub fn run(v: u32) -> u32 { helper(v) }\n",
        // Its only call is its own recursion.
        "fn helper(x: u32) -> u32 { if x == 0 { 0 } else { helper(x - 1) } }\n",
    ];
    for text in cases {
        let report = default_audit(&[("src/h.rs", text)]);
        assert!(
            hinted(&report, "single_caller_helper").is_empty(),
            "{text}: {report:?}"
        );
    }
    // Called from a test file: that file is read for its names, so the call still counts.
    let report = default_audit(&[
        (
            "src/h.rs",
            "fn helper(x: u32) -> u32 { x + 1 }\npub fn run(v: u32) -> u32 { helper(v) }\n",
        ),
        ("src/tests.rs", "fn check() { let _ = helper(1); }\n"),
    ]);
    assert!(
        hinted(&report, "single_caller_helper").is_empty(),
        "{report:?}"
    );
}

#[test]
fn abstraction_directive_leaves_a_helper_out() {
    let allowed = ONE_CALLER.replace(
        "fn helper",
        "// footnote-allow(abstraction): reads better as its own step\nfn helper",
    );
    let report = default_audit(&[("src/h.rs", allowed.as_str())]);
    assert!(
        hinted(&report, "single_caller_helper").is_empty(),
        "{report:?}"
    );
}

#[test]
fn private_follows_the_python_and_go_rules() {
    let python = "def _inner(a, b):\n    return a * b\n\ndef _outer(a, b):\n    return _inner(a, b)\n\ndef run(v):\n    return _outer(v, 2)\n";
    let report = default_audit(&[("src/p.py", python)]);
    assert_eq!(
        hinted(&report, "pass_through_wrapper"),
        vec!["_outer"],
        "{report:?}"
    );
    assert_eq!(
        hinted(&report, "single_caller_helper"),
        vec!["_inner", "_outer"],
        "{report:?}"
    );

    let public = "def inner(a, b):\n    return a * b\n\ndef outer(a, b):\n    return inner(a, b)\n";
    let report = default_audit(&[("src/q.py", public)]);
    assert!(report.hints.is_empty(), "{report:?}");

    let go = "package main\n\nfunc inner(a int, b int) int {\n\treturn a * b\n}\n\nfunc outer(a int, b int) int {\n\treturn inner(a, b)\n}\n\nfunc Outer(a int, b int) int {\n\treturn inner(a, b)\n}\n";
    let report = default_audit(&[("src/g.go", go)]);
    assert_eq!(
        hinted(&report, "pass_through_wrapper"),
        vec!["outer"],
        "{report:?}"
    );
    assert!(
        hinted(&report, "single_caller_helper").is_empty(),
        "{report:?}"
    );
}

#[test]
fn code_audit_since_leaves_out_hints_the_base_already_has() {
    let dir = repo_with(&[("src/w.rs", FORWARDER)], &[]);
    let report = code_audit_since(dir.path(), "HEAD", AuditOptions::default()).unwrap();
    assert!(report.hints.is_empty(), "{report:?}");
    assert_eq!(report.pre_existing, 2);
}

#[test]
fn code_audit_skips_minified_and_bundle_files() {
    let min_body = format!("function a(){{return '{}';}}", "x".repeat(10_240));
    let helper = "export function ok(v) { return v + 1; }\n";
    let report = default_audit(&[
        ("scenes/motion-studies/spatial.bundle.js", &min_body),
        ("app.min.js", &min_body),
        ("generated.js", &min_body),
        ("src/helper.js", helper),
    ]);
    assert_eq!(report.files_scanned, 1, "{report:?}");
    assert!(report.findings.is_empty(), "{report:?}");
}

#[test]
fn audit_report_serializes_accurate_top_level_counts() {
    let block_file_a = concat!(
        "fn first() -> i32 {\n",
        "    let a = 1 + 2;\n",
        "    let b = a * 3;\n",
        "    let c = b - 4;\n",
        "    let d = c + 5;\n",
        "    let e = d * 6;\n",
        "    let f = e - 7;\n",
        "    let g = f + 8;\n",
        "    g\n",
        "}\n",
    );
    let block_file_b = concat!(
        "fn second() -> i32 {\n",
        "    let x = 1 + 2;\n",
        "    let y = x * 3;\n",
        "    let z = y - 4;\n",
        "    let w = z + 5;\n",
        "    let u = w * 6;\n",
        "    let v = u - 7;\n",
        "    let t = v + 8;\n",
        "    let extra = t * 9 + 10;\n",
        "    extra\n",
        "}\n",
    );
    let opts = AuditOptions {
        min_block_tokens: 20,
        min_block_lines: 4,
        max_complexity: 8,
        ..AuditOptions::default()
    };
    let report = audit(
        &[
            ("src/a.rs", RUST_A),
            ("src/b.rs", RUST_B),
            ("src/blk1.rs", block_file_a),
            ("src/blk2.rs", block_file_b),
            ("src/cx.rs", CLASSIFY),
            (
                "src/w.rs",
                "// footnote-allow(abstraction)\nfn inner(a: i32, b: i32) -> i32 {\n    a * b\n}\n\nfn outer(a: i32, b: i32) -> i32 {\n    inner(a, b)\n}\n",
            ),
            (
                "alpha/a.js",
                "import { b } from '../beta/b.js';\nexport const a = 1;\n",
            ),
            (
                "beta/b.js",
                "import { a } from '../alpha/a.js';\nexport const b = 1;\n",
            ),
        ],
        opts,
    );
    let json = serde_json::to_value(&report).unwrap();
    let counts = &json["counts"];
    let dup_fns = of_kind(&report, "duplicate_function").len();
    let rep_blks = of_kind(&report, "repeated_block").len();
    let wrappers = hinted(&report, "pass_through_wrapper").len();
    let single_callers = hinted(&report, "single_caller_helper").len();
    assert!(dup_fns >= 1, "{json}");
    assert!(rep_blks >= 1, "{json}");
    assert!(!report.complex_functions.is_empty(), "{json}");
    assert_eq!(report.import_cycles.len(), 1, "{json}");
    assert_eq!(wrappers, 1, "{json}");
    assert_eq!(single_callers, 1, "{json}");
    assert_eq!(report.invalid_suppressions.len(), 1, "{json}");
    assert_eq!(counts["duplicate_functions"], dup_fns, "{json}");
    assert_eq!(counts["repeated_blocks"], rep_blks, "{json}");
    assert_eq!(
        counts["complex_functions"],
        report.complex_functions.len(),
        "{json}"
    );
    assert_eq!(
        counts["import_cycles"],
        report.import_cycles.len(),
        "{json}"
    );
    assert_eq!(counts["pass_through_wrappers"], wrappers, "{json}");
    assert_eq!(counts["single_caller_helpers"], single_callers, "{json}");
    assert_eq!(
        counts["invalid_suppressions"],
        report.invalid_suppressions.len(),
        "{json}"
    );
    // Existing top-level keys remain present.
    for key in [
        "options",
        "files_scanned",
        "functions_scanned",
        "tokens_scanned",
        "findings",
        "complex_functions",
        "import_cycles",
        "hints",
        "invalid_suppressions",
        "pre_existing",
    ] {
        assert!(json.get(key).is_some(), "missing key {key}: {json}");
    }
}

#[test]
fn code_audit_since_counts_reflect_filtered_report() {
    let base = [
        ("src/a.rs", RUST_A),
        ("src/b.rs", RUST_B),
        ("src/cx.rs", CLASSIFY),
        ("src/w.rs", FORWARDER),
    ];
    let dir = repo_with(&base, &[("src/d.rs", RUST_C), ("src/e.rs", RUST_C)]);
    let opts = AuditOptions {
        max_complexity: 8,
        ..AuditOptions::default()
    };
    let report = code_audit_since(dir.path(), "HEAD", opts).unwrap();
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["counts"]["duplicate_functions"], 1, "{json}");
    assert_eq!(json["counts"]["repeated_blocks"], 0, "{json}");
    assert_eq!(json["counts"]["complex_functions"], 0, "{json}");
    assert_eq!(json["counts"]["import_cycles"], 0, "{json}");
    assert_eq!(json["counts"]["pass_through_wrappers"], 0, "{json}");
    assert_eq!(json["counts"]["single_caller_helpers"], 0, "{json}");
    assert_eq!(json["counts"]["invalid_suppressions"], 0, "{json}");
    assert_eq!(json["base"], "HEAD");
}

#[test]
fn c_static_functions_extract_names_and_emit_private_hints() {
    let c_src = r#"int inner(int x) {
    return x + 1;
}

char *other(char *a) {
    return a;
}

static int helper(int x) {
    int y = x * 2;
    return y + 1;
}

static int wrap(int x) {
    return inner(x);
}

static char *pick(char *a) {
    return other(a);
}

int public_wrap(int x) {
    return inner(x);
}

int entry(int v) {
    return helper(v);
}
"#;
    let report = default_audit(&[("src/mod.c", c_src)]);
    assert_eq!(
        hinted(&report, "pass_through_wrapper"),
        vec!["wrap", "pick"],
        "{report:?}"
    );
    assert_eq!(
        hinted(&report, "single_caller_helper"),
        vec!["helper"],
        "{report:?}"
    );
    assert!(
        report.hints.iter().all(|h| h.name != "public_wrap"),
        "non-static C function must not emit private hint: {report:?}"
    );
}

#[test]
fn bindgen_generated_files_are_skipped_by_code_audit() {
    let report = default_audit(&[
        ("vendor/sqlcipher/bindgen_bundled_version.rs", RUST_A),
        ("vendor/sqlite3/BINDGEN_BUNDLED_VERSION.RS", RUST_A),
        ("src/hand_written_a.rs", RUST_A),
        ("src/hand_written_b.rs", RUST_B),
    ]);
    assert_eq!(report.files_scanned, 2, "{report:?}");
    let groups = of_kind(&report, "duplicate_function");
    assert_eq!(groups.len(), 1, "{report:?}");
    assert_eq!(
        paths(groups[0]),
        ["src/hand_written_a.rs", "src/hand_written_b.rs"]
    );
    assert!(of_kind(&report, "repeated_block").is_empty(), "{report:?}");
}
