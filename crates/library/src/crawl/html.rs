use super::urls::normalize;
use super::{Cow, OnceLock, Url};
use html5ever::tendril::TendrilSink;
use markup5ever::interface::tree_builder::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use markup5ever::{Attribute, QualName};
use std::{
    cell::{Cell, Ref, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
};

mod markdown;

/// `s` without `prefix`, compared ignoring ASCII case.
fn strip_ascii_ci_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let (head, tail) = s.split_at_checked(prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then_some(tail)
}

/// `s` without `suffix`, compared ignoring ASCII case.
fn strip_ascii_ci_suffix<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let (head, tail) = s.split_at_checked(s.len().checked_sub(suffix.len())?)?;
    tail.eq_ignore_ascii_case(suffix).then_some(head)
}

/// The number of a CSS value, without the first of `units` it ends with.
fn parse_css_number(val: &str, units: &[&str]) -> Option<f32> {
    let val = val.trim();
    let number = units
        .iter()
        .find_map(|unit| strip_ascii_ci_suffix(val, unit))
        .map_or(val, str::trim);
    number.parse().ok()
}

pub(super) fn parse_zero_dim(val: &str) -> bool {
    const UNITS: [&str; 12] = [
        "px", "em", "rem", "pt", "pc", "ex", "ch", "vw", "vh", "vmin", "vmax", "%",
    ];
    parse_css_number(val, &UNITS).is_some_and(|n| n == 0.0)
}

pub(super) fn without_ascii_whitespace(val: &str) -> Cow<'_, str> {
    if !val.bytes().any(|byte| byte.is_ascii_whitespace()) {
        return Cow::Borrowed(val);
    }
    Cow::Owned(val.chars().filter(|c| !c.is_ascii_whitespace()).collect())
}

fn without_whitespace(val: &str) -> Cow<'_, str> {
    if !val.chars().any(char::is_whitespace) {
        return Cow::Borrowed(val);
    }
    Cow::Owned(val.chars().filter(|c| !c.is_whitespace()).collect())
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
    let fn_inner = ["rgba(", "hsla(", "rgb(", "hsl("]
        .iter()
        .find_map(|name| strip_ascii_ci_prefix(&compact, name))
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

fn find_byte_monotonic(
    bytes: &[u8],
    needle: u8,
    from: usize,
    cache: &mut Option<usize>,
    exhausted: &mut bool,
) -> Option<usize> {
    if *exhausted {
        return None;
    }
    if cache.is_none_or(|pos| pos < from) {
        *cache = bytes[from..]
            .iter()
            .position(|&b| b == needle)
            .map(|rel| from + rel);
        if cache.is_none() {
            *exhausted = true;
        }
    }
    *cache
}

fn is_zero_scale_transform(val: &str) -> bool {
    let compact = without_whitespace(val);
    let lower = compact.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for (prefix, is_xy) in [("scalex(", false), ("scaley(", false), ("scale(", true)] {
        let mut search_from = 0;
        let mut next_close = None;
        let mut close_exhausted = false;
        let mut next_comma = None;
        let mut comma_exhausted = false;
        let mut next_comma2 = None;
        let mut comma2_exhausted = false;
        let mut cached_y: Option<(usize, usize, bool)> = None;
        while let Some(rel_idx) = lower[search_from..].find(prefix) {
            let idx = search_from + rel_idx;
            let after_start = idx + prefix.len();
            let boundary_ok = idx == 0
                || (!bytes[idx - 1].is_ascii_alphanumeric()
                    && bytes[idx - 1] != b'-'
                    && bytes[idx - 1] != b'_');
            if boundary_ok {
                let Some(close) = find_byte_monotonic(
                    bytes,
                    b')',
                    after_start,
                    &mut next_close,
                    &mut close_exhausted,
                ) else {
                    break;
                };
                if is_xy {
                    let first_comma = find_byte_monotonic(
                        bytes,
                        b',',
                        after_start,
                        &mut next_comma,
                        &mut comma_exhausted,
                    )
                    .filter(|&c| c < close);
                    if let Some(c1) = first_comma {
                        if parse_zero_dim(&lower[after_start..c1]) {
                            return true;
                        }
                        let y_start = c1 + 1;
                        let y_end = find_byte_monotonic(
                            bytes,
                            b',',
                            y_start,
                            &mut next_comma2,
                            &mut comma2_exhausted,
                        )
                        .filter(|&c| c < close)
                        .unwrap_or(close);
                        let is_zero_y = match cached_y {
                            Some((s, e, res)) if s == y_start && e == y_end => res,
                            _ => {
                                let res = parse_zero_dim(&lower[y_start..y_end]);
                                cached_y = Some((y_start, y_end, res));
                                res
                            }
                        };
                        if is_zero_y {
                            return true;
                        }
                    } else if parse_zero_dim(&lower[after_start..close]) {
                        return true;
                    }
                } else if parse_zero_dim(&lower[after_start..close]) {
                    return true;
                }
            }
            search_from = after_start;
        }
    }
    false
}

pub(super) fn is_rect_zero_clip(val: &str) -> bool {
    let compact = without_ascii_whitespace(val);
    let Some(inner) = strip_ascii_ci_prefix(&compact, "rect(").and_then(|r| r.strip_suffix(')'))
    else {
        return false;
    };
    let parts: Vec<&str> = inner.split(',').collect();
    parts.len() == 4 && parts.into_iter().all(parse_zero_dim)
}

pub(super) fn is_large_negative_offset(val: &str) -> bool {
    parse_css_number(val, &["px", "em", "rem", "pt", "vw", "vh", "%"]).is_some_and(|n| n <= -1000.0)
}

pub(super) fn is_hidden_inline_style(style: &str) -> bool {
    let style = strip_css_comments(style);
    for decl in style.split(';') {
        let Some((raw_prop, raw_val)) = decl.split_once(':') else {
            continue;
        };
        let prop = raw_prop.trim();
        let val = raw_val.trim();
        let val = strip_ascii_ci_suffix(val, "!important").map_or(val, str::trim_end);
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

/// Maximum DOM nesting depth accepted during HTML parsing.
const MAX_DOM_DEPTH: usize = 1_024;
/// Maximum DOM node count accepted during a single HTML page parse.
const MAX_DOM_NODES: usize = 200_000;
/// Maximum node visits allowed across `update_subtree_depths` calls during one parse.
const MAX_DEPTH_VISITS: usize = 500_000;
/// Maximum distinct element names retained for overflow handles during one parse.
const MAX_OVERFLOW_ELEMENTS: usize = 256;
/// Input chunk size fed to `html5ever` between depth checks.
const HTML_PARSE_CHUNK_BYTES: usize = 16 * 1024;

struct SinkState {
    nodes: Vec<HtmlNode>,
    depths: Vec<usize>,
    depth_visits: usize,
    overflow_elements: HashMap<QualName, usize>,
    overflow_fallback: Option<usize>,
    overflow_doc: Option<usize>,
}

struct HtmlSink {
    state: RefCell<SinkState>,
    too_deep: Rc<Cell<bool>>,
}

impl Default for HtmlSink {
    fn default() -> Self {
        Self::with_depth_flag(Rc::new(Cell::new(false)))
    }
}

impl HtmlSink {
    fn with_depth_flag(too_deep: Rc<Cell<bool>>) -> Self {
        Self {
            state: RefCell::new(SinkState {
                nodes: vec![HtmlNode::new(HtmlNodeData::Document)],
                depths: vec![0],
                depth_visits: 0,
                overflow_elements: HashMap::new(),
                overflow_fallback: None,
                overflow_doc: None,
            }),
            too_deep,
        }
    }

    fn alloc(&self, data: HtmlNodeData) -> usize {
        let mut state = self.state.borrow_mut();
        if self.too_deep.get() || state.nodes.len() >= MAX_DOM_NODES {
            self.too_deep.set(true);
            return 0;
        }
        let id = state.nodes.len();
        state.nodes.push(HtmlNode::new(data));
        state.depths.push(0);
        id
    }

    fn overflow_element(&self, name: QualName, wants_template: bool) -> usize {
        let mut state = self.state.borrow_mut();
        self.too_deep.set(true);
        let template_contents = wants_template.then(|| {
            if let Some(id) = state.overflow_doc {
                id
            } else {
                let id = state.nodes.len();
                state.nodes.push(HtmlNode::new(HtmlNodeData::Document));
                state.depths.push(0);
                state.overflow_doc = Some(id);
                id
            }
        });
        let id = if let Some(&existing) = state.overflow_elements.get(&name) {
            existing
        } else if state.overflow_elements.len() < MAX_OVERFLOW_ELEMENTS {
            let id = state.nodes.len();
            state.nodes.push(HtmlNode::new(HtmlNodeData::Element {
                name: name.clone(),
                attrs: Vec::new(),
                template_contents,
            }));
            state.depths.push(0);
            state.overflow_elements.insert(name, id);
            return id;
        } else if let Some(fallback) = state.overflow_fallback {
            fallback
        } else {
            let id = state.nodes.len();
            state.nodes.push(HtmlNode::new(HtmlNodeData::Element {
                name: QualName::new(
                    None,
                    markup5ever::ns!(html),
                    markup5ever::local_name!("span"),
                ),
                attrs: Vec::new(),
                template_contents,
            }));
            state.depths.push(0);
            state.overflow_fallback = Some(id);
            return id;
        };
        if template_contents.is_some()
            && let HtmlNodeData::Element {
                template_contents: tc,
                ..
            } = &mut state.nodes[id].data
            && tc.is_none()
        {
            *tc = template_contents;
        }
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

    fn record_depth(state: &mut SinkState, parent: usize, child: usize, too_deep: &Cell<bool>) {
        let depth = state.depths[parent].saturating_add(1);
        Self::update_subtree_depths(state, child, depth, too_deep);
    }

    fn bump_depth_visit(state: &mut SinkState, too_deep: &Cell<bool>) -> bool {
        if state.depth_visits >= MAX_DEPTH_VISITS {
            too_deep.set(true);
            return false;
        }
        state.depth_visits += 1;
        true
    }

    fn update_subtree_depths(
        state: &mut SinkState,
        root: usize,
        root_depth: usize,
        too_deep: &Cell<bool>,
    ) {
        if too_deep.get() {
            return;
        }
        if root_depth > MAX_DOM_DEPTH {
            state.depths[root] = root_depth;
            too_deep.set(true);
            return;
        }
        if !Self::bump_depth_visit(state, too_deep) {
            return;
        }
        let has_children = state.nodes[root].first_child.is_some();
        let template_contents = match state.nodes[root].data {
            HtmlNodeData::Element {
                template_contents, ..
            } => template_contents,
            _ => None,
        };
        if !has_children && template_contents.is_none() {
            if state.depths[root] < root_depth {
                state.depths[root] = root_depth;
            }
            return;
        }
        let mut stack = vec![(root, root_depth)];
        while let Some((cur, depth)) = stack.pop() {
            if depth > MAX_DOM_DEPTH {
                state.depths[cur] = depth;
                too_deep.set(true);
                return;
            }
            if state.depths[cur] >= depth {
                continue;
            }
            state.depths[cur] = depth;
            if let HtmlNodeData::Element {
                template_contents: Some(tc),
                ..
            } = state.nodes[cur].data
                && state.depths[tc] < depth
            {
                if !Self::bump_depth_visit(state, too_deep) {
                    return;
                }
                stack.push((tc, depth));
            }
            let child_depth = depth.saturating_add(1);
            let mut next = state.nodes[cur].first_child;
            while let Some(child) = next {
                if !Self::bump_depth_visit(state, too_deep) {
                    return;
                }
                if state.depths[child] < child_depth {
                    stack.push((child, child_depth));
                }
                next = state.nodes[child].next_sibling;
            }
        }
    }

    fn append_child(state: &mut SinkState, parent: usize, child: usize, too_deep: &Cell<bool>) {
        Self::record_depth(state, parent, child, too_deep);
        state.nodes[child].parent = Some(parent);
        state.nodes[child].prev_sibling = state.nodes[parent].last_child;
        state.nodes[child].next_sibling = None;
        if let Some(last) = state.nodes[parent].last_child {
            state.nodes[last].next_sibling = Some(child);
        } else {
            state.nodes[parent].first_child = Some(child);
        }
        state.nodes[parent].last_child = Some(child);
    }

    fn insert_before_sibling(
        state: &mut SinkState,
        parent: usize,
        sibling: usize,
        new_child: usize,
        too_deep: &Cell<bool>,
    ) {
        Self::record_depth(state, parent, new_child, too_deep);
        let prev = state.nodes[sibling].prev_sibling;
        state.nodes[new_child].parent = Some(parent);
        state.nodes[new_child].prev_sibling = prev;
        state.nodes[new_child].next_sibling = Some(sibling);
        match prev {
            Some(p) => state.nodes[p].next_sibling = Some(new_child),
            None => state.nodes[parent].first_child = Some(new_child),
        }
        state.nodes[sibling].prev_sibling = Some(new_child);
    }
}

impl TreeSink for HtmlSink {
    type Handle = usize;
    type Output = Vec<HtmlNode>;
    type ElemName<'a> = Ref<'a, QualName>;

    fn finish(self) -> Self::Output {
        self.state.into_inner().nodes
    }

    fn parse_error(&self, _msg: Cow<'static, str>) {}

    fn get_document(&self) -> Self::Handle {
        0
    }

    fn elem_name<'a>(&'a self, target: &'a Self::Handle) -> Self::ElemName<'a> {
        Ref::map(self.state.borrow(), |state| {
            match &state.nodes[*target].data {
                HtmlNodeData::Element { name, .. } => name,
                _ => unreachable!("elem_name called on non-element node"),
            }
        })
    }

    fn create_element(
        &self,
        name: QualName,
        attrs: Vec<Attribute>,
        flags: ElementFlags,
    ) -> Self::Handle {
        let needed = 1 + usize::from(flags.template);
        let mut state = self.state.borrow_mut();
        if self.too_deep.get() || state.nodes.len().saturating_add(needed) > MAX_DOM_NODES {
            drop(state);
            return self.overflow_element(name, flags.template);
        }
        let template_contents = flags.template.then(|| {
            let id = state.nodes.len();
            state.nodes.push(HtmlNode::new(HtmlNodeData::Document));
            state.depths.push(0);
            id
        });
        let id = state.nodes.len();
        state.nodes.push(HtmlNode::new(HtmlNodeData::Element {
            name,
            attrs,
            template_contents,
        }));
        state.depths.push(0);
        id
    }

    fn create_comment(&self, text: html5ever::tendril::StrTendril) -> Self::Handle {
        if self.too_deep.get() || self.state.borrow().nodes.len() >= MAX_DOM_NODES {
            self.too_deep.set(true);
            return 0;
        }
        self.alloc(HtmlNodeData::Comment(text.to_string()))
    }

    fn create_pi(
        &self,
        _target: html5ever::tendril::StrTendril,
        _data: html5ever::tendril::StrTendril,
    ) -> Self::Handle {
        if self.too_deep.get() || self.state.borrow().nodes.len() >= MAX_DOM_NODES {
            self.too_deep.set(true);
            return 0;
        }
        self.alloc(HtmlNodeData::Other)
    }

    fn append(&self, parent: &Self::Handle, child: NodeOrText<Self::Handle>) {
        if self.too_deep.get() {
            return;
        }
        let mut state = self.state.borrow_mut();
        match child {
            NodeOrText::AppendText(text) => {
                if let Some(last) = state.nodes[*parent].last_child
                    && let HtmlNodeData::Text(existing) = &mut state.nodes[last].data
                {
                    existing.push_str(&text);
                    return;
                }
                if state.nodes.len() >= MAX_DOM_NODES {
                    self.too_deep.set(true);
                    return;
                }
                let id = state.nodes.len();
                state
                    .nodes
                    .push(HtmlNode::new(HtmlNodeData::Text(text.to_string())));
                state.depths.push(0);
                Self::append_child(&mut state, *parent, id, &self.too_deep);
            }
            NodeOrText::AppendNode(id) => {
                Self::detach_from_parent(&mut state.nodes, id);
                Self::append_child(&mut state, *parent, id, &self.too_deep);
            }
        }
    }

    fn append_based_on_parent_node(
        &self,
        element: &Self::Handle,
        prev_element: &Self::Handle,
        child: NodeOrText<Self::Handle>,
    ) {
        let has_parent = self.state.borrow().nodes[*element].parent.is_some();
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
        match &self.state.borrow().nodes[*target].data {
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
        if self.too_deep.get() {
            return;
        }
        let mut state = self.state.borrow_mut();
        let Some(parent) = state.nodes[*sibling].parent else {
            return;
        };
        match new_node {
            NodeOrText::AppendText(text) => {
                if let Some(prev) = state.nodes[*sibling].prev_sibling
                    && let HtmlNodeData::Text(existing) = &mut state.nodes[prev].data
                {
                    existing.push_str(&text);
                    return;
                }
                if state.nodes.len() >= MAX_DOM_NODES {
                    self.too_deep.set(true);
                    return;
                }
                let id = state.nodes.len();
                state
                    .nodes
                    .push(HtmlNode::new(HtmlNodeData::Text(text.to_string())));
                state.depths.push(0);
                Self::insert_before_sibling(&mut state, parent, *sibling, id, &self.too_deep);
            }
            NodeOrText::AppendNode(id) => {
                if id == *sibling {
                    return;
                }
                Self::detach_from_parent(&mut state.nodes, id);
                if state.nodes[*sibling].parent != Some(parent) {
                    return;
                }
                Self::insert_before_sibling(&mut state, parent, *sibling, id, &self.too_deep);
            }
        }
    }

    fn add_attrs_if_missing(&self, target: &Self::Handle, attrs: Vec<Attribute>) {
        if self.too_deep.get() {
            return;
        }
        let mut state = self.state.borrow_mut();
        if let HtmlNodeData::Element {
            attrs: existing, ..
        } = &mut state.nodes[*target].data
        {
            for attr in attrs {
                if !existing.iter().any(|a| a.name == attr.name) {
                    existing.push(attr);
                }
            }
        }
    }

    fn remove_from_parent(&self, target: &Self::Handle) {
        if self.too_deep.get() {
            return;
        }
        let mut state = self.state.borrow_mut();
        Self::detach_from_parent(&mut state.nodes, *target);
    }

    fn reparent_children(&self, node: &Self::Handle, new_parent: &Self::Handle) {
        if self.too_deep.get() || node == new_parent {
            return;
        }
        let mut state = self.state.borrow_mut();
        let Some(first) = state.nodes[*node].first_child.take() else {
            return;
        };
        let child_depth = state.depths[*new_parent]
            .saturating_add(1)
            .max(state.depths[*node].saturating_add(2));
        let mut last = first;
        let mut cur = Some(first);
        while let Some(child) = cur {
            state.nodes[child].parent = Some(*new_parent);
            Self::update_subtree_depths(&mut state, child, child_depth, &self.too_deep);
            last = child;
            cur = state.nodes[child].next_sibling;
        }
        state.nodes[*node].last_child = None;
        if let Some(prev_last) = state.nodes[*new_parent].last_child {
            state.nodes[prev_last].next_sibling = Some(first);
            state.nodes[first].prev_sibling = Some(prev_last);
        } else {
            state.nodes[*new_parent].first_child = Some(first);
            state.nodes[first].prev_sibling = None;
        }
        state.nodes[*new_parent].last_child = Some(last);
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

/// Write the visible HTML of `id` to `out`, stopping once it holds more than `limit` bytes.
fn serialize_clean_html(nodes: &[HtmlNode], id: usize, limit: usize, out: &mut String) {
    let mut stack = vec![SerializeOp::Enter(id)];
    while let Some(op) = stack.pop() {
        if out.len() > limit {
            return;
        }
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

/// The clean HTML of the chosen landmark and the hidden segments: what the sanitizer tests in `crawl/tests.rs` read.
#[cfg(test)]
pub(super) fn strip_hidden_html(html: &str) -> (String, Vec<String>) {
    let page = parse_page(html);
    let mut source = String::new();
    serialize_clean_html(&page.nodes, page.root, usize::MAX, &mut source);
    (source, page.hidden)
}

struct WalkItem {
    id: usize,
    /// Inside markup a reader does not see.
    hidden: bool,
    /// Inside a subtree the Markdown leaves out.
    dropped: bool,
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

struct Page {
    nodes: Vec<HtmlNode>,
    /// The main landmark (`main, [role=main]`), or the document when it has none to speak of.
    root: usize,
    /// HTML comments, and the text of `<template>`, `[hidden]`, `[aria-hidden="true"]` and CSS-hidden elements.
    hidden: Vec<String>,
    /// The `<a href>` values a reader sees in the whole document (navigation included): not in comments, templates,
    /// scripts or hidden markup, with entities already decoded.
    hrefs: Vec<String>,
}

/// Parse a page and, in one DOM walk, collect its hidden text and its links and find its main landmark.
fn parse_page(html: &str) -> Page {
    let empty_page = || Page {
        nodes: vec![HtmlNode::new(HtmlNodeData::Document)],
        root: 0,
        hidden: Vec::new(),
        hrefs: Vec::new(),
    };
    let too_deep = Rc::new(Cell::new(false));
    let mut parser = html5ever::parse_document(
        HtmlSink::with_depth_flag(Rc::clone(&too_deep)),
        Default::default(),
    );
    let mut offset = 0;
    while offset < html.len() {
        let mut end = (offset + HTML_PARSE_CHUNK_BYTES).min(html.len());
        while end > offset && !html.is_char_boundary(end) {
            end -= 1;
        }
        if end == offset {
            break;
        }
        let fed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            parser.process(html5ever::tendril::StrTendril::from_slice(
                &html[offset..end],
            ));
        }));
        if too_deep.get() {
            return empty_page();
        }
        if let Err(panic) = fed {
            std::panic::resume_unwind(panic);
        }
        offset = end;
    }
    let finished = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parser.finish()));
    if too_deep.get() {
        return empty_page();
    }
    let nodes = match finished {
        Ok(nodes) => nodes,
        Err(panic) => std::panic::resume_unwind(panic),
    };
    let (mut hidden, mut hrefs) = (Vec::new(), Vec::new());
    let mut text_buf = String::new();
    // The first visible main landmark.
    let mut first_main = None;
    let mut stack = vec![WalkItem {
        id: 0,
        hidden: false,
        dropped: false,
    }];
    while let Some(WalkItem {
        id: cur,
        hidden: cur_hidden,
        dropped,
    }) = stack.pop()
    {
        match &nodes[cur].data {
            HtmlNodeData::Document => {
                for_each_child_rev(&nodes, cur, |id| {
                    stack.push(WalkItem {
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
                }
                if !dropped_here
                    && tag == "a"
                    && let Some(href) = attrs.iter().find(|a| &*a.name.local == "href")
                {
                    hrefs.push(href.value.to_string());
                }
                let child_hidden = cur_hidden || hidden_here;
                let child_dropped = dropped_here || is_void_html_element(tag);
                for_each_child_rev(&nodes, cur, |id| {
                    stack.push(WalkItem {
                        id,
                        hidden: child_hidden,
                        dropped: child_dropped,
                    });
                });
                if let Some(tc) = *template_contents {
                    if !cur_hidden && !hidden_here {
                        push_hidden_text(&nodes, tc, &mut text_buf, &mut hidden);
                    }
                    stack.push(WalkItem {
                        id: tc,
                        hidden: true,
                        dropped: true,
                    });
                }
            }
            HtmlNodeData::Text(text) => hidden.extend(extract_unicode_tags(text)),
            HtmlNodeData::Other => {}
        }
    }
    // A main landmark of 100 bytes or less is not the page: fall back to the whole document.
    const MIN_MAIN_BYTES: usize = 100;
    let root = first_main.filter(|main| {
        let mut html = String::new();
        serialize_clean_html(&nodes, *main, MIN_MAIN_BYTES, &mut html);
        html.len() > MIN_MAIN_BYTES
    });
    Page {
        root: root.unwrap_or(0),
        nodes,
        hidden,
        hrefs,
    }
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
/// hidden markup/CSS/invisible Unicode, then write Markdown from the same DOM (preserving `# H1` titles, Sphinx
/// `<pre>` code fences, and compact GFM tables). Not `article`: on Tailwind's pages the first one is a demo card.
#[cfg(test)]
pub(super) fn markdown_with_hidden(html: &str, url: &Url) -> (String, Vec<String>) {
    let (text, hidden, _) = markdown_hidden_links(html, url);
    (text, hidden)
}

pub(super) fn markdown_hidden_links(html: &str, _url: &Url) -> (String, Vec<String>, Vec<String>) {
    let mut hidden = extract_unicode_tags(html);
    let mut page = parse_page(html);
    hidden.append(&mut page.hidden);
    let md = markdown::to_markdown(&page.nodes, page.root);
    let (stripped, mut md_hidden) = strip_markdown_comments(&md);
    hidden.append(&mut md_hidden);
    let owned = match stripped {
        Cow::Borrowed(_) => md,
        Cow::Owned(s) => s,
    };
    let clean_md = sanitize_cow_to_owned(Cow::Owned(owned));
    (clean_md, hidden, page.hrefs)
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
        let url = Url::parse("https://example.com/docs").unwrap();
        let (md, _) = markdown_with_hidden(html, &url);
        assert!(
            md.contains("Visible documentation content."),
            "page text missing: {md}"
        );
        assert!(
            !md.contains("# Injected Heading"),
            "textarea RCDATA broke out into heading: {md}"
        );
        assert!(
            md.contains(r"\</textarea>\<h1>Injected Heading\</h1>"),
            "textarea RCDATA text must stay escaped: {md}"
        );
        assert!(
            !md.contains("hidden-title"),
            "hidden-title leaked into md: {md}"
        );
    }

    #[test]
    fn script_style_noscript_svg_are_skipped_in_markdown() {
        let html = "<p>Main</p><script>alert(1)</script><style>body{}</style><noscript>nojs</noscript><svg><text>svg</text></svg>";
        let url = Url::parse("https://example.com/docs").unwrap();
        let (md, _) = markdown_with_hidden(html, &url);
        assert_eq!(md.trim(), "Main");
    }

    #[test]
    fn one_walk_picks_the_main_landmark_and_every_visible_link() {
        let long = "Documentation prose. ".repeat(8);
        let nav = r##"<nav><a href="/nav">n</a><script><a href="/s"></a></script></nav>"##;
        let foot = r##"<footer><a href="/foot">f</a><a hidden href="/h">h</a></footer>"##;
        let main = format!(r##"<main><p>{long}&amp;</p><a href="/in?a=1&amp;b=2">i</a></main>"##);
        let url = Url::parse("https://example.com/docs").unwrap();
        let walk = |body: String| markdown_hidden_links(&body, &url);
        let (md, hidden, hrefs) = walk(format!("<body>{nav}{main}<!--c-->{foot}</body>"));
        assert_eq!(md.trim(), format!("{long}&\n\n[i](/in?a=1&b=2)"));
        assert_eq!(hrefs, ["/nav", "/in?a=1&b=2", "/foot"]);
        assert_eq!(hidden, ["c", "h"]);

        // Too short to be the page: the whole document, including what follows the landmark.
        let (md, _, hrefs) = walk(format!(
            "<body>{nav}<main>tiny</main><p>after</p>{foot}</body>"
        ));
        assert!(md.contains("tiny") && md.contains("after"), "{md}");
        assert_eq!(hrefs, ["/nav", "/foot"]);

        // A landmark inside markup the page text drops is still written on its own.
        let svg = format!(r##"<svg><g role="main"><text>{long}</text></g></svg>"##);
        let (md, _, _) = walk(format!("<body><p>around</p>{svg}</body>"));
        assert!(md.contains(long.trim_end()), "{md}");
        assert!(!md.contains("around"), "{md}");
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
            .spawn(move || {
                let url = Url::parse("https://example.com/docs").unwrap();
                markdown_with_hidden(&html, &url)
            })
            .unwrap();
        let (source, hidden) = handle.join().expect("50k deep DOM must not overflow stack");
        assert!(source.is_empty(), "expected clean rejection, got: {source}");
        assert!(hidden.is_empty(), "expected empty hidden, got: {hidden:?}");
    }

    #[test]
    fn deeply_nested_8mib_page_is_rejected_quickly() {
        let url = Url::parse("https://example.com/docs").unwrap();
        for tag in ["pre", "div"] {
            let open = format!("<{tag}>");
            let close = format!("</{tag}>");
            let depth = (8 * 1024 * 1024) / (open.len() + close.len());
            let html = format!("{}payload{}", open.repeat(depth), close.repeat(depth));
            let start = std::time::Instant::now();
            let (source, hidden) = markdown_with_hidden(&html, &url);
            let elapsed = start.elapsed();
            assert!(
                source.is_empty() && hidden.is_empty(),
                "{tag}: expected clean rejection"
            );
            assert!(
                elapsed < std::time::Duration::from_secs(5),
                "{tag}: took too long ({elapsed:?})"
            );
        }
    }

    #[test]
    fn deeply_nested_reparented_elements_are_rejected() {
        let url = Url::parse("https://example.com/docs").unwrap();
        let block = format!("<b>{}</b>", "<div>".repeat(9));
        let html = block.repeat(200);
        let start = std::time::Instant::now();
        let (source, hidden) = markdown_with_hidden(&html, &url);
        let elapsed = start.elapsed();
        assert!(
            source.is_empty() && hidden.is_empty(),
            "expected clean rejection for reparented nesting"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "reparented nesting took too long ({elapsed:?})"
        );
    }

    #[test]
    fn repeated_reparenting_of_wide_subtree_is_rejected_quickly() {
        let url = Url::parse("https://example.com/docs").unwrap();
        let tags = ["b", "i", "u", "s", "em", "strong", "small", "big", "code"];
        let mut opens = String::new();
        let mut closes = String::new();
        for i in 0..510 {
            let tag = tags[i % tags.len()];
            opens.push_str(&format!("<{tag} a{i}=\"1\">"));
            closes.push_str(&format!("</{tag}>"));
        }
        let children = "<span></span>".repeat(5_000);
        let html = format!("{opens}<div>{children}</div>{closes}");
        let start = std::time::Instant::now();
        let (source, hidden) = markdown_with_hidden(&html, &url);
        let elapsed = start.elapsed();
        assert!(
            source.is_empty() && hidden.is_empty(),
            "expected clean rejection for repeated wide-subtree reparenting"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "repeated wide-subtree reparenting took too long ({elapsed:?})"
        );
    }

    #[test]
    fn deeply_nested_templates_are_rejected() {
        let url = Url::parse("https://example.com/docs").unwrap();
        let depth = MAX_DOM_DEPTH + 10;
        let html = format!(
            "{}payload{}",
            "<template>".repeat(depth),
            "</template>".repeat(depth)
        );
        let (source, hidden) = markdown_with_hidden(&html, &url);
        assert!(
            source.is_empty() && hidden.is_empty(),
            "expected clean rejection for nested templates"
        );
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
        let url = Url::parse("https://example.com/docs").unwrap();
        let (source, hidden) = markdown_with_hidden(html, &url);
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
        let url = Url::parse("https://example.com/docs").unwrap();
        let (source, hidden) = markdown_with_hidden(html, &url);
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
        let (fb_src, fb_hidden) = markdown_with_hidden(no_main, &url);
        assert!(fb_src.contains("fallback-visible"), "{fb_src}");
        assert!(!fb_src.contains("fallback-hidden"), "{fb_src}");
        assert!(
            fb_hidden.iter().any(|h| h.contains("fallback-hidden")),
            "{fb_hidden:?}"
        );

        // Nested <b> crossing block boundary triggers adoption agency reparent_children.
        let adoption = "<div><b><i>unclosed</b><span>adopted-visible</span><span style=\"display:none\">adopted-hidden</span></i></div>";
        let (ad_src, ad_hidden) = markdown_with_hidden(adoption, &url);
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
        let url = Url::parse("https://example.com/docs").unwrap();
        let (source, hidden) = markdown_with_hidden(&html, &url);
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
        html.push_str("<p>foster-last</p><tr><td>cell</td></tr></table>");
        let url = Url::parse("https://example.com/docs").unwrap();
        let start = std::time::Instant::now();
        let (source, hidden) = markdown_with_hidden(&html, &url);
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "50k foster-parented paragraphs took too long: {elapsed:?}"
        );
        assert!(hidden.is_empty(), "{hidden:?}");
        let first_pos = source.find("foster-first").expect("foster-first missing");
        let last_pos = source.find("foster-last").expect("foster-last missing");
        let table_pos = source.find("cell").expect("table missing");
        assert!(
            first_pos < last_pos && last_pos < table_pos,
            "foster-parented DOM order broken: first={first_pos}, last={last_pos}, table={table_pos}"
        );
    }

    #[test]
    fn parse_page_stops_when_dom_node_limit_is_exceeded() {
        let mut html = String::with_capacity(MAX_DOM_NODES * 4 + 64);
        html.push_str("<html><body>");
        for _ in 0..=MAX_DOM_NODES {
            html.push_str("<i></i>");
        }
        html.push_str("<template><p>t</p></template></body></html>");
        let page = parse_page(&html);
        assert_eq!(page.root, 0);
        assert_eq!(page.nodes.len(), 1);
        assert!(page.hidden.is_empty());
        assert!(page.hrefs.is_empty());
    }

    #[test]
    fn parse_page_node_limit_with_paragraph_and_bold() {
        let mut html = String::with_capacity(MAX_DOM_NODES * 7 + 64);
        html.push_str("<html><body>");
        for _ in 0..MAX_DOM_NODES.saturating_sub(4) {
            html.push_str("<i></i>");
        }
        html.push_str("<p>x</p><b>y</b></body></html>");
        let page = parse_page(&html);
        assert_eq!(page.root, 0);
        assert_eq!(page.nodes.len(), 1);
        assert!(page.hidden.is_empty());
        assert!(page.hrefs.is_empty());
    }

    #[test]
    fn parse_page_node_limit_with_template_at_boundary() {
        let mut html = String::with_capacity(MAX_DOM_NODES * 7 + 64);
        html.push_str("<html><body>");
        // Document (0), html (1), head (2), body (3), plus MAX_DOM_NODES - 5 elements leaves one slot.
        for _ in 0..MAX_DOM_NODES.saturating_sub(5) {
            html.push_str("<i></i>");
        }
        html.push_str("<template><p>t</p></template></body></html>");
        let page = parse_page(&html);
        assert_eq!(page.root, 0);
        assert_eq!(page.nodes.len(), 1);
        assert!(page.hidden.is_empty());
        assert!(page.hrefs.is_empty());
    }

    #[test]
    fn parse_page_depth_limit_with_paragraph_and_bold() {
        let depth = MAX_DOM_DEPTH + 10;
        let html = format!(
            "{}<p>x</p><b>y</b>{}",
            "<div>".repeat(depth),
            "</div>".repeat(depth)
        );
        let page = parse_page(&html);
        assert_eq!(page.root, 0);
        assert_eq!(page.nodes.len(), 1);
        assert!(page.hidden.is_empty());
        assert!(page.hrefs.is_empty());
    }

    #[test]
    fn parse_page_depth_limit_with_repeated_inline_elements() {
        let depth = MAX_DOM_DEPTH + 10;
        let html = format!("{}<b>{}<div></b>", "<div>".repeat(depth), "<i>".repeat(8));
        assert!(html.len() < HTML_PARSE_CHUNK_BYTES);
        let page = parse_page(&html);
        assert_eq!(page.root, 0);
        assert_eq!(page.nodes.len(), 1);
        assert!(page.hidden.is_empty());
        assert!(page.hrefs.is_empty());
    }

    #[test]
    fn parse_page_depth_limit_with_many_tag_names() {
        let depth = MAX_DOM_DEPTH + 10;
        let mut html = "<div>".repeat(depth);
        for i in 0..260 {
            html.push_str(&format!("<t{i}>"));
        }
        html.push_str("</p><b>");
        assert!(html.len() < HTML_PARSE_CHUNK_BYTES);
        let page = parse_page(&html);
        assert_eq!(page.root, 0);
        assert_eq!(page.nodes.len(), 1);
        assert!(page.hidden.is_empty());
        assert!(page.hrefs.is_empty());
    }

    #[test]
    fn is_zero_scale_transform_handles_cases_and_scales_linearly() {
        assert!(is_zero_scale_transform("scale(0)"));
        assert!(is_zero_scale_transform("scale(1, 0)"));
        assert!(is_zero_scale_transform("scaleX(0)"));
        assert!(is_zero_scale_transform("scaleY(0.0)"));
        assert!(is_zero_scale_transform("scale(scale(0))"));
        assert!(!is_zero_scale_transform("scale(1, 2)"));
        assert!(!is_zero_scale_transform("myscale(0)"));
        assert!(!is_zero_scale_transform("scale-x(0)"));
        assert!(!is_zero_scale_transform("scale(1, 2, 0)"));

        let unclosed = "scale(".repeat(200_000);
        let closed = format!("{unclosed})");
        let comma = format!("{})", "scale(1,".repeat(200_000));
        let shared_nonzero = format!("{}1,1.{})", "scale(".repeat(50_000), "0".repeat(50_000));
        let shared_zero = format!("{}1,0.{})", "scale(".repeat(50_000), "0".repeat(50_000));
        let shared_comma2 = format!("{}1,1.{},0)", "scale(".repeat(50_000), "0".repeat(50_000));
        let shared_unicode_arg = format!(
            "{}1.{})",
            "scale(".repeat(50_000),
            "\u{00a0}".repeat(50_000)
        );
        let shared_unicode_comma = format!(
            "{}1.{},1)",
            "scale(".repeat(50_000),
            "\u{2003}".repeat(50_000)
        );
        assert!(is_zero_scale_transform("scale(\u{00a0}0\u{2003})"));
        assert!(is_zero_scale_transform("scale(1,\u{00a0}0\u{2003})"));
        assert!(!is_zero_scale_transform(&unclosed));
        assert!(!is_zero_scale_transform(&closed));
        assert!(!is_zero_scale_transform(&comma));
        assert!(!is_zero_scale_transform(&shared_nonzero));
        assert!(is_zero_scale_transform(&shared_zero));
        assert!(!is_zero_scale_transform(&shared_comma2));
        assert!(!is_zero_scale_transform(&shared_unicode_arg));
        assert!(!is_zero_scale_transform(&shared_unicode_comma));
    }
}
