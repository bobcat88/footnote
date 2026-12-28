use super::{Url, VecDeque};

pub(super) fn is_doc_file(segment: &str) -> bool {
    let Some((_, ext)) = segment.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "html"
            | "htm"
            | "xhtml"
            | "md"
            | "markdown"
            | "txt"
            | "rst"
            | "adoc"
            | "php"
            | "asp"
            | "aspx"
            | "jsp"
            | "xml"
            | "json"
            | "pdf"
    )
}

/// The start URL's folder: "/3/" and "/docs" keep theirs; "/guide/index.html" keeps "/guide".
pub fn scope_dir(start: &Url) -> &str {
    let p = start.path();
    let last = p.rsplit('/').next().unwrap_or("");
    if p.ends_with('/') || !is_doc_file(last) {
        p.trim_end_matches('/')
    } else {
        p.rsplit_once('/').map_or("", |(d, _)| d)
    }
}

pub(super) fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && a.host_str()
            .zip(b.host_str())
            .is_some_and(|(ha, hb)| ha.eq_ignore_ascii_case(hb))
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Scope of a crawl whose start URL answered from `last`. Within the site the original URL stays the scope (tailwindcss.com/docs
/// redirects to one page, /docs/installation/using-vite, and the scope must stay /docs). Another host is a move of the site
/// (vitejs.dev/guide/ to vite.dev/guide/; docs.pydantic.dev/latest/ to pydantic.dev/docs/validation/latest/get-started/): the
/// scope is the original folder as it sits in the target's path (/docs/validation/latest), or the target's own folder when the
/// original folder does not appear there.
pub(super) fn redirect_scope(start: &Url, last: &Url) -> Url {
    if same_origin(last, start) {
        let trimmed = start.path().trim_end_matches('/');
        if !start.path().ends_with('/')
            && !trimmed.is_empty()
            && (last.path() == format!("{trimmed}/")
                || (scope_dir(start) != trimmed && last.path().starts_with(&format!("{trimmed}/"))))
        {
            let mut scope = start.clone();
            scope.set_path(&format!("{trimmed}/"));
            return scope;
        }
        return start.clone();
    }
    let dir = scope_dir(start);
    let mut scope = last.clone();
    if let Some(at) = last.path().find(&format!("{dir}/")) {
        scope.set_path(&format!("{}/", &last.path()[..at + dir.len()]).replace("//", "/"));
    }
    scope
}

/// Same scheme, host, and port, under the start path, http(s), no userinfo, not excluded.
pub(super) fn in_scope(u: &Url, start: &Url, exclude: &Option<regex::Regex>) -> bool {
    let dir = scope_dir(start);
    matches!(u.scheme(), "http" | "https")
        && u.username().is_empty()
        && u.password().is_none()
        && same_origin(u, start)
        && (u.path() == dir || u.path().strip_prefix(dir).is_some_and(|tail| tail.starts_with('/'))) // "/3" must not take "/3.11/"
        && !exclude.as_ref().is_some_and(|re| re.is_match(u.as_str()))
}

pub(super) fn normalize(mut u: Url) -> Url {
    u.set_fragment(None);
    u.set_query(None);
    let _ = u.set_username("");
    let _ = u.set_password(None);
    u
}

/// The address a reader would cite: a Markdown copy listed by llms.txt (`/guide/features.md`, `/concepts/config/index.md`)
/// stands for its HTML page (`/guide/features`, `/concepts/config/`).
pub fn page_url(u: &Url) -> String {
    let s = u.as_str();
    match s.strip_suffix(".md") {
        Some(page) => page
            .strip_suffix("/index")
            .map_or(page.to_string(), |dir| format!("{dir}/")),
        None => s.to_string(),
    }
}

/// One key per page whatever its form: `/guide/features`, `/guide/features/`, `.md`, `.html` and `/index.html` are the same page.
pub(super) fn page_key(u: &Url) -> String {
    let s = u.as_str().trim_end_matches('/');
    let s = s
        .strip_suffix(".md")
        .or_else(|| s.strip_suffix(".html"))
        .unwrap_or(s);
    s.strip_suffix("/index").unwrap_or(s).to_string()
}

/// Markdown links `](target)` in `text`, resolved against `base` (`http`/`https` only).
/// Supports `<destination>`, balanced parentheses in unbracketed destinations, and optional titles
/// (`"..."`, `'...'`, `(...)`) in a single linear pass.
pub fn markdown_links(base: &Url, text: &str) -> Vec<Url> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;

    let push_if_valid = |out: &mut Vec<Url>, raw: &str| {
        if !raw.is_empty()
            && !raw.starts_with('#')
            && let Ok(u) = base.join(raw)
            && matches!(u.scheme(), "http" | "https")
        {
            out.push(u);
        }
    };

    while i + 1 < bytes.len() {
        let Some(rel) = text[i..].find("](") else {
            break;
        };
        let mut pos = i + rel + 2;

        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }

        let (raw, after_dest) = if bytes[pos] == b'<' {
            let start = pos + 1;
            let mut j = start;
            let mut found_end = None;
            while j < bytes.len() {
                match bytes[j] {
                    b'\\' if j + 1 < bytes.len() && bytes[j + 1].is_ascii() => j += 2,
                    b'>' => {
                        found_end = Some(j);
                        break;
                    }
                    b'\n' | b'\r' | b'<' => break,
                    _ => j += 1,
                }
            }
            let Some(end) = found_end else {
                i = j;
                continue;
            };
            (&text[start..end], end + 1)
        } else {
            let start = pos;
            let mut j = start;
            let mut depth = 0usize;
            while j < bytes.len() {
                match bytes[j] {
                    b'\\' if j + 1 < bytes.len() && bytes[j + 1].is_ascii() => j += 2,
                    b'(' => {
                        depth += 1;
                        j += 1;
                    }
                    b')' => {
                        if depth == 0 {
                            break;
                        }
                        depth -= 1;
                        j += 1;
                    }
                    b' ' | b'\t' | b'\n' | b'\r' => break,
                    _ => j += 1,
                }
            }
            if depth != 0 {
                i = j;
                continue;
            }
            (&text[start..j], j)
        };

        let mut j = after_dest;
        while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
            j += 1;
        }
        if j < bytes.len() && bytes[j] == b')' {
            push_if_valid(&mut out, raw);
            i = j + 1;
            continue;
        }
        if j > after_dest && j < bytes.len() && matches!(bytes[j], b'"' | b'\'' | b'(') {
            let close = match bytes[j] {
                b'"' => b'"',
                b'\'' => b'\'',
                _ => b')',
            };
            j += 1;
            let mut closed = false;
            while j < bytes.len() {
                if bytes[j] == b'\\' && j + 1 < bytes.len() && bytes[j + 1].is_ascii() {
                    j += 2;
                    continue;
                }
                if bytes[j] == close {
                    closed = true;
                    j += 1;
                    break;
                }
                if matches!(bytes[j], b'\n' | b'\r') {
                    break;
                }
                j += 1;
            }
            if !closed {
                i = j;
                continue;
            }
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b')' {
                push_if_valid(&mut out, raw);
                i = j + 1;
                continue;
            }
        }
        i = j;
    }
    out
}

/// Next page to fetch: the sitemap's order and the links found on fetched pages take turns, so a page cap is spent on both. The
/// sitemap alone can fill it with an alphabetical corner of a big site (Django: 0.435 of the judged pages in 200); links alone
/// miss pages nothing links to (DOCS-SPHINX-CRAWL-2026-11-19.md).
pub(super) fn next_url(
    listed: &mut VecDeque<Url>,
    linked: &mut VecDeque<Url>,
    turn: &mut usize,
) -> Option<Url> {
    *turn += 1;
    if (*turn).is_multiple_of(2) {
        linked.pop_front().or_else(|| listed.pop_front())
    } else {
        listed.pop_front().or_else(|| linked.pop_front())
    }
}
