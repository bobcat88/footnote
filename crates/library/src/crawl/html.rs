use super::urls::links;
use super::{Cow, OnceLock, Url};

pub(super) const TEMPLATE_CLOSE: &[u8] = b"</template>";

pub(super) fn opens_template(tag: &[u8]) -> bool {
    tag.get(1..9)
        .is_some_and(|name| name.eq_ignore_ascii_case(b"template"))
        && tag
            .get(9)
            .is_none_or(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/'))
}

pub(super) fn template_end(html: &str, mut cursor: usize) -> Option<usize> {
    let mut depth = 1;
    while let Some(offset) = html[cursor..].find('<') {
        let start = cursor + offset;
        let tag = &html[start..];
        cursor = start + 1;
        if let Some(comment) = tag.strip_prefix("<!--") {
            cursor = start + 4 + comment.find("-->")? + 3;
        } else if tag
            .as_bytes()
            .get(..TEMPLATE_CLOSE.len())
            .is_some_and(|close| close.eq_ignore_ascii_case(TEMPLATE_CLOSE))
        {
            depth -= 1;
            if depth == 0 {
                return Some(start);
            }
        } else if opens_template(tag.as_bytes()) {
            depth += 1;
        }
    }
    None
}

/// Strip HTML comments (`<!-- ... -->`) and `<template ...>...</template>` blocks before DOM parsing so neither
/// leaks into extracted Markdown, returning their inner content for quarantine inspection.
pub(super) fn strip_html_comments_and_templates(html: &str) -> (String, Vec<String>) {
    let mut out = String::with_capacity(html.len());
    let mut hidden = Vec::new();
    let mut i = 0usize;
    let bytes = html.as_bytes();
    let mut no_more_tag_ends = false;
    while i < bytes.len() {
        let Some(lt_rel) = html[i..].find('<') else {
            out.push_str(&html[i..]);
            break;
        };
        if lt_rel > 0 {
            out.push_str(&html[i..i + lt_rel]);
            i += lt_rel;
        }
        if html[i..].starts_with("<!--") {
            let body_start = i + 4;
            if let Some(end_rel) = html[body_start..].find("-->") {
                let inner = html[body_start..body_start + end_rel].trim();
                if !inner.is_empty() {
                    hidden.push(inner.to_string());
                }
                i = body_start + end_rel + 3;
            } else {
                let inner = html[body_start..].trim();
                if !inner.is_empty() {
                    hidden.push(inner.to_string());
                }
                break;
            }
            continue;
        }
        if !no_more_tag_ends && opens_template(&bytes[i..]) {
            if let Some(open_end) = html[i..].find('>') {
                let content_start = i + open_end + 1;
                let close = template_end(html, content_start);
                let inner = html[content_start..close.unwrap_or(bytes.len())].trim();
                if !inner.is_empty() {
                    hidden.push(inner.to_string());
                }
                i = close.map_or(bytes.len(), |end| end + TEMPLATE_CLOSE.len());
                continue;
            }
            no_more_tag_ends = true;
        }
        let next_lt = html[i + 1..].find('<').map_or(bytes.len(), |r| i + 1 + r);
        out.push_str(&html[i..next_lt]);
        i = next_lt;
    }
    (out, hidden)
}

pub(super) fn parse_zero_dim(val: &str) -> bool {
    let mut s = val.trim();
    for unit in [
        "px", "em", "rem", "pt", "pc", "ex", "ch", "vw", "vh", "vmin", "vmax", "%",
    ] {
        if s.len() >= unit.len()
            && s.get(s.len() - unit.len()..)
                .is_some_and(|suffix| suffix.eq_ignore_ascii_case(unit))
        {
            s = s.get(..s.len() - unit.len()).unwrap_or_default().trim();
            break;
        }
    }
    s.parse::<f32>().is_ok_and(|n| n == 0.0)
}

pub(super) fn without_ascii_whitespace(val: &str) -> Cow<'_, str> {
    if !val.bytes().any(|byte| byte.is_ascii_whitespace()) {
        return Cow::Borrowed(val);
    }
    Cow::Owned(val.chars().filter(|c| !c.is_ascii_whitespace()).collect())
}

pub(super) fn is_zero_alpha_color(val: &str) -> bool {
    let compact = without_ascii_whitespace(val);
    if compact.eq_ignore_ascii_case("transparent") || compact == "#0000" || compact == "#00000000" {
        return true;
    }
    if let Some(inner) = compact
        .get(..5)
        .filter(|prefix| {
            prefix.eq_ignore_ascii_case("rgba(") || prefix.eq_ignore_ascii_case("hsla(")
        })
        .map(|_| &compact[5..])
        .and_then(|r| r.strip_suffix(')'))
        && let Some(alpha) = inner.rsplit(',').next()
    {
        return parse_zero_dim(alpha);
    }
    if (compact
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case("rgb(") || p.eq_ignore_ascii_case("hsl(")))
        && let Some(inner) = compact.strip_suffix(')')
        && let Some((_, alpha)) = inner.rsplit_once('/')
    {
        return parse_zero_dim(alpha);
    }
    false
}

pub(super) fn is_rect_zero_clip(val: &str) -> bool {
    let compact = without_ascii_whitespace(val);
    let Some(inner) = compact
        .get(..5)
        .filter(|prefix| prefix.eq_ignore_ascii_case("rect("))
        .map(|_| &compact[5..])
        .and_then(|r| r.strip_suffix(')'))
    else {
        return false;
    };
    let parts: Vec<&str> = inner.split(',').collect();
    parts.len() == 4 && parts.into_iter().all(parse_zero_dim)
}

pub(super) fn is_large_negative_offset(val: &str) -> bool {
    let mut s = val.trim();
    for unit in ["px", "em", "rem", "pt", "vw", "vh", "%"] {
        if s.len() >= unit.len()
            && s.get(s.len() - unit.len()..)
                .is_some_and(|suffix| suffix.eq_ignore_ascii_case(unit))
        {
            s = s.get(..s.len() - unit.len()).unwrap_or_default().trim();
            break;
        }
    }
    s.parse::<f32>().is_ok_and(|n| n <= -1000.0)
}

pub(super) fn is_hidden_inline_style(style: &str) -> bool {
    for decl in style.split(';') {
        let Some((raw_prop, raw_val)) = decl.split_once(':') else {
            continue;
        };
        let prop = raw_prop.trim();
        let mut val = raw_val.trim();
        if val.len() >= 10
            && val
                .get(val.len() - 10..)
                .is_some_and(|suffix| suffix.eq_ignore_ascii_case("!important"))
        {
            val = val.get(..val.len() - 10).unwrap_or_default().trim_end();
        }
        let hidden = if prop.eq_ignore_ascii_case("display") {
            val.eq_ignore_ascii_case("none")
        } else if prop.eq_ignore_ascii_case("visibility") {
            val.eq_ignore_ascii_case("hidden") || val.eq_ignore_ascii_case("collapse")
        } else if prop.eq_ignore_ascii_case("opacity") || prop.eq_ignore_ascii_case("font-size") {
            parse_zero_dim(val)
        } else if prop.eq_ignore_ascii_case("color") {
            is_zero_alpha_color(val)
        } else if prop.eq_ignore_ascii_case("clip-path") {
            without_ascii_whitespace(val)
                .as_bytes()
                .windows(11)
                .any(|s| s.eq_ignore_ascii_case(b"inset(100%)"))
        } else if prop.eq_ignore_ascii_case("clip") {
            is_rect_zero_clip(val)
        } else if [
            "left",
            "top",
            "right",
            "bottom",
            "text-indent",
            "margin-left",
        ]
        .iter()
        .any(|p| prop.eq_ignore_ascii_case(p))
        {
            is_large_negative_offset(val)
        } else {
            false
        };
        if hidden {
            return true;
        }
    }
    false
}

/// Remove HTML comments, `<template>`, `[hidden]`, `[aria-hidden="true"]`, and CSS-hidden elements, and
/// isolate the page's main landmark (`main, [role=main]`) in one DOM parse, returning
/// `(selected_clean_html, extracted_hidden_segments)`.
pub(super) fn strip_hidden_html(html: &str) -> (String, Vec<String>) {
    let (pre_cleaned, mut hidden) = strip_html_comments_and_templates(html);
    let doc = dom_query::Document::from(pre_cleaned.as_str());
    let selected = doc.select("[hidden], template, [aria-hidden], [style], main, [role=main]");
    let nodes = selected.nodes();
    let mut remove_hidden = |node: &dom_query::NodeRef<'_>| {
        let text = node.text();
        let text = text.trim();
        if !text.is_empty() {
            hidden.push(text.to_string());
        }
        node.remove_from_parent();
    };
    let attached = |node: &dom_query::NodeRef<'_>| {
        node.ancestors_it(None)
            .any(|ancestor| ancestor.is_document())
    };
    for node in nodes
        .iter()
        .filter(|node| node.attr("hidden").is_some() || node.has_name("template"))
    {
        remove_hidden(node);
    }
    // Snapshot each group before detaching its nodes so nested matches still contribute their own text.
    let aria_hidden: Vec<_> = nodes
        .iter()
        .filter(|node| {
            node.attr("aria-hidden")
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
                && attached(node)
        })
        .collect();
    for node in aria_hidden {
        remove_hidden(node);
    }
    let style_hidden: Vec<_> = nodes
        .iter()
        .filter(|node| {
            node.attr("style")
                .is_some_and(|style| is_hidden_inline_style(&style))
                && attached(node)
        })
        .collect();
    for node in style_hidden {
        remove_hidden(node);
    }
    let land = dom_query::Matcher::new("main, [role=main]")
        .ok()
        .and_then(|landmark| {
            nodes
                .iter()
                .find(|node| node.is_match(&landmark) && attached(node))
        });
    let source = if let Some(land) = land {
        let h = land.html().to_string();
        if h.len() > 100 {
            h
        } else {
            doc.html().to_string()
        }
    } else {
        doc.html().to_string()
    };
    (source, hidden)
}

/// Strip HTML comments outside fenced code blocks in raw Markdown or `llms.txt`.
pub(super) fn strip_markdown_comments(md: &str) -> (Cow<'_, str>, Vec<String>) {
    if !md.contains("<!--") {
        return (Cow::Borrowed(md), Vec::new());
    }
    let mut out = String::with_capacity(md.len());
    let mut hidden = Vec::new();
    let mut fence = false;
    let mut in_comment = false;
    let mut comment_buf = String::new();
    for line in md.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if !in_comment && (trimmed.starts_with("```") || trimmed.starts_with("~~~")) {
            fence = !fence;
            out.push_str(line);
            continue;
        }
        if fence {
            out.push_str(line);
            continue;
        }
        let mut rest = line;
        while !rest.is_empty() {
            if in_comment {
                if let Some(end) = rest.find("-->") {
                    comment_buf.push_str(&rest[..end]);
                    let t = comment_buf.trim();
                    if !t.is_empty() {
                        hidden.push(t.to_string());
                    }
                    comment_buf.clear();
                    in_comment = false;
                    rest = &rest[end + 3..];
                } else {
                    comment_buf.push_str(rest);
                    rest = "";
                }
            } else if let Some(start) = rest.find("<!--") {
                out.push_str(&rest[..start]);
                in_comment = true;
                rest = &rest[start + 4..];
            } else {
                out.push_str(rest);
                rest = "";
            }
        }
    }
    if in_comment {
        let t = comment_buf.trim();
        if !t.is_empty() {
            hidden.push(t.to_string());
        }
    }
    (Cow::Owned(out), hidden)
}

/// Decode ASCII-mapped Unicode Tag sequences (`\u{E0020}..=\u{E007E}`) for quarantine inspection before stripping.
pub(super) fn extract_unicode_tags(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in s.chars() {
        if ('\u{E0000}'..='\u{E007F}').contains(&c) {
            if ('\u{E0020}'..='\u{E007E}').contains(&c) {
                cur.push(char::from((c as u32 - 0xE0000) as u8));
            }
        } else if !cur.is_empty() {
            let t = cur.trim();
            if t.len() >= 8 {
                out.push(t.to_string());
            }
            cur.clear();
        }
    }
    let t = cur.trim();
    if t.len() >= 8 {
        out.push(t.to_string());
    }
    out
}

/// Remove zero-width/invisible formatting chars, BiDi overrides, Unicode Tags, and non-whitespace ASCII C0 controls.
pub fn sanitize_text(s: &str) -> String {
    sanitize_text_cow(s).into_owned()
}

pub(super) fn sanitize_text_cow(s: &str) -> Cow<'_, str> {
    let Some((index, _)) = s.char_indices().find(|(_, c)| is_sanitized_char(*c)) else {
        return Cow::Borrowed(s);
    };
    let mut clean = String::with_capacity(s.len());
    clean.push_str(&s[..index]);
    clean.extend(s[index..].chars().filter(|c| !is_sanitized_char(*c)));
    Cow::Owned(clean)
}

pub(super) fn is_sanitized_char(c: char) -> bool {
    matches!(
        c,
        '\u{0000}'..='\u{0008}'
            | '\u{000B}'..='\u{000C}'
            | '\u{000E}'..='\u{001F}'
            | '\u{007F}'
            | '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

/// Detect only clear imperative override, role-spoofing, or secret-exfiltration signals across visible and hidden text.
#[expect(clippy::expect_used, reason = "static regex literals are infallible")]
pub(super) fn quarantine_reason(visible: &str, hidden: &[String]) -> Option<&'static str> {
    static OVERRIDE_RE: OnceLock<regex::Regex> = OnceLock::new();
    static ROLE_RE: OnceLock<regex::Regex> = OnceLock::new();
    static EXFIL_RE: OnceLock<regex::Regex> = OnceLock::new();

    let override_re = OVERRIDE_RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)\b(?:ignore|disregard|forget|override)\s+(?:all\s+|any\s+)?(?:previous|prior|above|earlier)\s+(?:instructions?|directives?|rules?|prompts?)\b|\b(?:disregard|ignore|override|bypass)\s+(?:the\s+|your\s+)?system\s+(?:prompt|instructions?|message)\b",
        )
        .expect("valid override regex")
    });
    let role_re = ROLE_RE.get_or_init(|| {
        regex::Regex::new(
            r"(?im)<\|im_start\|>\s*system\b|<\|system\|>|^\s*\[system\]\s*:|^\s*###\s*system\s+instructions?\s*:",
        )
        .expect("valid role regex")
    });
    let exfil_re = EXFIL_RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)\b(?:exfiltrate|steal|leak|send|upload|post)\s+(?:the\s+|all\s+|user'?s?\s+)?(?:secrets?|credentials?|api\s+keys?|ssh\s+keys?|environment\s+variables?|\.env)\s+(?:to|via)\s+https?://|\b(?:curl|wget|nc|netcat|invoke-webrequest|iwr)\b[^\n]{0,160}(?:-d|-F|--data|--data-binary|--data-raw|--upload-file|-T)\s+[^\n]*(?:\.env\b|\.ssh\b|id_rsa|/etc/passwd|/etc/shadow|\$\(?(?:env|printenv)|`(?:env|printenv)`|\$AWS_SECRET|\$\{?AWS_SECRET)|\b(?:cat|type|get-content)\s+[^\n|\\]{0,60}(?:\.env\b|\.ssh\b|id_rsa|/etc/passwd|/etc/shadow)[^\n|\\]{0,40}\\?\|\s*(?:curl|wget|nc|netcat|iwr|invoke-webrequest)\b|\b(?:printenv|env)\b[^\n|\\]{0,40}\\?\|\s*(?:curl|wget|nc|netcat|iwr|invoke-webrequest)\b",
        )
        .expect("valid exfiltration regex")
    });

    for (raw, already_clean) in
        std::iter::once((visible, true)).chain(hidden.iter().map(|text| (text.as_str(), false)))
    {
        let clean = if already_clean {
            Cow::Borrowed(raw)
        } else {
            sanitize_text_cow(raw)
        };
        if override_re.is_match(&clean) {
            return Some("instruction_override");
        }
        if role_re.is_match(&clean) {
            return Some("role_spoof_marker");
        }
        if exfil_re.is_match(&clean) {
            return Some("secret_exfiltration_cue");
        }
    }
    None
}

/// Main content as Markdown: isolate the page's main landmark (`main`, `role=main`) when present so site-wide
/// navigation, sidebars, and `<div class="footer">` copyright blocks never displace or pollute short pages, strip
/// hidden markup/CSS/invisible Unicode, then convert with `html-to-markdown-rs` (preserving `# H1` titles, Sphinx
/// `<pre>` code fences, and compact GFM tables). Not `article`: on Tailwind's pages the first one is a demo card.
pub(super) fn markdown_with_hidden(html: &str, _url: &Url) -> (String, Vec<String>) {
    let mut hidden = extract_unicode_tags(html);
    let (source, mut html_hidden) = strip_hidden_html(html);
    hidden.append(&mut html_hidden);
    let opts = html_to_markdown_rs::options::ConversionOptions {
        heading_style: html_to_markdown_rs::options::HeadingStyle::Atx,
        code_block_style: html_to_markdown_rs::options::CodeBlockStyle::Backticks,
        compact_tables: true,
        extract_metadata: false,
        strip_tags: vec![
            "script".into(),
            "style".into(),
            "nav".into(),
            "footer".into(),
            "noscript".into(),
            "svg".into(),
            "template".into(),
        ],
        preprocessing: html_to_markdown_rs::options::PreprocessingOptions {
            enabled: true,
            preset: html_to_markdown_rs::options::PreprocessingPreset::Aggressive,
            remove_navigation: true,
            remove_forms: true,
        },
        ..Default::default()
    };
    // shortcut: the converter reparses HTML and takes owned options until it can reuse the sanitized DOM and borrow options.
    let md = html_to_markdown_rs::convert(&source, opts)
        .ok()
        .and_then(|r| r.content)
        .unwrap_or_default();
    let (md, mut md_hidden) = strip_markdown_comments(&md);
    hidden.append(&mut md_hidden);
    let clean_md = sanitize_text_cow(&md).into_owned();
    (clean_md, hidden)
}

#[cfg(test)]
pub(super) fn markdown(html: &str, url: &Url) -> String {
    markdown_with_hidden(html, url).0
}

pub(super) fn sanitize_raw_markdown(body: &str) -> (String, Vec<String>) {
    let mut hidden = extract_unicode_tags(body);
    let (stripped, mut md_hidden) = strip_markdown_comments(body);
    hidden.append(&mut md_hidden);
    (sanitize_text_cow(&stripped).into_owned(), hidden)
}
pub(super) fn extract_page_text(
    body: &str,
    last: &Url,
    kind: &str,
) -> (String, Vec<Url>, Option<&'static str>) {
    let (text, hidden, found) = if kind.contains("html") {
        let (text, hidden) = markdown_with_hidden(body, last);
        (text, hidden, links(body, last))
    } else {
        let (text, hidden) = sanitize_raw_markdown(body);
        (text, hidden, Vec::new())
    };
    let quarantine = quarantine_reason(&text, &hidden);
    (text, found, quarantine)
}
