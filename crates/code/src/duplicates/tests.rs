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
