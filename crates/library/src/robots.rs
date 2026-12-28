//! Audited in-tree RFC 9309 `robots.txt` parser and matcher (#257).
//!
//! Zero-backtracking linear-time implementation supporting RFC 9309 group selection,
//! percent-encoding normalization, `*` / `$` pattern matching, longest-match tie breaking
//! (`Allow` wins ties), and `Crawl-delay`.
//!
//! Input is bounded: only the first [`MAX_ROBOTS_BYTES`] of a document are parsed (RFC 9309 §2.5
//! requires at least 500 KiB), at most [`MAX_RULES`] rules are kept, and a pattern is at most
//! [`MAX_PATTERN_LEN`] bytes. Matching one pattern costs `O(|pattern| + |path|)`.

use url::Url;

/// Upper bound applied to `robots.txt` `Crawl-delay` values (in seconds).
pub(crate) const MAX_CRAWL_DELAY_SECS: f32 = 60.0;

/// Most bytes of a `robots.txt` document that are fetched and parsed: 512 KiB, above the 500 KiB
/// parsers must support (RFC 9309 §2.5). Anything beyond is ignored.
pub(crate) const MAX_ROBOTS_BYTES: usize = 512 * 1024;

/// Most `Allow` / `Disallow` rules kept across all groups of one document; later rules are ignored.
pub(crate) const MAX_RULES: usize = 10_000;

/// Longest normalized rule pattern in bytes. A longer `Disallow` is truncated to this length (which
/// only blocks more); a longer `Allow` is dropped (which only allows less).
pub(crate) const MAX_PATTERN_LEN: usize = 4096;

/// Parsed `robots.txt` rule set and optional `Crawl-delay` for one user agent.
#[derive(Debug, Clone, PartialEq)]
pub struct Robot {
    rules: Vec<Rule>,
    /// Polite delay in seconds declared via `Crawl-delay`, if valid and non-negative, clamped to
    /// `0.0..=60.0`.
    pub delay: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Rule {
    allow: bool,
    pattern: String,
}

#[derive(Default)]
struct RawGroup {
    agents: Vec<String>,
    rules: Vec<Rule>,
    delay: Option<f32>,
}

impl Robot {
    /// Parse a `robots.txt` document for `agent` per RFC 9309 (§2.1–§2.2).
    #[must_use]
    pub fn parse(agent: &str, body: &str) -> Self {
        let body = bounded(body);
        let body = body.strip_prefix('\u{FEFF}').unwrap_or(body);
        let mut groups: Vec<RawGroup> = Vec::new();
        let mut current = RawGroup::default();
        let mut seen_non_ua_rule = false;
        let mut rule_total = 0usize;

        for raw_line in body.lines() {
            let line = raw_line.trim_end_matches('\r');
            let without_comment = line.split('#').next().unwrap_or("");
            let trimmed = without_comment.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((raw_field, raw_val)) = trimmed.split_once(':') else {
                continue;
            };
            let field = raw_field.trim();
            let val = raw_val.trim();

            if field.eq_ignore_ascii_case("user-agent") {
                if seen_non_ua_rule {
                    if !current.agents.is_empty() {
                        groups.push(std::mem::take(&mut current));
                    }
                    seen_non_ua_rule = false;
                }
                let ua = val.to_ascii_lowercase();
                if !ua.is_empty() {
                    current.agents.push(ua);
                }
            } else if field.eq_ignore_ascii_case("allow") {
                seen_non_ua_rule = true;
                if !current.agents.is_empty() && !val.is_empty() {
                    push_rule(&mut current.rules, &mut rule_total, true, val);
                }
            } else if field.eq_ignore_ascii_case("disallow") {
                seen_non_ua_rule = true;
                // Per RFC 9309 §2.2.2, empty `Disallow:` means allow everything (no disallow rule).
                if !current.agents.is_empty() && !val.is_empty() {
                    push_rule(&mut current.rules, &mut rule_total, false, val);
                }
            } else if field.eq_ignore_ascii_case("crawl-delay") {
                seen_non_ua_rule = true;
                if !current.agents.is_empty()
                    && let Ok(d) = val.parse::<f32>()
                    && d.is_finite()
                    && d >= 0.0
                {
                    let clamped = d.clamp(0.0, MAX_CRAWL_DELAY_SECS);
                    current.delay = Some(current.delay.map_or(clamped, |prev| prev.max(clamped)));
                }
            }
            // Other directives (`Sitemap`, etc.) are ignored without splitting groups.
        }
        if !current.agents.is_empty() {
            groups.push(current);
        }

        select_groups(agent, groups)
    }

    /// Return whether crawling `url` is allowed by the active rule set (longest pattern wins;
    /// `Allow` wins exact-length ties; default `true` if no rule matches).
    #[must_use]
    pub fn allowed(&self, url: &str) -> bool {
        if self.rules.is_empty() {
            return true;
        }
        self.allowed_normalized(&target_path(url))
    }

    /// Return whether crawling a pre-parsed `Url` is allowed without re-parsing it.
    #[must_use]
    pub fn allowed_url(&self, url: &Url) -> bool {
        if self.rules.is_empty() {
            return true;
        }
        self.allowed_normalized(&target_path_url(url))
    }

    fn allowed_normalized(&self, path: &str) -> bool {
        let mut best: Option<(usize, bool)> = None;
        for rule in &self.rules {
            if matches(&rule.pattern, path) {
                let cand = (rule.pattern.len(), rule.allow);
                if best.is_none_or(|b| cand > b) {
                    best = Some(cand);
                }
            }
        }
        best.is_none_or(|(_, allow)| allow)
    }
}

/// The first [`MAX_ROBOTS_BYTES`] of `body`, cut at a line boundary so a partial rule is never read.
fn bounded(body: &str) -> &str {
    if body.len() < MAX_ROBOTS_BYTES {
        return body;
    }
    let mut end = MAX_ROBOTS_BYTES;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    let head = &body[..end];
    head.rfind('\n').map_or("", |nl| &head[..=nl])
}

/// Keep one rule unless the document already holds [`MAX_RULES`], bounding a pattern to
/// [`MAX_PATTERN_LEN`] in the direction that never relaxes a `Disallow`.
fn push_rule(rules: &mut Vec<Rule>, total: &mut usize, allow: bool, raw: &str) {
    if *total >= MAX_RULES {
        return;
    }
    let mut pattern = normalize_path(raw);
    if pattern.len() > MAX_PATTERN_LEN {
        if allow {
            return;
        }
        // `normalize_path` output is ASCII, so any byte index is a char boundary.
        pattern.truncate(MAX_PATTERN_LEN);
    }
    *total += 1;
    rules.push(Rule { allow, pattern });
}

/// Select the most specific matching agent group(s) per RFC 9309 §2.2.1, merging all matching
/// groups that tie for longest matched `User-agent` length, or falling back to `*` groups.
fn select_groups(agent: &str, groups: Vec<RawGroup>) -> Robot {
    let agent_full = agent.trim().to_ascii_lowercase();
    let product_token = agent_full
        .split(['/', ' ', '\t'])
        .next()
        .unwrap_or("")
        .to_string();

    let mut specific_max = 0usize;
    let mut group_scores: Vec<(Option<usize>, bool, RawGroup)> = Vec::with_capacity(groups.len());

    for g in groups {
        let mut best_specific = None::<usize>;
        let mut has_wildcard = false;
        for ua in &g.agents {
            if ua == "*" {
                has_wildcard = true;
                continue;
            }
            if let Some(len) = match_agent(&agent_full, &product_token, ua)
                && best_specific.is_none_or(|cur| len > cur)
            {
                best_specific = Some(len);
            }
        }
        if let Some(len) = best_specific
            && len > specific_max
        {
            specific_max = len;
        }
        group_scores.push((best_specific, has_wildcard, g));
    }

    let mut rules = Vec::new();
    let mut delay: Option<f32> = None;

    if specific_max > 0 {
        for (spec, _, g) in group_scores {
            if spec == Some(specific_max) {
                rules.extend(g.rules);
                if let Some(d) = g.delay {
                    delay = Some(delay.map_or(d, |prev| prev.max(d)));
                }
            }
        }
    } else {
        for (_, has_wildcard, g) in group_scores {
            if has_wildcard {
                rules.extend(g.rules);
                if let Some(d) = g.delay {
                    delay = Some(delay.map_or(d, |prev| prev.max(d)));
                }
            }
        }
    }

    Robot { rules, delay }
}

fn match_agent(agent_full: &str, product_token: &str, ua: &str) -> Option<usize> {
    if ua.is_empty() {
        return None;
    }
    if agent_full == ua
        || (!ua.contains('/') && !product_token.is_empty() && product_token.starts_with(ua))
    {
        return Some(ua.len());
    }
    None
}

/// Normalize percent-encoding per RFC 9309 §2.2.2:
/// - `%XX` decoding to RFC 3986 unreserved (`A-Z`, `a-z`, `0-9`, `-`, `.`, `_`, `~`) is unencoded.
/// - Other valid `%XX` escapes are emitted with uppercase hex digits (e.g. `%2f` -> `%2F`).
/// - Non-ASCII bytes are percent-encoded as uppercase `%XX`.
fn normalize_path(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_digit(bytes[i + 1]), hex_digit(bytes[i + 2]))
        {
            let decoded = (hi << 4) | lo;
            if is_unreserved(decoded) {
                out.push(decoded as char);
            } else {
                out.push('%');
                out.push(HEX[(decoded >> 4) as usize] as char);
                out.push(HEX[(decoded & 0x0f) as usize] as char);
            }
            i += 3;
            continue;
        }
        let b = bytes[i];
        if b.is_ascii() {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
        i += 1;
    }
    out
}

const fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

const fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn target_path_url(parsed: &Url) -> String {
    let p = if parsed.path().is_empty() {
        "/"
    } else {
        parsed.path()
    };
    if let Some(q) = parsed.query() {
        normalize_path(&format!("{p}?{q}"))
    } else {
        normalize_path(p)
    }
}

/// Extract normalized path and optional `?query` from a URL (or relative path).
fn target_path(url: &str) -> String {
    if let Ok(parsed) = Url::parse(url) {
        return target_path_url(&parsed);
    }
    let raw = if url.starts_with('/') {
        url.split('#').next().unwrap_or("/")
    } else {
        "/"
    };
    normalize_path(raw)
}

/// Linear-time wildcard matcher per RFC 9309 §2.2.3: `O(|pattern| + |path|)`, no backtracking.
///
/// The pattern (minus an optional trailing `$` anchor) splits on `*` into literal segments. The
/// first must be a prefix of `path`; each later one is taken at its leftmost occurrence after the
/// previous one (greedy leftmost is optimal and never needs to be revisited); with `$` the last
/// must also be a suffix. Each search is a linear two-way `str::find` over a haystack that only
/// moves forward.
fn matches(pattern: &str, path: &str) -> bool {
    let (pat, anchored) = match pattern.strip_suffix('$') {
        Some(p) => (p, true),
        None => (pattern, false),
    };
    let mut segments = pat.split('*');
    let first = segments.next().unwrap_or("");
    let Some(mut hay) = path.strip_prefix(first) else {
        return false;
    };
    if !pat.contains('*') {
        // No wildcard: a plain prefix (or, with `$`, the whole path).
        return !anchored || hay.is_empty();
    }
    let mut rest: Vec<&str> = segments.collect();
    if anchored {
        // The last segment (possibly empty, as in `*$`) must close the path.
        let tail = rest.pop().unwrap_or("");
        let Some(body) = hay.strip_suffix(tail) else {
            return false;
        };
        hay = body;
    }
    for seg in rest {
        if seg.is_empty() {
            continue;
        }
        match hay.find(seg) {
            Some(at) => hay = &hay[at + seg.len()..],
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn group_selection_prefers_most_specific_agent_and_merges_ties() {
        let txt = "\
User-agent: *
Disallow: /

User-agent: footnote
Disallow: /almost

User-agent: footnotedocs
Disallow: /private/
Crawl-delay: 1.5

User-agent: FootnoteDocs
Allow: /private/public.html
Crawl-delay: 2.0
";
        let robot = Robot::parse("FootnoteDocs/0.1 (+https://example.org)", txt);
        assert!(robot.allowed("https://example.com/docs/intro"));
        assert!(!robot.allowed("https://example.com/private/secret"));
        assert!(robot.allowed("https://example.com/private/public.html"));
        // Merged max crawl-delay across tied specific groups:
        assert_eq!(robot.delay, Some(2.0));

        // Unrelated agent falls back to `*`:
        let other = Robot::parse("OtherBot", txt);
        assert!(!other.allowed("https://example.com/docs/intro"));
        assert_eq!(other.delay, None);
    }

    #[test]
    fn consecutive_user_agents_and_sitemap_do_not_split_group() {
        let txt = "\
User-agent: alpha
Sitemap: https://example.com/sitemap.xml
User-agent: FootnoteDocs
Disallow: /blocked/
";
        let r_alpha = Robot::parse("alpha", txt);
        let r_fn = Robot::parse("FootnoteDocs", txt);
        assert!(!r_alpha.allowed("https://example.com/blocked/x"));
        assert!(!r_fn.allowed("https://example.com/blocked/x"));
        assert!(r_fn.allowed("https://example.com/open"));
    }

    #[test]
    fn longest_match_precedence_and_allow_breaks_equal_ties() {
        let txt = "\
User-agent: *
Disallow: /docs/
Allow: /docs/api/
Disallow: /docs/api/internal/
Disallow: /tie
Allow: /tie
";
        let r = Robot::parse("FootnoteDocs", txt);
        assert!(!r.allowed("https://example.com/docs/page"));
        assert!(r.allowed("https://example.com/docs/api/guide"));
        assert!(!r.allowed("https://example.com/docs/api/internal/key"));
        assert!(r.allowed("https://example.com/tie"));
    }

    #[test]
    fn empty_disallow_allows_everything() {
        let txt = "\
User-agent: *
Disallow:
";
        let r = Robot::parse("FootnoteDocs", txt);
        assert!(r.allowed("https://example.com/"));
        assert!(r.allowed("https://example.com/anything/at/all"));
    }

    #[test]
    fn wildcards_anchors_and_query_strings() {
        let txt = "\
User-agent: *
Disallow: /*.pdf$
Disallow: /*?sort=
Allow: /papers/*.pdf$
";
        let r = Robot::parse("FootnoteDocs", txt);
        assert!(!r.allowed("https://example.com/a/b/report.pdf"));
        // `$` anchor prevents matching when suffix continues:
        assert!(r.allowed("https://example.com/a/b/report.pdf.html"));
        // Longer Allow overrides shorter Disallow:
        assert!(r.allowed("https://example.com/papers/rfc9309.pdf"));
        // Query string rules match:
        assert!(!r.allowed("https://example.com/docs/list?sort=asc"));
        assert!(r.allowed("https://example.com/docs/list?page=2"));
    }

    #[test]
    fn percent_encoding_unreserves_tilde_and_preserves_reserved_slashes() {
        let txt = "\
User-agent: *
Disallow: /%7euser/secret
Disallow: /dir%2Fsub
";
        let r = Robot::parse("FootnoteDocs", txt);
        // `%7e` normalizes to `~` (unreserved):
        assert!(!r.allowed("https://example.com/~user/secret"));
        assert!(!r.allowed("https://example.com/%7Euser/secret"));
        // `%2f` normalizes to `%2F` (reserved), distinct from literal `/`:
        assert!(!r.allowed("https://example.com/dir%2fsub"));
        assert!(!r.allowed("https://example.com/dir%2Fsub"));
        assert!(r.allowed("https://example.com/dir/sub"));
    }

    #[test]
    fn handles_utf8_bom_crlf_comments_and_crawl_delay() {
        let txt = "\u{FEFF}# leading comment\r\n\
User-agent: * # wildcard\r\n\
Disallow: /tmp/ # block tmp\r\n\
Crawl-delay: 2.5 # seconds\r\n\
Crawl-delay: -1.0\r\n\
Crawl-delay: NaN\r\n";
        let r = Robot::parse("FootnoteDocs", txt);
        assert!(!r.allowed("https://example.com/tmp/a"));
        assert!(r.allowed("https://example.com/docs"));
        assert_eq!(r.delay, Some(2.5));
    }

    #[test]
    fn pathological_wildcards_avoid_backtracking_blowup() {
        let pattern = format!("/{}b$", "a*".repeat(40));
        let path = format!("/{}", "a".repeat(200));
        let txt = format!("User-agent: *\nDisallow: {pattern}\n");
        let r = Robot::parse("FootnoteDocs", &txt);

        let started = Instant::now();
        let allowed = r.allowed(&format!("https://example.com{path}"));
        let elapsed = started.elapsed();
        assert!(allowed);
        assert!(
            elapsed.as_millis() < 50,
            "wildcard match took too long: {elapsed:?}"
        );
    }

    #[test]
    fn matches_is_linear_for_a_long_wildcard_pattern() {
        // Used to cost O(|pattern| * |path|) of backtracking: `*`, 10 000 `a`, then an anchored `b`.
        let pattern = format!("/*{}b$", "a".repeat(10_000));
        let path = "/".to_string() + &"a".repeat(10_000);
        let started = Instant::now();
        assert!(!matches(&pattern, &path));
        assert!(matches(&pattern, &format!("{path}b")));
        assert!(
            started.elapsed().as_millis() < 250,
            "took {:?}",
            started.elapsed()
        );

        // Many wildcards over a long path that never completes the last segment.
        let pattern = format!("/{}b$", "*a".repeat(5_000));
        let path = "/".to_string() + &"a".repeat(50_000);
        let started = Instant::now();
        assert!(!matches(&pattern, &path));
        assert!(matches(&pattern, &format!("{path}b")));
        assert!(
            started.elapsed().as_millis() < 250,
            "took {:?}",
            started.elapsed()
        );
    }

    /// Exponential-time reference matcher (RFC 9309 §2.2.3 semantics) for small inputs.
    fn reference(pat: &[u8], anchored: bool, path: &[u8]) -> bool {
        fn go(p: &[u8], anchored: bool, s: &[u8], i: usize, j: usize) -> bool {
            if i == p.len() {
                return !anchored || j == s.len();
            }
            if p[i] == b'*' {
                return go(p, anchored, s, i + 1, j)
                    || (j < s.len() && go(p, anchored, s, i, j + 1));
            }
            j < s.len() && s[j] == p[i] && go(p, anchored, s, i + 1, j + 1)
        }
        go(pat, anchored, path, 0, 0)
    }

    #[test]
    fn matches_agrees_with_reference_exhaustively_on_small_inputs() {
        fn strings(alphabet: &[u8], max_len: usize) -> Vec<String> {
            let mut all = vec![String::new()];
            let mut frontier = vec![String::new()];
            for _ in 0..max_len {
                let mut next = Vec::new();
                for s in &frontier {
                    for &c in alphabet {
                        next.push(format!("{s}{}", c as char));
                    }
                }
                all.extend(next.iter().cloned());
                frontier = next;
            }
            all
        }
        let paths = strings(b"ab", 6);
        for base in strings(b"ab*", 5) {
            for anchored in [false, true] {
                let pattern = if anchored {
                    format!("{base}$")
                } else {
                    base.clone()
                };
                for path in &paths {
                    assert_eq!(
                        matches(&pattern, path),
                        reference(base.as_bytes(), anchored, path.as_bytes()),
                        "pattern {pattern:?} path {path:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn wildcard_edges_leading_trailing_empty_and_anchor() {
        assert!(matches("*", "/anything"));
        assert!(matches("/*", "/"));
        assert!(matches("*/x", "/a/x"));
        assert!(matches("/a**b", "/aXXb"));
        assert!(matches("/a*", "/a"));
        assert!(matches("/a*$", "/abc"));
        assert!(matches("/a*b*c$", "/a1b2c"));
        assert!(!matches("/a*b*c$", "/a1b2c3"));
        assert!(matches("/a*b*c", "/a1b2c3"));
        assert!(!matches("/a*bc$", "/abc/d"));
        // The anchored tail may not overlap the prefix: `/ab` + `*` + `b$` needs two `b`.
        assert!(!matches("/ab*b$", "/ab"));
        assert!(matches("/ab*b$", "/abb"));
        assert!(matches("/exact$", "/exact"));
        assert!(!matches("/exact$", "/exact/"));
        assert!(!matches("/b", "/a"));
    }

    #[test]
    fn precedence_is_unchanged_by_wildcard_rules() {
        let txt = "\
User-agent: *
Disallow: /*/private
Allow: /pub*/private
Disallow: /pub*/private/secret$
";
        let r = Robot::parse("FootnoteDocs", txt);
        assert!(!r.allowed("https://example.com/x/private"));
        assert!(r.allowed("https://example.com/public/private"));
        assert!(!r.allowed("https://example.com/public/private/secret"));
        assert!(r.allowed("https://example.com/public/private/secret/more"));
    }

    #[test]
    fn oversized_document_is_cut_at_the_byte_cap_on_a_line_boundary() {
        let filler = "# padding\n".repeat(MAX_ROBOTS_BYTES / 10);
        let txt = format!("User-agent: *\nDisallow: /early\n{filler}Disallow: /late\n");
        assert!(txt.len() > MAX_ROBOTS_BYTES);
        let r = Robot::parse("FootnoteDocs", &txt);
        assert!(!r.allowed("https://example.com/early"));
        assert!(r.allowed("https://example.com/late"));

        // A rule straddling the cap is dropped whole instead of read as a shorter prefix.
        let pad = "#".repeat(MAX_ROBOTS_BYTES - "User-agent: *\n".len() - "Disallow: /ab".len());
        let txt = format!("User-agent: *\n{pad}\nDisallow: /abcdef\n");
        let r = Robot::parse("FootnoteDocs", &txt);
        assert!(r.allowed("https://example.com/abcdef"));
        assert!(r.allowed("https://example.com/abx"));

        // Multi-byte text across the cap must not panic.
        let wide = "é".repeat(MAX_ROBOTS_BYTES);
        let _ = Robot::parse(
            "FootnoteDocs",
            &format!("User-agent: *\n# {wide}\nDisallow: /x\n"),
        );
    }

    #[test]
    fn exact_byte_cap_drops_potentially_truncated_final_line() {
        let prefix = "User-agent: *\n";
        let tail = "Disallow: /ab";
        let pad = "#".repeat(MAX_ROBOTS_BYTES - prefix.len() - 1 - tail.len());
        let exact = format!("{prefix}{pad}\n{tail}");
        assert_eq!(exact.len(), MAX_ROBOTS_BYTES);
        let r = Robot::parse("FootnoteDocs", &exact);
        assert!(r.allowed("https://example.com/ab"));
        assert!(r.allowed("https://example.com/abcdef"));
        assert!(r.allowed("https://example.com/abx"));

        // An exact-cap body ending with a newline still keeps the completed final line.
        let tail_nl = "Disallow: /ab\n";
        let pad_nl = "#".repeat(MAX_ROBOTS_BYTES - prefix.len() - 1 - tail_nl.len());
        let exact_nl = format!("{prefix}{pad_nl}\n{tail_nl}");
        assert_eq!(exact_nl.len(), MAX_ROBOTS_BYTES);
        let r_nl = Robot::parse("FootnoteDocs", &exact_nl);
        assert!(!r_nl.allowed("https://example.com/ab"));
    }

    #[test]
    fn rule_count_is_capped() {
        let mut txt = String::from("User-agent: *\n");
        for i in 0..MAX_RULES + 500 {
            txt.push_str(&format!("Disallow: /p{i}/\n"));
        }
        assert!(txt.len() < MAX_ROBOTS_BYTES);
        let r = Robot::parse("FootnoteDocs", &txt);
        assert_eq!(r.rules.len(), MAX_RULES);
        assert!(!r.allowed("https://example.com/p0/x"));
        assert!(!r.allowed(&format!("https://example.com/p{}/x", MAX_RULES - 1)));
        assert!(r.allowed(&format!("https://example.com/p{}/x", MAX_RULES + 1)));
    }

    #[test]
    fn pattern_length_is_capped_without_relaxing_disallow() {
        let long = format!("/{}", "a".repeat(MAX_PATTERN_LEN * 2));
        let txt = format!(
            "User-agent: *\nDisallow: {long}\nAllow: /ok{}\n",
            "z".repeat(MAX_PATTERN_LEN)
        );
        let r = Robot::parse("FootnoteDocs", &txt);
        // The long `Disallow` is truncated (blocks a superset); the long `Allow` is dropped.
        assert_eq!(r.rules.len(), 1);
        assert_eq!(r.rules[0].pattern.len(), MAX_PATTERN_LEN);
        assert!(!r.allowed(&format!("https://example.com{long}")));
        assert!(r.allowed("https://example.com/elsewhere"));
    }

    #[test]
    fn crawl_delay_clamps_huge_values_and_ignores_invalid() {
        for (raw, expected) in [
            ("1e30", Some(60.0)),
            ("86400", Some(60.0)),
            ("60.1", Some(60.0)),
            ("60", Some(60.0)),
            ("1.5", Some(1.5)),
            ("0", Some(0.0)),
            ("inf", None),
            ("-inf", None),
            ("nan", None),
            ("NaN", None),
            ("-5", None),
        ] {
            let txt = format!("User-agent: *\nCrawl-delay: {raw}\n");
            let r = Robot::parse("FootnoteDocs", &txt);
            assert_eq!(r.delay, expected, "raw Crawl-delay={raw}");
            if let Some(d) = r.delay {
                assert!(d.is_finite());
                assert!((0.0..=60.0).contains(&d));
            }
        }
    }
}
