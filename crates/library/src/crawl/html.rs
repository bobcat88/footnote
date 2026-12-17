use super::urls::links;
use super::{Cow, OnceLock, Url};
use html5ever::tendril::TendrilSink;
use markup5ever::interface::tree_builder::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use markup5ever::{Attribute, QualName};
use std::cell::{Ref, RefCell};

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

enum HtmlNodeData {
    Document,
    Element {
        name: QualName,
        attrs: Vec<Attribute>,
        template_contents: Option<usize>,
    },
    Text(String),
    Other,
}

struct HtmlNode {
    parent: Option<usize>,
    children: Vec<usize>,
    data: HtmlNodeData,
}

struct HtmlSink {
    nodes: RefCell<Vec<HtmlNode>>,
}

impl Default for HtmlSink {
    fn default() -> Self {
        Self {
            nodes: RefCell::new(vec![HtmlNode {
                parent: None,
                children: Vec::new(),
                data: HtmlNodeData::Document,
            }]),
        }
    }
}

impl HtmlSink {
    fn alloc(&self, data: HtmlNodeData) -> usize {
        let mut nodes = self.nodes.borrow_mut();
        let id = nodes.len();
        nodes.push(HtmlNode {
            parent: None,
            children: Vec::new(),
            data,
        });
        id
    }

    fn detach_from_parent(nodes: &mut [HtmlNode], id: usize) {
        if let Some(old_parent) = nodes[id].parent.take() {
            nodes[old_parent].children.retain(|&c| c != id);
        }
    }
}

impl TreeSink for HtmlSink {
    type Handle = usize;
    type Output = Vec<HtmlNode>;
    type ElemName<'a> = Ref<'a, QualName>;

    fn finish(self) -> Self::Output {
        self.nodes.into_inner()
    }

    fn parse_error(&self, _msg: Cow<'static, str>) {}

    fn get_document(&self) -> Self::Handle {
        0
    }

    fn elem_name<'a>(&'a self, target: &'a Self::Handle) -> Self::ElemName<'a> {
        Ref::map(self.nodes.borrow(), |nodes| match &nodes[*target].data {
            HtmlNodeData::Element { name, .. } => name,
            _ => unreachable!("elem_name called on non-element node"),
        })
    }

    fn create_element(
        &self,
        name: QualName,
        attrs: Vec<Attribute>,
        flags: ElementFlags,
    ) -> Self::Handle {
        let template_contents = flags.template.then(|| self.alloc(HtmlNodeData::Document));
        self.alloc(HtmlNodeData::Element {
            name,
            attrs,
            template_contents,
        })
    }

    fn create_comment(&self, _text: html5ever::tendril::StrTendril) -> Self::Handle {
        self.alloc(HtmlNodeData::Other)
    }

    fn create_pi(
        &self,
        _target: html5ever::tendril::StrTendril,
        _data: html5ever::tendril::StrTendril,
    ) -> Self::Handle {
        self.alloc(HtmlNodeData::Other)
    }

    fn append(&self, parent: &Self::Handle, child: NodeOrText<Self::Handle>) {
        let mut nodes = self.nodes.borrow_mut();
        match child {
            NodeOrText::AppendText(text) => {
                if let Some(&last) = nodes[*parent].children.last()
                    && let HtmlNodeData::Text(existing) = &mut nodes[last].data
                {
                    existing.push_str(&text);
                    return;
                }
                let id = nodes.len();
                nodes.push(HtmlNode {
                    parent: Some(*parent),
                    children: Vec::new(),
                    data: HtmlNodeData::Text(text.to_string()),
                });
                nodes[*parent].children.push(id);
            }
            NodeOrText::AppendNode(id) => {
                Self::detach_from_parent(&mut nodes, id);
                nodes[id].parent = Some(*parent);
                nodes[*parent].children.push(id);
            }
        }
    }

    fn append_based_on_parent_node(
        &self,
        element: &Self::Handle,
        prev_element: &Self::Handle,
        child: NodeOrText<Self::Handle>,
    ) {
        let has_parent = self.nodes.borrow()[*element].parent.is_some();
        if has_parent {
            self.append(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(
        &self,
        _name: html5ever::tendril::StrTendril,
        _public_id: html5ever::tendril::StrTendril,
        _system_id: html5ever::tendril::StrTendril,
    ) {
    }

    fn get_template_contents(&self, target: &Self::Handle) -> Self::Handle {
        match &self.nodes.borrow()[*target].data {
            HtmlNodeData::Element {
                template_contents: Some(id),
                ..
            } => *id,
            _ => unreachable!("get_template_contents called on non-template node"),
        }
    }

    fn same_node(&self, x: &Self::Handle, y: &Self::Handle) -> bool {
        x == y
    }

    fn set_quirks_mode(&self, _mode: QuirksMode) {}

    fn append_before_sibling(&self, sibling: &Self::Handle, new_node: NodeOrText<Self::Handle>) {
        let mut nodes = self.nodes.borrow_mut();
        let Some(parent) = nodes[*sibling].parent else {
            return;
        };
        match new_node {
            NodeOrText::AppendText(text) => {
                let Some(idx) = nodes[parent].children.iter().position(|&c| c == *sibling) else {
                    return;
                };
                if idx > 0 {
                    let prev = nodes[parent].children[idx - 1];
                    if let HtmlNodeData::Text(existing) = &mut nodes[prev].data {
                        existing.push_str(&text);
                        return;
                    }
                }
                let id = nodes.len();
                nodes.push(HtmlNode {
                    parent: Some(parent),
                    children: Vec::new(),
                    data: HtmlNodeData::Text(text.to_string()),
                });
                nodes[parent].children.insert(idx, id);
            }
            NodeOrText::AppendNode(id) => {
                Self::detach_from_parent(&mut nodes, id);
                let Some(idx) = nodes[parent].children.iter().position(|&c| c == *sibling) else {
                    return;
                };
                nodes[id].parent = Some(parent);
                nodes[parent].children.insert(idx, id);
            }
        }
    }

    fn add_attrs_if_missing(&self, target: &Self::Handle, attrs: Vec<Attribute>) {
        let mut nodes = self.nodes.borrow_mut();
        if let HtmlNodeData::Element {
            attrs: existing, ..
        } = &mut nodes[*target].data
        {
            for attr in attrs {
                if !existing.iter().any(|a| a.name == attr.name) {
                    existing.push(attr);
                }
            }
        }
    }

    fn remove_from_parent(&self, target: &Self::Handle) {
        let mut nodes = self.nodes.borrow_mut();
        Self::detach_from_parent(&mut nodes, *target);
    }

    fn reparent_children(&self, node: &Self::Handle, new_parent: &Self::Handle) {
        let mut nodes = self.nodes.borrow_mut();
        let children = std::mem::take(&mut nodes[*node].children);
        for &child in &children {
            nodes[child].parent = Some(*new_parent);
        }
        nodes[*new_parent].children.extend(children);
    }
}

fn is_hidden_element(name: &QualName, attrs: &[Attribute]) -> bool {
    if str::eq_ignore_ascii_case(&name.local, "template") {
        return true;
    }
    attrs.iter().any(|attr| {
        let key: &str = &attr.name.local;
        if key.eq_ignore_ascii_case("hidden") {
            true
        } else if key.eq_ignore_ascii_case("aria-hidden") {
            attr.value.trim().eq_ignore_ascii_case("true")
        } else if key.eq_ignore_ascii_case("style") {
            is_hidden_inline_style(&attr.value)
        } else {
            false
        }
    })
}

fn is_main_landmark(name: &QualName, attrs: &[Attribute]) -> bool {
    str::eq_ignore_ascii_case(&name.local, "main")
        || attrs.iter().any(|attr| {
            str::eq_ignore_ascii_case(&attr.name.local, "role")
                && attr.value.trim().eq_ignore_ascii_case("main")
        })
}

fn collect_node_text(nodes: &[HtmlNode], id: usize, buf: &mut String) {
    match &nodes[id].data {
        HtmlNodeData::Text(text) => buf.push_str(text),
        HtmlNodeData::Element {
            template_contents, ..
        } => {
            if let Some(tc) = template_contents {
                collect_node_text(nodes, *tc, buf);
            }
            for &child in &nodes[id].children {
                collect_node_text(nodes, child, buf);
            }
        }
        HtmlNodeData::Document => {
            for &child in &nodes[id].children {
                collect_node_text(nodes, child, buf);
            }
        }
        HtmlNodeData::Other => {}
    }
}

fn walk_hidden_and_main(
    nodes: &[HtmlNode],
    id: usize,
    in_hidden: bool,
    hidden: &mut Vec<String>,
    first_main: &mut Option<usize>,
    text_buf: &mut String,
) {
    match &nodes[id].data {
        HtmlNodeData::Document => {
            for &child in &nodes[id].children {
                walk_hidden_and_main(nodes, child, in_hidden, hidden, first_main, text_buf);
            }
        }
        HtmlNodeData::Element {
            name,
            attrs,
            template_contents,
        } => {
            let hidden_here = is_hidden_element(name, attrs);
            if hidden_here {
                text_buf.clear();
                collect_node_text(nodes, id, text_buf);
                let trimmed = text_buf.trim();
                if !trimmed.is_empty() {
                    hidden.push(trimmed.to_string());
                }
            } else if !in_hidden && first_main.is_none() && is_main_landmark(name, attrs) {
                *first_main = Some(id);
            }
            let child_hidden = in_hidden || hidden_here;
            if let Some(tc) = template_contents {
                walk_hidden_and_main(nodes, *tc, child_hidden, hidden, first_main, text_buf);
            }
            for &child in &nodes[id].children {
                walk_hidden_and_main(nodes, child, child_hidden, hidden, first_main, text_buf);
            }
        }
        HtmlNodeData::Text(_) | HtmlNodeData::Other => {}
    }
}

fn is_void_html_element(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "source"
            | "track"
            | "wbr"
    )
}

fn is_raw_text_element(name: &str) -> bool {
    matches!(name, "script" | "style" | "textarea" | "title")
}

fn push_escaped_text(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

fn push_escaped_attr(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
}

fn serialize_clean_html(nodes: &[HtmlNode], id: usize, raw_text: bool, out: &mut String) {
    match &nodes[id].data {
        HtmlNodeData::Document => {
            for &child in &nodes[id].children {
                serialize_clean_html(nodes, child, false, out);
            }
        }
        HtmlNodeData::Element { name, attrs, .. } => {
            if is_hidden_element(name, attrs) {
                return;
            }
            let tag: &str = &name.local;
            out.push('<');
            out.push_str(tag);
            for attr in attrs {
                out.push(' ');
                out.push_str(&attr.name.local);
                out.push_str("=\"");
                push_escaped_attr(out, &attr.value);
                out.push('"');
            }
            out.push('>');
            if !is_void_html_element(tag) {
                let child_raw = is_raw_text_element(tag);
                for &child in &nodes[id].children {
                    serialize_clean_html(nodes, child, child_raw, out);
                }
                out.push_str("</");
                out.push_str(tag);
                out.push('>');
            }
        }
        HtmlNodeData::Text(text) => {
            if raw_text {
                out.push_str(text);
            } else {
                push_escaped_text(out, text);
            }
        }
        HtmlNodeData::Other => {}
    }
}

/// Remove HTML comments, `<template>`, `[hidden]`, `[aria-hidden="true"]`, and CSS-hidden elements, and
/// isolate the page's main landmark (`main, [role=main]`) in one DOM parse, returning
/// `(selected_clean_html, extracted_hidden_segments)`.
pub(super) fn strip_hidden_html(html: &str) -> (String, Vec<String>) {
    let (pre_cleaned, mut hidden) = strip_html_comments_and_templates(html);
    let nodes = html5ever::parse_document(HtmlSink::default(), Default::default())
        .one(pre_cleaned.as_str());
    let mut first_main = None;
    let mut text_buf = String::new();
    walk_hidden_and_main(
        &nodes,
        0,
        false,
        &mut hidden,
        &mut first_main,
        &mut text_buf,
    );
    let source = if let Some(main_id) = first_main {
        let mut main_html = String::new();
        serialize_clean_html(&nodes, main_id, false, &mut main_html);
        if main_html.len() > 100 {
            main_html
        } else {
            let mut doc_html = String::with_capacity(pre_cleaned.len());
            serialize_clean_html(&nodes, 0, false, &mut doc_html);
            doc_html
        }
    } else {
        let mut doc_html = String::with_capacity(pre_cleaned.len());
        serialize_clean_html(&nodes, 0, false, &mut doc_html);
        doc_html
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

fn sanitize_cow_to_owned(s: Cow<'_, str>) -> String {
    match sanitize_text_cow(&s) {
        Cow::Borrowed(_) => s.into_owned(),
        Cow::Owned(clean) => clean,
    }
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
    let (stripped, mut md_hidden) = strip_markdown_comments(&md);
    hidden.append(&mut md_hidden);
    let owned = match stripped {
        Cow::Borrowed(_) => md,
        Cow::Owned(s) => s,
    };
    let clean_md = sanitize_cow_to_owned(Cow::Owned(owned));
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
    (sanitize_cow_to_owned(stripped), hidden)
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
