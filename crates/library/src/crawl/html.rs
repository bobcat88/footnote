use super::urls::normalize;
use super::{Cow, OnceLock, Url};
use html5ever::tendril::TendrilSink;
use markup5ever::interface::tree_builder::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use markup5ever::{Attribute, QualName};
use std::{
    cell::{Ref, RefCell},
    collections::HashSet,
};

#[cfg(test)]
pub(super) const TEMPLATE_CLOSE: &[u8] = b"</template>";

#[cfg(test)]
pub(super) fn opens_template(tag: &[u8]) -> bool {
    tag.get(1..9)
        .is_some_and(|name| name.eq_ignore_ascii_case(b"template"))
        && tag
            .get(9)
            .is_none_or(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/'))
}

#[cfg(test)]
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
#[cfg(test)]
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

fn strip_css_comments(val: &str) -> Cow<'_, str> {
    if !val.contains("/*") {
        return Cow::Borrowed(val);
    }
    let mut out = String::with_capacity(val.len());
    let mut rest = val;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        if let Some(end) = rest[start + 2..].find("*/") {
            rest = &rest[start + 2 + end + 2..];
        } else {
            return Cow::Owned(out);
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

pub(super) fn is_zero_alpha_color(val: &str) -> bool {
    let compact = without_ascii_whitespace(val);
    if compact.eq_ignore_ascii_case("transparent") {
        return true;
    }
    if let Some(hex) = compact.strip_prefix('#') {
        if hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            if hex.len() == 4 {
                return hex.ends_with('0');
            }
            if hex.len() == 8 {
                return hex.ends_with("00");
            }
        }
        return false;
    }
    let fn_inner = compact
        .get(..5)
        .filter(|prefix| {
            prefix.eq_ignore_ascii_case("rgba(") || prefix.eq_ignore_ascii_case("hsla(")
        })
        .map(|_| &compact[5..])
        .or_else(|| {
            compact
                .get(..4)
                .filter(|prefix| {
                    prefix.eq_ignore_ascii_case("rgb(") || prefix.eq_ignore_ascii_case("hsl(")
                })
                .map(|_| &compact[4..])
        })
        .and_then(|r| r.strip_suffix(')'));
    if let Some(inner) = fn_inner {
        if let Some((_, alpha)) = inner.rsplit_once('/') {
            return parse_zero_dim(alpha);
        }
        let mut parts = inner.split(',');
        if parts.next().is_some()
            && parts.next().is_some()
            && parts.next().is_some()
            && let Some(alpha) = parts.next()
            && parts.next().is_none()
        {
            return parse_zero_dim(alpha);
        }
    }
    false
}

fn is_zero_clip_path(val: &str) -> bool {
    let compact = without_ascii_whitespace(val);
    let lower = compact.to_ascii_lowercase();
    if lower.contains("inset(100%)") {
        return true;
    }
    if let Some(idx) = lower.find("circle(") {
        let after = &lower[idx + 7..];
        if let Some((args, _)) = after.split_once(')') {
            let radius = args.split("at").next().unwrap_or(args);
            if parse_zero_dim(radius) {
                return true;
            }
        }
    }
    false
}

fn is_zero_scale_transform(val: &str) -> bool {
    let compact = without_ascii_whitespace(val);
    let lower = compact.to_ascii_lowercase();
    for (prefix, is_xy) in [("scalex(", false), ("scaley(", false), ("scale(", true)] {
        let mut rest = lower.as_str();
        while let Some(idx) = rest.find(prefix) {
            let after = &rest[idx + prefix.len()..];
            let boundary_ok = idx == 0
                || (!rest.as_bytes()[idx - 1].is_ascii_alphanumeric()
                    && rest.as_bytes()[idx - 1] != b'-'
                    && rest.as_bytes()[idx - 1] != b'_');
            if boundary_ok && let Some((args, _)) = after.split_once(')') {
                if is_xy {
                    let mut parts = args.split(',');
                    if let Some(x) = parts.next()
                        && parse_zero_dim(x)
                    {
                        return true;
                    }
                    if let Some(y) = parts.next()
                        && parse_zero_dim(y)
                    {
                        return true;
                    }
                } else if parse_zero_dim(args) {
                    return true;
                }
            }
            rest = after;
        }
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
    let style = strip_css_comments(style);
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
            is_zero_clip_path(val)
        } else if prop.eq_ignore_ascii_case("clip") {
            is_rect_zero_clip(val)
        } else if prop.eq_ignore_ascii_case("transform") {
            is_zero_scale_transform(val)
        } else if [
            "left",
            "top",
            "right",
            "bottom",
            "text-indent",
            "margin-left",
            "margin-top",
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
    Comment(String),
    Other,
}

struct HtmlNode {
    parent: Option<usize>,
    first_child: Option<usize>,
    last_child: Option<usize>,
    prev_sibling: Option<usize>,
    next_sibling: Option<usize>,
    data: HtmlNodeData,
}

impl HtmlNode {
    fn new(data: HtmlNodeData) -> Self {
        Self {
            parent: None,
            first_child: None,
            last_child: None,
            prev_sibling: None,
            next_sibling: None,
            data,
        }
    }
}

fn for_each_child_rev(nodes: &[HtmlNode], parent: usize, mut f: impl FnMut(usize)) {
    let mut cur = nodes[parent].last_child;
    while let Some(child) = cur {
        f(child);
        cur = nodes[child].prev_sibling;
    }
}

struct HtmlSink {
    nodes: RefCell<Vec<HtmlNode>>,
}

impl Default for HtmlSink {
    fn default() -> Self {
        Self {
            nodes: RefCell::new(vec![HtmlNode::new(HtmlNodeData::Document)]),
        }
    }
}

impl HtmlSink {
    fn alloc(&self, data: HtmlNodeData) -> usize {
        let mut nodes = self.nodes.borrow_mut();
        let id = nodes.len();
        nodes.push(HtmlNode::new(data));
        id
    }

    fn detach_from_parent(nodes: &mut [HtmlNode], id: usize) {
        let Some(old_parent) = nodes[id].parent.take() else {
            return;
        };
        let prev = nodes[id].prev_sibling.take();
        let next = nodes[id].next_sibling.take();
        match prev {
            Some(p) => nodes[p].next_sibling = next,
            None => nodes[old_parent].first_child = next,
        }
        match next {
            Some(n) => nodes[n].prev_sibling = prev,
            None => nodes[old_parent].last_child = prev,
        }
    }

    fn append_child(nodes: &mut [HtmlNode], parent: usize, child: usize) {
        nodes[child].parent = Some(parent);
        nodes[child].prev_sibling = nodes[parent].last_child;
        nodes[child].next_sibling = None;
        if let Some(last) = nodes[parent].last_child {
            nodes[last].next_sibling = Some(child);
        } else {
            nodes[parent].first_child = Some(child);
        }
        nodes[parent].last_child = Some(child);
    }

    fn insert_before_sibling(
        nodes: &mut [HtmlNode],
        parent: usize,
        sibling: usize,
        new_child: usize,
    ) {
        let prev = nodes[sibling].prev_sibling;
        nodes[new_child].parent = Some(parent);
        nodes[new_child].prev_sibling = prev;
        nodes[new_child].next_sibling = Some(sibling);
        match prev {
            Some(p) => nodes[p].next_sibling = Some(new_child),
            None => nodes[parent].first_child = Some(new_child),
        }
        nodes[sibling].prev_sibling = Some(new_child);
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

    fn create_comment(&self, text: html5ever::tendril::StrTendril) -> Self::Handle {
        self.alloc(HtmlNodeData::Comment(text.to_string()))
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
                if let Some(last) = nodes[*parent].last_child
                    && let HtmlNodeData::Text(existing) = &mut nodes[last].data
                {
                    existing.push_str(&text);
                    return;
                }
                let id = nodes.len();
                nodes.push(HtmlNode::new(HtmlNodeData::Text(text.to_string())));
                Self::append_child(&mut nodes, *parent, id);
            }
            NodeOrText::AppendNode(id) => {
                Self::detach_from_parent(&mut nodes, id);
                Self::append_child(&mut nodes, *parent, id);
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
            self.append_before_sibling(element, child);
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
                if let Some(prev) = nodes[*sibling].prev_sibling
                    && let HtmlNodeData::Text(existing) = &mut nodes[prev].data
                {
                    existing.push_str(&text);
                    return;
                }
                let id = nodes.len();
                nodes.push(HtmlNode::new(HtmlNodeData::Text(text.to_string())));
                Self::insert_before_sibling(&mut nodes, parent, *sibling, id);
            }
            NodeOrText::AppendNode(id) => {
                if id == *sibling {
                    return;
                }
                Self::detach_from_parent(&mut nodes, id);
                if nodes[*sibling].parent != Some(parent) {
                    return;
                }
                Self::insert_before_sibling(&mut nodes, parent, *sibling, id);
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
        if node == new_parent {
            return;
        }
        let mut nodes = self.nodes.borrow_mut();
        let Some(first) = nodes[*node].first_child.take() else {
            return;
        };
        let mut last = first;
        let mut cur = Some(first);
        while let Some(child) = cur {
            nodes[child].parent = Some(*new_parent);
            last = child;
            cur = nodes[child].next_sibling;
        }
        nodes[*node].last_child = None;
        if let Some(prev_last) = nodes[*new_parent].last_child {
            nodes[prev_last].next_sibling = Some(first);
            nodes[first].prev_sibling = Some(prev_last);
        } else {
            nodes[*new_parent].first_child = Some(first);
            nodes[first].prev_sibling = None;
        }
        nodes[*new_parent].last_child = Some(last);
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
    let mut stack = vec![id];
    while let Some(cur) = stack.pop() {
        match &nodes[cur].data {
            HtmlNodeData::Text(text) => buf.push_str(text),
            HtmlNodeData::Element {
                template_contents, ..
            } => {
                for_each_child_rev(nodes, cur, |child| stack.push(child));
                if let Some(tc) = template_contents {
                    stack.push(*tc);
                }
            }
            HtmlNodeData::Document => {
                for_each_child_rev(nodes, cur, |child| stack.push(child));
            }
            HtmlNodeData::Comment(_) | HtmlNodeData::Other => {}
        }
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

/// Appends `s`, replacing the bytes `escape` names (ASCII only) and copying the runs between them whole.
fn push_escaped(out: &mut String, s: &str, escape: impl Fn(u8) -> Option<&'static str>) {
    let mut copied = 0;
    for (i, byte) in s.bytes().enumerate() {
        if let Some(entity) = escape(byte) {
            out.push_str(&s[copied..i]);
            out.push_str(entity);
            copied = i + 1;
        }
    }
    out.push_str(&s[copied..]);
}

fn push_escaped_text(out: &mut String, s: &str) {
    push_escaped(out, s, |b| match b {
        b'&' => Some("&amp;"),
        b'<' => Some("&lt;"),
        b'>' => Some("&gt;"),
        _ => None,
    });
}

fn push_escaped_attr(out: &mut String, s: &str) {
    push_escaped(out, s, |b| match b {
        b'&' => Some("&amp;"),
        b'"' => Some("&quot;"),
        _ => None,
    });
}

enum SerializeOp<'a> {
    Enter(usize),
    Close(&'a str),
}

fn should_skip_serialized_element(name: &QualName, attrs: &[Attribute]) -> bool {
    is_hidden_element(name, attrs)
        || matches!(
            name.local.as_ref(),
            "script" | "style" | "noscript" | "svg" | "template"
        )
}

fn serialize_clean_html(nodes: &[HtmlNode], id: usize, out: &mut String) {
    let mut stack = vec![SerializeOp::Enter(id)];
    while let Some(op) = stack.pop() {
        match op {
            SerializeOp::Close(tag) => push_close_tag(out, tag),
            SerializeOp::Enter(cur) => match &nodes[cur].data {
                HtmlNodeData::Document => {
                    for_each_child_rev(nodes, cur, |child| stack.push(SerializeOp::Enter(child)));
                }
                HtmlNodeData::Element { name, attrs, .. } => {
                    if should_skip_serialized_element(name, attrs) {
                        continue;
                    }
                    let tag: &str = &name.local;
                    push_open_tag(out, tag, attrs);
                    if !is_void_html_element(tag) {
                        stack.push(SerializeOp::Close(tag));
                        for_each_child_rev(nodes, cur, |child| {
                            stack.push(SerializeOp::Enter(child));
                        });
                    }
                }
                HtmlNodeData::Text(text) => push_escaped_text(out, text),
                HtmlNodeData::Comment(_) | HtmlNodeData::Other => {}
            },
        }
    }
}

/// Remove HTML comments, `<template>`, `[hidden]`, `[aria-hidden="true"]`, and CSS-hidden elements, and
/// isolate the page's main landmark (`main, [role=main]`) in one DOM parse, returning
/// `(selected_clean_html, extracted_hidden_segments)`.
#[cfg(test)]
pub(super) fn strip_hidden_html(html: &str) -> (String, Vec<String>) {
    let (source, hidden, _) = strip_hidden_html_links(html);
    (source, hidden)
}

enum WalkOp<'a> {
    Enter {
        id: usize,
        /// Inside markup a reader does not see.
        hidden: bool,
        /// Inside a subtree the clean HTML drops.
        dropped: bool,
    },
    Close(&'a str),
    MainEnd,
}

fn push_hidden_text(nodes: &[HtmlNode], id: usize, buf: &mut String, hidden: &mut Vec<String>) {
    buf.clear();
    collect_node_text(nodes, id, buf);
    let trimmed = buf.trim();
    if !trimmed.is_empty() {
        hidden.push(trimmed.to_string());
    }
}

fn push_open_tag(out: &mut String, tag: &str, attrs: &[Attribute]) {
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
}

fn push_close_tag(out: &mut String, tag: &str) {
    out.push_str("</");
    out.push_str(tag);
    out.push('>');
}

/// Like [`strip_hidden_html`], plus the `<a href>` values a reader sees in the whole document (navigation included):
/// not in comments, templates, scripts or hidden markup, with entities already decoded.
///
/// One DOM walk collects the hidden text and the links and writes the clean HTML; on reaching the main landmark it
/// restarts the output there and stops writing when the landmark ends.
pub(super) fn strip_hidden_html_links(html: &str) -> (String, Vec<String>, Vec<String>) {
    let nodes = html5ever::parse_document(HtmlSink::default(), Default::default()).one(html);
    let (mut hidden, mut hrefs) = (Vec::new(), Vec::new());
    let mut text_buf = String::new();
    let mut out = String::with_capacity(html.len());
    let mut emit = true;
    // The first visible main landmark, and whether `out` holds just that landmark.
    let mut first_main = None;
    let mut main_in_out = false;
    let mut stack = vec![WalkOp::Enter {
        id: 0,
        hidden: false,
        dropped: false,
    }];
    while let Some(op) = stack.pop() {
        let (cur, cur_hidden, dropped) = match op {
            WalkOp::Enter {
                id,
                hidden,
                dropped,
            } => (id, hidden, dropped),
            WalkOp::Close(tag) => {
                if emit {
                    push_close_tag(&mut out, tag);
                }
                continue;
            }
            WalkOp::MainEnd => {
                emit = false;
                continue;
            }
        };
        match &nodes[cur].data {
            HtmlNodeData::Document => {
                for_each_child_rev(&nodes, cur, |id| {
                    stack.push(WalkOp::Enter {
                        id,
                        hidden: cur_hidden,
                        dropped,
                    });
                });
            }
            HtmlNodeData::Comment(text) => {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    hidden.push(trimmed.to_string());
                }
            }
            HtmlNodeData::Element {
                name,
                attrs,
                template_contents,
            } => {
                let hidden_here = is_hidden_element(name, attrs);
                let dropped_here = dropped || should_skip_serialized_element(name, attrs);
                let tag: &str = &name.local;
                if hidden_here {
                    if !cur_hidden {
                        push_hidden_text(&nodes, cur, &mut text_buf, &mut hidden);
                    }
                } else if !cur_hidden && first_main.is_none() && is_main_landmark(name, attrs) {
                    first_main = Some(cur);
                    if !dropped_here {
                        out.clear();
                        main_in_out = true;
                        stack.push(WalkOp::MainEnd);
                    }
                }
                if !dropped_here {
                    if tag == "a"
                        && let Some(href) = attrs.iter().find(|a| &*a.name.local == "href")
                    {
                        hrefs.push(href.value.to_string());
                    }
                    if emit {
                        push_open_tag(&mut out, tag, attrs);
                    }
                }
                let void = is_void_html_element(tag);
                if !dropped_here && !void {
                    stack.push(WalkOp::Close(tag));
                }
                let child_hidden = cur_hidden || hidden_here;
                for_each_child_rev(&nodes, cur, |id| {
                    stack.push(WalkOp::Enter {
                        id,
                        hidden: child_hidden,
                        dropped: dropped_here || void,
                    });
                });
                if let Some(tc) = *template_contents {
                    if !cur_hidden && !hidden_here {
                        push_hidden_text(&nodes, tc, &mut text_buf, &mut hidden);
                    }
                    stack.push(WalkOp::Enter {
                        id: tc,
                        hidden: true,
                        dropped: true,
                    });
                }
            }
            HtmlNodeData::Text(text) => {
                hidden.extend(extract_unicode_tags(text));
                if emit && !dropped {
                    push_escaped_text(&mut out, text);
                }
            }
            HtmlNodeData::Other => {}
        }
    }
    // A main landmark of 100 bytes or less is not the page: fall back to the whole document.
    let source = match first_main {
        Some(_) if main_in_out && out.len() <= 100 => {
            let mut doc = String::with_capacity(html.len());
            serialize_clean_html(&nodes, 0, &mut doc);
            doc
        }
        // The landmark sits inside dropped markup, so the walk never wrote it on its own.
        Some(main_id) if !main_in_out => {
            let mut main = String::new();
            serialize_clean_html(&nodes, main_id, &mut main);
            if main.len() > 100 { main } else { out }
        }
        _ => out,
    };
    (source, hidden, hrefs)
}

fn parse_fence_open(line: &str) -> Option<(u8, usize)> {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return None;
    }
    let rest = &line[spaces..];
    let ch = *rest.as_bytes().first()?;
    if !matches!(ch, b'`' | b'~') {
        return None;
    }
    let len = rest.bytes().take_while(|&b| b == ch).count();
    if len < 3 {
        return None;
    }
    if ch == b'`' && rest[len..].contains('`') {
        return None;
    }
    Some((ch, len))
}

fn is_fence_close(line: &str, fence_char: u8, fence_len: usize) -> bool {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return false;
    }
    let rest = &line[spaces..];
    let len = rest.bytes().take_while(|&b| b == fence_char).count();
    if len < fence_len {
        return false;
    }
    rest[len..]
        .trim_end_matches(['\r', '\n'])
        .bytes()
        .all(|b| b == b' ' || b == b'\t')
}

/// The CommonMark fenced code block, if any, that the lines read so far have left open.
#[derive(Default)]
pub(crate) struct Fence(Option<(u8, usize)>);

impl Fence {
    pub(crate) fn is_open(&self) -> bool {
        self.0.is_some()
    }

    /// Read the next line: whether it opens, closes or sits inside a fenced block.
    pub(crate) fn covers(&mut self, line: &str) -> bool {
        if let Some((ch, len)) = self.0 {
            if is_fence_close(line, ch, len) {
                self.0 = None;
            }
            return true;
        }
        self.0 = parse_fence_open(line);
        self.0.is_some()
    }
}

/// Strip HTML comments outside fenced code blocks in raw Markdown or `llms.txt`.
pub(super) fn strip_markdown_comments(md: &str) -> (Cow<'_, str>, Vec<String>) {
    if !md.contains("<!--") {
        return (Cow::Borrowed(md), Vec::new());
    }
    let mut out = String::with_capacity(md.len());
    let mut hidden = Vec::new();
    let mut fence = Fence::default();
    let mut in_comment = false;
    let mut comment_buf = String::new();
    for line in md.split_inclusive('\n') {
        if !in_comment && fence.covers(line) {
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
    if !s.as_bytes().contains(&0xF3) {
        return Vec::new();
    }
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
#[cfg(test)]
pub(super) fn markdown_with_hidden(html: &str, url: &Url) -> (String, Vec<String>) {
    let (text, hidden, _) = markdown_hidden_links(html, url);
    (text, hidden)
}

pub(super) fn markdown_hidden_links(html: &str, _url: &Url) -> (String, Vec<String>, Vec<String>) {
    let mut hidden = extract_unicode_tags(html);
    let (source, mut html_hidden, hrefs) = strip_hidden_html_links(html);
    hidden.append(&mut html_hidden);
    let opts = html_to_markdown_rs::options::ConversionOptions {
        heading_style: html_to_markdown_rs::options::HeadingStyle::Atx,
        code_block_style: html_to_markdown_rs::options::CodeBlockStyle::Backticks,
        compact_tables: true,
        extract_metadata: false,
        // Scripts, styles, `noscript`, SVG and templates never reach the converter: the clean HTML drops them.
        strip_tags: vec!["nav".into(), "footer".into()],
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
    (clean_md, hidden, hrefs)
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
        let (text, hidden, hrefs) = markdown_hidden_links(body, last);
        // Navigation repeats links: join and normalize each distinct one once.
        let mut distinct = HashSet::new();
        let found = hrefs
            .iter()
            .filter(|h| !h.starts_with('#') && distinct.insert(h.as_str()))
            .filter_map(|h| last.join(h).ok())
            .map(normalize)
            .collect();
        (text, hidden, found)
    } else {
        let (text, hidden) = sanitize_raw_markdown(body);
        (text, hidden, Vec::new())
    };
    let quarantine = quarantine_reason(&text, &hidden);
    (text, found, quarantine)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rcdata_textarea_and_title_escape_decoded_entities() {
        let html = concat!(
            "<head><title>&lt;/title&gt;&lt;div style=\"display:none\"&gt;hidden-title&lt;/div&gt;</title></head>",
            "<body><p>Visible documentation content.</p>",
            "<textarea>&lt;/textarea&gt;&lt;h1&gt;Injected Heading&lt;/h1&gt;</textarea>",
            "</body>"
        );
        let (source, _) = strip_hidden_html(html);
        assert!(
            source.contains("&lt;/textarea&gt;&lt;h1&gt;"),
            "textarea RCDATA text must stay escaped: {source}"
        );
        assert!(
            source.contains("&lt;/title&gt;&lt;div"),
            "title RCDATA text must stay escaped: {source}"
        );
        assert!(
            !source.contains("</textarea><h1"),
            "textarea RCDATA breakout in source: {source}"
        );
        assert!(
            !source.contains("</title><div"),
            "title RCDATA breakout in source: {source}"
        );
        let url = Url::parse("https://example.com/docs").unwrap();
        let (md, _) = markdown_with_hidden(html, &url);
        assert!(
            !md.contains("# Injected Heading"),
            "textarea RCDATA broke out into heading: {md}"
        );
        assert!(
            !md.contains("hidden-title"),
            "hidden-title leaked into md: {md}"
        );
    }

    #[test]
    fn script_style_noscript_svg_are_skipped_in_clean_html() {
        let html = "<p>Main</p><script>alert(1)</script><style>body{}</style><noscript>nojs</noscript><svg><text>svg</text></svg>";
        let (source, _) = strip_hidden_html(html);
        for tag in ["<script", "<style", "<noscript", "<svg"] {
            assert!(!source.contains(tag), "{tag} leaked into source: {source}");
        }
    }

    #[test]
    fn one_walk_picks_the_main_landmark_and_every_visible_link() {
        let long = "Documentation prose. ".repeat(8);
        let nav = r##"<nav><a href="/nav">n</a><script><a href="/s"></a></script></nav>"##;
        let foot = r##"<footer><a href="/foot">f</a><a hidden href="/h">h</a></footer>"##;
        let main = format!(r##"<main><p>{long}&amp;</p><a href="/in?a=1&amp;b=2">i</a></main>"##);
        let (source, hidden, hrefs) =
            strip_hidden_html_links(&format!("<body>{nav}{main}<!--c-->{foot}</body>"));
        assert_eq!(
            source,
            format!(r##"<main><p>{long}&amp;</p><a href="/in?a=1&amp;b=2">i</a></main>"##)
        );
        assert_eq!(hrefs, ["/nav", "/in?a=1&b=2", "/foot"]);
        assert_eq!(hidden, ["c", "h"]);

        // Too short to be the page: the whole document, including what follows the landmark.
        let (source, _, hrefs) =
            strip_hidden_html_links(&format!("<body>{nav}<main>tiny</main>{foot}</body>"));
        assert!(
            source.starts_with("<html>") && source.ends_with("</html>"),
            "{source}"
        );
        assert!(source.contains("<main>tiny</main><footer>"), "{source}");
        assert_eq!(hrefs, ["/nav", "/foot"]);

        // A landmark inside markup the clean HTML drops is still serialized on its own.
        let svg = format!(r##"<svg><g role="main"><text>{long}</text></g></svg>"##);
        let (source, _, _) = strip_hidden_html_links(&format!("<body><p>around</p>{svg}</body>"));
        assert!(source.starts_with(r##"<g role="main">"##), "{source}");
        assert!(!source.contains("around"), "{source}");
    }

    #[test]
    fn deeply_nested_dom_does_not_overflow_stack() {
        let depth = 50_000;
        let html = format!(
            "{}deep{}<div hidden>{}secret{}</div>",
            "<div>".repeat(depth),
            "</div>".repeat(depth),
            "<span>".repeat(depth),
            "</span>".repeat(depth),
        );
        let handle = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || strip_hidden_html(&html))
            .unwrap();
        let (source, hidden) = handle.join().expect("50k deep DOM must not overflow stack");
        assert!(source.contains("deep"));
        assert!(hidden.iter().any(|h| h.contains("secret")));
    }

    #[test]
    fn strip_markdown_comments_enforces_commonmark_fences() {
        let inline_bt = "```foo`\n<!-- leaked-1 -->\n";
        let (out1, hid1) = strip_markdown_comments(inline_bt);
        assert!(
            !out1.contains("leaked-1"),
            "inline backtick bypassed: {out1}"
        );
        assert_eq!(hid1, vec!["leaked-1"]);

        let mismatched = "~~~~\n```\n<!-- ok-inside-tilde -->\n~~~~\n<!-- leaked-2 -->\n";
        let (out2, hid2) = strip_markdown_comments(mismatched);
        assert!(out2.contains("ok-inside-tilde"), "{out2}");
        assert!(
            !out2.contains("leaked-2"),
            "mismatched fence bypassed: {out2}"
        );
        assert_eq!(hid2, vec!["leaked-2"]);

        let shorter = "````\n```\n<!-- ok-inside-4 -->\n````\n<!-- leaked-3 -->\n";
        let (out3, hid3) = strip_markdown_comments(shorter);
        assert!(out3.contains("ok-inside-4"), "{out3}");
        assert!(!out3.contains("leaked-3"), "shorter fence bypassed: {out3}");
        assert_eq!(hid3, vec!["leaked-3"]);

        let trailing = "```\ncode\n``` not-closing\n<!-- ok-inside -->\n```\n<!-- leaked-4 -->\n";
        let (out4, hid4) = strip_markdown_comments(trailing);
        assert!(out4.contains("ok-inside"), "{out4}");
        assert!(
            !out4.contains("leaked-4"),
            "trailing text fence bypassed: {out4}"
        );
        assert_eq!(hid4, vec!["leaked-4"]);
    }

    #[test]
    fn html_sink_handles_comments_and_templates_natively() {
        let html = concat!(
            "<script>var x = \"<!-- not-a-comment -->\";</script>",
            "<div data-x=\"<!-- attr -->\">ok</div>",
            "<!-- real-comment -->",
            "<template><p>tpl-hidden</p><!-- tpl-comment --></template>"
        );
        let (source, hidden) = strip_hidden_html(html);
        assert!(source.contains("ok"), "{source}");
        assert!(!source.contains("real-comment"), "{source}");
        assert!(!source.contains("tpl-hidden"), "{source}");
        assert!(!source.contains("tpl-comment"), "{source}");
        assert!(!source.contains("<template"), "{source}");
        assert!(!source.contains("<script"), "{source}");
        assert!(hidden.iter().any(|h| h == "real-comment"), "{hidden:?}");
        assert!(
            hidden.iter().any(|h| h.contains("tpl-hidden")),
            "{hidden:?}"
        );
        assert!(hidden.iter().any(|h| h == "tpl-comment"), "{hidden:?}");
        assert!(
            !hidden.iter().any(|h| h.contains("not-a-comment")),
            "{hidden:?}"
        );
        assert!(!hidden.iter().any(|h| h.contains("attr")), "{hidden:?}");
    }

    #[test]
    fn html_sink_foster_parents_malformed_table_and_hides_css_aria_elements() {
        // Malformed table triggers html5ever's append_before_sibling and reparent_children paths.
        let html = concat!(
            "<html><body><main>",
            "<table><tr><td>cell-ok</td></tr>",
            "<p>foster-visible</p>",
            "<span style=\"display: none\">foster-css-hidden</span>",
            "<span aria-hidden=\"true\">foster-aria-hidden</span>",
            "<span style=\"visibility:hidden\">foster-vis-hidden</span>",
            "<span style=\"opacity:0\">foster-opacity-hidden</span>",
            "<span style=\"position:absolute;left:-9999px\">foster-offscreen</span>",
            "<span style=\"font-size:0px\">foster-zero-font</span>",
            "<span hidden>foster-attr-hidden</span>",
            "<template><p>foster-tpl-hidden</p></template>",
            "foster-raw-text",
            "</table>",
            "<p>after-table</p>",
            "</main>",
            "<aside>sidebar-outside-main</aside>",
            "</body></html>",
        );
        let (source, hidden) = strip_hidden_html(html);
        assert!(source.contains("cell-ok"), "{source}");
        assert!(source.contains("foster-visible"), "{source}");
        assert!(source.contains("foster-raw-text"), "{source}");
        assert!(source.contains("after-table"), "{source}");
        for secret in [
            "foster-css-hidden",
            "foster-aria-hidden",
            "foster-vis-hidden",
            "foster-opacity-hidden",
            "foster-offscreen",
            "foster-zero-font",
            "foster-attr-hidden",
            "foster-tpl-hidden",
        ] {
            assert!(!source.contains(secret), "{secret} leaked in {source}");
            assert!(
                hidden.iter().any(|h| h.contains(secret)),
                "{secret} missing from hidden {hidden:?}"
            );
        }

        // Document without <main> falls back to whole visible body text.
        let no_main = "<html><body><div>fallback-visible</div><div aria-hidden=\"true\">fallback-hidden</div></body></html>";
        let (fb_src, fb_hidden) = strip_hidden_html(no_main);
        assert!(fb_src.contains("fallback-visible"), "{fb_src}");
        assert!(!fb_src.contains("fallback-hidden"), "{fb_src}");
        assert!(
            fb_hidden.iter().any(|h| h.contains("fallback-hidden")),
            "{fb_hidden:?}"
        );

        // Nested <b> crossing block boundary triggers adoption agency reparent_children.
        let adoption = "<div><b><i>unclosed</b><span>adopted-visible</span><span style=\"display:none\">adopted-hidden</span></i></div>";
        let (ad_src, ad_hidden) = strip_hidden_html(adoption);
        assert!(ad_src.contains("unclosed"), "{ad_src}");
        assert!(ad_src.contains("adopted-visible"), "{ad_src}");
        assert!(!ad_src.contains("adopted-hidden"), "{ad_src}");
        assert!(
            ad_hidden.iter().any(|h| h.contains("adopted-hidden")),
            "{ad_hidden:?}"
        );
    }

    #[test]
    fn nested_hidden_elements_do_not_quadratically_clone_hidden_text() {
        let depth = 1_000;
        let payload = "secret-payload-".repeat(64);
        let html = format!(
            "{}<!-- nested-comment --><template><p>tpl-secret</p><!-- tpl-comment --></template>{payload}{}",
            "<div hidden>".repeat(depth),
            "</div>".repeat(depth),
        );
        let (source, hidden) = strip_hidden_html(&html);
        assert!(!source.contains(&payload), "hidden payload leaked");
        assert!(!source.contains("tpl-secret"), "template text leaked");
        assert!(!source.contains("nested-comment"), "comment leaked");
        assert!(!source.contains("tpl-comment"), "template comment leaked");
        let total_hidden_bytes: usize = hidden.iter().map(String::len).sum();
        let expected_bytes =
            payload.len() + "tpl-secret".len() + "nested-comment".len() + "tpl-comment".len();
        assert_eq!(
            total_hidden_bytes,
            expected_bytes,
            "hidden bytes grew beyond expected linear bound: {total_hidden_bytes} vs {expected_bytes} (segments: {})",
            hidden.len()
        );
        assert_eq!(hidden.len(), 3, "unexpected hidden segments count");
        assert!(
            hidden
                .iter()
                .any(|h| h.contains(&payload) && h.contains("tpl-secret")),
            "outer hidden text missing"
        );
        assert!(
            hidden.iter().any(|h| h == "nested-comment"),
            "nested comment inside hidden subtree missing"
        );
        assert!(
            hidden.iter().any(|h| h == "tpl-comment"),
            "comment inside hidden template missing"
        );
    }

    #[test]
    fn foster_parenting_50k_paragraphs_completes_linearly() {
        let count = 50_000;
        let mut html = String::with_capacity(count * 8 + 64);
        html.push_str("<table><p>foster-first</p>");
        for _ in 1..count - 1 {
            html.push_str("<p>x</p>");
        }
        html.push_str("<p>foster-last</p></table>");
        let start = std::time::Instant::now();
        let (source, hidden) = strip_hidden_html(&html);
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "50k foster-parented paragraphs took too long: {elapsed:?}"
        );
        assert!(hidden.is_empty(), "{hidden:?}");
        let first_pos = source.find("foster-first").expect("foster-first missing");
        let last_pos = source.find("foster-last").expect("foster-last missing");
        let table_pos = source.find("<table").expect("table missing");
        assert!(
            first_pos < last_pos && last_pos < table_pos,
            "foster-parented DOM order broken: first={first_pos}, last={last_pos}, table={table_pos}"
        );
    }
}
