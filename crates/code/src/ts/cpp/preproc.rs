use super::is_all_caps_macro;

/// Clang's thread-safety annotations (`int n GUARDED_BY(mu);`, `void f() EXCLUSIVE_LOCKS_REQUIRED(mu) {`) read as a function
/// named like the macro: they are blanked, with their arguments.
const ANNOTATIONS: &[&str] = &[
    "GUARDED_BY",
    "PT_GUARDED_BY",
    "ACQUIRED_AFTER",
    "ACQUIRED_BEFORE",
    "EXCLUSIVE_LOCKS_REQUIRED",
    "SHARED_LOCKS_REQUIRED",
    "LOCKS_EXCLUDED",
    "LOCK_RETURNED",
    "EXCLUSIVE_LOCK_FUNCTION",
    "SHARED_LOCK_FUNCTION",
    "UNLOCK_FUNCTION",
    "EXCLUSIVE_TRYLOCK_FUNCTION",
    "SHARED_TRYLOCK_FUNCTION",
    "ASSERT_EXCLUSIVE_LOCK",
    "ASSERT_SHARED_LOCK",
];

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Scan word-boundary tokens `[start..end)` in `src`; `on_word` returns the next index to continue from (defaulting to `end`).
fn scan_words(src: &[u8], mut on_word: impl FnMut(usize, usize) -> Option<usize>) {
    let mut i = 0;
    while i < src.len() {
        if !(is_word_byte(src[i]) && (i == 0 || !is_word_byte(src[i - 1]))) {
            i += 1;
            continue;
        }
        let start = i;
        while i < src.len() && is_word_byte(src[i]) {
            i += 1;
        }
        if let Some(next) = on_word(start, i) {
            i = next;
        }
    }
}

fn blank_annotations(src: &[u8], out: &mut Option<Vec<u8>>) {
    scan_words(src, |start, end| {
        if !src[start..end]
            .iter()
            .all(|b| b.is_ascii_uppercase() || *b == b'_')
            || !ANNOTATIONS.iter().any(|a| a.as_bytes() == &src[start..end])
        {
            return None;
        }
        let mut j = end;
        while j < src.len() && src[j].is_ascii_whitespace() {
            j += 1;
        }
        if src.get(j) != Some(&b'(') {
            return None;
        }
        let mut depth = 0usize;
        let mut k = j;
        while k < src.len() {
            match src[k] {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            k += 1;
        }
        if k < src.len() {
            let buf = out.get_or_insert_with(|| src.to_vec());
            for b in &mut buf[start..=k] {
                if *b != b'\n' {
                    *b = b' ';
                }
            }
            Some(k + 1)
        } else {
            None
        }
    });
}

/// `class EXPORT_MACRO Name {` reads as a function named `Name`: blank the macro (same length, so every position holds).
/// A macro here is an ALL-CAPS word of two or more characters between `class`, `struct` or `union` and the name that is
/// followed by `{` or a base list.
fn mask_classes(src: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    let mut out: Option<Vec<u8>> = None;
    scan_words(src, |start, end| {
        if !matches!(&src[start..end], b"class" | b"struct" | b"union") {
            return None;
        }
        let skip = |mut j: usize| {
            while j < src.len() && src[j].is_ascii_whitespace() {
                j += 1;
            }
            j
        };
        let read = |j: usize| {
            let mut k = j;
            while k < src.len() && is_word_byte(src[k]) {
                k += 1;
            }
            k
        };
        let a = skip(end);
        let a_end = read(a);
        let b = skip(a_end);
        let b_end = read(b);
        let c = skip(b_end);
        let caps = a_end - a >= 2
            && src[a..a_end]
                .iter()
                .all(|&x| x.is_ascii_uppercase() || x.is_ascii_digit() || x == b'_');
        let name_follows = b_end > b
            && !src[b].is_ascii_digit()
            && &src[b..b_end] != b"final"
            && (src.get(c) == Some(&b'{')
                || (src.get(c) == Some(&b':') && src.get(c + 1) != Some(&b':'))
                || src[c..].starts_with(b"final"));
        if caps && a_end < b && name_follows {
            out.get_or_insert_with(|| src.to_vec())[a..a_end].fill(b' ');
        }
        None
    });
    out.map_or(std::borrow::Cow::Borrowed(src), std::borrow::Cow::Owned)
}

/// Blank standalone ALL-CAPS macro lines (`LIB_BEGIN_EXPORT`, `LIB_BEGIN_NAMESPACE`, etc.) so they do not turn the
/// following `template` or `class` declaration into an `ERROR` node.
fn blank_macro_lines(src: &[u8], out: &mut Option<Vec<u8>>) {
    let mut i = 0;
    while i < src.len() {
        let line_start = i;
        while i < src.len() && src[i] != b'\n' {
            i += 1;
        }
        let line_end = i;
        if i < src.len() && src[i] == b'\n' {
            i += 1;
        }
        let trimmed = std::str::from_utf8(&src[line_start..line_end])
            .unwrap_or("")
            .trim();
        if is_all_caps_macro(trimmed) {
            let buf = out.get_or_insert_with(|| src.to_vec());
            for b in &mut buf[line_start..line_end] {
                if *b != b'\r' {
                    *b = b' ';
                }
            }
        }
    }
}

/// Libraries commonly prefix export and attribute macros with a project name.
/// Only recognize declaration markers, leaving calls and ordinary constants alone.
fn declaration_marker(token: &str) -> bool {
    is_all_caps_macro(token)
        && [
            "_FUNC",
            "_API",
            "_EXPORT",
            "_INLINE",
            "_CONSTEXPR",
            "_CONSTEXPR_CHAR_TRAITS",
            "_NORETURN",
            "_NODISCARD",
            "_MUST_USE_RESULT",
        ]
        .iter()
        .any(|suffix| {
            token
                .trim_end_matches('_')
                .trim_end_matches(|c: char| c.is_ascii_digit())
                .ends_with(suffix)
        })
}

fn blank_decl_macros(src: &[u8], out: &mut Option<Vec<u8>>) {
    scan_words(src, |start, end| {
        let tok = std::str::from_utf8(&src[start..end]).unwrap_or("");
        if declaration_marker(tok)
            && src[end..]
                .iter()
                .find(|b| !b.is_ascii_whitespace())
                .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
        {
            let buf = out.get_or_insert_with(|| src.to_vec());
            buf[start..end].fill(b' ');
        }
        None
    });
}

/// The source as the grammar reads it: annotation macros, standalone macro lines, declaration-prefix macros and export
/// macros blanked, every position kept.
pub(in crate::ts) fn mask(src: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    let mut out: Option<Vec<u8>> = None;
    blank_annotations(src, &mut out);
    blank_macro_lines(src, &mut out);
    blank_decl_macros(src, &mut out);
    match out {
        Some(buf) => std::borrow::Cow::Owned(mask_classes(&buf).into_owned()),
        None => mask_classes(src),
    }
}
