//! C++: the parts of the tree-sitter base layer that are specific to the language (#298).
mod extract;
mod preproc;
mod resolve;

use extract::Macro;
pub(super) use extract::{Facts, extract};
pub(super) use preproc::mask;
pub(super) use resolve::{Index, finish};

/// No tags query: the walk reads types too.
pub(super) const TYPES: &str = "";

fn text<'a>(n: tree_sitter::Node, src: &'a [u8]) -> &'a str {
    n.utf8_text(src).unwrap_or("")
}

fn is_all_caps_macro(s: &str) -> bool {
    s.len() >= 4
        && s.contains('_')
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn strip_const(t: &str) -> (&str, bool) {
    match t.strip_prefix("const ") {
        Some(r) => (r, true),
        None => (t, false),
    }
}

fn last_segment(path: &str) -> &str {
    path.rsplit("::").next().unwrap_or(path)
}
