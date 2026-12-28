//! Fetch on miss (#301): a docs search whose results are weak fetches the pages most likely to answer it, live, into the cache
//! entry, and is searched again. The weak rule is `footnote_library::miss::is_weak`; the page choice and the politeness and scope
//! rules are `crawl::Client::fetch_on_miss`. Keyword-first: the new pages are indexed for keywords at once and get their
//! embeddings with the next `docs refresh` or `docs embed`.
use crate::refresh::{self, Sidecar};
use footnote_library::crawl::Client;
use serde_json::Value;
use std::path::Path;

/// Most pages fetched for one query, across all docs entries.
pub const CAP: usize = 3;

/// The text a hit is judged on.
fn hit_text(h: &Value) -> String {
    ["heading", "path", "text", "snippet"]
        .iter()
        .filter_map(|k| h[k].as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn weak(query: &str, hits: &[Value]) -> bool {
    let texts: Vec<String> = hits.iter().map(hit_text).collect();
    footnote_library::miss::is_weak(query, texts.iter().map(String::as_str))
}

/// Fetch up to `room` pages for `query` into the docs entry `db` and index them; the URLs fetched. Empty for a database that is
/// not a crawled docs entry, when nothing was found, and on any error (a failed live fetch must never fail the search).
pub fn rescue(db: &Path, query: &str, room: usize) -> Vec<String> {
    let dir = db.with_extension("pages");
    let sidecar_path = dir.join("refresh.json");
    if footnote_core::no_links(&dir).is_err() {
        return Vec::new();
    }
    let Ok(side) = Sidecar::load(&sidecar_path) else {
        return Vec::new();
    };
    let scope = side.scope.clone();
    let found = Client::default().fetch_on_miss(&scope, query, &side.known(), room);
    if found.is_empty() {
        return Vec::new();
    }
    let Ok(_entry_lock) = crate::docs::lock_entry(db) else {
        return Vec::new();
    };
    if footnote_core::no_links(&dir).is_err() {
        return Vec::new();
    }
    let Ok(mut side) = Sidecar::load(&sidecar_path) else {
        return Vec::new();
    };
    if side.scope != scope {
        return Vec::new();
    }
    let known = side.known();
    let found: Vec<_> = found
        .into_iter()
        .filter(|f| {
            footnote_library::crawl::key_of(f.url.as_str()).is_none_or(|k| !known.contains(&k))
        })
        .collect();
    if found.is_empty() {
        return Vec::new();
    }
    let urls: Vec<String> = found.iter().map(|f| f.url.to_string()).collect();
    if store(db, &dir, &mut side, found).is_ok() {
        urls
    } else {
        Vec::new()
    }
}

/// Add `found` to the entry and index it. On any failure the new `N.md` files and their `urls.json` entries are removed, so
/// nothing the index and `refresh.json` do not know about stays on disk.
fn store(
    db: &Path,
    dir: &Path,
    side: &mut Sidecar,
    found: Vec<footnote_library::crawl::Found>,
) -> anyhow::Result<()> {
    let sidecar_path = dir.join("refresh.json");
    let urls_before = refresh::snapshot_urls(dir)?;
    let keys_before: std::collections::HashSet<String> = side.pages.keys().cloned().collect();
    let done = (|| -> anyhow::Result<()> {
        side.add(dir, found)?;
        refresh::reindex(db, dir)?;
        crate::atomic::write_bytes_atomic(&sidecar_path, &serde_json::to_vec_pretty(&*side)?)
    })();
    if done.is_err() {
        let new: Vec<_> = side
            .pages
            .keys()
            .filter(|k| !keys_before.contains(*k))
            .map(|k| (dir.join(k), None))
            .collect();
        refresh::restore_pages(&new);
        refresh::restore_urls(dir, urls_before);
        side.pages.retain(|k, _| keys_before.contains(k));
        // The index may already hold the pages just removed; best effort, a later refresh drops them too.
        let _ = refresh::reindex(db, dir);
    }
    done
}

const GENERIC_TOKENS: &[&str] = &[
    "www",
    "com",
    "org",
    "net",
    "io",
    "dev",
    "app",
    "doc",
    "docs",
    "latest",
    "stable",
    "main",
    "master",
    "guide",
    "api",
    "ref",
    "reference",
    "book",
    "manual",
    "wiki",
    "http",
    "https",
    "html",
    "htm",
    "index",
    "home",
    "page",
    "pages",
    "site",
    "web",
    "en",
    "eng",
    "english",
];

fn is_meaningful_token(tok: &str) -> bool {
    tok.chars().count() >= 3 && !GENERIC_TOKENS.contains(&tok)
}

fn push_tokens(set: &mut std::collections::HashSet<String>, text: &str) {
    for tok in text.split(|c: char| !c.is_alphanumeric()) {
        let low = tok.to_lowercase();
        if is_meaningful_token(&low) {
            set.insert(low);
        }
    }
}

/// Whether the query names this docs entry: a non-generic whole word of it (3 letters or more) matches a token of the
/// database's folder/file name or of the host and path of the site it was crawled from. A live fetch for a library of
/// many corpora goes only to these (#670).
pub fn names(db: &Path, query: &str) -> bool {
    let mut tokens = std::collections::HashSet::new();
    // The entry is `<site>/<version>.db`: the site is the folder, the stem is only a version such as `latest`
    // (or the corpus name in a flat `<name>.db` layout).
    if let Some(parent) = db.parent().and_then(Path::file_name) {
        push_tokens(&mut tokens, &parent.to_string_lossy());
    }
    if let Some(stem) = db.file_stem() {
        push_tokens(&mut tokens, &stem.to_string_lossy());
    }
    let dir = db.with_extension("pages");
    if footnote_core::no_links(&dir).is_ok()
        && let Ok(side) = Sidecar::load(&dir.join("refresh.json"))
    {
        if let Ok(url) = url::Url::parse(&side.scope) {
            if let Some(host) = url.host_str() {
                push_tokens(&mut tokens, host);
            }
            push_tokens(&mut tokens, url.path());
        } else {
            push_tokens(&mut tokens, &side.scope);
        }
    }
    query
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .any(|w| is_meaningful_token(&w) && tokens.contains(&w))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn the_site_folder_names_the_entry_not_its_version_file() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("pytest").join("latest.db");
        assert!(names(&db, "how does pytest fixture scope work"));
        assert!(!names(
            &t.path().join("django").join("stable.db"),
            "latest release notes"
        ));
    }

    #[test]
    fn a_query_names_the_docs_entry_it_mentions() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("pytest-docs.db");
        assert!(names(&db, "how does pytest fixture scope work"));
        assert!(!names(&db, "sqlite busy timeout"));
        assert!(!names(&db, "an of to"), "short words name nothing");
        let pages = db.with_extension("pages");
        std::fs::create_dir(&pages).unwrap();
        let side = Sidecar {
            scope: "https://docs.rs/tantivy/latest/".into(),
            max_pages: 10,
            pages: Default::default(),
            refreshed_unix: 0,
            empty: Default::default(),
        };
        std::fs::write(
            pages.join("refresh.json"),
            serde_json::to_vec(&side).unwrap(),
        )
        .unwrap();
        assert!(names(&db, "tantivy reader reload policy"));
        assert!(names(&db, "tantivy reader"));
        assert!(!names(&db, "latest https docs"));
        assert!(!names(&db, "tan"), "partial token must not match");
    }

    #[test]
    fn empty_rescue_is_noop_without_rewriting_refresh_json_or_reindexing() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("demo.db");
        let c = crate::app::open(&db, true).unwrap();
        drop(c);
        let pages = db.with_extension("pages");
        std::fs::create_dir(&pages).unwrap();
        let raw_sidecar = br#"{  "scope": "http://127.0.0.1:1/", "max_pages": 10, "pages": {} }"#;
        let sidecar_path = pages.join("refresh.json");
        std::fs::write(&sidecar_path, raw_sidecar).unwrap();

        let urls = rescue(&db, "anything", 3);
        assert!(urls.is_empty());
        assert_eq!(std::fs::read(&sidecar_path).unwrap(), raw_sidecar);
    }

    fn page(status_line: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn doc(title: &str) -> String {
        let text = "Documentation paragraph with enough words to pass extraction. ".repeat(4);
        format!("<html><body><main><h1>{title}</h1><p>{text}</p></main></body></html>")
    }

    /// A docs entry crawled from a loopback site whose sitemap lists a page the first crawl never fetched.
    fn crawled_entry(state: &Path) -> (PathBuf, String) {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                let mut buf = [0u8; 2048];
                let n = c.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                let reply = match path.as_str() {
                    "/docs/" => page("200 OK", &doc("Home")),
                    "/docs/widgets/" => page("200 OK", &doc("Widgets")),
                    "/sitemap.xml" => page(
                        "200 OK",
                        &format!(
                            "<?xml version=\"1.0\"?><urlset><url><loc>http://127.0.0.1:{port}/docs/widgets/</loc></url></urlset>"
                        ),
                    ),
                    _ => page("404 Not Found", ""),
                };
                let _ = c.write_all(reply.as_bytes());
            }
        });
        let docs_url = format!("http://127.0.0.1:{port}/docs/");
        crate::docs::add(
            state,
            &crate::docs::Add {
                url: Some(&docs_url),
                from: None,
                site: Some("mockmiss"),
                version: None,
                max_pages: 1,
                models: &[],
                no_embed: true,
                force: false,
            },
        )
        .unwrap();
        let (_, _, db) = crate::docs::entries(state).into_iter().next().unwrap();
        (db, docs_url)
    }

    #[test]
    fn a_live_fetched_page_has_a_url_in_its_hits() {
        let t = tempfile::tempdir().unwrap();
        let (db, docs_url) = crawled_entry(t.path());
        let urls = rescue(&db, "widgets", 3);
        assert_eq!(urls, [format!("{docs_url}widgets/")]);
        let c = crate::app::open(&db, true).unwrap();
        let hits = footnote_search::store::search(&c, "Widgets", 5, &Default::default()).unwrap();
        let hits = footnote_search::store::lean(hits["results"].as_array().unwrap().clone());
        let hit = hits
            .iter()
            .find(|h| h["path"].as_str().is_some_and(|p| p.ends_with("2.md")))
            .unwrap_or_else(|| panic!("no hit for the new page: {hits:?}"));
        assert_eq!(hit["url"], format!("{docs_url}widgets/"));
    }

    #[test]
    fn a_failed_reindex_after_add_leaves_no_new_page_behind() {
        let t = tempfile::tempdir().unwrap();
        let (db, _) = crawled_entry(t.path());
        let dir = db.with_extension("pages");
        let urls_before = std::fs::read(dir.join("urls.json")).unwrap();
        // A folder where the database should be makes the reindex fail after the page is written.
        std::fs::remove_file(&db).unwrap();
        std::fs::create_dir(&db).unwrap();
        assert!(rescue(&db, "widgets", 3).is_empty());
        assert!(!dir.join("2.md").exists(), "an orphaned page file is left");
        assert_eq!(std::fs::read(dir.join("urls.json")).unwrap(), urls_before);
        let side = Sidecar::load(&dir.join("refresh.json")).unwrap();
        assert_eq!(side.pages.len(), 1);
    }

    #[test]
    fn scope_change_during_live_fetch_stores_nothing() {
        use std::io::{Read, Write};
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let sidecar_slot: std::sync::Arc<std::sync::Mutex<Option<PathBuf>>> = Default::default();
        let slot_for_server = sidecar_slot.clone();
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                let mut buf = [0u8; 2048];
                let n = c.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                let reply = match path.as_str() {
                    "/docs/" => page("200 OK", &doc("Home")),
                    "/docs/widgets/" => {
                        if let Some(p) = slot_for_server.lock().unwrap().as_ref() {
                            let mut side = Sidecar::load(p).unwrap();
                            side.scope = "https://other.example/docs/".into();
                            std::fs::write(p, serde_json::to_vec(&side).unwrap()).unwrap();
                        }
                        page("200 OK", &doc("ScopeChangedWidgets"))
                    }
                    "/sitemap.xml" => page(
                        "200 OK",
                        &format!(
                            "<?xml version=\"1.0\"?><urlset><url><loc>http://127.0.0.1:{port}/docs/widgets/</loc></url></urlset>"
                        ),
                    ),
                    _ => page("404 Not Found", ""),
                };
                let _ = c.write_all(reply.as_bytes());
            }
        });
        let docs_url = format!("http://127.0.0.1:{port}/docs/");
        crate::docs::add(
            &state,
            &crate::docs::Add {
                url: Some(&docs_url),
                from: None,
                site: Some("mockmiss"),
                version: None,
                max_pages: 1,
                models: &[],
                no_embed: true,
                force: false,
            },
        )
        .unwrap();
        let (_, _, db) = crate::docs::entries(&state).into_iter().next().unwrap();
        let dir = db.with_extension("pages");
        let sidecar_path = dir.join("refresh.json");
        let urls_before = std::fs::read(dir.join("urls.json")).unwrap();
        *sidecar_slot.lock().unwrap() = Some(sidecar_path.clone());

        let urls = rescue(&db, "widgets", 3);
        assert!(
            urls.is_empty(),
            "must store nothing on scope change: {urls:?}"
        );
        assert!(
            !dir.join("2.md").exists(),
            "no new page file may be written"
        );
        assert_eq!(std::fs::read(dir.join("urls.json")).unwrap(), urls_before);
        let side = Sidecar::load(&sidecar_path).unwrap();
        assert_eq!(side.scope, "https://other.example/docs/");
        assert_eq!(side.pages.len(), 1);
    }

    fn link_dir(target: &Path, link: &Path) -> bool {
        #[cfg(windows)]
        {
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .is_ok_and(|o| o.status.success())
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
    }

    fn remove_dir_link(link: &Path) {
        #[cfg(windows)]
        let _ = std::fs::remove_dir(link);
        #[cfg(unix)]
        let _ = std::fs::remove_file(link);
    }

    #[test]
    fn names_and_rescue_reject_oversized_linked_and_invalid_key_sidecars() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("demo.db");
        let pages = db.with_extension("pages");
        std::fs::create_dir(&pages).unwrap();
        let sidecar_path = pages.join("refresh.json");

        // Invalid page key is rejected by Sidecar::load in both `names` and `rescue`.
        let bad_keys_json = br#"{"scope":"https://docs.rs/tantivy/latest/","max_pages":10,"pages":{"../escape.md":{"url":"https://docs.rs/tantivy/latest/","validators":{"hash":"h","fetched_at":1}}}}"#;
        std::fs::write(&sidecar_path, bad_keys_json).unwrap();
        assert!(!names(&db, "tantivy reader reload policy"));
        assert!(rescue(&db, "tantivy", 1).is_empty());

        // Valid JSON padded past `MAX_FILE` is rejected by `bounded_read`.
        let mut oversized =
            br#"{"scope":"https://docs.rs/tantivy/latest/","max_pages":10,"pages":{}}"#.to_vec();
        oversized.resize(footnote_core::MAX_FILE as usize + 1, b' ');
        std::fs::write(&sidecar_path, &oversized).unwrap();
        assert!(!names(&db, "tantivy reader reload policy"));
        assert!(rescue(&db, "tantivy", 1).is_empty());

        // Symlinked/junctioned `.pages` directory is rejected by `no_links`.
        let outside = t.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(
            outside.join("refresh.json"),
            br#"{"scope":"https://docs.rs/tantivy/latest/","max_pages":10,"pages":{}}"#,
        )
        .unwrap();
        std::fs::remove_dir_all(&pages).unwrap();
        assert!(link_dir(&outside, &pages));
        assert!(!names(&db, "tantivy reader reload policy"));
        assert!(rescue(&db, "tantivy", 1).is_empty());
        remove_dir_link(&pages);
    }
}
