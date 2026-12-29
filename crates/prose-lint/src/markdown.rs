//! One pass over Markdown: prose blocks with what is not prose blanked out, plus `stet` suppressions.
//!
//! Skipped: front matter, fenced and indented code, HTML comments, blockquotes, tables and `prose-ok` lines.
//! Blanked inside a block: inline code, HTML tags, URLs, link targets and "quoted" mentions.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Paragraph,
    Heading,
    Item,
}

#[derive(Debug)]
pub struct Block {
    pub kind: Kind,
    pub first_line: usize,
    /// Source lines joined with `\n`, comments removed.
    pub raw: String,
    /// `raw` with the skipped spans replaced by spaces; line breaks are kept.
    pub text: String,
}

/// `<!-- stet <rule-id>: reason -->`: the lines where that rule stays silent.
#[derive(Debug)]
pub struct Stet {
    pub from: usize,
    pub to: usize,
    pub rule: String,
}

#[derive(Debug, Default)]
pub struct Document {
    pub blocks: Vec<Block>,
    pub stets: Vec<Stet>,
    /// Every line after the front matter without HTML comments, code and tables included (for fact comparison).
    pub lines: Vec<(usize, String)>,
}

fn stet_rule(comment: &str) -> Option<String> {
    let (rule, reason) = comment.trim().strip_prefix("stet ")?.split_once(':')?;
    let rule = rule.trim();
    (!rule.is_empty() && !reason.trim().is_empty()).then(|| rule.to_owned())
}

/// Remove HTML comments outside inline code. `open` carries a comment across lines.
fn strip_comments(line: &str, open: &mut bool, rules: &mut Vec<String>) -> String {
    let mut out = String::new();
    let mut rest = line;
    loop {
        if *open {
            match rest.split_once("-->") {
                Some((_, after)) => {
                    *open = false;
                    rest = after;
                }
                None => return out,
            }
        }
        let comment = rest.find("<!--");
        let tick = rest.find('`');
        if let Some(t) = tick.filter(|&t| comment.is_some_and(|c| t < c)) {
            let (before, code) = rest.split_at(t);
            out.push_str(before);
            let ticks = code.len() - code.trim_start_matches('`').len();
            let (marker, body) = code.split_at(ticks);
            out.push_str(marker);
            let end = body.find(marker).map_or(0, |e| e + ticks);
            let (span, after) = body.split_at(end);
            out.push_str(span);
            rest = after;
            continue;
        }
        let Some(start) = comment else {
            out.push_str(rest);
            return out;
        };
        let (before, after) = rest.split_at(start);
        out.push_str(before);
        let body = after.strip_prefix("<!--").unwrap_or(after);
        if let Some((inner, _)) = body.split_once("-->")
            && let Some(rule) = stet_rule(inner)
        {
            rules.push(rule);
        }
        *open = true;
        rest = body;
    }
}

fn blank(out: &mut String, span: &str) {
    out.extend(span.chars().map(|c| if c == '\n' { '\n' } else { ' ' }));
}

/// Byte length of the skipped span that starts at `rest`, if one does.
fn skipped_span(rest: &str, previous: Option<char>) -> Option<usize> {
    if rest.starts_with('`') {
        let ticks = rest.len() - rest.trim_start_matches('`').len();
        let (marker, body) = rest.split_at(ticks);
        return Some(body.find(marker).map_or(ticks, |e| e + 2 * ticks));
    }
    if let Some(body) = rest.strip_prefix("](") {
        let mut depth = 0usize;
        for (i, c) in body.char_indices() {
            match c {
                '(' => depth += 1,
                ')' if depth == 0 => return Some(i + 3),
                ')' => depth -= 1,
                '\n' => break,
                _ => {}
            }
        }
        return None;
    }
    if rest.starts_with("http://") || rest.starts_with("https://") {
        let end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '>' | '"' | ']'))
            .unwrap_or(rest.len());
        let url = rest.get(..end).unwrap_or(rest);
        return Some(url.trim_end_matches(['.', ',', ';', ':', '!', '?']).len());
    }
    if let Some(body) = rest.strip_prefix('<') {
        if body.starts_with(|c: char| c.is_ascii_alphabetic() || c == '/' || c == '!') {
            return body.find('>').map(|e| e + 2);
        }
        return None;
    }
    // A quoted mention ("avoid \"delve\""); `5"` is an inch mark, not an opening quote.
    if previous.is_none_or(|c| !c.is_alphanumeric())
        && let Some(body) = rest.strip_prefix('"')
    {
        return body.find('"').filter(|&e| e <= 300).map(|e| e + 2);
    }
    None
}

fn mask(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    let mut previous = None;
    while let Some(c) = rest.chars().next() {
        let skip = skipped_span(rest, previous).filter(|&n| n > 0);
        let len = skip.unwrap_or(c.len_utf8());
        let (span, after) = rest.split_at_checked(len).unwrap_or((rest, ""));
        if skip.is_some() {
            blank(&mut out, span);
        } else {
            out.push_str(span);
        }
        previous = span.chars().next_back();
        rest = after;
    }
    out
}

/// The text after a list marker, if the trimmed line is a list item.
pub fn item_body(trimmed: &str) -> Option<&str> {
    if let Some(body) = ["- ", "* ", "+ "]
        .iter()
        .find_map(|m| trimmed.strip_prefix(m))
    {
        return Some(body);
    }
    let digits = trimmed.len()
        - trimmed
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .len();
    let after = trimmed.get(digits..)?;
    (digits > 0)
        .then(|| {
            after
                .strip_prefix(". ")
                .or_else(|| after.strip_prefix(") "))
        })
        .flatten()
}

fn is_heading(trimmed: &str) -> bool {
    let body = trimmed.trim_start_matches('#');
    let hashes = trimmed.len() - body.len();
    (1..=6).contains(&hashes) && body.starts_with([' ', '\t'])
}

fn is_rule_line(trimmed: &str) -> bool {
    trimmed.len() >= 3
        && ["-", "*", "_", "="]
            .iter()
            .any(|c| trimmed.replace(' ', "").replace(c, "").is_empty())
}

fn is_table_delimiter(trimmed: &str) -> bool {
    trimmed.contains('|')
        && trimmed.contains('-')
        && trimmed.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

/// The fence character and length that open a code block.
fn fence_open(trimmed: &str) -> Option<(char, usize)> {
    let c = trimmed.chars().next().filter(|&c| c == '`' || c == '~')?;
    let body = trimmed.trim_start_matches(c);
    let n = trimmed.len() - body.len();
    (n >= 3 && !(c == '`' && body.contains('`'))).then_some((c, n))
}

#[derive(Default)]
struct Scanner {
    doc: Document,
    block: Option<Block>,
    pending: Vec<String>,
    fence: Option<(char, usize)>,
    comment: bool,
    quote: bool,
    table: bool,
    list: bool,
    previous_blank: bool,
}

impl Scanner {
    fn flush(&mut self) {
        let Some(mut block) = self.block.take() else {
            return;
        };
        block.text = mask(&block.raw);
        let last = block.first_line + block.raw.matches('\n').count();
        for rule in self.pending.drain(..) {
            self.doc.stets.push(Stet {
                from: block.first_line,
                to: last,
                rule,
            });
        }
        self.doc.blocks.push(block);
    }

    fn start(&mut self, kind: Kind, number: usize, line: &str) {
        self.flush();
        self.block = Some(Block {
            kind,
            first_line: number,
            raw: line.to_owned(),
            text: String::new(),
        });
    }

    /// Append to the current block, padding skipped lines so line numbers stay true.
    fn append(&mut self, number: usize, line: &str) {
        match &mut self.block {
            Some(block) => {
                let next = block.first_line + block.raw.matches('\n').count() + 1;
                for _ in next..=number {
                    block.raw.push('\n');
                }
                block.raw.push_str(line);
            }
            None => self.start(Kind::Paragraph, number, line),
        }
    }

    fn line(&mut self, number: usize, source: &str, next: Option<&str>) {
        if let Some((c, n)) = self.fence {
            self.doc.lines.push((number, source.to_owned()));
            let t = source.trim();
            if t.chars().take_while(|&x| x == c).count() >= n && t.trim_start_matches(c).is_empty()
            {
                self.fence = None;
            }
            return;
        }
        let was_comment = self.comment;
        let mut rules = Vec::new();
        let line = strip_comments(source, &mut self.comment, &mut rules);
        let trimmed = line.trim();
        self.doc.lines.push((number, line.clone()));
        if trimmed.is_empty() {
            if !rules.is_empty() {
                // A `stet` on its own line covers the next block.
                self.flush();
                self.pending.extend(rules);
            }
            if was_comment || source.contains("<!--") {
                return;
            }
            self.flush();
            self.quote = false;
            self.table = false;
            self.previous_blank = true;
            return;
        }
        for rule in rules {
            self.doc.stets.push(Stet {
                from: number,
                to: number,
                rule,
            });
        }
        self.table &= trimmed.contains('|');
        let previous_blank = std::mem::replace(&mut self.previous_blank, false);
        let indented = line.starts_with("    ") || line.starts_with('\t');
        if let Some(fence) = fence_open(trimmed) {
            self.flush();
            self.fence = Some(fence);
        } else if indented && previous_blank && !self.list && self.block.is_none() {
            self.previous_blank = true;
        } else if trimmed.starts_with('>') {
            self.flush();
            self.quote = true;
        } else if self.table && trimmed.contains('|') {
        } else if trimmed.starts_with('|')
            || (trimmed.contains('|') && next.is_some_and(|n| is_table_delimiter(n.trim())))
        {
            self.flush();
            self.table = true;
        } else if source.contains("prose-ok") {
        } else if is_rule_line(trimmed) {
            self.flush();
        } else if is_heading(trimmed) {
            self.quote = false;
            self.list = false;
            self.start(Kind::Heading, number, &line);
            self.flush();
        } else if item_body(trimmed).is_some() {
            self.quote = false;
            self.list = true;
            self.start(Kind::Item, number, &line);
        } else if !self.quote {
            if previous_blank && !indented {
                self.list = false;
            }
            if previous_blank {
                self.flush();
            }
            self.append(number, &line);
        }
    }
}

pub fn parse(text: &str) -> Document {
    let mut scanner = Scanner::default();
    let mut lines = text
        .trim_start_matches('\u{feff}')
        .lines()
        .enumerate()
        .peekable();
    if let Some((_, first)) = lines.peek()
        && first.trim_end() == "---"
        && let Some(close) = lines
            .clone()
            .skip(1)
            .position(|(_, line)| line.trim_end() == "---")
    {
        for _ in 0..=close + 1 {
            lines.next();
        }
    }
    while let Some((i, line)) = lines.next() {
        let next = lines.peek().map(|(_, l)| *l);
        scanner.line(i + 1, line, next);
    }
    scanner.flush();
    scanner.doc
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn unclosed_leading_rule_is_not_consumed_as_front_matter() {
        let doc = parse("---\n\nBody text.\n");
        assert_eq!(doc.lines.first(), Some(&(1, "---".to_owned())));
        assert_eq!(doc.blocks.len(), 1);
        assert_eq!(doc.blocks[0].first_line, 3);
        assert_eq!(doc.blocks[0].raw, "Body text.");
    }

    #[test]
    fn closed_front_matter_is_consumed_with_true_line_numbers() {
        let doc = parse("---\ntitle: demo\n---\n\nBody text.\n");
        assert_eq!(doc.lines.first(), Some(&(4, String::new())));
        assert_eq!(doc.blocks.len(), 1);
        assert_eq!(doc.blocks[0].first_line, 5);
        assert_eq!(doc.blocks[0].raw, "Body text.");
    }
}
