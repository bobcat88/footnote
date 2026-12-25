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
    let found = Client::default().fetch_on_miss(&side.scope, query, &side.known(), room);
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
    let stored = side.add(&dir, found).is_ok()
        && refresh::reindex(db, &dir).is_ok()
        && serde_json::to_vec_pretty(&side)
            .ok()
            .is_some_and(|b| crate::atomic::write_bytes_atomic(&sidecar_path, &b).is_ok());
    if stored { urls } else { Vec::new() }
}

/// Whether the query names this docs entry: a word of it (3 letters or more) is part of the database's file name or of the
/// address of the site it was crawled from. A live fetch for a library of many corpora goes only to these (#670).
pub fn names(db: &Path, query: &str) -> bool {
    // The entry is `<site>/<version>.db`: the site is the folder, the stem is only a version such as `latest`.
    let mut haystack = db
        .parent()
        .and_then(Path::file_name)
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if let Some(stem) = db.file_stem() {
        haystack.push(' ');
        haystack.push_str(&stem.to_string_lossy().to_lowercase());
    }
    let dir = db.with_extension("pages");
    if footnote_core::no_links(&dir).is_ok()
        && let Ok(side) = Sidecar::load(&dir.join("refresh.json"))
    {
        haystack.push(' ');
        haystack.push_str(&side.scope.to_lowercase());
    }
    query
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| w.chars().count() >= 3 && haystack.contains(w))
}

#[cfg(test)]
mod tests {
    use super::*;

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
