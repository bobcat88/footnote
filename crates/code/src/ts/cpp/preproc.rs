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

/// Per byte of the source: whether it is code (not inside a comment, string or character literal) and whether it sits
/// directly in the body of an `enum`.
struct Map {
    code: Vec<bool>,
    in_enum: Vec<bool>,
}

fn map_source(src: &[u8]) -> Map {
    let n = src.len();
    let mut code = vec![true; n];
    let mut in_enum = vec![false; n];
    // Open braces, each: did an `enum` head open it.
    let mut braces: Vec<bool> = Vec::new();
    let mut stmt_start = 0usize;
    let mut i = 0;
    while i < n {
        let b = src[i];
        let rest = &src[i..];
        if rest.starts_with(b"//") {
            // A line comment runs to the end of its line, past a backslash-continued one.
            while i < n && src[i] != b'\n' {
                code[i] = false;
                if src[i] == b'\\' && matches!(src.get(i + 1), Some(b'\n')) {
                    code[i + 1] = false;
                    i += 1;
                } else if src[i] == b'\\'
                    && src.get(i + 1) == Some(&b'\r')
                    && src.get(i + 2) == Some(&b'\n')
                {
                    code[i + 1] = false;
                    code[i + 2] = false;
                    i += 2;
                }
                i += 1;
            }
            continue;
        }
        if rest.starts_with(b"/*") {
            let end = rest[2..]
                .windows(2)
                .position(|w| w == b"*/")
                .map_or(n, |p| i + 2 + p + 2);
            code[i..end].fill(false);
            i = end;
            continue;
        }
        // A raw string `R"delim( ... )delim"`.
        if b == b'R' && src.get(i + 1) == Some(&b'"') && (i == 0 || !is_word_byte(src[i - 1])) {
            let open = i + 2;
            if let Some(p) = src[open..].iter().position(|&c| c == b'(') {
                let mut close = b")".to_vec();
                close.extend_from_slice(&src[open..open + p]);
                close.push(b'"');
                let end = src[open + p..]
                    .windows(close.len())
                    .position(|w| w == close.as_slice())
                    .map_or(n, |q| open + p + q + close.len());
                code[i..end].fill(false);
                i = end;
                continue;
            }
        }
        // `1'000` is a digit separator, not a character literal.
        let separator = b == b'\'' && i > 0 && src[i - 1].is_ascii_hexdigit() && i > 0 && {
            let mut s = i;
            while s > 0 && is_word_byte(src[s - 1]) {
                s -= 1;
            }
            src[s].is_ascii_digit()
        };
        if (b == b'"' || b == b'\'') && !separator {
            let mut j = i + 1;
            while j < n && src[j] != b && src[j] != b'\n' {
                if src[j] == b'\\' {
                    j += 1;
                }
                j += 1;
            }
            let end = (j + 1).min(n);
            code[i..end].fill(false);
            i = end;
            continue;
        }
        match b {
            b'{' => {
                let head = &src[stmt_start..i];
                let mut is_enum = false;
                for w in head.split(|c| !is_word_byte(*c)) {
                    if w == b"enum" {
                        is_enum = true;
                    }
                }
                braces.push(is_enum);
                stmt_start = i + 1;
            }
            b'}' => {
                braces.pop();
                stmt_start = i + 1;
            }
            b';' => stmt_start = i + 1,
            _ => {}
        }
        in_enum[i] = braces.last().copied().unwrap_or(false);
        i += 1;
    }
    // Comment and string bytes keep the enum context of where they sit.
    let mut last = false;
    for k in 0..n {
        if code[k] {
            last = in_enum[k];
        } else {
            in_enum[k] = last;
        }
    }
    Map { code, in_enum }
}

/// Scan word-boundary tokens `[start..end)` in `src`; `on_word` returns the next index to continue from (defaulting to `end`).
fn scan_words(src: &[u8], map: &Map, mut on_word: impl FnMut(usize, usize) -> Option<usize>) {
    let mut i = 0;
    while i < src.len() {
        if !(map.code[i] && is_word_byte(src[i]) && (i == 0 || !is_word_byte(src[i - 1]))) {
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

fn blank_annotations(src: &[u8], map: &Map, out: &mut Option<Vec<u8>>) {
    scan_words(src, map, |start, end| {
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
                b'(' if map.code[k] => depth += 1,
                b')' if map.code[k] => {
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
fn mask_classes(src: &[u8], map: &Map, out: &mut Option<Vec<u8>>) {
    scan_words(src, map, |start, end| {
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
        // `struct MY_TYPE var{1};` declares a variable: its braces start with a value, not a member.
        let brace_init = src.get(c) == Some(&b'{')
            && src[c + 1..]
                .iter()
                .find(|b| !b.is_ascii_whitespace())
                .is_some_and(|b| {
                    b.is_ascii_digit() || matches!(b, b'"' | b'\'' | b'-' | b'.' | b'&' | b'(')
                });
        if caps && a_end < b && name_follows && !brace_init {
            out.get_or_insert_with(|| src.to_vec())[a..a_end].fill(b' ');
        }
        None
    });
}

/// Blank standalone ALL-CAPS macro lines (`LIB_BEGIN_EXPORT`, `LIB_BEGIN_NAMESPACE`, etc.) so they do not turn the
/// following `template` or `class` declaration into an `ERROR` node.
fn blank_macro_lines(src: &[u8], map: &Map, out: &mut Option<Vec<u8>>) {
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
        // Not inside a comment or string, and not an enumerator (`BLUE` ending an `enum` body).
        let first = src[line_start..line_end]
            .iter()
            .position(|b| !b.is_ascii_whitespace())
            .map(|p| line_start + p);
        if is_all_caps_macro(trimmed) && first.is_some_and(|f| map.code[f] && !map.in_enum[f]) {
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

fn blank_decl_macros(src: &[u8], map: &Map, out: &mut Option<Vec<u8>>) {
    scan_words(src, map, |start, end| {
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
    let map = map_source(src);
    blank_annotations(src, &map, &mut out);
    blank_macro_lines(src, &map, &mut out);
    blank_decl_macros(src, &map, &mut out);
    mask_classes(src, &map, &mut out);
    out.map_or(std::borrow::Cow::Borrowed(src), std::borrow::Cow::Owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_borrows_clean_source_and_blanks_export_macro() {
        let clean = b"class Foo { public: int x; };\n";
        assert!(matches!(mask(clean), std::borrow::Cow::Borrowed(_)));

        let exported = b"class MY_API Foo { public: int x; };\n";
        let masked = mask(exported);
        assert!(matches!(masked, std::borrow::Cow::Owned(_)));
        assert_eq!(masked.len(), exported.len());
        assert_eq!(
            std::str::from_utf8(&masked).unwrap(),
            "class        Foo { public: int x; };\n"
        );
    }
}
