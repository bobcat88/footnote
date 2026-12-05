//! Fetch on miss (#301): when a search over a cached documentation site comes back weak, the pages most likely to hold the
//! answer are fetched live. This file is the pure part: the weak-result rule, the Sphinx `objects.inv` parser and the ranking of
//! candidate pages. Fetching is `crawl::Client::fetch_on_miss`.
use std::collections::HashSet;
use std::io::{BufRead, Read};
use url::Url;

/// Largest inventory after decompression (a zip bomb guard; numpy's is about 2 MB).
const MAX_INV: u64 = 16 * 1024 * 1024;
/// Most objects kept from one inventory (the largest real ones hold well under 100,000).
const MAX_OBJECTS: usize = 200_000;
/// Words that carry no topic; a query made only of them has no terms and is never "weak".
const STOP: &[&str] = &[
    "the", "and", "for", "how", "what", "does", "with", "that", "this", "from", "can", "are",
    "use", "using", "when", "which", "why", "its", "into", "not", "you", "your", "get", "set",
];

/// Topic words of a query: lowercase alphanumeric runs of 3 or more characters, minus `STOP`. `requests.Session.mount` gives
/// `requests`, `session`, `mount`.
pub fn terms(query: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    query
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|w| w.chars().count() >= 3 && !STOP.contains(&w.as_str()) && seen.insert(w.clone()))
        .collect()
}

/// Weak-result rule, deterministic and independent of the ranker's score scale (lexical, hybrid and reranked scores differ, and
/// the lexical ones are not returned). Of the first `TOP` hits take the one holding the most query terms in its title, path
/// and text (case-insensitive substring); the result is weak when there is no hit, or when that hit holds fewer than
/// `COVERAGE` of the terms. A strong result therefore has one passage that talks about (nearly) everything asked.
pub const TOP: usize = 3;
pub const COVERAGE: f64 = 0.6;

pub fn is_weak<'a>(query: &str, hits: impl IntoIterator<Item = &'a str>) -> bool {
    let want = terms(query);
    if want.is_empty() {
        return false;
    }
    let best = hits
        .into_iter()
        .take(TOP)
        .map(|h| {
            let h = h.to_lowercase();
            want.iter().filter(|t| h.contains(t.as_str())).count()
        })
        .max()
        .unwrap_or(0);
    (best as f64) < COVERAGE * want.len() as f64
}

/// One documented object of a Sphinx inventory.
#[derive(Debug, PartialEq)]
pub struct Object {
    pub name: String,
    /// Priority: 0 important, 1 normal, 2 unimportant (hidden objects, -1, are dropped).
    pub priority: i64,
    /// Relative to the inventory's folder; may carry `#anchor`.
    pub uri: String,
}

/// Parse an `objects.inv` (version 2): four text header lines, then zlib-compressed lines `name domain:role priority uri
/// dispname`; a `uri` ending in `$` stands for the name appended. `None` for anything else (version 1 is not supported) or for a
/// corrupt stream. A hostile site cannot exhaust memory: only the first `MAX_INV` decompressed bytes are read and at most
/// `MAX_OBJECTS` objects are kept; past either limit the objects found so far are returned.
pub fn parse(bytes: &[u8]) -> Option<Vec<Object>> {
    let mut rest = bytes;
    let mut first = &bytes[..0];
    for i in 0..4 {
        let at = rest.iter().position(|&b| b == b'\n')?;
        if i == 0 {
            first = &rest[..at];
        }
        rest = &rest[at + 1..];
    }
    if !first.starts_with(b"# Sphinx inventory version 2") {
        return None;
    }
    static LINE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    #[expect(clippy::expect_used, reason = "static regex literal is infallible")]
    let re = LINE.get_or_init(|| {
        regex::Regex::new(r"^(.+?)\s+(\S+)\s+(-?\d+)\s+(\S*)\s+(.*)$").expect("valid pattern")
    });
    let lines =
        std::io::BufReader::new(flate2::read::ZlibDecoder::new(rest).take(MAX_INV)).split(b'\n');
    let mut out = Vec::new();
    for line in lines {
        let line = line.ok()?;
        let line = String::from_utf8_lossy(&line);
        let Some(c) = re.captures(line.trim_end_matches('\r')) else {
            continue;
        };
        let Ok(priority) = c[3].parse::<i64>() else {
            continue;
        };
        let uri = c[4]
            .strip_suffix('$')
            .map_or_else(|| c[4].to_string(), |u| format!("{u}{}", &c[1]));
        if priority >= 0 && !uri.is_empty() {
            out.push(Object {
                name: c[1].to_string(),
                priority,
                uri,
            });
            if out.len() >= MAX_OBJECTS {
                break;
            }
        }
    }
    Some(out)
}

/// Pages (fragment dropped, deduplicated, inventory order) of the given URIs resolved against `base`, at most `cap`.
pub fn pages<'a>(uris: impl IntoIterator<Item = &'a str>, base: &Url, cap: usize) -> Vec<Url> {
    let mut out = Vec::new();
    if cap == 0 {
        return out;
    }
    let mut seen = HashSet::new();
    for u in uris {
        if out.len() >= cap {
            break;
        }
        let Ok(mut url) = base.join(u) else {
            continue;
        };
        url.set_fragment(None);
        if seen.insert(url.as_str().to_owned()) {
            out.push(url);
        }
    }
    out
}

/// How many of `want` are a whole alphanumeric part of `name`; a stack bitmask when `want` fits, no allocation per object.
fn count_hits(name: &str, want: &[String], ascii_ci: bool) -> usize {
    if want.len() > u64::BITS as usize {
        if ascii_ci {
            return want
                .iter()
                .filter(|t| {
                    name.split(|c: char| !c.is_alphanumeric())
                        .any(|part| part.eq_ignore_ascii_case(t))
                })
                .count();
        }
        let parts: HashSet<&str> = name.split(|c: char| !c.is_alphanumeric()).collect();
        return want.iter().filter(|t| parts.contains(t.as_str())).count();
    }
    let mut seen = 0u64;
    for part in name.split(|c: char| !c.is_alphanumeric()) {
        let pos = if ascii_ci {
            want.iter().position(|t| part.eq_ignore_ascii_case(t))
        } else {
            want.iter().position(|t| t == part)
        };
        if let Some(k) = pos {
            seen |= 1 << k;
        }
    }
    seen.count_ones() as usize
}

/// Pages of the objects the query names, best first, at most `cap`. A query word equal to an object's full name
/// (`requests.Session.mount`) ranks first, one that is the tail of a name (`Session.mount`) next, then objects whose name parts
/// hold at least half of the query's terms, by how many.
pub fn resolve(objects: &[Object], query: &str, base: &Url, cap: usize) -> Vec<Url> {
    let words: Vec<String> = query
        .split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric() && c != '_')
                .to_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect();
    let want = terms(query);
    let dotted: Vec<String> = words
        .iter()
        .filter(|w| w.contains('.'))
        .map(|w| format!(".{w}"))
        .collect();
    let mut scored: Vec<(usize, i64, usize)> = Vec::new(); // (score, priority, index)
    for (i, o) in objects.iter().enumerate() {
        let score = if o.name.is_ascii() {
            if words.iter().any(|w| o.name.eq_ignore_ascii_case(w)) {
                10_000
            } else if dotted.iter().any(|d| {
                o.name.len() >= d.len() && o.name[o.name.len() - d.len()..].eq_ignore_ascii_case(d)
            }) {
                5_000
            } else {
                let hit = count_hits(&o.name, &want, true);
                if hit == 0 || hit * 2 < want.len() {
                    0
                } else {
                    hit
                }
            }
        } else {
            let name = o.name.to_lowercase();
            if words.contains(&name) {
                10_000
            } else if dotted.iter().any(|d| name.ends_with(d.as_str())) {
                5_000
            } else {
                let hit = count_hits(&name, &want, false);
                if hit == 0 || hit * 2 < want.len() {
                    0
                } else {
                    hit
                }
            }
        };
        if score > 0 {
            scored.push((score, o.priority, i));
        }
    }
    scored.sort_by_key(|&(s, p, i)| (std::cmp::Reverse(s), p, i));
    pages(
        scored.iter().map(|&(_, _, i)| objects[i].uri.as_str()),
        base,
        cap,
    )
}

/// Sitemap pages whose path holds query terms, best first, at most `cap`: the fallback when the site has no inventory.
pub fn rank_urls(urls: &[Url], query: &str, cap: usize) -> Vec<Url> {
    let want = terms(query);
    let mut scored: Vec<(usize, usize)> = urls
        .iter()
        .enumerate()
        .map(|(i, u)| {
            let p = u.path().to_lowercase();
            (want.iter().filter(|t| p.contains(t.as_str())).count(), i)
        })
        .filter(|&(n, _)| n > 0 && n * 2 >= want.len())
        .collect();
    scored.sort_by_key(|&(n, i)| (std::cmp::Reverse(n), i));
    scored
        .into_iter()
        .take(cap)
        .map(|(_, i)| urls[i].clone())
        .collect()
}

/// An `objects.inv` as a test fixture.
#[expect(clippy::expect_used, reason = "in-memory zlib test fixture")]
pub fn inventory_fixture(lines: &str) -> Vec<u8> {
    use std::io::Write;
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    z.write_all(lines.as_bytes()).expect("in memory");
    let mut out = b"# Sphinx inventory version 2\n# Project: demo\n# Version: 1.0\n# The remainder of this file is compressed using zlib.\n".to_vec();
    out.extend(z.finish().expect("in memory"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const INV: &str = "requests.Session py:class 1 api/#$ -\nrequests.Session.mount py:method 1 api/#$ -\n\
                       requests.get py:function 1 api/#$ -\nquickstart std:doc -1 user/quickstart/ Quickstart\n\
                       Making a Request std:label 1 user/quickstart/#make-a-request Make a request\n\
                       adapters std:label 2 user/advanced/#transport-adapters Transport Adapters\n";

    #[test]
    fn weak_rule_needs_one_top_passage_holding_most_terms() {
        assert!(is_weak("mount adapter prefix", []));
        assert!(
            is_weak(
                "mount adapter prefix",
                [
                    "session pooling",
                    "cookies",
                    "retries",
                    "mount adapter prefix"
                ]
            ),
            "4th hit is not looked at"
        );
        assert!(!is_weak(
            "mount adapter prefix",
            ["unrelated", "Session.mount(prefix, adapter)"]
        ));
        assert!(
            !is_weak("how to the", []),
            "no topic terms, nothing to judge"
        );
    }

    #[test]
    fn resolve_edge_cases_are_pinned() {
        let o = |n: &str, u: &str| Object {
            name: n.into(),
            priority: 1,
            uri: u.into(),
        };
        let objs = [
            o("Pkg.Mod.Fn", "a/#1"),
            o("pkg.other_thing", "b/#2"),
            o("caf{e9}.cr{e8}me", "c/#3"),
            o("pkg.mod", "d/#4"),
        ];
        let base = Url::parse("https://d.dev/").unwrap();
        let got = |q: &str| {
            resolve(&objs, q, &base, 9)
                .iter()
                .map(Url::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(got("MOD.fn"), ["https://d.dev/a/", "https://d.dev/d/"]);
        assert_eq!(
            got("pkg.mod"),
            ["https://d.dev/d/", "https://d.dev/a/", "https://d.dev/b/"]
        );
        assert_eq!(
            got("pkg mod fn"),
            ["https://d.dev/a/", "https://d.dev/d/", "https://d.dev/b/"]
        );
        assert_eq!(got("other_thing pkg"), ["https://d.dev/b/"]);
        assert_eq!(got("caf{e9} cr{e8}me"), ["https://d.dev/c/"]);
        assert!(got("").is_empty());
        assert!(got("zz").is_empty());
    }

    #[test]
    fn inventory_is_parsed_and_a_symbol_resolves_to_its_page() {
        let objs = parse(&inventory_fixture(INV)).unwrap();
        assert_eq!(objs.len(), 5, "the -1 object is hidden");
        assert_eq!(
            objs[1],
            Object {
                name: "requests.Session.mount".into(),
                priority: 1,
                uri: "api/#requests.Session.mount".into()
            }
        );
        let base = Url::parse("https://docs.example.dev/en/latest/").unwrap();
        let got = |q: &str| {
            resolve(&objs, q, &base, 3)
                .iter()
                .map(Url::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            got("requests.Session.mount"),
            ["https://docs.example.dev/en/latest/api/"]
        );
        assert_eq!(
            got("how does Session.mount work?"),
            ["https://docs.example.dev/en/latest/api/"]
        );
        assert_eq!(
            got("transport adapters"),
            ["https://docs.example.dev/en/latest/user/advanced/"]
        );
        assert!(got("pagination cursor").is_empty());
        assert_eq!(
            pages(objs.iter().map(|o| o.uri.as_str()), &base, usize::MAX).len(),
            3
        );
        assert!(parse(b"not an inventory\n\n\n\nxx").is_none());
    }

    #[test]
    fn sitemap_fallback_ranks_by_path_terms() {
        let u: Vec<Url> = ["a/index", "a/timeouts", "a/retry-timeouts"]
            .map(|p| Url::parse(&format!("https://x.dev/{p}")).unwrap())
            .into();
        let r = rank_urls(&u, "retry timeouts", 5);
        assert_eq!(r[0], u[2]);
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn resolve_caps_early_and_matches_ascii_case_insensitively() {
        let base = Url::parse("https://d.dev/").unwrap();
        let objs = vec![
            Object {
                name: "Requests.Session.Mount".into(),
                priority: 1,
                uri: "a.html#frag1".into(),
            },
            Object {
                name: "Requests.Session.Get".into(),
                priority: 1,
                uri: "a.html#frag2".into(),
            },
            Object {
                name: "Requests.Session.Post".into(),
                priority: 1,
                uri: "b.html".into(),
            },
            Object {
                name: "Requests.Session.Put".into(),
                priority: 1,
                uri: "c.html".into(),
            },
        ];
        let got = resolve(&objs, "requests.session.mount requests session", &base, 2);
        assert_eq!(
            got,
            vec![
                Url::parse("https://d.dev/a.html").unwrap(),
                Url::parse("https://d.dev/b.html").unwrap(),
            ]
        );
    }

    #[test]
    fn count_hits_handles_more_than_a_machine_word_case_insensitively() {
        let want: Vec<String> = (0..65).map(|i| format!("term{i}")).collect();
        assert_eq!(count_hits("TERM0 TERM64", &want, true), 2);
    }

    #[test]
    fn a_hostile_inventory_is_bounded_by_object_count_and_size() {
        // Millions of minimal lines would otherwise become millions of `Object`s.
        let minimal = "a b:c 1 d x\n".repeat(MAX_OBJECTS + 100_000);
        let objs = parse(&inventory_fixture(&minimal)).unwrap();
        assert_eq!(objs.len(), MAX_OBJECTS);
        // Long lines hit the decompressed-size cap first: far fewer objects, none past the cap.
        let long = format!("{} b:c 1 d x\n", "n".repeat(400)).repeat(60_000);
        assert!(long.len() as u64 > MAX_INV);
        let objs = parse(&inventory_fixture(&long)).unwrap();
        assert!(!objs.is_empty());
        assert!((objs.len() * 400) as u64 <= MAX_INV);
        assert!(objs.len() < 60_000);
    }

    #[test]
    fn pages_stops_at_its_cap() {
        let base = Url::parse("https://d.dev/").unwrap();
        let uris: Vec<String> = (0..50).map(|i| format!("p{i}.html")).collect();
        assert_eq!(pages(uris.iter().map(String::as_str), &base, 7).len(), 7);
    }
}
