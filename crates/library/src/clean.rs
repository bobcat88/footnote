//! Markdown made for search (#634): a link keeps its text and loses its target, an image keeps its alt text, and
//! rustdoc chrome (`Run code`, `§` anchors, `Copy item path`) goes. Measured on the Rust std crawl of 2026-11-23, link
//! targets were 29% of `struct.Vec` and 38% of `struct.VecDeque`: they filled the chunk budget and the embedder's
//! window with paths. Fenced code is left as is.

/// Link texts dropped with their link: page chrome, not content.
const CHROME_LINKS: [&str; 2] = ["Run code", "§"];
const COPY_PATH: &str = " Copy item path";
const MAX_LINK_NESTING: usize = 32;

pub fn search_markdown(md: &str) -> String {
    let mut out = String::with_capacity(md.len());
    let mut fence = crate::crawl::Fence::default();
    let mut container = 0;
    let mut close_bracket = Vec::new();
    let mut bracket_stack = Vec::new();
    let mut close_paren = Vec::new();
    let mut paren_stacks = [Vec::new(), Vec::new()];
    for line in md.lines() {
        // A list item or a documentation tab indents its fences four spaces or more: read them from that column, or the
        // code inside would lose its `[a](b)`.
        let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
        if !fence.is_open() {
            let deep = indent > 3 || line[..indent].contains('\t');
            container = if deep { indent } else { 0 };
        }
        if fence.covers(&line[indent.min(container)..]) {
            out.push_str(line);
        } else if !line.contains("](") {
            if line.contains(COPY_PATH) {
                out.push_str(line.replace(COPY_PATH, "").trim_end());
            } else {
                out.push_str(line.trim_end());
            }
        } else {
            let bytes = line.as_bytes();
            close_bracket.clear();
            close_bracket.resize(bytes.len(), usize::MAX);
            bracket_stack.clear();
            for (idx, &b) in bytes.iter().enumerate() {
                match b {
                    b'[' => bracket_stack.push(idx),
                    b']' => {
                        if let Some(open) = bracket_stack.pop() {
                            close_bracket[open] = idx;
                        }
                    }
                    _ => {}
                }
            }

            close_paren.clear();
            close_paren.resize(bytes.len(), usize::MAX);
            let mut quote_parity = false;
            paren_stacks[0].clear();
            paren_stacks[1].clear();
            for (idx, &b) in bytes.iter().enumerate() {
                match b {
                    b'"' => quote_parity = !quote_parity,
                    b'(' => paren_stacks[usize::from(quote_parity)].push(idx),
                    b')' => {
                        if let Some(open) = paren_stacks[usize::from(quote_parity)].pop() {
                            close_paren[open] = idx;
                        }
                    }
                    _ => {}
                }
            }

            let line_start = out.len();
            strip_links_into(
                line,
                0,
                bytes.len(),
                MAX_LINK_NESTING,
                &close_bracket,
                &close_paren,
                &mut out,
            );
            if out[line_start..].contains(COPY_PATH) {
                let stripped = out[line_start..].replace(COPY_PATH, "");
                out.truncate(line_start);
                out.push_str(stripped.trim_end());
            } else {
                let trimmed_len = out[line_start..].trim_end().len();
                out.truncate(line_start + trimmed_len);
            }
        }
        out.push('\n');
    }
    out
}

/// `[text](target "title")` -> `text`, `![alt](src)` -> `alt`. Inline code spans are copied untouched.
fn strip_links_into(
    line: &str,
    start: usize,
    end: usize,
    remaining: usize,
    close_bracket: &[usize],
    close_paren: &[usize],
    out: &mut String,
) {
    // shortcut: keep deeper labels verbatim; parse iteratively if deeper simplification is needed.
    if remaining == 0 {
        out.push_str(&line[start..end]);
        return;
    }
    let bytes = line.as_bytes();
    let mut i = start;
    let mut span_start = start;
    while i < end {
        match bytes[i] {
            b'`' => {
                // copy a code span whole so `a[i](x)` in code is not read as a link
                out.push_str(&line[span_start..i]);
                let mut ticks = 0;
                while i + ticks < end && bytes[i + ticks] == b'`' {
                    ticks += 1;
                }
                let mut j = i + ticks;
                let mut close = None;
                while j < end {
                    if bytes[j] == b'`' {
                        let mut run = 0;
                        while j + run < end && bytes[j + run] == b'`' {
                            run += 1;
                        }
                        if run == ticks {
                            close = Some(j);
                            break;
                        }
                        j += run;
                    } else {
                        j += 1;
                    }
                }
                let span_end = close.map_or(end, |pos| pos + ticks);
                out.push_str(&line[i..span_end]);
                i = span_end;
                span_start = i;
            }
            b'[' | b'!' => {
                let open = if bytes[i] == b'!' { i + 1 } else { i };
                let close = if open < end && bytes[open] == b'[' {
                    close_bracket[open]
                } else {
                    usize::MAX
                };
                let paren_close = if close < end && close + 1 < end && bytes[close + 1] == b'(' {
                    close_paren[close + 1]
                } else {
                    usize::MAX
                };
                if paren_close < end {
                    out.push_str(&line[span_start..i]);
                    let before = out.len();
                    strip_links_into(
                        line,
                        open + 1,
                        close,
                        remaining - 1,
                        close_bracket,
                        close_paren,
                        out,
                    );
                    if CHROME_LINKS.contains(&out[before..].trim()) {
                        out.truncate(before);
                    }
                    i = paren_close + 1;
                    span_start = i;
                } else {
                    i += 1;
                }
            }
            _ => {
                i += 1;
            }
        }
    }
    out.push_str(&line[span_start..end]);
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{MAX_LINK_NESTING, search_markdown};

    #[test]
    fn plain_lines_pass_through_trimmed() {
        assert_eq!(search_markdown(""), "");
        assert_eq!(search_markdown("\n"), "\n");
        assert_eq!(
            search_markdown("  café 中文  \n!bang (x) `a`\n"),
            "  café 中文\n!bang (x) `a`\n"
        );
        assert_eq!(
            search_markdown("x Copy item path\nCopy item path\nA Copy item path B [t](u)"),
            "x\nCopy item path\nA B t\n"
        );
        assert_eq!(search_markdown("a `[b](c)` d"), "a `[b](c)` d\n");
    }

    #[test]
    fn deeply_nested_links_keep_the_remaining_label() {
        for nesting in [40, 10_000] {
            let md = format!(
                "{}label{}",
                "[".repeat(nesting),
                "](target)".repeat(nesting)
            );
            let clean = search_markdown(&md);
            assert!(clean.contains("label"));
            assert_eq!(
                clean.matches("](target)").count(),
                nesting - MAX_LINK_NESTING
            );
        }
    }

    #[test]
    fn links_keep_their_text_and_chrome_goes() {
        let md = "# Struct VecDeque Copy item path\n\
[std](../index.html)::[collections](index.html)\n\
#### **pub fn [with_capacity](#method.with_capacity)(capacity: [usize](../primitive.usize.html)) -> [VecDeque](struct.VecDeque.html \"struct std::collections::VecDeque\")<T>**\n\
Use [`push_back`](struct.VecDeque.html#method.push_back \"method (x)\") then ![logo](a(b).png).\n\
[Run code](https://play.rust-lang.org/?code=fn+main()+%7B%7D&edition=2024 \"Run code\")\n\
## Implementations[§](#implementations)\n\
`a[i](x)` stays, [ref][1] stays, [no target] stays\n\
```\nlet v = [x](y);\n```\n";
        assert_eq!(
            search_markdown(md),
            "# Struct VecDeque\n\
std::collections\n\
#### **pub fn with_capacity(capacity: usize) -> VecDeque<T>**\n\
Use `push_back` then logo.\n\
\n\
## Implementations\n\
`a[i](x)` stays, [ref][1] stays, [no target] stays\n\
```\nlet v = [x](y);\n```\n"
        );
    }

    #[test]
    fn unclosed_brackets_and_parens_scale_linearly() {
        for input in [
            "[".repeat(50_000),
            "[a](".repeat(30_000),
            "[a](\"".repeat(30_000),
            format!("[a](b){}", " Copy item path".repeat(20_000)),
        ] {
            let start = Instant::now();
            let cleaned = search_markdown(&input);
            assert!(!cleaned.is_empty());
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "search_markdown took {:?} on {} bytes",
                start.elapsed(),
                input.len()
            );
        }
    }

    #[test]
    fn edge_cases_preserve_semantics_and_utf8() {
        assert_eq!(search_markdown("[a](b [c](d)"), "[a](b c\n");
        assert_eq!(search_markdown(r#"[x](url "a ( b") [y](z)"#), "x y\n");
        assert_eq!(
            search_markdown("héllo [🦀](url) Copy item path 中文"),
            "héllo 🦀 中文\n"
        );
    }

    /// #890: only the CommonMark closing fence ends a block, and only an opening fence starts one.
    #[test]
    fn fences_follow_commonmark() {
        for kept in [
            "```\n~~~\n[a](b)\n```",
            "````\n```\n[a](b)\n````",
            "```\n``` not-closing\n[a](b)\n```",
            "```\n    ```\n[a](b)\n```",
            "~~~ info\n```\n[a](b)\n~~~",
            "   ```\n[a](b)\n   ```",
            "1. Step\n\n    ```cpp\n    [&](int x)\n    ```",
            "    ```\n        ```\n    [a](b)\n    ```",
            "\t```\n\t[a](b)\n\t```",
        ] {
            let md = format!("{kept}\n[c](d)\n");
            assert_eq!(search_markdown(&md), format!("{kept}\nc\n"), "{md:?}");
        }
        // Not a fence: inline backticks.
        assert_eq!(search_markdown("``` `x` ```\n[c](d)\n"), "``` `x` ```\nc\n");
    }
}
