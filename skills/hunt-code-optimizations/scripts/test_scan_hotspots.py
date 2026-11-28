import unittest
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
import scan_hotspots


SAMPLE_RUST = """
use regex::Regex;
use std::sync::OnceLock;
use std::fmt::Write;

#[cfg(test)] const TEST_DIM: usize = 384;

fn after_inline_cfg_test(x: Option<i32>) {
    let _v = x.unwrap();
}

fn hoisted_ok() {
    static RE: OnceLock<Regex> = OnceLock::new();
    let _re = RE.get_or_init(|| Regex::new(r"abc").unwrap());
}

fn mut_buf_ok(out: &mut Vec<String>) {
    out.clear();
}

fn hot_bad(root: &Path, items: &Vec<String>, flag_a: bool, flag_b: bool) {
    let mut out = Vec::new();
    for item in items {
        let r = Regex::new(item).unwrap();
        let s = item.clone();
        let _root = std::fs::canonicalize(root);
        let mut stmt = c.prepare(&format!("SELECT * FROM t WHERE id IN ({item})")).unwrap();
        let _ = tx.execute("INSERT INTO t VALUES (?1)", [item]);
        let _ = std::fs::write("x", s.as_bytes());
        let _ser = serde_json::to_vec(&item);
        let _look = footnote_code::lookup(&db, item);
        out.push(r.as_str().to_string());
    }
    for seg in "a/b".split('/') {
        let _ = std::fs::symlink_metadata(seg);
    }
    let _dup = std::fs::symlink_metadata("a/b");
    out.retain(|l| l.to_ascii_lowercase().contains("x"));
    let _ = write!(&mut String::new(), "{:02x}", 10);
    let val = std::env::var("FOO");
    let mut names = vec!["B", "a"];
    names.sort_by_key(|s| s.to_lowercase());
    let _slice = &names.iter().collect::<Vec<_>>()[..];
    let _ext = matches!("MD".to_ascii_lowercase().as_str(), "md");
    let _norm = "a  b".split_whitespace().collect::<Vec<_>>().join(" ");
    let _mat: Vec<Vec<f64>> = Vec::new();
    let _ = writeln!(out, "{val:?}");
    let _slots: Vec<_> = (0..2).map(|_| Mutex::new(None)).collect();
    for _f in items {
        let _cur = QueryCursor::new();
    }
    let _flags = STORED | FAST;
    let _p = "PRAGMA synchronous=OFF;";
    for line in items {
        let _v = serde_json::from_str::<Value>(line);
    }
    let _hit = raw.windows(7).any(|w| w == b"\\"usage\\"");
    let _dec = zstd::decode_all(raw);
    let _k = hmac::Key::new(alg, key);
    let _head = &text[..10];
    let _ = out.flush();
    static CACHE: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    let _p = Box::leak(Box::new(1));
    if iter.peek().is_some() { let _ = iter.next().unwrap(); }
    let _m = related(name)["memory"].clone();
    names.sort_by(|a, b| a.cmp(b));
    names.truncate(1);
    let _b = &bytes[..4];
}

#[cfg(all(test, windows))]
mod win_tests {
    #[test]
    fn ignored_win_test() {
        let r = Regex::new("xyz").unwrap();
    }
}
"""

SAMPLE_PY = """
def extract_pages(pages):
    for p in pages:
        if sum(len(x['text']) for x in pages) > 100:
            break
        raw = p['text'].encode()
"""

SAMPLE_JS = """
const cacheKey = (args) => `${prefix()}\\0${JSON.stringify(args.map(String))}`;
"""


class ScanHotspotsTest(unittest.TestCase):
    def test_detects_v5_rust_rules_and_skips_cfg_all_test(self):
        findings, _ = scan_hotspots.scan_rust_text(SAMPLE_RUST, "crates/search/src/sample.rs")
        labels = [f.label for f in findings]
        lines = [f.line for f in findings]

        # Inline #[cfg(test)] item must not mask the production function right after it
        inline_unwrap_line = next(
            i for i, l in enumerate(SAMPLE_RUST.splitlines(), 1) if "let _v = x.unwrap();" in l
        )
        self.assertTrue(
            any(f.line == inline_unwrap_line and f.label == "unwrap/expect in prod code" for f in findings),
            "Inline #[cfg(test)] masked subsequent production function",
        )

        self.assertIn("Regex::new (verify OnceLock)", labels)
        self.assertIn("immutable &Vec/&String/&PathBuf param", labels)
        self.assertEqual(labels.count("immutable &Vec/&String/&PathBuf param"), 1)
        self.assertIn("multi-bool signature (2 bools)", labels)
        self.assertIn("let mut Container::new() before loop (check with_capacity)", labels)
        self.assertIn("dynamic prepare(&format!(...))", labels)
        self.assertIn("raw conn/tx SQL query/exec in loop", labels)
        self.assertIn("canonicalize(root) on path helper", labels)
        self.assertIn("duplicate symlink_metadata after path split('/') loop", labels)
        self.assertIn("case-folding alloc inside filter/retain", labels)
        self.assertIn("write! hex formatting loop", labels)
        self.assertIn("std::env::var lookup", labels)
        self.assertIn("sort_by_key with alloc", labels)
        self.assertIn("collect::<Vec>()[..] or .join()", labels)
        self.assertIn("to_ascii_lowercase().as_str() literal check", labels)
        self.assertIn("split_whitespace().collect().join() chain", labels)
        self.assertIn("nested Vec<Vec<num>> allocation", labels)
        self.assertIn("unbuffered writeln! on stream/out", labels)
        self.assertIn("per-item Mutex<Option<_>> vec", labels)
        self.assertIn("QueryCursor::new() in loop", labels)
        self.assertIn("Tantivy STORED | FAST field (verify .doc() calls)", labels)
        self.assertIn("bulk PRAGMA synchronous=OFF (check cache_size)", labels)
        self.assertIn("serde_json::Value DOM parse in loop", labels)
        self.assertIn("naive .windows(N).any() byte scan (use memchr::memmem)", labels)
        self.assertIn("zstd::decode_all full buffer (stream via Decoder)", labels)
        self.assertIn("cipher/HMAC key expansion (check ctx cache)", labels)
        self.assertEqual(labels.count("raw slice &[..n] (verify UTF-8 char boundary)"), 1)
        self.assertIn("silent let _ = on write/flush/commit/rename/sync", labels)
        self.assertIn("sort_by() before .truncate() (use select_nth_unstable_by)", labels)
        # v5 rules
        self.assertIn("unbounded global Mutex<HashMap> cache (check eviction)", labels)
        self.assertIn("Box::leak/from_raw manual lifetime (prefer Arc/RAII)", labels)
        self.assertIn("peek().is_some() before unwrap (prefer if let Some)", labels)
        self.assertIn("call(...)[key] may discard expensive multi-branch result", labels)
        self.assertIn("serde_json::to_vec/to_string inside loop", labels)
        self.assertIn("DB/config helper called inside loop (check hoisted Connection/Config)", labels)

        test_start = next(
            i for i, l in enumerate(SAMPLE_RUST.splitlines(), 1) if "#[cfg(all(test, windows))]" in l
        )
        self.assertTrue(all(ln < test_start for ln in lines), f"Leaked cfg(all(test)) lines >= {test_start}: {lines}")

    def test_duplicate_private_fns(self):
        src_a = """
#[cfg(test)] const TEST_ONLY: usize = 1;
fn strip_js_ext(s: &str) -> &str { s }
fn normalize(s: &str) -> &str { s }
pub fn shared_fn(s: &str) -> &str { s }
#[cfg(test)]
mod tests {
    fn test_only_helper() {}
}
"""
        src_b = """
fn strip_js_ext(s: &str) -> &str { s }
fn normalize(s: &str) -> &str { s }
pub fn shared_fn(s: &str) -> &str { s }
#[cfg(test)]
mod tests {
    fn test_only_helper() {}
}
"""
        dups = scan_hotspots.find_duplicate_private_fns(
            [("crates/code/src/a.rs", src_a), ("crates/code/src/b.rs", src_b)]
        )
        self.assertEqual(len(dups), 1)
        self.assertEqual(dups[0].category, "O7_dup_fn")
        self.assertEqual(dups[0].file, "crates/code/src/b.rs")
        self.assertIn("strip_js_ext", dups[0].snippet)

    def test_python_and_js_rules(self):
        py_findings = scan_hotspots.scan_python_text(SAMPLE_PY, "tools/extract.py")
        py_labels = [f.label for f in py_findings]
        self.assertIn("O(N^2) sum/join generator in loop", py_labels)
        self.assertIn(".encode() inside loop", py_labels)

        js_findings = scan_hotspots.scan_js_text(SAMPLE_JS, "apps/launcher/src/data.js")
        js_labels = [f.label for f in js_findings]
        self.assertIn("JSON.stringify in helper/render", js_labels)
        self.assertIn(".map(String) array alloc", js_labels)

    def test_is_test_path(self):
        self.assertTrue(scan_hotspots.is_test_path(Path("crates/library/src/scan_tests.rs")))
        self.assertTrue(scan_hotspots.is_test_path(Path("crates/search/tests/foo.rs")))
        self.assertFalse(scan_hotspots.is_test_path(Path("crates/search/src/semantic.rs")))


if __name__ == "__main__":
    unittest.main()
