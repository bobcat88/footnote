//! Markdown straight from the parsed page: ATX headings, fenced code, compact GFM tables (#968).
//!
//! One walk with its own stack, so a deep page cannot overflow the thread's. Blocks only record the line ends they owe;
//! the next text pays them, so empty elements leave nothing behind and spaces fall outside `**` and `[..]`.
use super::super::Cow;
use super::{
    Attribute, HtmlNode, HtmlNodeData, collect_node_text, for_each_child_rev, is_main_landmark,
    should_skip_serialized_element,
};

/// Nested lists and quotes past this depth keep their text but add no more indentation, so output stays linear.
const MAX_PREFIXES: usize = 32;
/// The largest `colspan` or `rowspan` read: a few bytes of markup must not write kilobytes of `|`.
const MAX_SPAN: usize = 64;
/// The widest data table rendered as GFM pipes; wider tables degrade to flow layout.
const MAX_TABLE_COLUMNS: usize = 256;

/// Class and id tokens that always denote page chrome: navigation, then advertising and consent.
const STRONG_CHROME: &[&str] = &[
    "nav",
    "navbar",
    "breadcrumbs",
    "breadcrumb",
    "toc",
    "sidebar",
    "sidenav",
    "menubar",
    "mainmenu",
    "subnav",
    "tablist",
    "toolbar",
    "pager",
    "pagination",
    "skipnav",
    "skip-link",
    "skiplinks",
    "site-nav",
    "site-menu",
    "site-header",
    "site-footer",
    "topbar",
    "bottombar",
    "masthead",
    "vector-nav",
    "vector-header",
    "vector-footer",
    "cookie",
    "consent",
    "gdpr",
    "banner",
    "advertisement",
    "ad-container",
    "advert",
    "social-share",
    "share-buttons",
    "popup",
    "modal-overlay",
    "newsletter-signup",
];

/// Tokens that commonly appear both on chrome containers and on legitimate documentation sections or tabs.
const AMBIGUOUS_CHROME: &[&str] = &["navigation", "menu", "tabs"];

/// Maximum nodes inspected when checking whether an ambiguous chrome container holds prose content.
const MAX_PROSE_PROBE_NODES: usize = 512;

fn attr<'a>(attrs: &'a [Attribute], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|a| &*a.name.local == name)
        .map(|a| &*a.value)
}

fn matches_token_list(value: &str, list: &[&str]) -> bool {
    value.split_whitespace().any(|token| {
        list.iter().any(|c| {
            token.len() == c.len()
                && token.bytes().zip(c.bytes()).all(|(t, c)| {
                    let t = if b"_:./".contains(&t) { b'-' } else { t };
                    t.eq_ignore_ascii_case(&c)
                })
        })
    })
}

/// Whether `value` contains `phrase` as consecutive alphanumeric words (ASCII case-insensitive).
fn has_aria_phrase(value: &str, phrase: &[&str]) -> bool {
    let Some((first, tail)) = phrase.split_first() else {
        return false;
    };
    let mut words = value
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty());
    while let Some(word) = words.next() {
        if word.eq_ignore_ascii_case(first) {
            let mut rest = words.clone();
            if tail
                .iter()
                .all(|p| rest.next().is_some_and(|w| w.eq_ignore_ascii_case(p)))
            {
                return true;
            }
        }
    }
    false
}

/// Whether the element's ARIA role or label marks it as page chrome.
fn is_chrome_aria(tag: &str, attrs: &[Attribute]) -> ChromeHint {
    let mut ambiguous = false;
    for a in attrs {
        let value: &str = &a.value;
        match &*a.name.local {
            "role" => {
                if value.split_whitespace().any(|token| {
                    ["navigation", "menubar", "tablist", "toolbar"]
                        .iter()
                        .any(|r| token.eq_ignore_ascii_case(r))
                }) {
                    return ChromeHint::Strong;
                }
            }
            "aria-label" => {
                if has_aria_phrase(value, &["table", "of", "contents"])
                    || has_aria_phrase(value, &["toc"])
                {
                    return ChromeHint::Strong;
                }
                if has_aria_phrase(value, &["navigation"]) || has_aria_phrase(value, &["menu"]) {
                    match tag {
                        "main" | "section" | "article" => ambiguous = true,
                        t if is_heading(t) => {}
                        _ => return ChromeHint::Strong,
                    }
                }
            }
            _ => {}
        }
    }
    if ambiguous {
        ChromeHint::Ambiguous
    } else {
        ChromeHint::None
    }
}

enum ChromeHint {
    None,
    Strong,
    Ambiguous,
}

/// Class/id chrome classification, avoiding heading-slug `id` drops on sections, articles, main, and headings.
fn chrome_attr_hint(tag: &str, attrs: &[Attribute]) -> ChromeHint {
    let check_id = match tag {
        "main" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => return ChromeHint::None,
        "section" | "article" => false,
        _ => true,
    };
    let mut ambiguous = false;
    for a in attrs {
        let matched_name = match &*a.name.local {
            "class" => true,
            "id" => check_id,
            _ => false,
        };
        if !matched_name {
            continue;
        }
        let value: &str = &a.value;
        if matches_token_list(value, STRONG_CHROME) {
            return ChromeHint::Strong;
        }
        if matches_token_list(value, AMBIGUOUS_CHROME) {
            ambiguous = true;
        }
    }
    if ambiguous {
        ChromeHint::Ambiguous
    } else {
        ChromeHint::None
    }
}

/// The element's name, or the one a `<span data-as="p">` (Mintlify) stands for.
fn effective_tag<'a>(tag: &'a str, attrs: &'a [Attribute]) -> &'a str {
    if !matches!(tag, "span" | "div") {
        return tag;
    }
    match attr(attrs, "data-as") {
        Some(name) if is_heading(name) => name,
        Some(name @ ("p" | "li" | "ul" | "ol" | "blockquote" | "pre" | "div")) => name,
        _ => tag,
    }
}

fn is_heading(tag: &str) -> bool {
    matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
}

fn is_block(tag: &str) -> bool {
    matches!(
        tag,
        "address"
            | "article"
            | "aside"
            | "center"
            | "dd"
            | "details"
            | "dialog"
            | "dir"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figure"
            | "footer"
            | "header"
            | "hgroup"
            | "main"
            | "menu"
            | "p"
            | "search"
            | "section"
    )
}

/// White space owed between two words.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Space {
    Blank,
    Newline,
}

/// The start of every line inside a list item or a quote: `first` once, then `rest`.
struct Prefix {
    first: String,
    rest: String,
    used: bool,
}

/// An open inline marker. `written` is the offset after its opening, once text needed it.
struct Mark {
    open: &'static str,
    close: &'static str,
    written: Option<usize>,
}

#[derive(Default)]
struct Writer {
    out: String,
    prefixes: Vec<Prefix>,
    marks: Vec<Mark>,
    /// Line ends owed before the next text: 1 for a new line, 2 for a blank line.
    gap: usize,
    space: Option<Space>,
    hard_break: bool,
    /// The `## ` the next text starts with.
    lead: &'static str,
    /// Inside a heading, link or table cell: blocks are spaces, everything stays on one line.
    flat: usize,
    in_cell: bool,
    /// Nothing written yet in the open table cell.
    cell_start: bool,
    /// The text of the open inline code, since the last link or line break in it.
    code: Option<String>,
    /// The marker written last and where it ended: the same one right after it continues the span.
    closed: (usize, &'static str),
}

impl Writer {
    fn at_start(&self) -> bool {
        self.out.is_empty() || self.gap > 0 || self.cell_start
    }

    /// End the current block; the next text starts `gap` lines below.
    fn block(&mut self, gap: usize) {
        if let Some(code) = &mut self.code {
            code.push('\n');
        } else if self.flat > 0 {
            self.owe(Space::Blank);
        } else {
            self.close_marks();
            self.space = None;
            self.hard_break = false;
            // The first block of a list item starts on the marker's line.
            if self.prefixes.last().is_none_or(|p| p.used) {
                self.gap = self.gap.max(gap);
            }
        }
    }

    fn owe(&mut self, space: Space) {
        self.space = self.space.max(Some(space));
    }

    fn line_break(&mut self) {
        if self.flat > 0 {
            self.owe(Space::Blank);
        } else if self.hard_break {
            self.block(2);
        } else if !self.at_start() {
            self.hard_break = true;
        }
    }

    fn write_prefix(&mut self) {
        for p in &mut self.prefixes {
            self.out.push_str(if p.used { &p.rest } else { &p.first });
            p.used = true;
        }
    }

    /// Write the owed line ends or space. Whether the output is now at the start of a line.
    fn pay(&mut self) -> bool {
        let space = self.space.take();
        let hard_break = std::mem::take(&mut self.hard_break);
        let gap = std::mem::take(&mut self.gap);
        if std::mem::take(&mut self.cell_start) {
            return false;
        }
        if self.out.is_empty() || gap > 0 {
            if !self.out.is_empty() {
                self.out.push('\n');
                if gap > 1 {
                    for p in self.prefixes.iter().take_while(|p| p.used) {
                        self.out.push_str(&p.rest);
                    }
                    self.out.truncate(self.out.trim_end_matches(' ').len());
                    self.out.push('\n');
                }
            }
        } else if hard_break {
            self.out.push_str("  \n");
        } else if space == Some(Space::Newline) && self.flat == 0 {
            self.out.push('\n');
        } else {
            if space.is_some() {
                self.out.push(' ');
            }
            return false;
        }
        self.write_prefix();
        true
    }

    /// Get ready for inline content: owed white space, then the markers waiting for it. Whether a plain word written now
    /// would start a line.
    fn begin(&mut self) -> bool {
        let start = self.pay();
        let lead = std::mem::take(&mut self.lead);
        self.out.push_str(lead);
        let mut opened = false;
        for mark in self.marks.iter_mut().filter(|m| m.written.is_none()) {
            // `<em>a</em><em>b</em>` is `*ab*`: `*a**b*` would read as another marker.
            if self.closed == (self.out.len(), mark.open) {
                self.out.truncate(self.out.len() - mark.open.len());
            } else {
                self.out.push_str(mark.open);
            }
            mark.written = Some(self.out.len());
            opened = true;
        }
        start && lead.is_empty() && !opened
    }

    /// Wait for text to mark. False when the marker is already open: `<b><strong>` is one emphasis.
    fn open_mark(&mut self, open: &'static str, close: &'static str) -> bool {
        let new = self.marks.iter().all(|m| m.open != open);
        if new {
            self.marks.push(Mark {
                open,
                close,
                written: None,
            });
        }
        new
    }

    fn close_mark(&mut self) {
        if let Some(mark) = self.marks.pop()
            && mark.written.is_some()
        {
            self.out.push_str(mark.close);
            self.closed = (self.out.len(), mark.close);
        }
    }

    /// Close the markers at the end of a block or cell; the ones still open start again with the next text.
    fn close_marks(&mut self) {
        for mark in self.marks.iter_mut().rev() {
            if mark.written.take().is_some() {
                self.out.push_str(mark.close);
                self.closed = (self.out.len(), mark.close);
            }
        }
    }

    fn text(&mut self, text: &str) {
        if let Some(code) = &mut self.code {
            code.push_str(text);
            return;
        }
        let mut rest = text;
        while !rest.is_empty() {
            let (blank, tail) = rest.split_at(rest.len() - rest.trim_start().len());
            if !blank.is_empty() {
                // Only a line end inside the text is kept: beside an element it is one space.
                let inside = rest.len() < text.len() && !tail.is_empty();
                self.owe(if inside && blank.contains('\n') {
                    Space::Newline
                } else {
                    Space::Blank
                });
            }
            let end = tail.find(char::is_whitespace);
            let (word, tail) = tail.split_at(end.unwrap_or(tail.len()));
            self.word(word, tail);
            rest = tail;
        }
    }

    /// Write one word; `rest` is the text after it.
    fn word(&mut self, word: &str, rest: &str) {
        if word.is_empty() {
            return;
        }
        let opener = self.begin().then(|| block_opener(word, rest)).flatten();
        let bytes = word.as_bytes();
        let mut copied = 0;
        for (i, b) in bytes.iter().enumerate() {
            let escape = opener == Some(i)
                || match b {
                    b'<' => starts_with_tag(&word[i + 1..], rest),
                    b'&' => starts_with_entity(&word[i + 1..]),
                    b'|' => self.in_cell,
                    b'\\' => bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation),
                    _ => false,
                };
            if escape {
                self.out.push_str(&word[copied..i]);
                self.out.push('\\');
                copied = i;
            }
        }
        self.out.push_str(&word[copied..]);
    }

    /// Markup written as is, but for the `|` that would end a table cell.
    fn raw(&mut self, markup: &str) {
        if self.in_cell && markup.contains('|') {
            self.out.push_str(&markup.replace('|', "\\|"));
        } else {
            self.out.push_str(markup);
        }
    }

    /// Write `text` as one code span.
    fn code_span(&mut self, text: &str) {
        let text = text.replace(['\r', '\n'], " ");
        if text.trim().is_empty() {
            if !text.is_empty() {
                self.owe(Space::Blank);
            }
            return;
        }
        self.begin();
        let plain = !text.contains('`');
        if self.closed == (self.out.len(), "`") {
            // Two spans that touch would read as one with longer markers.
            if plain {
                self.out.pop();
                self.raw(&format!("{text}`"));
                self.closed.0 = self.out.len();
                return;
            }
            self.out.push(' ');
        }
        let runs = backtick_runs(&text);
        let ticks = "`".repeat((1..).find(|n| !runs.contains(n)).unwrap_or(1));
        let edge = text.starts_with('`') || text.ends_with('`');
        let pad = if edge { " " } else { "" };
        self.raw(&format!("{ticks}{pad}{text}{pad}{ticks}"));
        if plain {
            self.closed = (self.out.len(), "`");
        }
    }

    /// Write the inline code read so far; what follows is still code.
    fn cut_code(&mut self) {
        if let Some(code) = self.code.as_mut().map(std::mem::take) {
            self.code_span(code.trim_matches(['\r', '\n']));
        }
    }

    fn code_block(&mut self, text: &str, language: &str) {
        let text = text.trim_start_matches(['\r', '\n']).trim_end();
        if text.is_empty() {
            return;
        }
        self.block(2);
        if self.flat > 0 {
            let line: Vec<&str> = text.lines().map(str::trim).collect();
            self.code_span(&line.join(" "));
            self.block(2);
            return;
        }
        let longest = backtick_runs(text).into_iter().max().unwrap_or(0);
        let fence = "`".repeat((longest + 1).max(3));
        self.pay();
        self.out.push_str(&fence);
        self.out.push_str(language);
        for line in text.lines().chain([fence.as_str()]) {
            self.out.push('\n');
            let start = self.out.len();
            self.write_prefix();
            if line.is_empty() {
                let kept = self.out[start..].trim_end().len();
                self.out.truncate(start + kept);
            }
            self.out.push_str(line);
        }
        self.block(2);
    }

    /// Start a list item or quote. False when it is on one line or too deep to indent.
    fn push_prefix(&mut self, first: String, rest: String) -> bool {
        let fits = self.flat == 0 && self.prefixes.len() < MAX_PREFIXES;
        if fits {
            self.prefixes.push(Prefix {
                first,
                rest,
                used: false,
            });
        }
        fits
    }

    /// End what `push_prefix` started. Whether anything was written in it.
    fn pop_prefix(&mut self) -> bool {
        self.prefixes.pop().is_some_and(|p| p.used)
    }
}

/// The lengths of the backtick runs in `text`.
fn backtick_runs(text: &str) -> Vec<usize> {
    let runs = text.split(|c| c != '`').map(str::len);
    let mut runs: Vec<usize> = runs.filter(|n| *n > 0).collect();
    runs.sort_unstable();
    runs.dedup();
    runs
}

/// Whether the text after a `<` reads as the rest of an HTML tag, as in `Vec<T>` but not in `Vec<T, A>`.
fn starts_with_tag(word: &str, rest: &str) -> bool {
    if word.starts_with(['/', '!', '?']) {
        return true;
    }
    let len = word
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-')
        .count();
    let next = word[len..].chars().next();
    let next = next.or_else(|| rest.trim_start().chars().next());
    word.starts_with(|c: char| c.is_ascii_alphabetic())
        && next.is_none_or(|c| c.is_ascii_alphabetic() || matches!(c, '>' | '/' | '_' | ':'))
}

/// Whether the text after a `&` reads as the rest of a character reference.
fn starts_with_entity(rest: &str) -> bool {
    let name = rest.strip_prefix('#').unwrap_or(rest);
    let len = name.bytes().take_while(u8::is_ascii_alphanumeric).count();
    len > 0 && name.as_bytes().get(len) == Some(&b';')
}

/// Where a word at the start of a line needs a `\` so that it does not open a heading, list, quote, rule or fence.
fn block_opener(word: &str, rest: &str) -> Option<usize> {
    let first = *word.as_bytes().first()?;
    let run = word.bytes().take_while(|b| *b == first).count();
    let alone = run == word.len();
    let opens = match first {
        b'>' => true,
        b'#' => alone && run <= 6,
        b'+' => alone && run == 1,
        b'-' | b'*' => alone && run != 2,
        b'_' => alone && run >= 3,
        b'=' => alone && rest.trim_start().is_empty(),
        b'`' | b'~' => run >= 3,
        b'0'..=b'9' => {
            let digits = word.bytes().take_while(u8::is_ascii_digit).count();
            return (digits <= 9 && matches!(&word[digits..], "." | ")")).then_some(digits);
        }
        _ => false,
    };
    opens.then_some(0)
}

/// Escape the brackets of a link label that have no partner; the label is `out[start..]`. Code spans need no escape.
fn balance_label(out: &mut String, start: usize) {
    let label = &out.as_bytes()[start..];
    let (mut open, mut lone) = (Vec::new(), Vec::new());
    let mut i = 0;
    while let Some(b) = label.get(i) {
        match b {
            b'\\' => i += 1,
            b'[' => open.push(i),
            b']' if open.pop().is_none() => lone.push(i),
            b'`' => {
                let run = label[i..].iter().take_while(|b| **b == b'`').count();
                let close = label[i + run..]
                    .chunk_by(|a, b| (*a == b'`') == (*b == b'`'))
                    .scan(i + run, |at, chunk| {
                        *at += chunk.len();
                        Some((*at, chunk[0] == b'`' && chunk.len() == run))
                    })
                    .find_map(|(end, closes)| closes.then_some(end));
                i = close.unwrap_or(i + run);
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    lone.append(&mut open);
    lone.sort_unstable();
    if lone.is_empty() {
        return;
    }
    let label = out.split_off(start);
    let mut copied = 0;
    for at in lone {
        out.push_str(&label[copied..at]);
        out.push('\\');
        copied = at;
    }
    out.push_str(&label[copied..]);
}

/// `(target "title")` of a link or image.
fn destination(href: &str, title: Option<&str>) -> String {
    let mut href = Cow::Borrowed(href.trim());
    if href.contains(['\n', '\r', '\t']) {
        href = Cow::Owned(href.replace(['\n', '\r', '\t'], ""));
    }
    let mut depth = 0_i32;
    let nested = href.bytes().all(|b| {
        depth += i32::from(b == b'(') - i32::from(b == b')');
        depth >= 0
    });
    let mut out = String::with_capacity(href.len() + 2);
    out.push('(');
    if !nested || depth != 0 || href.contains([' ', '<', '>']) {
        out.push('<');
        out.push_str(&href.replace('<', "%3C").replace('>', "%3E"));
        out.push('>');
    } else {
        out.push_str(&href);
    }
    if let Some(title) = title
        .map(footnote_core::collapse_ws)
        .filter(|t| !t.is_empty())
    {
        out.push_str(" \"");
        out.push_str(&title.replace('"', "\\\""));
        out.push('"');
    }
    out.push(')');
    out
}

struct List {
    /// The next number, in an ordered list.
    next: Option<u64>,
    /// How many unordered lists it sits in, itself excluded: each level has its own bullet.
    depth: usize,
    /// 1 when its items follow each other, 2 when one of them holds a paragraph.
    gap: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// Rows and cells of a GFM table.
    Data,
    /// A few links side by side: one list item per row.
    Links,
    /// Holds code blocks or other tables, which a GFM cell cannot: cells are plain blocks.
    Flow,
}

struct Table {
    layout: Layout,
    columns: usize,
    /// Columns written so far in the open row.
    column: usize,
    row_open: bool,
    header_done: bool,
    /// Rows each column is still taken by a `rowspan` from above.
    spans: Vec<usize>,
}

/// What an element still has to do after its children.
enum Leave {
    Nothing,
    Block,
    Section,
    Heading,
    Mark,
    MarkedBlock,
    Link { id: usize, heading: bool },
    Code,
    Title(usize),
    Control,
    Quote { id: usize, prefixed: bool },
    List,
    Item { prefixed: bool },
    Table,
    Row,
    LinkRow,
    Cell { columns: usize },
}

enum Op {
    Enter(usize),
    Leave(Leave),
}

struct Emitter<'a> {
    nodes: &'a [HtmlNode],
    w: Writer,
    lists: Vec<List>,
    tables: Vec<Table>,
    /// Open `article`, `section` and `main` elements: a `header` outside them belongs to the site, not the page.
    sections: usize,
    in_link: bool,
    in_heading: bool,
}

/// The subtree at `root` as Markdown, without navigation, forms and other page chrome.
pub(super) fn to_markdown(nodes: &[HtmlNode], root: usize) -> String {
    let landmark = matches!(
        &nodes[root].data,
        HtmlNodeData::Element { name, attrs, .. } if is_main_landmark(name, attrs)
    );
    let mut e = Emitter {
        nodes,
        w: Writer::default(),
        lists: Vec::new(),
        tables: Vec::new(),
        sections: usize::from(landmark),
        in_link: false,
        in_heading: false,
    };
    let mut stack = Vec::new();
    for_each_child_rev(nodes, root, |child| stack.push(Op::Enter(child)));
    while let Some(op) = stack.pop() {
        let id = match op {
            Op::Enter(id) => id,
            Op::Leave(leave) => {
                e.leave(leave);
                continue;
            }
        };
        match &nodes[id].data {
            HtmlNodeData::Text(text) => e.w.text(text),
            HtmlNodeData::Element { name, attrs, .. } => {
                let tag = effective_tag(&name.local, attrs);
                if should_skip_serialized_element(name, attrs) || e.is_chrome(id, tag, attrs) {
                    continue;
                }
                if let Some(leave) = e.enter(id, tag, attrs) {
                    if !matches!(leave, Leave::Nothing) {
                        stack.push(Op::Leave(leave));
                    }
                    for_each_child_rev(nodes, id, |child| stack.push(Op::Enter(child)));
                }
            }
            HtmlNodeData::Document | HtmlNodeData::Comment(_) | HtmlNodeData::Other => {}
        }
    }
    let mut out = e.w.out;
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

impl<'a> Emitter<'a> {
    fn element(&self, id: usize) -> Option<(&'a str, &'a [Attribute])> {
        match &self.nodes[id].data {
            HtmlNodeData::Element { name, attrs, .. } => {
                Some((effective_tag(&name.local, attrs), attrs))
            }
            _ => None,
        }
    }

    fn attr(&self, id: usize, name: &str) -> Option<&'a str> {
        self.element(id).and_then(|(_, attrs)| attr(attrs, name))
    }

    fn children(&self, id: usize) -> impl Iterator<Item = usize> + use<'a> {
        let nodes = self.nodes;
        std::iter::successors(nodes[id].first_child, move |c| nodes[*c].next_sibling)
    }

    fn child_elements(
        &self,
        id: usize,
    ) -> impl Iterator<Item = (&'a str, &'a [Attribute])> + use<'_, 'a> {
        self.children(id).filter_map(|child| self.element(child))
    }

    fn has_prose_content(&self, root: usize) -> bool {
        let mut stack = Vec::new();
        for_each_child_rev(self.nodes, root, |child| stack.push((child, false, false)));
        let mut visited = 0usize;
        while let Some((cur, in_p, in_a)) = stack.pop() {
            visited += 1;
            if visited > MAX_PROSE_PROBE_NODES {
                return false;
            }
            match &self.nodes[cur].data {
                HtmlNodeData::Text(text) => {
                    if in_p && !in_a && text.chars().any(char::is_alphanumeric) {
                        return true;
                    }
                }
                HtmlNodeData::Element { name, attrs, .. } => {
                    let tag = effective_tag(&name.local, attrs);
                    if should_skip_serialized_element(name, attrs)
                        || matches!(
                            tag,
                            "head"
                                | "title"
                                | "nav"
                                | "footer"
                                | "aside"
                                | "form"
                                | "rp"
                                | "annotation"
                                | "annotation-xml"
                        )
                        || matches!(is_chrome_aria(tag, attrs), ChromeHint::Strong)
                    {
                        continue;
                    }
                    if matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "pre") {
                        return true;
                    }
                    let next_p = in_p || tag == "p";
                    let next_a = in_a || tag == "a";
                    for_each_child_rev(self.nodes, cur, |child| {
                        stack.push((child, next_p, next_a));
                    });
                }
                HtmlNodeData::Document | HtmlNodeData::Comment(_) | HtmlNodeData::Other => {}
            }
        }
        false
    }

    fn is_chrome(&self, id: usize, tag: &str, attrs: &[Attribute]) -> bool {
        match tag {
            "html" | "body" => false,
            "head" | "title" | "nav" | "footer" | "aside" | "form" | "rp" | "annotation"
            | "annotation-xml" => true,
            "header" if self.sections == 0 => true,
            _ => {
                let aria = is_chrome_aria(tag, attrs);
                if matches!(aria, ChromeHint::Strong) {
                    return true;
                }
                match chrome_attr_hint(tag, attrs) {
                    ChromeHint::Strong => true,
                    ChromeHint::Ambiguous => !self.has_prose_content(id),
                    ChromeHint::None => {
                        matches!(aria, ChromeHint::Ambiguous) && !self.has_prose_content(id)
                    }
                }
            }
        }
    }

    /// Start an element. `None` when its children are not to be walked.
    fn enter(&mut self, id: usize, tag: &str, attrs: &'a [Attribute]) -> Option<Leave> {
        if self.w.code.is_some() && !matches!(tag, "a" | "br" | "img") {
            // Inline code is plain text, but for its links, images and line breaks.
            if is_block(tag) || matches!(tag, "pre" | "li" | "tr") {
                self.w.block(1);
                return Some(Leave::Block);
            }
            return Some(Leave::Nothing);
        }
        Some(match tag {
            "article" | "section" | "main" => {
                self.sections += 1;
                self.w.block(2);
                Leave::Section
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.w.block(2);
                if self.w.flat > 0 {
                    return Some(Leave::Block);
                }
                self.open_heading(tag);
                Leave::Heading
            }
            "a" => return self.enter_link(id, attrs),
            "code" | "kbd" | "samp" | "tt" => {
                self.w.code = Some(String::new());
                Leave::Code
            }
            "pre" => {
                self.enter_pre(id, attrs);
                return None;
            }
            "strong" | "b" => self.mark("**", "**"),
            "em" | "i" | "dfn" | "var" => self.mark("*", "*"),
            "del" | "s" | "strike" => self.mark("~~", "~~"),
            "mark" => self.mark("==", "=="),
            "q" => self.mark("\"", "\""),
            "rt" => self.mark("(", ")"),
            "summary" | "legend" => self.marked_block("**"),
            "figcaption" | "caption" => self.marked_block("*"),
            "abbr" => Leave::Title(id),
            "br" => {
                self.w.cut_code();
                self.w.line_break();
                return None;
            }
            "hr" => {
                self.w.block(2);
                if self.w.flat == 0 {
                    self.w.pay();
                    self.w.out.push_str("---");
                    self.w.block(2);
                }
                return None;
            }
            "img" => {
                self.image(attrs);
                return None;
            }
            "iframe" | "video" | "audio" => {
                self.media(id, tag, attrs);
                Leave::Block
            }
            "input" => {
                self.checkbox(attrs);
                return None;
            }
            "button" | "select" | "option" | "textarea" | "output" => {
                self.w.owe(Space::Blank);
                Leave::Control
            }
            "blockquote" => {
                self.w.block(2);
                let prefixed = self.w.push_prefix("> ".into(), "> ".into());
                Leave::Quote { id, prefixed }
            }
            "ul" | "ol" => {
                self.enter_list(id, tag, attrs);
                Leave::List
            }
            "li" => self.enter_item(),
            "table" if self.w.flat == 0 => {
                self.w.block(2);
                self.tables.push(self.table(id));
                Leave::Table
            }
            "tr" if self.w.flat == 0 => self.enter_row(),
            "td" | "th" if self.w.flat == 0 => return self.enter_cell(attrs),
            _ if is_block(tag) || matches!(tag, "table" | "tr" | "td" | "th") => {
                self.w.block(2);
                Leave::Block
            }
            _ => Leave::Nothing,
        })
    }

    fn leave(&mut self, leave: Leave) {
        match leave {
            Leave::Nothing => {}
            Leave::Block => self.w.block(2),
            Leave::Section => {
                self.sections -= 1;
                self.w.block(2);
            }
            Leave::Heading => self.close_heading(),
            Leave::Mark => self.w.close_mark(),
            Leave::MarkedBlock => {
                self.w.close_mark();
                self.w.block(2);
            }
            Leave::Link { id, heading } => {
                self.leave_link(id);
                if heading {
                    self.close_heading();
                }
            }
            Leave::Code => {
                self.w.cut_code();
                self.w.code = None;
            }
            Leave::Title(id) => {
                let title = self.attr(id, "title").map(str::trim);
                if let Some(title) = title.filter(|t| !t.is_empty()) {
                    self.w.text(&format!(" ({title})"));
                }
            }
            Leave::Control => self.w.owe(Space::Blank),
            Leave::Quote { id, prefixed } => {
                self.w.block(2);
                let cite = self.attr(id, "cite").map(str::trim);
                if prefixed
                    && self.w.pop_prefix()
                    && let Some(cite) = cite.filter(|c| !c.is_empty())
                {
                    self.w.begin();
                    self.w
                        .raw(&format!("— <{}>", footnote_core::collapse_ws(cite)));
                    self.w.block(2);
                }
            }
            Leave::List => {
                self.lists.pop();
                self.w.block(2);
            }
            Leave::Item { prefixed } => {
                self.w.block(1);
                if prefixed && self.w.pop_prefix() {
                    // Whatever ended the item, the next one is as close as the list says.
                    self.w.gap = self.lists.last().map_or(1, |l| l.gap);
                }
            }
            Leave::Table => {
                self.tables.pop();
                self.w.block(2);
            }
            Leave::Row => self.leave_row(),
            Leave::LinkRow => {
                self.w.flat -= 1;
                self.w.block(1);
                self.w.pop_prefix();
            }
            Leave::Cell { columns } => {
                self.w.close_marks();
                self.w.space = None;
                self.w.cell_start = false;
                self.w.in_cell = false;
                self.w.flat -= 1;
                self.w.out.push_str(" |");
                self.w.out.push_str(&"  |".repeat(columns - 1));
            }
        }
    }

    fn mark(&mut self, open: &'static str, close: &'static str) -> Leave {
        if self.w.open_mark(open, close) {
            Leave::Mark
        } else {
            Leave::Nothing
        }
    }

    fn marked_block(&mut self, marker: &'static str) -> Leave {
        self.w.block(2);
        if self.w.open_mark(marker, marker) {
            Leave::MarkedBlock
        } else {
            Leave::Block
        }
    }

    fn open_heading(&mut self, tag: &str) {
        self.w.lead = match tag {
            "h1" => "# ",
            "h2" => "## ",
            "h3" => "### ",
            "h4" => "#### ",
            "h5" => "##### ",
            _ => "###### ",
        };
        self.w.flat += 1;
        self.in_heading = true;
    }

    fn close_heading(&mut self) {
        self.w.flat -= 1;
        self.in_heading = false;
        if std::mem::take(&mut self.w.lead).is_empty() {
            // `# Issue #` would lose its last `#`, read as the end marker of the heading.
            let title = self.w.out.trim_end_matches('#').len();
            if title < self.w.out.len() && self.w.out[..title].ends_with(' ') {
                self.w.out.insert(title, '\\');
            }
        }
        self.w.block(2);
    }

    fn enter_link(&mut self, id: usize, attrs: &'a [Attribute]) -> Option<Leave> {
        let Some(href) = attr(attrs, "href").filter(|_| !self.in_link) else {
            return Some(Leave::Nothing);
        };
        self.w.cut_code();
        let mut heading = false;
        if self.w.code.is_none() {
            if href.contains(':') && !href.contains([' ', '<', '>', '\n']) {
                let mut text = String::new();
                collect_node_text(self.nodes, id, &mut text);
                let text = text.trim();
                if !text.is_empty() && (text == href || href.strip_prefix("mailto:") == Some(text))
                {
                    self.w.begin();
                    self.w.raw(&format!("<{text}>"));
                    return None;
                }
            }
            // `<a><h3>..</h3></a>` is a linked heading.
            if self.w.flat == 0
                && let Some(tag) = self.only_heading(id)
            {
                self.w.block(2);
                self.open_heading(tag);
                heading = true;
            }
        }
        self.in_link = true;
        self.w.flat += 1;
        self.w.marks.push(Mark {
            open: "[",
            close: "]",
            written: None,
        });
        Some(Leave::Link { id, heading })
    }

    /// The heading that is all a link holds.
    fn only_heading(&self, id: usize) -> Option<&'a str> {
        let mut found = None;
        for child in self.children(id) {
            match &self.nodes[child].data {
                HtmlNodeData::Text(text) if text.trim().is_empty() => {}
                HtmlNodeData::Element { .. } if found.is_none() => {
                    found = self
                        .element(child)
                        .map(|(tag, _)| tag)
                        .filter(|t| is_heading(t));
                    found?;
                }
                HtmlNodeData::Comment(_) => {}
                _ => return None,
            }
        }
        found
    }

    fn leave_link(&mut self, id: usize) {
        let href = self.attr(id, "href").unwrap_or_default();
        let title = self.attr(id, "title");
        self.w.cut_code();
        let unnamed = self.w.marks.last().is_some_and(|m| m.written.is_none());
        if unnamed && self.w.code.is_none() && !href.starts_with('#') {
            // An icon link has the name a browser gives it.
            let label = self.attr(id, "aria-label").filter(|l| !l.trim().is_empty());
            self.w
                .text(label.or(title).map(str::trim).unwrap_or_default());
        }
        if let Some(start) = self.w.marks.pop().and_then(|m| m.written) {
            balance_label(&mut self.w.out, start);
            self.w.out.push(']');
            self.w.raw(&destination(href, title));
        }
        self.in_link = false;
        self.w.flat -= 1;
    }

    fn enter_pre(&mut self, id: usize, attrs: &'a [Attribute]) {
        fn language(attrs: &[Attribute]) -> Option<&str> {
            attr(attrs, "class")?
                .split_whitespace()
                .find_map(|class| {
                    class
                        .strip_prefix("language-")
                        .or_else(|| class.strip_prefix("lang-"))
                })
                .filter(|l| !l.contains('`'))
        }
        let language = language(attrs).or_else(|| {
            self.child_elements(id)
                .filter(|(tag, _)| *tag == "code")
                .find_map(|(_, attrs)| language(attrs))
        });
        let text = self.pre_text(id);
        self.w.code_block(&text, language.unwrap_or_default());
    }

    /// The text of a `<pre>`, with a line end where a `<br>` or a line element ends a line.
    fn pre_text(&self, id: usize) -> String {
        fn end_line(out: &mut String) {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
        }
        let mut out = String::new();
        let mut stack = Vec::new();
        for_each_child_rev(self.nodes, id, |child| stack.push(Some(child)));
        while let Some(op) = stack.pop() {
            let Some(cur) = op else {
                end_line(&mut out);
                continue;
            };
            match &self.nodes[cur].data {
                HtmlNodeData::Text(text) => out.push_str(text),
                HtmlNodeData::Element { name, attrs, .. } => {
                    let tag: &str = &name.local;
                    if should_skip_serialized_element(name, attrs)
                        || self.is_chrome(cur, tag, attrs)
                    {
                        continue;
                    }
                    if tag == "br" {
                        out.push('\n');
                    } else if is_block(tag) || matches!(tag, "li" | "tr") {
                        end_line(&mut out);
                        stack.push(None);
                    }
                    for_each_child_rev(self.nodes, cur, |child| stack.push(Some(child)));
                }
                _ => {}
            }
        }
        out
    }

    fn image(&mut self, attrs: &[Attribute]) {
        self.w.cut_code();
        let alt = footnote_core::collapse_ws(attr(attrs, "alt").unwrap_or_default());
        if self.in_heading {
            self.w.text(&alt);
            return;
        }
        let src = attr(attrs, "src").filter(|s| !s.trim().is_empty());
        if let Some(src) = src.or_else(|| attr(attrs, "data-src")) {
            let alt = alt.replace('[', "\\[").replace(']', "\\]");
            let target = destination(src, attr(attrs, "title"));
            self.w.begin();
            self.w.raw(&format!("![{alt}]{target}"));
        }
    }

    fn media(&mut self, id: usize, tag: &str, attrs: &'a [Attribute]) {
        self.w.block(2);
        let src = attr(attrs, "src").or_else(|| {
            self.child_elements(id)
                .find_map(|(tag, attrs)| attr(attrs, "src").filter(|_| tag == "source"))
        });
        if let Some(src) = src.filter(|s| !s.trim().is_empty() && !self.in_link) {
            self.w.begin();
            self.w.raw(&format!("[{tag}]{}", destination(src, None)));
            self.w.block(2);
        }
    }

    /// The checkbox of a task list item; other inputs have nothing to read.
    fn checkbox(&mut self, attrs: &[Attribute]) {
        let checkbox = attr(attrs, "type").is_some_and(|t| t.eq_ignore_ascii_case("checkbox"));
        if checkbox && self.w.flat == 0 && self.w.prefixes.last().is_some_and(|p| !p.used) {
            self.w.pay();
            let checked = attr(attrs, "checked").is_some();
            self.w.out.push_str(if checked { "[x]" } else { "[ ]" });
            self.w.owe(Space::Blank);
        }
    }

    fn enter_list(&mut self, id: usize, tag: &str, attrs: &[Attribute]) {
        let loose = self.children(id).any(|item| {
            self.child_elements(item)
                .any(|(tag, _)| matches!(tag, "p" | "div"))
        });
        self.w.block(self.lists.last().map_or(2, |outer| outer.gap));
        let start = || attr(attrs, "start").and_then(|s| s.trim().parse().ok());
        let depth = self
            .lists
            .last()
            .map_or(0, |outer| outer.depth + usize::from(outer.next.is_none()));
        self.lists.push(List {
            next: (tag == "ol").then(|| start().unwrap_or(1)),
            depth,
            gap: if loose { 2 } else { 1 },
        });
    }

    fn enter_item(&mut self) -> Leave {
        self.w.block(self.lists.last().map_or(1, |l| l.gap));
        let marker = match self.lists.last_mut() {
            Some(List { next: Some(n), .. }) => {
                let marker = format!("{n}. ");
                *n = n.saturating_add(1);
                marker
            }
            Some(list) => ["- ", "* ", "+ "][list.depth % 3].to_string(),
            None => "- ".to_string(),
        };
        let rest = " ".repeat(marker.len());
        let prefixed = self.w.push_prefix(marker, rest);
        Leave::Item { prefixed }
    }

    /// Read a table ahead to choose how to write it. A nested table is read on its own later, so each cell is read once.
    fn table(&self, id: usize) -> Table {
        let (mut rows, mut links, mut columns) = (0, 0, 0);
        let (mut named, mut nested, mut listing, mut content) = (false, false, false, false);
        let mut stack: Vec<(usize, bool)> = self.children(id).map(|child| (child, false)).collect();
        while let Some((cur, in_pre)) = stack.pop() {
            if let HtmlNodeData::Text(text) = &self.nodes[cur].data {
                content |= !text.trim().is_empty();
            }
            let Some((tag, attrs)) = self.element(cur) else {
                continue;
            };
            let mut child_in_pre = in_pre;
            match tag {
                "table" => {
                    nested = true;
                    continue;
                }
                "tr" => {
                    rows += 1;
                    let mut width = 0usize;
                    for (tag, attrs) in self.child_elements(cur) {
                        if matches!(tag, "td" | "th") {
                            width = width.saturating_add(span(attrs, "colspan"));
                            if width > MAX_TABLE_COLUMNS {
                                break;
                            }
                        }
                    }
                    columns = columns.max(width);
                }
                "th" | "caption" => named = true,
                "a" => links += usize::from(attr(attrs, "href").is_some()),
                "img" => content = true,
                "pre" if !in_pre => {
                    listing |= self.pre_text(cur).trim().contains('\n');
                    child_in_pre = true;
                }
                _ => {}
            }
            stack.extend(self.children(cur).map(|child| (child, child_in_pre)));
        }
        let layout = if !content || columns > MAX_TABLE_COLUMNS || (!named && (nested || listing)) {
            Layout::Flow
        } else if !named && rows <= 2 && links >= 3 {
            Layout::Links
        } else {
            Layout::Data
        };
        let columns = if layout == Layout::Data { columns } else { 0 };
        Table {
            layout,
            columns,
            column: 0,
            row_open: false,
            header_done: false,
            spans: vec![0; columns],
        }
    }

    fn enter_row(&mut self) -> Leave {
        match self.tables.last().map(|t| t.layout) {
            Some(Layout::Data) => Leave::Row,
            Some(Layout::Links) => {
                self.w.block(1);
                if self.w.push_prefix("- ".into(), "  ".into()) {
                    self.w.flat += 1;
                    Leave::LinkRow
                } else {
                    Leave::Block
                }
            }
            _ => {
                self.w.block(2);
                Leave::Block
            }
        }
    }

    fn leave_row(&mut self) {
        let Some(table) = self.tables.last_mut() else {
            return;
        };
        let column = std::mem::take(&mut table.column);
        if !std::mem::take(&mut table.row_open) {
            return;
        }
        if !std::mem::replace(&mut table.header_done, true) {
            // Only the header has to be as wide as the table.
            let missing = table.columns.saturating_sub(column);
            self.w.out.push_str(&"  |".repeat(missing));
            self.w.gap = 1;
            self.w.pay();
            self.w.out.push('|');
            self.w.out.push_str(&" --- |".repeat(table.columns));
        }
        self.w.gap = 1;
    }

    fn enter_cell(&mut self, attrs: &[Attribute]) -> Option<Leave> {
        let table = self.tables.last_mut();
        let Some(table) = table.filter(|t| t.layout == Layout::Data) else {
            // The line numbers beside a highlighted listing are not part of it.
            let class = attr(attrs, "class").unwrap_or_default();
            if class.split_whitespace().any(|c| c == "linenos") {
                return None;
            }
            self.w.block(2);
            return Some(Leave::Block);
        };
        if !std::mem::replace(&mut table.row_open, true) {
            self.w.block(1);
            self.w.pay();
            self.w.out.push('|');
        }
        while let Some(left) = table.spans.get_mut(table.column).filter(|n| **n > 0) {
            *left -= 1;
            table.column += 1;
            self.w.out.push_str("  |");
        }
        let columns = span(attrs, "colspan");
        let below = span(attrs, "rowspan") - 1;
        for taken in table.spans.iter_mut().skip(table.column).take(columns) {
            *taken = below;
        }
        table.column += columns;
        self.w.out.push(' ');
        self.w.cell_start = true;
        self.w.in_cell = true;
        self.w.flat += 1;
        Some(Leave::Cell { columns })
    }
}

/// A `colspan` or `rowspan`, at least 1.
fn span(attrs: &[Attribute], name: &str) -> usize {
    attr(attrs, name)
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(1)
        .clamp(1, MAX_SPAN)
}

#[cfg(test)]
mod tests {
    use super::super::parse_page;
    use super::{HtmlNode, HtmlNodeData, to_markdown};

    fn md(html: &str) -> String {
        let page = parse_page(html);
        super::to_markdown(&page.nodes, page.root)
    }

    #[track_caller]
    fn check(cases: &[(&str, &str)]) {
        for (html, expected) in cases {
            assert_eq!(md(html).trim_end_matches('\n'), *expected, "from {html}");
        }
    }

    /// The expected text of these cases is what `html-to-markdown-rs` 4.1 wrote for them.
    #[test]
    fn inline_markup_matches_the_former_converter() {
        check(&[
            (
                "<p>a <strong> bold </strong>b <em><strong>x</strong></em> <b><b>y</b></b> <i></i>z</p>",
                "a **bold** b ***x*** **y** z",
            ),
            (
                "<p>Use <code>a|b</code> <code>x``y</code> <code>`t`</code> <kbd>Ctrl</kbd>+<kbd>C</kbd></p>",
                "Use `a|b` `x``y` `` `t` `` `Ctrl`+`C`",
            ),
            (
                "<p><code><a href=\"/v\">Vec</a>&lt;<a href=\"/t\">T</a>&gt;</code> and <a href=\"/c\"><code>c</code></a></p>",
                "[`Vec`](/v)`<`[`T`](/t)`>` and [`c`](/c)",
            ),
            (
                "<p>H<sub>2</sub>O <del>d</del> <mark>m</mark> <abbr title=\"Long\">L</abbr> <q>qq</q> <var>v</var> <u>u</u></p>",
                "H2O ~~d~~ ==m== L (Long) \"qq\" *v* u",
            ),
            (
                "<p><em>t.Callable</em><em>[</em><em>..., </em><b>x</b><kbd>⌘K</kbd><kbd>Ctrl K</kbd></p>",
                "*t.Callable[...,* **x**`⌘KCtrl K`",
            ),
            ("<p>a<br> b</p><p><b>a<br>b</b></p>", "a  \nb\n\n**a  \nb**"),
            (
                "<strong><p>one</p><p>two</p></strong>",
                "**one**\n\n**two**",
            ),
            ("<ruby>漢<rp>(</rp><rt>kan</rt><rp>)</rp></ruby>", "漢(kan)"),
        ]);
    }

    #[test]
    fn links_and_images_keep_their_target_and_name() {
        check(&[
            (
                "<p><a href=\"#e\"></a><a>no href</a> <a href=\"https://a.b/\">https://a.b/</a> <a href=\"/p(a)\">par</a> \
                 <a href=\"/s p\">space</a> <a href=\"/t\" title='say \"hi\"'>t</a> <a href=\"/b\">a [b] c</a></p>",
                "no href <https://a.b/> [par](/p(a)) [space](</s p>) [t](/t \"say \\\"hi\\\"\") [a [b] c](/b)",
            ),
            (
                "<a href=\"/i\"><img src=\"/i.png\" alt=\"a]b\"></a>",
                "[![a\\]b](/i.png)](/i)",
            ),
            (
                "<p><a href=\"/k\" aria-label=\"Lab\"></a> <a href=/k title=Tit><svg></svg></a> <a href=/l>x] <code>]</code></a></p>",
                "[Lab](/k) [Tit](/k \"Tit\") [x\\] `]`](/l)",
            ),
            (
                "<a href=\"/y\"><h3>Card</h3></a><a href=\"/z\"><h3>Card</h3><p>Text</p></a>",
                "### [Card](/y)\n\n[Card Text](/z)",
            ),
            (
                "<figure><img src=/a.png alt=Alt title=T><figcaption>Caption</figcaption></figure><iframe src=/f></iframe>",
                "![Alt](/a.png \"T\")\n\n*Caption*\n\n[iframe](/f)",
            ),
        ]);
    }

    #[test]
    fn headings_are_atx_and_keep_their_level() {
        check(&[
            (
                "<h1>Issue #</h1><h2>Heading <code>x</code><a href=\"#h\" title=\"Permalink\">¶</a></h2><h3><b>B</b><br>it</h3>\
                 <h4></h4><h5><div>C#</div></h5><h6>Img <img src=/x alt=pic></h6>",
                "# Issue \\#\n\n## Heading `x`[¶](#h \"Permalink\")\n\n### **B** it\n\n##### C#\n\n###### Img pic",
            ),
            (
                "<span data-as=\"h2\">Mintlify</span><span data-as=\"p\">one</span><span data-as=\"p\">two</span>",
                "## Mintlify\n\none\n\ntwo",
            ),
        ]);
    }

    #[test]
    fn text_that_reads_as_markdown_is_escaped() {
        check(&[
            (
                "<p>1. no list</p><p># no heading</p><p>- dash</p><p>--- </p><p>``` x</p><p>&gt;&gt;&gt; repl</p>",
                "1\\. no list\n\n\\# no heading\n\n\\- dash\n\n\\---\n\n\\``` x\n\n\\>>> repl",
            ),
            (
                "<p>two\n- lines, Vec&lt;T&gt; Map&lt;K, V&gt; a &lt; b &amp;amp; \\\\.\\C __init__ 2*3</p>",
                "two\n\\- lines, Vec\\<T> Map<K, V> a < b \\&amp; \\\\\\\\.\\C __init__ 2*3",
            ),
        ]);
    }

    #[test]
    fn code_blocks_keep_their_lines_language_and_place() {
        check(&[
            (
                "<pre><code class=\"hljs language-rust\">fn main() {\n\n    x\n}\n</code></pre><pre class=\"lang-py\">y</pre>",
                "```rust\nfn main() {\n\n    x\n}\n```\n\n```py\ny\n```",
            ),
            (
                "<pre>\n\nlead\n  ind\n```\n</pre><pre></pre><pre><div>l1</div><div>l2</div>a<br>b</pre>",
                "````\nlead\n  ind\n```\n````\n\n```\nl1\nl2\na\nb\n```",
            ),
            // Highlighted listings with a line number column (Pygments, MkDocs): only the code.
            (
                "<table><tr><td class=\"linenos\"><pre>1\n2</pre></td><td class=code><pre>aa\n| b</pre></td></tr></table>",
                "```\naa\n| b\n```",
            ),
        ]);
    }

    #[test]
    fn lists_and_quotes_nest() {
        check(&[
            (
                "<ul><li>one</li><li>two<ul><li>nested<ul><li>deep</li></ul></li></ul></li></ul><p>after</p>",
                "- one\n- two\n  * nested\n    + deep\n\nafter",
            ),
            (
                "<ul><li><p>para</p><p>para2</p></li><li><p>last</p></li><li></li></ul>",
                "- para\n\n  para2\n\n- last",
            ),
            (
                "<ol start=9><li>nine</li><li>ten<pre>code\n more</pre>tail</li></ol>",
                "9. nine\n10. ten\n\n    ```\n    code\n     more\n    ```\n\n    tail",
            ),
            (
                "<ul><li><input type=checkbox checked> done</li><li><input type=checkbox> todo</li></ul>",
                "- [x] done\n- [ ] todo",
            ),
            (
                "<blockquote cite=\"http://c.d\"><p>q1</p><ul><li>i</li></ul><pre>c</pre><blockquote>in</blockquote></blockquote>",
                "> q1\n>\n> - i\n>\n> ```\n> c\n> ```\n>\n> > in\n\n— <http://c.d>",
            ),
            (
                "<dl><dt>Term</dt><dd>Def</dd></dl><details><summary>Sum</summary>Body</details><hr>",
                "Term\n\nDef\n\n**Sum**\n\nBody\n\n---",
            ),
        ]);
    }

    #[test]
    fn tables_are_compact_gfm() {
        check(&[
            (
                "<table><thead><tr><th>A</th><th>B</th></tr></thead><tbody><tr><td>1|2</td><td><code>a|b</code></td></tr>\
                 <tr><td>x<br>y</td><td><ul><li>p</li><li>q</li></ul></td></tr><tr><td><p>p1</p><p>p2</p></td><td><pre>c1\nc2</pre></td></tr></table>",
                "| A | B |\n| --- | --- |\n| 1\\|2 | `a\\|b` |\n| x y | p q |\n| p1 p2 | `c1 c2` |",
            ),
            (
                "<table><caption>Cap</caption><tr><td>a</td></tr><tr><td colspan=2>wide</td></tr><tr><td rowspan=2>r</td><td>1</td></tr>\
                 <tr><td>2</td></tr></table>",
                "*Cap*\n\n| a |  |\n| --- | --- |\n| wide |  |\n| r | 1 |\n|  | 2 |",
            ),
            (
                "<table><tr><td>only<table><tr><td>in</td><td>ner</td></tr></table></td></tr></table>",
                "only\n\n| in | ner |\n| --- | --- |",
            ),
            (
                "<table><tr><td><a href=/1>1</a></td><td><a href=/2>2</a></td><td><a href=/3>3</a></td></tr></table>",
                "- [1](/1) [2](/2) [3](/3)",
            ),
        ]);
    }

    #[test]
    fn page_chrome_is_left_out() {
        check(&[(
            "<title>T</title><header><h1>Site</h1></header><nav>nav</nav><section><header>Kept</header></section><aside>as</aside>\
             <div class=\"x site_nav\">sb</div><div aria-label=\"Main menu\">mm</div><div role=tablist>tabs</div>\
             <div id=\"cookie\">ck</div><form><p>f</p></form><p hidden>h</p><footer>ft</footer>",
            "Kept",
        )]);
    }

    #[test]
    fn prose_sections_matching_chrome_tokens_are_kept() {
        check(&[
            (
                "<main><section id=\"navigation\"><h2>Navigation</h2><p>How routing works in the app.</p></section></main>",
                "## Navigation\n\nHow routing works in the app.",
            ),
            (
                "<section id=\"cookie\"><h2>Cookies</h2><p>Set HttpOnly.</p></section>\
                 <section class=\"cookie\"><p>Accept cookies</p></section><div id=\"cookie\">ck</div>",
                "## Cookies\n\nSet HttpOnly.",
            ),
            (
                "<section class=\"menu\"><h2>Menu API</h2><p>Open a context menu.</p></section>\
                 <article class=\"tabs\"><p>Tab content here.</p></article>",
                "## Menu API\n\nOpen a context menu.\n\nTab content here.",
            ),
            (
                "<div class=\"tabs\"><div role=\"tablist\"><button>npm</button></div>\
                 <div role=\"tabpanel\"><pre>npm i pkg</pre></div></div>",
                "```\nnpm i pkg\n```",
            ),
            (
                "<div class=\"navigation\"><a href=\"/\">Home</a><a href=\"/api\">API</a></div>\
                 <div class=\"navigation\"><p><a href=\"/\">Home</a> | <a href=\"/api\">API</a></p></div>\
                 <div id=\"menu\"><ul><li><a href=\"/a\">A</a></li></ul></div><p>Kept</p>",
                "Kept",
            ),
            (
                "<h2 id=\"navigation\">Navigation</h2><p>Details.</p><h2 id=\"cookie\">Cookies</h2>",
                "## Navigation\n\nDetails.\n\n## Cookies",
            ),
            (
                "<section role=\"navigation\"><h2>Nav</h2><p>Links</p></section><nav><p>Prose in nav</p></nav><p>Kept</p>",
                "Kept",
            ),
            (
                "<div aria-label=\"Main navigation\"><a href=\"/\">Home</a></div>\
                 <div aria-label=\"Table of contents\"><ul><li><a href=\"#a\">A</a></li></ul></div>\
                 <div aria-label=\"Sidebar menu\"><a href=\"/a\">A</a></div>\
                 <nav aria-label=\"Navigation\"><p>Nav prose</p></nav>\
                 <aside aria-label=\"TOC\"><p>Toc prose</p></aside>\
                 <section aria-label=\"Main navigation\"><a href=\"/\">Home</a></section>\
                 <section aria-label=\"Table of contents\"><h2>On this page</h2><ul><li><a href=\"#a\">A</a></li></ul></section>\
                 <p>Kept</p>",
                "Kept",
            ),
            (
                "<main aria-label=\"HTTP protocol\"><p>HTTP details.</p></main>\
                 <section aria-label=\"Protocol overview\"><p>Overview.</p></section>\
                 <div aria-label=\"Autocomplete\"><p>Completion API.</p></div>\
                 <section aria-label=\"Nomenclature\"><p>Terms.</p></section>\
                 <article aria-label=\"Document contents\"><p>Full guide.</p></article>",
                "HTTP details.\n\nOverview.\n\nCompletion API.\n\nTerms.\n\nFull guide.",
            ),
            (
                "<section aria-label=\"Navigation\"><h2 aria-label=\"Menu\">Navigation</h2><p>How routing works.</p></section>\
                 <article aria-label=\"Menu\"><p>Open a context menu.</p></article>\
                 <main aria-label=\"Navigation\"><p>Docs about navigation.</p></main>",
                "## Navigation\n\nHow routing works.\n\nOpen a context menu.\n\nDocs about navigation.",
            ),
            (
                "<section class=\"menu\"><h2 aria-label=\"Menu\">Menu API</h2><p>Open a context menu.</p></section>",
                "## Menu API\n\nOpen a context menu.",
            ),
        ]);
    }

    #[test]
    fn hostile_nesting_and_spans_stay_small() {
        for (html, deep, limit) in [
            ("<blockquote>x".repeat(1_000), 1_000, 200),
            ("<ul><li>x".repeat(500), 500, 200),
            ("<table><tr><td>x".repeat(250), 250, 20),
            ("<b><i>x<p>".repeat(300), 300, 20),
            (
                "<table><tr><td colspan=9999 rowspan=9999>x".repeat(10),
                10,
                20_000,
            ),
        ] {
            let len = md(&html).len();
            assert!(len > 0 && len < limit * deep, "{len} from {}", &html[..20]);
        }
    }

    fn nested_pre_table_dom(depth: usize) -> Vec<HtmlNode> {
        use markup5ever::{LocalName, QualName, ns};
        let elem = |tag: &str| {
            HtmlNode::new(HtmlNodeData::Element {
                name: QualName::new(None, ns!(html), LocalName::from(tag)),
                attrs: Vec::new(),
                template_contents: None,
            })
        };
        let mut nodes = vec![HtmlNode::new(HtmlNodeData::Document)];
        let link = |nodes: &mut Vec<HtmlNode>, parent: usize, child: usize| {
            nodes[child].parent = Some(parent);
            nodes[child].prev_sibling = nodes[parent].last_child;
            if let Some(last) = nodes[parent].last_child {
                nodes[last].next_sibling = Some(child);
            } else {
                nodes[parent].first_child = Some(child);
            }
            nodes[parent].last_child = Some(child);
        };
        let push = |nodes: &mut Vec<HtmlNode>, parent: usize, node: HtmlNode| {
            let id = nodes.len();
            nodes.push(node);
            link(nodes, parent, id);
            id
        };
        let table = push(&mut nodes, 0, elem("table"));
        let tr = push(&mut nodes, table, elem("tr"));
        let mut parent = push(&mut nodes, tr, elem("td"));
        for _ in 0..depth {
            parent = push(&mut nodes, parent, elem("pre"));
        }
        push(
            &mut nodes,
            parent,
            HtmlNode::new(HtmlNodeData::Text("x".into())),
        );
        nodes
    }

    #[test]
    fn table_with_nested_pre_scales_linearly() {
        let small = nested_pre_table_dom(1_500);
        let large = nested_pre_table_dom(3_000);
        let bench = |nodes: &[HtmlNode]| {
            let start = std::time::Instant::now();
            for _ in 0..20 {
                let out = to_markdown(nodes, 0);
                assert!(!out.is_empty());
            }
            start.elapsed()
        };
        let t_small = bench(&small);
        let t_large = bench(&large);
        assert!(
            t_large < t_small.mul_f64(3.5) + std::time::Duration::from_millis(50),
            "expected linear scaling for nested <pre> in <table>: 1500={t_small:?}, 3000={t_large:?}"
        );
    }

    #[test]
    fn table_counts_links_and_lines_inside_nested_pre() {
        let links_html = "<table><tr><td><pre><a href=\"/a\">A</a><pre><a href=\"/b\">B</a><a href=\"/c\">C</a></pre></pre></td></tr></table>";
        let out = md(links_html);
        assert!(
            out.contains("A") && out.contains("B") && out.contains("C"),
            "{out}"
        );

        let multiline = "<table><tr><td><pre><pre>line1\nline2</pre></pre></td></tr></table>";
        let out = md(multiline);
        assert!(
            out.contains("```"),
            "expected fenced code block flow layout: {out}"
        );
        assert!(
            !out.contains("| --- |"),
            "expected flow layout, not pipe table: {out}"
        );
    }

    #[test]
    fn wide_colspan_table_degrades_to_flow_layout() {
        let within = format!(
            "<table><tr>{}</tr></table>",
            "<th colspan=\"64\">c</th>".repeat(4)
        );
        assert!(md(&within).contains("| --- |"));

        let wide = format!(
            "<table><tr>{}</tr></table>",
            "<th colspan=\"64\">cell</th>".repeat(20)
        );
        let out = md(&wide);
        assert!(
            !out.contains("| --- |"),
            "table wider than MAX_TABLE_COLUMNS must degrade to flow layout"
        );
        assert!(out.contains("cell"), "{out}");
    }
}
