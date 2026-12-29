//! `footnote docs`: one documentation index per site and version on this machine, shared by every project.
//!
//! A corpus is searchable once its keyword index is built. Embeddings are computed afterwards by a detached `docs embed`
//! worker (one `docs.embed` job per library, smallest first) and search upgrades to hybrid by itself when the vectors are
//! committed. Embedding commits in batches: a crash leaves the keyword corpus intact with the batches already embedded, and
//! re-running `docs add` resumes from there.
//! Layout: `<state>/docs/<site>/<version>.db`, each registered in the corpora list so Search finds it.
//! Old-version rule: a new version is added beside the old ones and nothing is deleted on its own; `docs prune` deletes,
//! per site, every version older than the newest (numbers compare as numbers, so 10.0 > 9.2; any non-numeric version such
//! as `latest` counts as newer than every numeric one).
use crate::find;
use anyhow::{Context, Result, bail, ensure};
use footnote_core::jobs::{self, Job};
use footnote_library::{crawl, index};
use serde_json::{Value, json};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};

mod compact;
mod embed_queue;
mod ingest;
mod matching;
mod store;

pub(crate) use compact::*;
pub(crate) use embed_queue::*;
pub(crate) use ingest::*;
pub(crate) use matching::*;
pub(crate) use store::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docs_sites_map_to_the_projects_that_use_them() {
        let lib = |e: &str, n: &str| (e.to_string(), n.to_string());
        let projects = [
            (
                "web".to_string(),
                vec![lib("npm", "next"), lib("npm", "@tanstack/react-table")],
            ),
            (
                "tool".to_string(),
                vec![lib("cargo", "pyo3"), lib("cargo", "serde")],
            ),
            (
                "data".to_string(),
                vec![lib("pypi", "numpy"), lib("pypi", "pandas")],
            ),
        ];
        let tokenized: Vec<_> = projects
            .iter()
            .map(|(name, libs)| (name.as_str(), tokenize_libraries(libs)))
            .collect();
        let u = |site: &str| usage(site, &tokenized);
        assert_eq!(u("nextjs"), (Some("npm".into()), vec!["web".into()]));
        assert_eq!(
            u("tanstack-table"),
            (Some("npm".into()), vec!["web".into()])
        );
        assert_eq!(u("pyo3-guide"), (Some("cargo".into()), vec!["tool".into()]));
        assert_eq!(
            u("docsrs-pyo3"),
            (Some("cargo".into()), vec!["tool".into()])
        );
        // The Rust numpy crate's docs are not the Python project's numpy.
        assert_eq!(u("docsrs-numpy"), (Some("cargo".into()), vec![]));
        assert_eq!(
            u("rust-perf-book"),
            (Some("cargo".into()), vec!["tool".into()])
        );
        assert_eq!(u("python"), (Some("pypi".into()), vec!["data".into()]));
        // A library named with its language is not every project's docs in that language.
        assert_eq!(u("polars-python"), (Some("pypi".into()), vec![]));
        assert_eq!(u("duckdb"), (None, vec![]));
    }

    /// #422: the lexical index built beside `<v>.db.part` is moved with the database, so no search builds it inline, and a
    /// forced re-build never keeps the previous version's index.
    #[test]
    fn a_built_corpus_keeps_its_lexical_index() {
        let t = tempfile::tempdir().unwrap();
        let (state, pages) = (t.path().join("state"), t.path().join("pages"));
        std::fs::create_dir_all(&pages).unwrap();
        std::fs::write(pages.join("guide.md"), "# Guide\n\nThe alpha widget.\n").unwrap();
        let mut a = Add {
            url: None,
            from: Some(&pages),
            site: Some("demo"),
            version: Some("1"),
            max_pages: 10,
            models: &[],
            no_embed: true,
            force: false,
        };
        let v = add_keyword(&state, &a).unwrap();
        let db = PathBuf::from(v["db"].as_str().unwrap());
        let index = PathBuf::from(format!("{}.tantivy", db.display()));
        let orphan = PathBuf::from(format!("{}.part.tantivy", db.display()));
        assert!(index.join("footnote.json").is_file(), "{v}");
        assert!(!orphan.exists(), "no index left at the .part name");
        std::fs::write(index.join("earlier"), b"x").unwrap();
        a.force = true;
        add_keyword(&state, &a).unwrap();
        assert!(!index.join("earlier").exists(), "the earlier index went");
        let c = crate::app::open(&db, false).unwrap();
        assert!(
            footnote_search::lexical::ready_only(|| footnote_search::lexical::top_ids(
                &c, "alpha", 5
            ))
            .unwrap()
            .is_some_and(|ids| !ids.is_empty()),
            "the index is current"
        );
    }

    #[test]
    fn the_queue_takes_the_most_imported_then_the_smallest() {
        let q = |v: &[(usize, &str)]| {
            v.iter()
                .map(|(r, d)| (*r, PathBuf::from(d)))
                .collect::<Vec<_>>()
        };
        let size = |d: &Path| match d.to_str() {
            Some("big") => 900,
            Some("mid") => 50,
            _ => 5,
        };
        assert_eq!(
            pick(&q(&[(0, "big"), (0, "mid"), (0, "small")]), size),
            Some("small".into())
        );
        assert_eq!(
            pick(&q(&[(0, "small"), (3, "big"), (1, "mid")]), size),
            Some("big".into())
        );
        assert_eq!(pick(&[], size), None);
    }

    #[test]
    fn libraries_rank_by_how_often_the_project_imports_them() {
        let counts = vec![
            (("python", "requests".to_string()), 12),
            (("python", "sqlalchemy".to_string()), 3),
        ];
        let urls = [
            "https://docs.sqlalchemy.org/en/20/",
            "https://docs.rs/serde/",
            "https://requests.readthedocs.io/",
        ];
        let mut ranked: Vec<(usize, &str)> = urls
            .iter()
            .map(|u| (import_rank(u, None, &counts), *u))
            .collect();
        ranked.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
        assert_eq!(ranked.iter().map(|r| r.0).collect::<Vec<_>>(), [12, 3, 0]);
        assert!(ranked[0].1.contains("requests") && ranked[2].1.contains("serde"));
    }

    fn make_corpus_with_chunks(db: &Path, text: &str, count: usize) {
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let dir = db.with_extension("src");
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..count {
            std::fs::write(
                dir.join(format!("p{i}.md")),
                format!("# Page {i}\n\n{text} item {i}\n"),
            )
            .unwrap();
        }
        let mut c = crate::app::open(db, true).unwrap();
        index(
            &mut c,
            &dir,
            std::slice::from_ref(&dir),
            100_000,
            2_048,
            &mut |_, _| {},
        )
        .unwrap();
        let _ = crate::lexical::sync(&c);
    }

    #[test]
    fn queue_position_and_eta_are_reported_in_jobs() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let alpha = root(state).join("alpha").join("latest.db");
        let beta = root(state).join("beta").join("latest.db");
        let gamma = root(state).join("gamma").join("latest.db");
        make_corpus_with_chunks(&alpha, "alpha documentation content", 2);
        make_corpus_with_chunks(&beta, "beta documentation content", 4);
        make_corpus_with_chunks(&gamma, "gamma documentation content", 1);
        enqueue(
            state,
            [(0, beta.clone()), (0, alpha.clone()), (0, gamma.clone())],
        )
        .unwrap();

        let jobs_dir = state.join("jobs");
        std::fs::create_dir_all(&jobs_dir).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        std::fs::write(
            jobs_dir.join("run.json"),
            json!({
                "id": "job-gamma",
                "kind": "docs.embed",
                "label": gamma.to_string_lossy(),
                "unit": "chunks",
                "pid": std::process::id(),
                "state": "running",
                "done": 20,
                "total": 40,
                "started": now - 2000,
                "updated": now,
            })
            .to_string(),
        )
        .unwrap();

        let mut out = jobs::list(state).unwrap();
        attach_embed_queue(state, &mut out);
        assert_eq!(out["chunks_per_sec"], 10.0);
        let q = out["embed_queue"].as_array().unwrap();
        assert_eq!(q.len(), 2);
        assert_eq!(q[0]["site"], "alpha");
        assert_eq!(q[0]["status"], "queued 1/2");
        assert_eq!(q[0]["queue_position"], 1);
        assert_eq!(q[0]["queue_total"], 2);
        assert!(q[0]["eta_seconds"].as_u64().unwrap() >= 2);
        assert_eq!(q[1]["site"], "beta");
        assert_eq!(q[1]["status"], "queued 2/2");
        assert_eq!(q[1]["queue_position"], 2);
    }

    #[test]
    fn cancelling_a_queued_or_running_embedding_keeps_keyword_search() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let alpha = root(state).join("alpha").join("latest.db");
        let beta = root(state).join("beta").join("latest.db");
        make_corpus_with_chunks(&alpha, "unique_keyword_needle in alpha", 1);
        make_corpus_with_chunks(&beta, "beta documentation content", 1);
        enqueue(state, [(0, alpha.clone()), (0, beta.clone())]).unwrap();

        let res = cancel_job(state, "alpha").unwrap();
        assert_eq!(res["cancelled"], true);
        assert_eq!(res["was"], "queued");
        let remaining = ordered_queue(state);
        assert_eq!(remaining, vec![beta.clone()]);

        // Keyword search on the cancelled corpus still works.
        let c = crate::app::open(&alpha, false).unwrap();
        let found = crate::app::search(
            &c,
            "unique_keyword_needle",
            5,
            &crate::records::Filters::default(),
        )
        .unwrap();
        assert!(
            !found["results"].as_array().unwrap().is_empty(),
            "keyword search must still return results after cancelling embedding"
        );
    }

    /// #1124: two docs URLs on one host default to one site key; the second must not reuse the first's corpus.
    #[test]
    fn add_refuses_reuse_when_the_cached_scope_does_not_cover_the_url() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                let mut buf = [0u8; 2048];
                let n = c.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                let text =
                    "Documentation paragraph with enough words to pass extraction. ".repeat(4);
                let reply = if path == "/serde/latest/" || path == "/tokio/latest/" {
                    let body = format!(
                        "<html><body><main><h1>{path}</h1><p>{text}</p></main></body></html>"
                    );
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                };
                let _ = c.write_all(reply.as_bytes());
            }
        });
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let serde_url = format!("http://127.0.0.1:{port}/serde/latest/");
        let tokio_url = format!("http://127.0.0.1:{port}/tokio/latest/");
        let mk = |url: &str, site: Option<&'static str>| {
            let url = url.to_string();
            let state = state.to_path_buf();
            move || {
                add(
                    &state,
                    &Add {
                        url: Some(&url),
                        from: None,
                        site,
                        version: None,
                        max_pages: 1,
                        models: &[],
                        no_embed: true,
                        force: false,
                    },
                )
            }
        };
        assert_eq!(mk(&serde_url, None)().unwrap()["reused"], false);
        assert_eq!(mk(&serde_url, None)().unwrap()["reused"], true);
        let err = mk(&tokio_url, None)().unwrap_err().to_string();
        assert!(err.contains("--site"), "unexpected error: {err}");
        assert_eq!(
            mk(&tokio_url, Some("tokio-docs"))().unwrap()["reused"],
            false
        );
    }
    #[test]
    fn add_force_recrawls_with_larger_cap_and_js_page_warns() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                let mut buf = [0u8; 2048];
                let n = c.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                let text =
                    "Documentation paragraph with enough words to pass extraction. ".repeat(4);
                let reply = match path.as_str() {
                    "/docs/" => {
                        let body = format!(
                            "<html><body><main><h1>Home</h1><p>{text}</p><a href=\"/docs/p2/\">p2</a><a href=\"/docs/p3/\">p3</a></main></body></html>"
                        );
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "/docs/p2/" | "/docs/p3/" => {
                        let body = format!(
                            "<html><body><main><h1>{path}</h1><p>{text}</p></main></body></html>"
                        );
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "/js/" => {
                        let body = "<html><body><div id=\"root\"></div><script src=\"/app.js\"></script></body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string(),
                };
                let _ = c.write_all(reply.as_bytes());
            }
        });

        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let docs_url = format!("http://127.0.0.1:{port}/docs/");
        let first = add(
            state,
            &Add {
                url: Some(&docs_url),
                from: None,
                site: Some("mockdocs"),
                version: None,
                max_pages: 1,
                models: &[],
                no_embed: true,
                force: false,
            },
        )
        .unwrap();
        assert_eq!(first["reused"], false);
        assert_eq!(first["index"]["indexed"], 1);

        let reused = add(
            state,
            &Add {
                url: Some(&docs_url),
                from: None,
                site: Some("mockdocs"),
                version: None,
                max_pages: 3,
                models: &[],
                no_embed: true,
                force: false,
            },
        )
        .unwrap();
        assert_eq!(reused["reused"], true);

        let forced = add(
            state,
            &Add {
                url: Some(&docs_url),
                from: None,
                site: Some("mockdocs"),
                version: None,
                max_pages: 3,
                models: &[],
                no_embed: true,
                force: true,
            },
        )
        .unwrap();
        assert_eq!(forced["reused"], false);
        assert_eq!(forced["index"]["indexed"], 3);

        let js_url = format!("http://127.0.0.1:{port}/js/");
        let err = add(
            state,
            &Add {
                url: Some(&js_url),
                from: None,
                site: Some("jsdocs"),
                version: None,
                max_pages: 5,
                models: &[],
                no_embed: true,
                force: false,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("1 page, no text: the site may need JavaScript"),
            "unexpected error: {err}"
        );
    }

    #[cfg(all(feature = "memory", feature = "code"))]
    #[test]
    fn ready_matching_sites_filters_by_stack_and_readiness() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let mark_ready = |db: &Path| {
            let c = crate::app::open(db, true).unwrap();
            c.execute(
                "INSERT INTO embedding_models(identity, manifest, helper_sha256, dimension) VALUES('m', '{}', 'h', 2)",
                [],
            )
            .unwrap();
            c.execute_batch(
                "INSERT INTO embeddings(model, kind, id, signature, vector)
                 SELECT 'm', 'chunk', id, 'sig', '[1.0,0.0]' FROM chunks;",
            )
            .unwrap();
        };

        let serde_v1 = root(state).join("serde").join("1.0.db");
        let serde_v2 = root(state).join("serde").join("2.0.db");
        let tokio_db = root(state).join("docsrs-tokio").join("1.0.db");
        let clap_db = root(state).join("clap").join("4.0.db");
        let flask_db = root(state).join("flask").join("3.0.db");
        let numpy_rs_db = root(state).join("docsrs-numpy").join("0.20.db");

        make_corpus_with_chunks(&serde_v1, "serde serialization docs", 1);
        mark_ready(&serde_v1);
        // Newer version of serde is keyword-only; older ready version still keeps serde surfaceable once.
        make_corpus_with_chunks(&serde_v2, "serde v2 serialization docs", 1);

        make_corpus_with_chunks(&tokio_db, "tokio async runtime docs", 1);
        mark_ready(&tokio_db);

        // Matching dependency but keyword-only (unembedded): must be excluded.
        make_corpus_with_chunks(&clap_db, "clap cli parser docs", 1);

        // Ready but unrelated to stack or wrong ecosystem: must be excluded.
        make_corpus_with_chunks(&flask_db, "flask python web docs", 1);
        mark_ready(&flask_db);
        make_corpus_with_chunks(&numpy_rs_db, "rust-numpy docs", 1);
        mark_ready(&numpy_rs_db);

        let libs = vec![
            ("cargo".to_string(), "serde".to_string()),
            ("cargo".to_string(), "tokio".to_string()),
            ("cargo".to_string(), "clap".to_string()),
            ("pypi".to_string(), "numpy".to_string()),
        ];
        let all = entries(state);
        assert_eq!(
            ready_matching_sites_from(state, &all, &libs),
            vec!["docsrs-tokio".to_string(), "serde".to_string()]
        );
    }

    #[cfg(feature = "memory")]
    #[test]
    fn ready_direct_sites_skip_shown_before_any_probe() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let serde_db = root(state).join("serde").join("1.0.db");
        let tokio_db = root(state).join("docsrs-tokio").join("1.0.db");
        for db in [&serde_db, &tokio_db] {
            make_corpus_with_chunks(db, "async serialization docs", 1);
            let c = crate::app::open(db, true).unwrap();
            c.execute(
                "INSERT INTO embedding_models(identity, manifest, helper_sha256, dimension) VALUES('m', '{}', 'h', 2)",
                [],
            )
            .unwrap();
            c.execute_batch(
                "INSERT INTO embeddings(model, kind, id, signature, vector)
                 SELECT 'm', 'chunk', id, 'sig', '[1.0,0.0]' FROM chunks;",
            )
            .unwrap();
        }
        let libs = vec![
            ("cargo".to_string(), "serde".to_string()),
            ("cargo".to_string(), "tokio".to_string()),
        ];
        let all = entries(state);

        // Every matching site already shown: no jobs read, no corpus opened.
        let before = probe_counts();
        let shown = vec!["SERDE".to_string(), "docsrs-tokio".to_string()];
        assert!(ready_direct_sites_from(state, &all, &libs, &shown).is_empty());
        assert_eq!(probe_counts(), before, "shown sites must not be probed");

        // One site shown: the other is still probed and reported exactly as without a skip list.
        let before = probe_counts();
        assert_eq!(
            ready_direct_sites_from(state, &all, &libs, &["serde".to_string()]),
            vec!["docsrs-tokio".to_string()]
        );
        assert_eq!(probe_counts(), (before.0 + 1, before.1 + 1));
        assert_eq!(
            ready_direct_sites_from(state, &all, &libs, &[]),
            vec!["docsrs-tokio".to_string(), "serde".to_string()]
        );
    }

    #[test]
    fn remove_deletes_one_version_or_whole_site_and_unregisters_corpora() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let v1 = root(state).join("demo").join("1.0.db");
        let v2 = root(state).join("demo").join("2.0.db");
        make_corpus_with_chunks(&v1, "demo v1 docs content", 1);
        make_corpus_with_chunks(&v2, "demo v2 docs content", 1);
        std::fs::create_dir_all(v1.with_extension("pages")).unwrap();
        std::fs::write(v1.with_extension("pages").join("1.md"), "page").unwrap();
        std::fs::write(v1.with_extension("licence.json"), "{}").unwrap();
        find::register(state, &v1).unwrap();
        find::register(state, &v2).unwrap();
        enqueue(state, [(0, v1.clone()), (0, v2.clone())]).unwrap();

        let one = remove(state, "demo", Some("1.0")).unwrap();
        assert_eq!(one["count"], 1, "{one}");
        assert!(!v1.exists());
        assert!(!v1.with_extension("pages").exists());
        assert!(!v1.with_extension("licence.json").exists());
        assert!(v2.exists());
        assert_eq!(ordered_queue(state), vec![v2.clone()]);

        let all = remove(state, "demo", None).unwrap();
        assert_eq!(all["count"], 1, "{all}");
        assert!(!v2.exists());
        assert!(ordered_queue(state).is_empty());
        assert!(remove(state, "demo", None).is_err());
    }

    #[test]
    fn ordered_queue_releases_lock_before_db_inspect_and_attach_opens_each_waiting_db_once() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let alpha = root(state).join("alpha").join("latest.db");
        let beta = root(state).join("beta").join("latest.db");
        let gamma = root(state).join("gamma").join("latest.db");
        make_corpus_with_chunks(&alpha, "alpha docs", 5);
        make_corpus_with_chunks(&beta, "beta docs", 20);
        make_corpus_with_chunks(&gamma, "gamma docs", 40);
        enqueue(
            state,
            [(0, beta.clone()), (0, alpha.clone()), (0, gamma.clone())],
        )
        .unwrap();

        let assert_queue_unlocked = || {
            let f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(root(state).join("embed-queue.lock"))
                .unwrap();
            assert!(
                f.try_lock().is_ok(),
                "embed-queue.lock must be released before inspecting SQLite DBs"
            );
        };

        let ordered = ordered_queue_with(state, |db| {
            assert_queue_unlocked();
            chunk_count(db)
        });
        assert_eq!(ordered, vec![alpha.clone(), beta.clone(), gamma.clone()]);

        let jobs_dir = state.join("jobs");
        std::fs::create_dir_all(&jobs_dir).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        std::fs::write(
            jobs_dir.join("run.json"),
            json!({
                "id": "job-gamma",
                "kind": "docs.embed",
                "label": gamma.to_string_lossy(),
                "unit": "chunks",
                "pid": std::process::id(),
                "state": "running",
                "done": 20,
                "total": 40,
                "started": now - 2000,
                "updated": now,
            })
            .to_string(),
        )
        .unwrap();

        let opens: std::cell::RefCell<std::collections::HashMap<PathBuf, usize>> =
            std::cell::RefCell::new(std::collections::HashMap::new());
        let mut out = jobs::list(state).unwrap();
        attach_embed_queue_with(state, &mut out, |db| {
            assert_queue_unlocked();
            *opens.borrow_mut().entry(db.to_path_buf()).or_insert(0) += 1;
            queue_counts(db)
        });

        let counts_by_db = opens.into_inner();
        assert_eq!(counts_by_db.get(&alpha).copied(), Some(1));
        assert_eq!(counts_by_db.get(&beta).copied(), Some(1));
        assert_eq!(
            counts_by_db.get(&gamma),
            None,
            "actively running DB should not be opened at all"
        );
        let q = out["embed_queue"].as_array().unwrap();
        assert_eq!(q.len(), 2);
        assert_eq!(q[0]["site"], "alpha");
        assert_eq!(q[0]["chunks"], 5);
        assert_eq!(q[1]["site"], "beta");
        assert_eq!(q[1]["chunks"], 20);
    }

    #[test]
    fn remove_and_prune_clean_tantivy_and_empty_site_dir() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let site_dir = root(state).join("site");
        std::fs::create_dir_all(&site_dir).unwrap();
        let db1 = site_dir.join("1.0.db");
        let db2 = site_dir.join("2.0.db");
        std::fs::write(&db1, b"").unwrap();
        std::fs::write(&db2, b"").unwrap();
        let t1 = PathBuf::from(format!("{}.tantivy", db1.display()));
        let l1 = PathBuf::from(format!("{}.tantivy.lock", db1.display()));
        std::fs::create_dir_all(&t1).unwrap();
        std::fs::write(t1.join("meta.json"), b"{}").unwrap();
        std::fs::write(&l1, b"").unwrap();
        let t2 = PathBuf::from(format!("{}.tantivy", db2.display()));
        let l2 = PathBuf::from(format!("{}.tantivy.lock", db2.display()));
        std::fs::create_dir_all(&t2).unwrap();
        std::fs::write(t2.join("meta.json"), b"{}").unwrap();
        std::fs::write(&l2, b"").unwrap();

        prune(state).unwrap();
        assert!(!t1.exists(), "prune leaked tantivy dir");
        assert!(!l1.exists(), "prune leaked tantivy lock");

        remove(state, "site", None).unwrap();
        assert!(!t2.exists(), "remove leaked tantivy dir");
        assert!(!l2.exists(), "remove leaked tantivy lock");
        // The `<version>.lock` files stay (removing one races a holder of the lock), nothing else may.
        let left: Vec<_> = std::fs::read_dir(&site_dir)
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            left.iter().all(|n| n.ends_with(".lock")),
            "site dir kept {left:?}"
        );
    }

    #[test]
    fn prune_strips_embed_queue_and_embed_one_skips_missing_db() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let site_dir = root(state).join("site");
        std::fs::create_dir_all(&site_dir).unwrap();
        let db1 = site_dir.join("1.0.db");
        let db2 = site_dir.join("2.0.db");
        std::fs::write(&db1, b"").unwrap();
        std::fs::write(&db2, b"").unwrap();
        with_queue(state, |q| q.push((0, db1.clone()))).unwrap();

        prune(state).unwrap();
        let left = with_queue(state, |q| q.clone()).unwrap();
        assert!(
            left.iter().all(|e| e.1 != db1),
            "pruned db remained in embed-queue: {left:?}"
        );

        let missing = site_dir.join("gone.db");
        let mut eff = None;
        let out = embed_one(state, &missing, &[], &mut eff);
        assert_eq!(out["ok"], false);
        assert_eq!(out["missing"], true);
        assert!(
            out["error"]
                .as_str()
                .is_some_and(|e| e.contains("no longer exists")),
            "{out}"
        );
        assert!(!missing.exists(), "embed_one created a ghost db file");
    }

    #[test]
    fn interrupted_swap_restores_the_old_pages_and_keeps_them_after_a_finished_swap() {
        let t = tempfile::tempdir().unwrap();
        let part = t.path().join("site.db.part");
        let pages = t.path().join("site.pages");
        let pages_old = t.path().join("site.pages.old");
        let seed = |new: bool| {
            std::fs::create_dir_all(&pages).unwrap();
            std::fs::write(pages.join("new.html"), b"new").unwrap();
            std::fs::create_dir_all(&pages_old).unwrap();
            std::fs::write(pages_old.join("old.html"), b"old").unwrap();
            if new {
                std::fs::write(&part, b"").unwrap();
            }
        };
        // Killed before `swap_in`: the part file is still there, the old pages are the live ones.
        seed(true);
        recover_interrupted_swap(&part, &pages, &pages_old).unwrap();
        assert!(pages.join("old.html").exists() && !pages.join("new.html").exists());
        assert!(!pages_old.exists());
        // Killed between the two renames: no `pages` at all.
        std::fs::remove_dir_all(&pages).unwrap();
        std::fs::create_dir_all(&pages_old).unwrap();
        std::fs::write(pages_old.join("old.html"), b"old").unwrap();
        recover_interrupted_swap(&part, &pages, &pages_old).unwrap();
        assert!(pages.join("old.html").exists());
        // Swap finished (no part file): `pages.old` is leftover and the new pages stay.
        std::fs::remove_dir_all(&pages).unwrap();
        std::fs::remove_file(&part).unwrap();
        seed(false);
        recover_interrupted_swap(&part, &pages, &pages_old).unwrap();
        assert!(pages.join("new.html").exists() && pages_old.exists());
    }

    #[test]
    fn rollback_swap_failure_restores_pages_old_and_cleans_part_sidecars() {
        let t = tempfile::tempdir().unwrap();
        let part = t.path().join("site.db.part");
        let pages = t.path().join("site.pages");
        let pages_old = t.path().join("site.pages.old");
        std::fs::write(&part, b"part").unwrap();
        std::fs::write(format!("{}-wal", part.display()), b"wal").unwrap();
        std::fs::write(format!("{}-shm", part.display()), b"shm").unwrap();
        let part_tantivy = PathBuf::from(format!("{}.tantivy", part.display()));
        std::fs::create_dir_all(&part_tantivy).unwrap();
        std::fs::create_dir_all(&pages).unwrap();
        std::fs::write(pages.join("new.html"), b"new").unwrap();
        std::fs::create_dir_all(&pages_old).unwrap();
        std::fs::write(pages_old.join("old.html"), b"old").unwrap();

        rollback_part_and_pages(&part, &pages, &pages_old, true, true).unwrap();

        assert!(!part.exists());
        assert!(!PathBuf::from(format!("{}-wal", part.display())).exists());
        assert!(!PathBuf::from(format!("{}-shm", part.display())).exists());
        assert!(!part_tantivy.exists());
        assert!(!pages_old.exists());
        assert!(pages.join("old.html").exists());
        assert!(!pages.join("new.html").exists());
    }

    #[test]
    fn now_skips_queue_when_idle_and_ready_sites_skips_ordering() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let db1 = state.join("docs").join("tokio").join("1.0.db");
        let db2 = state.join("docs").join("serde").join("1.0.db");
        enqueue(state, [(0, db1.clone()), (1, db2.clone())]).unwrap();
        let idle = now(state);
        assert!(
            idle.queue.is_empty(),
            "idle now() should skip reading/ordering queue"
        );
        let _job = Job::start(state, "docs.embed", &db1.to_string_lossy(), "chunks").unwrap();
        let active_unsorted = now_with_queue(state, false);
        assert_eq!(active_unsorted.queue, vec![db2.clone()]);
        assert_eq!(status(&db1, &active_unsorted).0, "embedding");
        assert_eq!(status(&db2, &active_unsorted).0, "queued");
    }

    #[test]
    fn status_with_conn_reuses_connection_and_matches_status() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let db = state.join("docs").join("tokio").join("1.0.db");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let conn = crate::app::open(&db, true).unwrap();
        let cur = now(state);
        assert_eq!(
            status_with_conn(&db, &cur, Some(&conn), false).0,
            status(&db, &cur)
        );
    }

    #[test]
    fn corrupt_corpus_reports_unreadable_status() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("docs").join("broken").join("1.0.db");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        std::fs::write(&db, b"not a sqlite database").unwrap();
        assert_eq!(status(&db, &now(t.path())), ("unreadable", None));
    }

    #[test]
    fn corpus_missing_embeddings_keeps_chunk_counts_and_keyword_status() {
        let t = tempfile::tempdir().unwrap();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE sources(id INTEGER PRIMARY KEY, status TEXT);
             CREATE TABLE chunks(source_id INTEGER);
             INSERT INTO sources VALUES (1, 'indexed');
             INSERT INTO chunks VALUES (1);",
        )
        .unwrap();
        let current = now(t.path());
        let db = t.path().join("legacy.db");
        assert_eq!(
            status_with_conn(&db, &current, Some(&conn), true),
            (("keyword-only", None), 1)
        );
    }

    #[test]
    fn pick_with_cached_chunk_count_opens_each_db_once() {
        let q = vec![
            (0, PathBuf::from("a.db")),
            (0, PathBuf::from("b.db")),
            (0, PathBuf::from("c.db")),
        ];
        let mut remaining = q;
        let mut opens: std::collections::HashMap<PathBuf, usize> = std::collections::HashMap::new();
        let mut cache: std::collections::HashMap<PathBuf, i64> = std::collections::HashMap::new();
        let mut order = Vec::new();
        while let Some(db) = pick(&remaining, |p| {
            *cache.entry(p.to_path_buf()).or_insert_with(|| {
                *opens.entry(p.to_path_buf()).or_insert(0) += 1;
                match p.to_str() {
                    Some("a.db") => 30,
                    Some("b.db") => 10,
                    _ => 20,
                }
            })
        }) {
            order.push(db.clone());
            remaining.retain(|e| e.1 != db);
        }
        assert_eq!(
            order,
            vec![
                PathBuf::from("b.db"),
                PathBuf::from("c.db"),
                PathBuf::from("a.db")
            ]
        );
        assert!(opens.values().all(|&n| n == 1));
    }

    #[test]
    fn wake_keeps_missing_queued_corpus_eligible_for_worker_cleanup() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        std::fs::write(state.join("memory.json"), br#"{"models":[]}"#).unwrap();
        let missing = root(state).join("missing").join("1.db");
        enqueue(state, [(0, missing.clone())]).unwrap();
        let result = wake(state).unwrap();
        assert!(
            result
                .as_str()
                .unwrap()
                .starts_with("no embedding models selected")
        );
        assert_eq!(read_queue(state), [(0, missing)]);
    }
}
