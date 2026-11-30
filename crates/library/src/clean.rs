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
    let mut fence = false;
    for line in md.lines() {
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            fence = !fence;
            out.push_str(line);
        } else if fence {
            out.push_str(line);
        } else {
            // no `[` means no link: skip the char buffer and the copies on the common line
            if line.contains('[') || line.contains(COPY_PATH) {
                let chars: Vec<_> = line.chars().collect();
                let l = strip_links(&chars, MAX_LINK_NESTING);
                out.push_str(l.replace(COPY_PATH, "").trim_end());
            } else {
                out.push_str(line.trim_end());
            }
        }
        out.push('\n');
    }
    out
}

/// `[text](target "title")` -> `text`, `![alt](src)` -> `alt`. Inline code spans are copied untouched.
fn strip_links(b: &[char], remaining: usize) -> String {
    // shortcut: keep deeper labels verbatim; parse iteratively if deeper simplification is needed.
    if remaining == 0 {
        return b.iter().collect();
    }
    let mut out = String::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            '`' => {
                // copy a code span whole so `a[i](x)` in code is not read as a link
                let ticks = b[i..].iter().take_while(|&&c| c == '`').count();
                let close = (i + ticks..b.len())
                    .find(|&j| b[j..].iter().take_while(|&&c| c == '`').count() == ticks);
                let end = close.map_or(b.len(), |j| j + ticks);
                out.extend(&b[i..end]);
                i = end;
            }
            '[' | '!' => {
                let open = if b[i] == '!' { i + 1 } else { i };
                if let Some((text, next)) = link_at(b, open) {
                    let text = strip_links(text, remaining - 1);
                    if !CHROME_LINKS.contains(&text.trim()) {
                        out.push_str(&text);
                    }
                    i = next;
                } else {
                    out.push(b[i]);
                    i += 1;
                }
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// At `[`: the link text and the index after the closing `)`, when a `[...](...)` link starts here.
fn link_at(b: &[char], open: usize) -> Option<(&[char], usize)> {
    if b.get(open) != Some(&'[') {
        return None;
    }
    let mut depth = 0;
    let mut close = None;
    for (j, &c) in b.iter().enumerate().skip(open) {
        match c {
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(j);
                    break;
                }
            }
            _ => {}
        }
    }
    let close = close?;
    if b.get(close + 1) != Some(&'(') {
        return None;
    }
    // the target ends at the `)` that balances, outside a quoted title
    let (mut depth, mut quoted) = (0, false);
    for (j, &c) in b.iter().enumerate().skip(close + 1) {
        match c {
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => {
                depth -= 1;
                if depth == 0 {
                    return Some((&b[open + 1..close], j + 1));
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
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
}
