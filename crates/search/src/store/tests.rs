use super::*;
use footnote_core::hash;
use rusqlite::params;
use std::collections::{HashMap, HashSet};

#[cfg(all(test, feature = "encryption"))]
#[test]
fn existing_encrypted_empty_file_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("empty.db");
    std::fs::write(&path, []).unwrap();
    for write in [false, true] {
        assert!(open_encrypted_existing(&path, write, &[42; 32]).is_err());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
    }
}

#[cfg(all(test, feature = "encryption"))]
#[test]
fn existing_encrypted_zero_version_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("zero.db");
    let key = [42; 32];
    let c = open_encrypted(&path, true, &key).unwrap();
    c.pragma_update(None, "user_version", 0).unwrap();
    drop(c);
    let original = std::fs::read(&path).unwrap();
    for write in [false, true] {
        assert!(open_encrypted_existing(&path, write, &key).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }
}

#[test]
fn records_filling_the_limit_do_not_open_the_chunk_index() {
    let t = tempfile::tempdir().unwrap();
    let c = open(&t.path().join("records.db"), true).unwrap();
    c.execute_batch("INSERT INTO records VALUES(1,'f',json_object('root_cause','needle'),'s','validated',1,NULL);").unwrap();
    fs::write(t.path().join("records.db.tantivy"), b"broken index").unwrap();
    let out = search(&c, "needle", 1, &Default::default()).unwrap();
    assert_eq!(out["records"].as_array().unwrap().len(), 1);
    assert_eq!(out["results"], json!([]));
    assert_eq!(out["trust"], TRUST);
    assert!(search(&c, "needle", 2, &Default::default()).is_err());
}

fn sample_hits() -> Vec<Value> {
    let full = |path: &str, page: Value| json!({"id":1,"path":path,"sha256":"ab","revision":2,"status":"active","extractor":"md","heading":"H \"q\" \u{e9}","page":page,"line":3,"text":"body \n text \u{1f600}","freshness":"current","trust":"untrusted_source_data"});
    vec![
        full(r"\\?\C:\docs\a.md", Value::Null),
        full("/tmp/b.md", json!(4)),
        json!({"path":"x","url":"https://old.example/a","page":null,"text":"t"}),
        json!("not an object"),
    ]
}

#[test]
fn lean_counts_the_same_bytes_as_measuring_before_and_after() {
    let hits = sample_hits();
    let before = serde_json::to_string(&hits).unwrap().len() as u64;
    take_lean_bytes();
    let out = lean(hits);
    let after = serde_json::to_string(&out).unwrap().len() as u64;
    assert_eq!(take_lean_bytes(), (before, after));
}

#[test]
fn freshness_memo_skips_rereading_unchanged_files_but_sees_edits() {
    use std::sync::atomic::Ordering::Relaxed;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.txt");
    fs::write(&file, b"one").unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(60);
    let set_time = |t| {
        fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(t)
            .unwrap()
    };
    set_time(old);
    let path = file.to_string_lossy().to_string();
    let sha = hash(b"one");
    let n = FRESHNESS_READS.load(Relaxed);
    for _ in 0..5 {
        assert_eq!(freshness(&path, &sha, "active"), "current");
    }
    assert_eq!(
        FRESHNESS_READS.load(Relaxed) - n,
        1,
        "read once, not five times"
    );
    // Same length, new time: re-read and detected.
    fs::write(&file, b"two").unwrap();
    set_time(old - Duration::from_secs(5));
    assert_eq!(freshness(&path, &sha, "active"), "stale");
    // A different indexed sha is never answered from the memo.
    assert_eq!(freshness(&path, &hash(b"two"), "active"), "current");
}

#[cfg(test)]
mod chunk_tests {
    use super::*;

    fn hit_source(c: &Connection, path: &str, sha: &str, status: &str) -> i64 {
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('r',?1,?2,1,?3,'t')",
            params![path, sha, status],
        )
        .unwrap();
        c.last_insert_rowid()
    }

    fn hit_chunk(c: &Connection, source_id: i64, text: &str) -> i64 {
        c.execute(
            "INSERT INTO chunks(source_id,heading,line,text) VALUES(?1,'h',1,?2)",
            params![source_id, text],
        )
        .unwrap();
        c.last_insert_rowid()
    }

    #[test]
    fn fetch_hits_by_ids_hydrates_across_batches_and_drops_duplicate_copies() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("hydrate.db"), true).unwrap();
        assert!(fetch_hits_by_ids(&c, &[], true).unwrap().is_empty());

        let many = hit_source(&c, "many.md", "many", "indexed");
        let mut ids: Vec<i64> = (0..260)
            .map(|i| hit_chunk(&c, many, &format!("text {i}")))
            .collect();
        let pending = hit_chunk(
            &c,
            hit_source(&c, "pending.md", "pending", "pending"),
            "text",
        );
        ids.extend([pending, i64::MAX]);
        let hits = fetch_hits_by_ids(&c, &ids, true).unwrap();
        assert_eq!(hits.len(), 260);
        assert!(!hits.contains_key(&pending));
        let first = &hits[&ids[0]];
        assert_eq!(
            (first.path.as_str(), first.text.as_str()),
            ("many.md", "text 0")
        );

        let a = hit_chunk(&c, hit_source(&c, "a.md", "same", "indexed"), "copy");
        let b = hit_chunk(&c, hit_source(&c, "b.md", "same", "indexed"), "copy");
        let deduped = fetch_hits_by_ids(&c, &[b, a], true).unwrap();
        assert_eq!(deduped.keys().copied().collect::<Vec<_>>(), vec![a]);
        let all = fetch_hits_by_ids(&c, &[b, a], false).unwrap();
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn public_chunk_filter_does_not_materialize_a_public_id_list() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("scope.db"), true).unwrap();
        for (path, scope) in [("memory:public", "project"), ("memory:private", "personal")] {
            c.execute(
                "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('memory',?1,'sha',1,'indexed','memory')",
                [path],
            ).unwrap();
            let source_id = c.last_insert_rowid();
            c.execute("INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(?1,'fact',?2,'2026-01-01')", params![source_id, scope]).unwrap();
            c.execute(
                "INSERT INTO chunks(source_id,heading,line,text) VALUES(?1,'h',1,'text')",
                [source_id],
            )
            .unwrap();
        }
        let (visible, private) = public_chunk_filter(&c, None).unwrap();
        assert!(visible.is_none());
        assert_eq!(private, [2].into_iter().collect());
        let all: HashSet<_> = [1, 2].into_iter().collect();
        let (visible, private) = public_chunk_filter(&c, Some(&all)).unwrap();
        assert_eq!(visible, Some([1].into_iter().collect()));
        assert_eq!(private, [2].into_iter().collect());
    }

    fn ids_of(v: &Value) -> Vec<i64> {
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["id"].as_i64().unwrap())
            .collect()
    }

    /// #484: a keyword search reads the private chunk ids once, with or without an include-list,
    /// and never returns a private chunk.
    #[test]
    fn search_reads_personal_chunk_ids_once_and_hides_private_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("once.db"), true).unwrap();
        let mut chunk = HashMap::new();
        for (path, scope) in [("memory:public", "project"), ("memory:private", "personal")] {
            c.execute(
                "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('memory',?1,?1,1,'indexed','memory')",
                [path],
            ).unwrap();
            let source_id = c.last_insert_rowid();
            c.execute("INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(?1,'fact',?2,'2026-01-01')", params![source_id, scope]).unwrap();
            chunk.insert(scope, hit_chunk(&c, source_id, &format!("zephyr {scope}")));
        }
        let (public, private) = (chunk["project"], chunk["personal"]);
        let mut filters = crate::records::Filters::default();
        reset_personal_chunk_ids_calls();
        let all = search(&c, "zephyr", 10, &filters).unwrap();
        assert_eq!(personal_chunk_ids_calls(), 1, "only: None");
        assert_eq!(ids_of(&all), vec![public], "{all}");

        filters.only = Some([public, private].into_iter().collect());
        reset_personal_chunk_ids_calls();
        let only = search(&c, "zephyr", 10, &filters).unwrap();
        assert_eq!(personal_chunk_ids_calls(), 1, "only: Some");
        assert_eq!(only["results"], all["results"]);

        // An include-list naming only the private chunk finds nothing, and the list is left as the caller built it.
        filters.only = Some([private].into_iter().collect());
        let none = search(&c, "zephyr", 10, &filters).unwrap();
        assert!(ids_of(&none).is_empty(), "{none}");
        assert_eq!(filters.only, Some([private].into_iter().collect()));
    }

    /// Indexes `dead` copies of a chunk in Tantivy, then deletes them from SQLite, as re-indexing a source does.
    fn dead_copies(c: &Connection, source_id: i64, text: &str, dead: usize) {
        for _ in 0..dead {
            c.execute(
                "INSERT INTO chunks(source_id,heading,line,text) VALUES(?1,'h',1,?2)",
                params![source_id, text],
            )
            .unwrap();
        }
        assert!(crate::lexical::sync(c).unwrap().is_some());
        c.execute("DELETE FROM chunks WHERE source_id=?1", [source_id])
            .unwrap();
    }

    fn source(c: &Connection, path: &str) -> i64 {
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('r',?1,?1,1,'indexed','md')",
            [path],
        )
        .unwrap();
        c.last_insert_rowid()
    }

    /// #480: more dead copies than the first Tantivy window must not hide the live chunk.
    #[test]
    fn reindexed_source_still_finds_its_live_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("reindex.db"), true).unwrap();
        let id = source(&c, "note.md");
        dead_copies(&c, id, "zebrafish note", 5 * 30 + 50);
        c.execute(
            "INSERT INTO chunks(source_id,heading,line,text) VALUES(?1,'h',1,'zebrafish note')",
            [id],
        )
        .unwrap();
        let out = search(&c, "zebrafish", 5, &crate::records::Filters::default()).unwrap();
        assert_eq!(out["mode"], "lexical_bm25");
        assert_eq!(out["results"].as_array().unwrap().len(), 1, "{out}");
    }

    /// #480: dead chunks that outrank every live match must not shorten the result list.
    #[test]
    fn dead_chunks_do_not_take_the_place_of_live_hits() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("outranked.db"), true).unwrap();
        let old = source(&c, "old.md");
        dead_copies(&c, old, "zebrafish zebrafish zebrafish", 400);
        for n in 0..7 {
            let id = source(&c, &format!("live{n}.md"));
            c.execute(
                "INSERT INTO chunks(source_id,heading,line,text) VALUES(?1,'h',1,?2)",
                params![
                    id,
                    format!(
                        "a longer note {n} that mentions zebrafish once among many other words"
                    )
                ],
            )
            .unwrap();
        }
        let out = search(&c, "zebrafish", 5, &crate::records::Filters::default()).unwrap();
        assert_eq!(out["mode"], "lexical_bm25");
        assert_eq!(out["results"].as_array().unwrap().len(), 5, "{out}");
    }

    #[cfg(feature = "encryption")]
    #[test]
    fn sqlcipher_raw_key_format_is_pinned() {
        let mut key = [0u8; 32];
        for (i, b) in key.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(37).wrapping_add(11);
        }
        key[0] = 0x00;
        key[31] = 0xff;
        let raw = sqlcipher_raw_key(&key);
        assert_eq!(
            raw.as_str(),
            "x'0030557a9fc4e90e33587da2c7ec11365b80a5caef14395e83a8cdf2173c61ff'"
        );
    }

    #[test]
    fn search_paths_drop_the_windows_verbatim_prefix() {
        assert_eq!(plain_path(r"\\?\D:\docs\a.md"), r"D:\docs\a.md");
        assert_eq!(plain_path(r"\\?\UNC\srv\share\a.md"), r"\\srv\share\a.md");
        assert_eq!(plain_path("/home/u/a.md"), "/home/u/a.md");
        let out = lean(vec![
            json!({"path": r"\\?\D:\a.md", "sha256": "x", "page": null}),
        ]);
        assert_eq!(out[0], json!({"path": r"D:\a.md"}));
    }

    #[test]
    fn hybrid_hit_fields_apply_text_cap_when_building_the_output() {
        let text = "x".repeat(800);
        let hit = cached_hit_fields(
            HitFields {
                id: 1,
                path: "memory:1".into(),
                sha: "sha".into(),
                revision: 1,
                status: "indexed".into(),
                extractor: "markdown".into(),
                heading: "Heading".into(),
                page: None,
                line: 1,
                text,
            },
            false,
            &mut FreshnessCache::new(),
        )
        .unwrap();
        assert_eq!(hit["text"].as_str().unwrap().len(), 500);
    }

    #[test]
    fn crawled_hits_carry_their_page_url() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("urls.json"),
            r#"{"1.md":"https://docs.example.com/a","2.md":"file:///etc/passwd"}"#,
        )
        .unwrap();
        let at = |f: &str| dir.path().join(f).to_string_lossy().into_owned();
        let out = lean(vec![
            json!({"path": at("1.md")}),
            json!({"path": at("2.md")}),
            json!({"path": at("3.md")}),
            json!({"path": "memory:7"}),
        ]);
        assert_eq!(out[0]["url"], "https://docs.example.com/a");
        assert!(out[1..].iter().all(|h| h.get("url").is_none()));
    }

    #[test]
    fn chunks_follow_structure_merge_short_sections_and_keep_code_whole() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("t.db"), true).unwrap();
        c.execute("INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('r','p','s',1,'indexed','md')", [])
            .unwrap();
        let id = c.last_insert_rowid();
        let code = format!(
            "# not a heading\n{}",
            "let x = 1; // some code\n".repeat(90)
        ); // ~2,000 chars
        let doc = format!(
            "# T\nintro\n## A\n{}\n## B\n```sh\n{code}```\n## C\nshort\n### D\nd\n# U\nu\n",
            "a".repeat(600)
        );
        text_chunks(&c, id, &doc, None).unwrap();
        let rows: Vec<(String, String)> = c
            .prepare("SELECT heading, text FROM chunks ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let heads: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
        // A's short intro joins A; B keeps its whole code block; D joins its short parent C; U leaves C's parent.
        assert_eq!(heads, ["T", "T > B", "T > C", "U"]);
        assert_eq!(rows[1].1.matches("```").count(), 2);
        assert!(rows[2].1.contains("### D"));
        assert!(heading_of("#hashtag").is_none() && heading_of("#!/bin/sh").is_none());
    }

    #[test]
    fn open_configures_wal_pragmas_and_readonly_falls_back_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pragmas.db");
        let c = open(&path, true).unwrap();
        let mode: String = c
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
        assert_eq!(
            c.pragma_query_value(None, "synchronous", |r| r.get::<_, i64>(0))
                .unwrap(),
            1 // NORMAL
        );
        assert_eq!(
            c.pragma_query_value(None, "temp_store", |r| r.get::<_, i64>(0))
                .unwrap(),
            2 // MEMORY
        );
        assert_eq!(
            c.pragma_query_value(None, "cache_size", |r| r.get::<_, i64>(0))
                .unwrap(),
            -16_384
        );
        let mmap: i64 = c
            .pragma_query_value(None, "mmap_size", |r| r.get(0))
            .unwrap();
        assert!((0..=preferred_mmap_size(false)).contains(&mmap));
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h1',1,'indexed','md')",
            [],
        )
        .unwrap();

        // Concurrent reader sees committed data while writer connection stays open under WAL.
        let ro = open(&path, false).unwrap();
        assert_eq!(
            ro.pragma_query_value(None, "temp_store", |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            ro.pragma_query_value(None, "cache_size", |r| r.get::<_, i64>(0))
                .unwrap(),
            -16_384
        );
        assert_eq!(
            ro.query_row("SELECT count(*) FROM sources", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        drop(ro);
        drop(c);

        // Read-only file opens cleanly without attempting WAL conversion.
        let orig = fs::metadata(&path).unwrap().permissions();
        let mut readonly = orig.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&path, readonly).unwrap();
        let ro_file = open(&path, false);
        fs::set_permissions(&path, orig).unwrap();
        let ro_file = ro_file.unwrap();
        assert_eq!(
            ro_file
                .query_row("SELECT count(*) FROM sources", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[cfg(feature = "encryption")]
    #[test]
    fn is_encrypted_conn_distinguishes_plain_and_encrypted() {
        let plain = Connection::open_in_memory().unwrap();
        assert!(!is_encrypted_conn(&plain));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("enc_check.db");
        let key = [0x61; 32];
        let enc = open_encrypted(&path, true, &key).unwrap();
        assert!(is_encrypted_conn(&enc));
    }

    #[cfg(feature = "encryption")]
    #[test]
    fn encrypted_open_keeps_mmap_disabled_and_configures_cache_pragmas() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("enc_pragmas.db");
        let key = [0x61; 32];
        let c = open_encrypted(&path, true, &key).unwrap();
        assert_eq!(
            c.pragma_query_value(None, "temp_store", |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            c.pragma_query_value(None, "cache_size", |r| r.get::<_, i64>(0))
                .unwrap(),
            -16_384
        );
        assert_eq!(
            c.pragma_query_value(None, "mmap_size", |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        drop(c);

        let ro = open_encrypted(&path, false, &key).unwrap();
        assert_eq!(
            ro.pragma_query_value(None, "mmap_size", |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            ro.pragma_query_value(None, "cache_size", |r| r.get::<_, i64>(0))
                .unwrap(),
            -16_384
        );
    }
}

#[cfg(test)]
mod fastpath_tests {
    use super::*;

    // Mirror of the limits local to `text_chunks`.
    const TARGET: usize = 2000;
    const MAX: usize = 3000;

    /// The pre-optimisation character loop, for text without headings.
    fn reference_chunks(text: &str) -> Vec<String> {
        let (mut out, mut chunk, mut len, mut fence) = (Vec::new(), String::new(), 0usize, false);
        for s in text.lines() {
            let t = s.trim_start();
            let fence_line = t.starts_with("```") || t.starts_with("~~~");
            if !fence && len + s.chars().count() > TARGET {
                out.push(std::mem::take(&mut chunk));
                len = 0;
            }
            for ch in s.chars().chain(std::iter::once('\n')) {
                if len >= if fence { MAX } else { TARGET } {
                    out.push(std::mem::take(&mut chunk));
                    len = 0;
                }
                chunk.push(ch);
                len += 1;
            }
            if fence_line {
                fence = !fence;
            }
        }
        out.push(chunk);
        out.retain(|c| !c.trim().is_empty());
        out
    }

    #[test]
    fn text_chunks_fast_path_matches_char_loop() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("t.db"), true).unwrap();
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','p','h',1,'indexed','t')",
            [],
        )
        .unwrap();
        let long = "é".repeat(2500);
        let fenced = format!("```\n{}\n```", "x".repeat(3200));
        let mut text = String::new();
        for i in 0..60 {
            text += &format!("line {i} naïve café {}\n", "w".repeat(i * 7));
        }
        text += &format!("{long}\n{fenced}\nafter\n\n{}\n", "z".repeat(1990));
        text += &format!("{}\nend", "y".repeat(2999));
        text_chunks(&c, 1, &text, None).unwrap();
        let got: Vec<String> = c
            .prepare("SELECT text FROM chunks ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(got.len() > 3);
        assert_eq!(got, reference_chunks(&text));
    }

    #[test]
    fn named_dialogue_meta_keys_are_sorted_and_unique() {
        assert!(
            chunks::DIALOGUE_META_KEYS.windows(2).all(|w| w[0] < w[1]),
            "DIALOGUE_META_KEYS must stay strictly sorted for binary_search"
        );
    }

    #[test]
    fn named_dialogue_detector_rejects_docs_code_french_and_ai_transcripts() {
        let prose = "# Guide\n\nNote: keep lines short.\nExample: run the test.\nWarning: check output.\nNote: second note.\nExample: second example.\nWarning: second warning.\n";
        assert!(!chunks::is_named_dialogue(prose));

        let fr_doc = "# Algèbre\n\nRemarque: vérifie le signe.\nExemple: x + 2 = 5.\nAstuce: isole x.\nRemarque: autre détail.\nExemple: 2x = 8.\nAstuce: divise par 2.\n";
        assert!(!chunks::is_named_dialogue(fr_doc));

        let ai_chat = "# Conversation\nSession: s1\nDate: 2023/05/01\n\nuser: Hello there\nassistant: Hi! How can I help?\nuser: What is Rust?\nassistant: A systems language.\n";
        assert!(!chunks::is_named_dialogue(ai_chat));

        let fenced = "# Spec\n\n```text\nAlice: hi\nBob: hello\nAlice: more\nBob: reply\nAlice: again\nBob: done\n```\n";
        assert!(!chunks::is_named_dialogue(fenced));

        let yaml_like = "name: app\ntype: bin\nname: lib\ntype: rlib\nversion: 1\nversion: 2\n";
        assert!(!chunks::is_named_dialogue(yaml_like));

        let short = "Alice: hi\nBob: hello\nAlice: bye\nBob: bye\n";
        assert!(!chunks::is_named_dialogue(short));

        // Ordinary doc must produce unchanged chunks via plan_chunks.
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("doc.db"), true).unwrap();
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','p','h',1,'indexed','t')",
            [],
        )
        .unwrap();
        text_chunks(&c, 1, prose, None).unwrap();
        let headings: Vec<String> = c
            .prepare("SELECT heading FROM chunks ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(headings, vec!["Guide"]);
    }

    #[test]
    fn named_dialogue_chunks_pack_whole_turns_with_date_lines_and_utf8_cap() {
        let mut text = String::from("# Session sess-7\nDate: 2:14 pm on 9 May, 2023\n\n");
        let filler = "we talked about hiking trails and gear ";
        for i in 0..8 {
            let speaker = if i % 2 == 0 { "Alice" } else { "Bob Smith" };
            text += &format!("{speaker}: turn {i} {}\n", filler.repeat(5));
        }
        // Continuation line and fenced code block containing a speaker-like line must stay inside the turn.
        text += "Alice: look at this snippet\ncontinuation line\n```\nBob: inside fence\n```\n";
        text += "Bob Smith: final reply\n";
        assert!(chunks::is_named_dialogue(&text));

        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("dlg.db"), true).unwrap();
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','p','h',1,'indexed','t')",
            [],
        )
        .unwrap();
        text_chunks(&c, 1, &text, None).unwrap();
        let rows: Vec<(String, i64, String)> = c
            .prepare("SELECT heading, line, text FROM chunks ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            rows.len() >= 2,
            "expected multiple ~1000-char parts, got {}",
            rows.len()
        );
        assert_eq!(
            rows[0].0,
            "Session sess-7 > 2:14 pm on 9 May, 2023 | Part 1"
        );
        assert_eq!(
            rows[0].1, 4,
            "first chunk starts at line 4 after header/blank"
        );
        let full_text: String = rows.iter().map(|r| r.2.as_str()).collect();
        assert!(full_text.contains("```\nBob: inside fence\n```"));
        // Verify exact 1-based line numbers match chunk text prefixes.
        let src_lines: Vec<&str> = text.lines().collect();
        for (idx, (heading, line, body)) in rows.iter().enumerate() {
            assert!(
                heading.ends_with(&format!("| Part {}", idx + 1)),
                "unexpected heading: {heading}"
            );
            let first = body.lines().next().unwrap();
            assert_eq!(src_lines[(*line - 1) as usize], first);
        }

        // Single UTF-8 turn over CHUNK_MAX (3000 chars) splits safely on char boundaries.
        let mut huge = String::from("# Session huge\n\n");
        for i in 0..3 {
            huge += &format!("Alice: short {i}\nBob: short {i}\n");
        }
        huge += &format!("Alice: {}\nBob: ok\n", "é".repeat(3200));
        let huge_chunks = plan_chunks(&huge, None);
        assert!(huge_chunks.len() >= 2);
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(2,'r','p2','h2',1,'indexed','t')",
            [],
        )
        .unwrap();
        insert_chunks(&c, 2, &huge_chunks).unwrap();
        let huge_headings: Vec<String> = c
            .prepare("SELECT heading FROM chunks WHERE source_id=2 ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            huge_headings
                .iter()
                .all(|h| h.starts_with("Session huge | Part "))
        );
    }

    fn chunk_rows(doc: &str) -> Vec<(String, String)> {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("fence.db"), true).unwrap();
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','p','h',1,'indexed','t')",
            [],
        )
        .unwrap();
        text_chunks(&c, 1, doc, None).unwrap();
        c.prepare("SELECT heading, text FROM chunks ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn nested_backtick_fence_does_not_treat_inner_hash_as_heading() {
        let doc = concat!(
            "# Top\n\n",
            "````markdown\n",
            "```bash\n",
            "# x\n",
            "```\n",
            "````\n\n",
            "## Next\n\n",
            "Body text.\n",
        );
        let chunks = chunk_rows(doc);
        let joined: String = chunks.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(joined, doc);
        assert!(
            chunks.iter().all(|(h, _)| !h.contains("x")),
            "inner `# x` must not become a heading: {:?}",
            chunks.iter().map(|(h, _)| h).collect::<Vec<_>>()
        );

        // Force a chunk flush before `## Next` so it gets its own heading path.
        let padded = format!(
            "# Top\n\n````markdown\n```bash\n# x\n```\n````\n\n{}\n\n## Next\n\nAfter.\n",
            "a".repeat(600)
        );
        let padded_chunks = chunk_rows(&padded);
        let headings: Vec<&str> = padded_chunks.iter().map(|(h, _)| h.as_str()).collect();
        assert_eq!(headings, vec!["Top", "Top > Next"]);
    }

    #[test]
    fn inline_backtick_fence_line_does_not_toggle_fence_state() {
        let doc = format!(
            "# Top\n\n```x```\n\n{}\n\n## Real\n\nAfter.\n",
            "a".repeat(600)
        );
        let chunks = chunk_rows(&doc);
        let headings: Vec<&str> = chunks.iter().map(|(h, _)| h.as_str()).collect();
        assert_eq!(headings, vec!["Top", "Top > Real"]);

        // Also ensure dialogue detection ignores inline backtick spans.
        let dlg = concat!(
            "# Chat\n\n",
            "```x```\n",
            "Alice: one\n",
            "Bob: two\n",
            "Alice: three\n",
            "Bob: four\n",
            "Alice: five\n",
            "Bob: six\n",
        );
        assert!(chunks::is_named_dialogue(dlg));
    }

    #[test]
    fn indented_fences_in_lists_hide_inner_headings() {
        let doc = format!(
            "# Top\n\n- item\n\n  ```\n  # not a heading\n  ```\n\n{}\n\n## Real\n\nAfter.\n",
            "a".repeat(600)
        );
        let chunks = chunk_rows(&doc);
        let headings: Vec<&str> = chunks.iter().map(|(h, _)| h.as_str()).collect();
        assert_eq!(headings, vec!["Top", "Top > Real"]);
    }

    #[test]
    fn tilde_and_backtick_fences_cannot_close_each_other() {
        let tilde_doc = format!(
            "# Top\n\n~~~\n```\n# still inside tilde\n~~~\n\n{}\n\n## After Tilde\n\nDone.\n",
            "a".repeat(600)
        );
        let tilde_headings: Vec<String> =
            chunk_rows(&tilde_doc).into_iter().map(|(h, _)| h).collect();
        assert_eq!(tilde_headings, vec!["Top", "Top > After Tilde"]);

        let tick_doc = format!(
            "# Top\n\n```\n~~~\n# still inside backtick\n```\n\n{}\n\n## After Tick\n\nDone.\n",
            "a".repeat(600)
        );
        let tick_headings: Vec<String> =
            chunk_rows(&tick_doc).into_iter().map(|(h, _)| h).collect();
        assert_eq!(tick_headings, vec!["Top", "Top > After Tick"]);
    }

    fn explain(c: &Connection, sql: &str) -> String {
        let mut stmt = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        // Unbound parameters read as NULL, which does not change the plan.
        let mut rows = stmt.raw_query();
        let mut out = String::new();
        while let Some(r) = rows.next().unwrap() {
            out += &r.get::<_, String>(3).unwrap();
            out.push('\n');
        }
        out
    }

    #[test]
    fn first_copy_dedup_seeks_the_position_index() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("dedup.db");
        let c = open(&db, true).unwrap();
        let sql = fetch_candidate_paths_by_ids_sql(true);
        let plan = explain(&c, &sql);
        println!("{plan}");
        assert!(
            plan.contains("chunk_source_line (source_id=? AND line=? AND page=? AND heading=?"),
            "{plan}"
        );
        // A file that predates the index keeps working read-only, and a writable open builds it.
        c.execute_batch("DROP INDEX chunk_source_line").unwrap();
        drop(c);
        let old = open(&db, false).unwrap();
        let plan = explain(&old, &sql);
        assert!(plan.contains("chunk_source (source_id=?"), "{plan}");
        drop(old);
        let c = open(&db, true).unwrap();
        assert!(explain(&c, &sql).contains("chunk_source_line"));
    }

    #[test]
    fn first_copy_dedup_keeps_the_lowest_indexed_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("t.db"), true).unwrap();
        for (id, sha, status) in [
            (1i64, "h", "deleted"),
            (2, "h", "indexed"),
            (3, "h", "indexed"),
            (4, "g", "indexed"),
        ] {
            c.execute(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'r',?1,?2,1,?3,'t')",
                rusqlite::params![id, sha, status],
            )
            .unwrap();
            // The same chunk twice in one source, then one that differs only by page.
            add_chunk(&c, id, "H", None, 1, "same", "").unwrap();
            add_chunk(&c, id, "H", None, 1, "same", "").unwrap();
            add_chunk(&c, id, "H", Some(2), 1, "same", "").unwrap();
        }
        let ids: Vec<i64> = (1..=12).collect();
        let mut got: Vec<i64> = fetch_hits_by_ids(&c, &ids, true)
            .unwrap()
            .into_keys()
            .collect();
        got.sort_unstable();
        assert_eq!(got, [4, 6, 10, 12]);
    }

    #[test]
    fn writable_open_caps_the_wal_and_indexes_records() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("wal.db");
        let c = open(&db, true).unwrap();
        let wal_limit = |c: &Connection| -> i64 {
            c.pragma_query_value(None, "journal_size_limit", |r| r.get(0))
                .unwrap()
        };
        assert_eq!(wal_limit(&c), 67_108_864);
        c.execute_batch("DROP INDEX records_status; DROP INDEX records_tech_proj")
            .unwrap();
        drop(c);
        let indexes = |c: &Connection| -> i64 {
            c.query_row(
                "SELECT count(*) FROM sqlite_master WHERE name IN ('records_status','records_tech_proj')",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        let old = open(&db, false).unwrap();
        assert_eq!(indexes(&old), 0);
        assert_eq!(wal_limit(&old), -1);
        drop(old);
        assert_eq!(indexes(&open(&db, true).unwrap()), 2);
    }

    #[test]
    fn json_len_matches_serialized_vec() {
        let v = vec![
            serde_json::json!({"a": "é\"x", "n": [1, 2.5, null]}),
            serde_json::json!("plain"),
        ];
        assert_eq!(json_len(&v), serde_json::to_vec(&v).unwrap().len() as u64);
    }

    #[test]
    fn open_waits_longer_for_locks_only_while_setting_up() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("busy.db"), true).unwrap();
        let ms: i64 = conn
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        assert_eq!(ms, BUSY.as_millis() as i64);
    }

    /// #910: a read-only open switches nothing to WAL, so it waits `BUSY`, not `OPEN_BUSY`, on a locked store.
    #[test]
    fn read_only_open_of_a_locked_store_waits_only_busy() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("locked.db");
        let holder = Connection::open(&db).unwrap();
        holder
            .execute_batch("CREATE TABLE t(x); BEGIN EXCLUSIVE")
            .unwrap();
        let start = std::time::Instant::now();
        assert!(open(&db, false).is_err());
        let waited = start.elapsed();
        assert!(waited < OPEN_BUSY / 2, "read-only open waited {waited:?}");
    }

    #[test]
    fn open_probe_opens_current_schema_read_only_and_rejects_unmigrated() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("probe.db");
        drop(open(&db, true).unwrap());

        let probe = open_probe(&db, Duration::from_millis(200)).unwrap();
        assert!(probe.is_readonly(rusqlite::MAIN_DB).unwrap());
        let ms: i64 = probe
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        assert_eq!(ms, 200);
        let mmap: i64 = probe
            .pragma_query_value(None, "mmap_size", |r| r.get(0))
            .unwrap();
        assert_eq!(mmap, 0);

        let raw_path = dir.path().join("unmigrated.db");
        Connection::open(&raw_path).unwrap();
        assert!(open_probe(&raw_path, Duration::from_millis(200)).is_err());
    }

    #[test]
    fn concurrent_open_serializes_schema_init_on_fresh_db() {
        for _ in 0..10 {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("fresh.db");
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
            let handles: Vec<_> = (0..6)
                .map(|_| {
                    let db_path = db_path.clone();
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        let conn = open(&db_path, true).unwrap();
                        let version: i64 = conn
                            .pragma_query_value(None, "user_version", |r| r.get(0))
                            .unwrap();
                        assert_eq!(version, SCHEMA);
                    })
                })
                .collect();
            for handle in handles {
                handle.join().unwrap();
            }
        }
    }

    #[test]
    fn concurrent_open_serializes_migrations_from_v1_db() {
        for _ in 0..10 {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("v1.db");
            {
                let conn = Connection::open(&db_path).unwrap();
                conn.execute_batch(
                    "CREATE TABLE sources(id INTEGER PRIMARY KEY,root TEXT NOT NULL,path TEXT NOT NULL UNIQUE,sha256 TEXT NOT NULL,revision INTEGER NOT NULL,status TEXT NOT NULL,extractor TEXT NOT NULL);
                    CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),heading TEXT NOT NULL,page INTEGER,line INTEGER NOT NULL,text TEXT NOT NULL);
                    CREATE VIRTUAL TABLE search_fts USING fts5(text,heading, tokenize='unicode61 remove_diacritics 2');
                    PRAGMA user_version=1;",
                )
                .unwrap();
            }
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
            let handles: Vec<_> = (0..6)
                .map(|_| {
                    let db_path = db_path.clone();
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        let conn = open(&db_path, true).unwrap();
                        let version: i64 = conn
                            .pragma_query_value(None, "user_version", |r| r.get(0))
                            .unwrap();
                        assert_eq!(version, SCHEMA);
                    })
                })
                .collect();
            for handle in handles {
                handle.join().unwrap();
            }
        }
    }
}

#[cfg(test)]
mod apple_sqlite_apfs_tests {
    use super::*;

    #[test]
    fn preferred_page_size_targets_only_new_unencrypted_apple_silicon_dbs() {
        assert_eq!(preferred_page_size_for(0, false, true), Some(16_384));
        assert_eq!(preferred_page_size_for(1, false, true), None);
        assert_eq!(preferred_page_size_for(SCHEMA, false, true), None);
        assert_eq!(preferred_page_size_for(0, true, true), None);
        assert_eq!(preferred_page_size_for(0, false, false), None);
        assert_eq!(preferred_page_size_for(0, true, false), None);
    }

    #[test]
    fn preferred_mmap_size_scales_for_uma_and_preserves_encrypted_zero() {
        // Encrypted SQLCipher connections must always stay at 0.
        assert_eq!(preferred_mmap_size_for(true, false, None), 0);
        assert_eq!(preferred_mmap_size_for(true, true, Some(64 * GIB_BYTES)), 0);
        // Non-Apple-Silicon hosts keep the 64 MiB default.
        assert_eq!(
            preferred_mmap_size_for(false, false, Some(64 * GIB_BYTES)),
            DEFAULT_MMAP_BYTES
        );
        // Apple Silicon low-RAM (< 16 GiB) and unknown-RAM hosts do not regress.
        assert_eq!(
            preferred_mmap_size_for(false, true, None),
            DEFAULT_MMAP_BYTES
        );
        assert_eq!(
            preferred_mmap_size_for(false, true, Some(8 * GIB_BYTES)),
            DEFAULT_MMAP_BYTES
        );
        assert_eq!(
            preferred_mmap_size_for(false, true, Some(16 * GIB_BYTES - 1)),
            DEFAULT_MMAP_BYTES
        );
        // Apple Silicon >= 16 GiB and >= 32 GiB UMA scale up safely.
        assert_eq!(
            preferred_mmap_size_for(false, true, Some(16 * GIB_BYTES)),
            APPLE_UMA_16G_MMAP_BYTES
        );
        assert_eq!(
            preferred_mmap_size_for(false, true, Some(32 * GIB_BYTES - 1)),
            APPLE_UMA_16G_MMAP_BYTES
        );
        assert_eq!(
            preferred_mmap_size_for(false, true, Some(32 * GIB_BYTES)),
            APPLE_UMA_32G_MMAP_BYTES
        );
    }

    #[test]
    fn store_open_initializes_new_db_and_preserves_existing_page_size() {
        let dir = tempfile::tempdir().unwrap();
        let fresh_path = dir.path().join("fresh.db");
        let fresh = open(&fresh_path, true).unwrap();
        let fresh_page_size: i64 = fresh
            .pragma_query_value(None, "page_size", |r| r.get(0))
            .unwrap();
        let expected_page_size = preferred_page_size(0, false).unwrap_or(4096);
        assert_eq!(fresh_page_size, expected_page_size);
        drop(fresh);

        // Pre-existing 4 KB database with user_version > 0 must never be vacuumed or resized.
        let existing_path = dir.path().join("existing.db");
        {
            let seed = Connection::open(&existing_path).unwrap();
            seed.pragma_update(None, "page_size", 4096_i64).unwrap();
            seed.execute_batch(
                "CREATE TABLE sources(id INTEGER PRIMARY KEY,root TEXT NOT NULL,path TEXT NOT NULL UNIQUE,sha256 TEXT NOT NULL,revision INTEGER NOT NULL,status TEXT NOT NULL,extractor TEXT NOT NULL);
                 CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),heading TEXT NOT NULL,page INTEGER,line INTEGER NOT NULL,text TEXT NOT NULL);
                 CREATE VIRTUAL TABLE search_fts USING fts5(text,heading, tokenize='unicode61 remove_diacritics 2');",
            )
            .unwrap();
            seed.pragma_update(None, "user_version", 1_i64).unwrap();
        }
        let reopened = open(&existing_path, true).unwrap();
        let existing_page_size: i64 = reopened
            .pragma_query_value(None, "page_size", |r| r.get(0))
            .unwrap();
        assert_eq!(existing_page_size, 4096);
    }

    #[test]
    fn clone_or_copy_file_preserves_exact_bytes_and_backup_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source.bin");
        let dst = dir.path().join("copy.bin");
        let payload: Vec<u8> = (0..10_000).map(|i| (i % 251) as u8).collect();
        fs::write(&src, &payload).unwrap();

        clone_or_copy_file(&src, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), payload);

        let db_path = dir.path().join("store.db");
        let c = open(&db_path, true).unwrap();
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h1',1,'indexed','md')",
            [],
        )
        .unwrap();
        let backup_path = dir.path().join("store.bak.db");
        let info = backup(&c, &backup_path).unwrap();
        assert_eq!(info["backup"], serde_json::json!(backup_path));
        assert!(info["sha256"].as_str().is_some_and(|s| s.len() == 64));

        let restored = open(&backup_path, false).unwrap();
        let count: i64 = restored
            .query_row("SELECT count(*) FROM sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn v6_migration_converts_fts5_to_external_content_with_triggers_and_rebuild_parity() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("v5.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sources(id INTEGER PRIMARY KEY,root TEXT NOT NULL,path TEXT NOT NULL UNIQUE,sha256 TEXT NOT NULL,revision INTEGER NOT NULL,status TEXT NOT NULL,extractor TEXT NOT NULL);
                 CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),heading TEXT NOT NULL,page INTEGER,line INTEGER NOT NULL,text TEXT NOT NULL);
                 CREATE VIRTUAL TABLE search_fts USING fts5(text,heading, tokenize='unicode61 remove_diacritics 2');
                 CREATE TABLE records(id INTEGER PRIMARY KEY AUTOINCREMENT,fingerprint TEXT NOT NULL UNIQUE,payload TEXT NOT NULL,payload_sha256 TEXT NOT NULL,status TEXT NOT NULL CHECK(status IN ('proposal','validated','superseded')),revision INTEGER NOT NULL,validation TEXT);
                 CREATE TABLE record_history(record_id INTEGER NOT NULL,revision INTEGER NOT NULL,snapshot TEXT NOT NULL,PRIMARY KEY(record_id,revision));
                 CREATE VIRTUAL TABLE records_fts USING fts5(body,tokenize='unicode61 remove_diacritics 2');
                 CREATE INDEX source_hash ON sources(sha256,status);
                 CREATE INDEX source_status ON sources(status);
                 CREATE INDEX chunk_source ON chunks(source_id);",
            )
            .unwrap();
            conn.execute_batch(crate::semantic::MIGRATION).unwrap();
            conn.execute_batch(MEMORY_MIGRATION).unwrap();
            conn.execute_batch(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'','a.md','h1',1,'indexed','md');
                 INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(2,'','deleted.md','h2',1,'deleted','md');
                 INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(3,'','pending.md','h3',1,'pending','md');
                 INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(1,1,'H1',NULL,1,'legacy chunk alpha');
                 INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(2,2,'H2',NULL,1,'legacy deleted hiddenword');
                 INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(3,3,'H3',NULL,1,'legacy pending queuedword');
                 INSERT INTO search_fts(rowid,text,heading) VALUES(1,'legacy chunk alpha','H1');
                 INSERT INTO records(id,fingerprint,payload,payload_sha256,status,revision) VALUES(1,'fp1',json_object('root_cause','legacy record gamma'),'sha1','validated',1);
                 INSERT INTO records_fts(rowid,body) VALUES(1,'legacy record gamma');
                 PRAGMA user_version=5;",
            )
            .unwrap();
        }

        let conn = open(&db_path, true).unwrap();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA);

        let search_sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='search_fts'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            search_sql.contains("content='search_fts_content'"),
            "{search_sql}"
        );
        let records_sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='records_fts'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(records_sql.contains("content='records'"), "{records_sql}");

        // Pre-existing rows rebuilt into external-content FTS5 (only indexed sources) and pass integrity-check.
        conn.execute_batch(
            "INSERT INTO search_fts(search_fts, rank) VALUES('integrity-check', 1);
             INSERT INTO records_fts(records_fts, rank) VALUES('integrity-check', 1);",
        )
        .unwrap();
        assert_eq!(
            fts5_chunks(&conn, "alpha", 5, None, None, true)
                .unwrap()
                .len(),
            1
        );
        assert!(
            fts5_chunks(&conn, "hiddenword", 5, None, None, true)
                .unwrap()
                .is_empty()
        );
        assert!(
            fts5_chunks(&conn, "queuedword", 5, None, None, true)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            crate::records::lexical_hits(&conn, "gamma", 5, &Default::default())
                .unwrap()
                .len(),
            1
        );

        // Title-prefixed heading search preserves `chunks.heading` while indexing `title`.
        add_chunk(
            &conn,
            1,
            "Section",
            None,
            2,
            "fresh chunk beta",
            "UniquePageTitle",
        )
        .unwrap();
        let stored_heading: String = conn
            .query_row("SELECT heading FROM chunks WHERE id=4", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored_heading, "Section");
        assert_eq!(
            fts5_chunks(&conn, "\"UniquePageTitle\"", 5, None, None, true)
                .unwrap()
                .len(),
            1
        );
        conn.execute(
            "UPDATE chunks SET text='updated chunk omega', heading='RescopedHeading' WHERE id=1",
            [],
        )
        .unwrap();
        assert!(
            fts5_chunks(&conn, "alpha", 5, None, None, true)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            fts5_chunks(&conn, "omega", 5, None, None, true)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            fts5_chunks(&conn, "RescopedHeading", 5, None, None, true)
                .unwrap()
                .len(),
            1
        );

        // Status transitions: retire, restore, and revive + chunk replacement keep FTS5 clean.
        conn.execute("UPDATE sources SET status='deleted' WHERE id=1", [])
            .unwrap();
        assert!(
            fts5_chunks(&conn, "omega", 5, None, None, true)
                .unwrap()
                .is_empty()
        );
        assert!(
            fts5_chunks(&conn, "\"UniquePageTitle\"", 5, None, None, true)
                .unwrap()
                .is_empty()
        );
        conn.execute("UPDATE sources SET status='indexed' WHERE id=1", [])
            .unwrap();
        assert_eq!(
            fts5_chunks(&conn, "omega", 5, None, None, true)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            fts5_chunks(&conn, "\"UniquePageTitle\"", 5, None, None, true)
                .unwrap()
                .len(),
            1
        );
        conn.execute("UPDATE sources SET status='deleted' WHERE id=1", [])
            .unwrap();
        conn.execute("UPDATE sources SET status='indexed' WHERE id=1", [])
            .unwrap();
        conn.execute("DELETE FROM chunks WHERE source_id=1 AND id=4", [])
            .unwrap();
        add_chunk(
            &conn,
            1,
            "Revived",
            None,
            3,
            "revived chunk zeta",
            "ReviveTitle",
        )
        .unwrap();
        assert_eq!(
            fts5_chunks(&conn, "zeta", 5, None, None, true)
                .unwrap()
                .len(),
            1
        );
        conn.execute("DELETE FROM chunks WHERE id=1", []).unwrap();
        assert!(
            fts5_chunks(&conn, "omega", 5, None, None, true)
                .unwrap()
                .is_empty()
        );

        conn.execute(
            "UPDATE records SET payload=json_object('root_cause','updated record delta') WHERE id=1",
            [],
        )
        .unwrap();
        assert!(
            crate::records::lexical_hits(&conn, "gamma", 5, &Default::default())
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            crate::records::lexical_hits(&conn, "delta", 5, &Default::default())
                .unwrap()
                .len(),
            1
        );
        conn.execute("DELETE FROM records WHERE id=1", []).unwrap();
        assert!(
            crate::records::lexical_hits(&conn, "delta", 5, &Default::default())
                .unwrap()
                .is_empty()
        );

        conn.execute_batch(
            "INSERT INTO search_fts(search_fts, rank) VALUES('integrity-check', 1);
             INSERT INTO records_fts(records_fts, rank) VALUES('integrity-check', 1);",
        )
        .unwrap();
    }

    #[test]
    fn v5_schema_opens_read_only_for_search_stats_and_probe_without_migrating() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("v5_read.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sources(id INTEGER PRIMARY KEY,root TEXT NOT NULL,path TEXT NOT NULL UNIQUE,sha256 TEXT NOT NULL,revision INTEGER NOT NULL,status TEXT NOT NULL,extractor TEXT NOT NULL);
                 CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),heading TEXT NOT NULL,page INTEGER,line INTEGER NOT NULL,text TEXT NOT NULL);
                 CREATE VIRTUAL TABLE search_fts USING fts5(text,heading, tokenize='unicode61 remove_diacritics 2');
                 CREATE TABLE records(id INTEGER PRIMARY KEY AUTOINCREMENT,fingerprint TEXT NOT NULL UNIQUE,payload TEXT NOT NULL,payload_sha256 TEXT NOT NULL,status TEXT NOT NULL CHECK(status IN ('proposal','validated','superseded')),revision INTEGER NOT NULL,validation TEXT);
                 CREATE TABLE record_history(record_id INTEGER NOT NULL,revision INTEGER NOT NULL,snapshot TEXT NOT NULL,PRIMARY KEY(record_id,revision));
                 CREATE VIRTUAL TABLE records_fts USING fts5(body,tokenize='unicode61 remove_diacritics 2');
                 CREATE INDEX source_hash ON sources(sha256,status);
                 CREATE INDEX source_status ON sources(status);
                 CREATE INDEX chunk_source ON chunks(source_id);",
            )
            .unwrap();
            conn.execute_batch(crate::semantic::MIGRATION).unwrap();
            conn.execute_batch(MEMORY_MIGRATION).unwrap();
            conn.execute_batch(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'','a.md','h1',1,'indexed','md');
                 INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(2,'','memory:1','h2',1,'indexed','memory');
                 INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(1,1,'H1',NULL,1,'legacy chunk alpha');
                 INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(2,2,'H2',NULL,1,'legacy memory note');
                 INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(2,'fact','global','2026-12-17');
                 INSERT INTO search_fts(rowid,text,heading) VALUES(1,'legacy chunk alpha','H1');
                 INSERT INTO search_fts(rowid,text,heading) VALUES(2,'legacy memory note','H2');
                 INSERT INTO records(id,fingerprint,payload,payload_sha256,status,revision) VALUES(1,'fp1',json_object('root_cause','legacy record gamma'),'sha1','validated',1);
                 INSERT INTO records_fts(rowid,body) VALUES(1,'legacy record gamma');
                 PRAGMA user_version=5;",
            )
            .unwrap();
        }
        let before = std::fs::read(&db_path).unwrap();

        let ro = open(&db_path, false).unwrap();
        assert!(ro.is_readonly(rusqlite::MAIN_DB).unwrap());
        let ro_version: i64 = ro
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(ro_version, 5);
        assert_eq!(
            fts5_chunks(&ro, "alpha", 5, None, None, true)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            crate::records::lexical_hits(&ro, "gamma", 5, &Default::default())
                .unwrap()
                .len(),
            1
        );
        let st = stats(&ro).unwrap();
        assert_eq!(st["schema"], 5);
        drop(ro);
        assert_eq!(std::fs::read(&db_path).unwrap(), before);

        let probe = open_probe(&db_path, Duration::from_millis(200)).unwrap();
        assert!(probe.is_readonly(rusqlite::MAIN_DB).unwrap());
        let probe_version: i64 = probe
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(probe_version, 5);
        drop(probe);
        assert_eq!(std::fs::read(&db_path).unwrap(), before);

        let v4_path = dir.path().join("v4_read.db");
        std::fs::copy(&db_path, &v4_path).unwrap();
        {
            let c = Connection::open(&v4_path).unwrap();
            c.execute_batch("DROP TABLE memories; PRAGMA user_version=4;")
                .unwrap();
        }
        let v4_err = open(&v4_path, false).unwrap_err().to_string();
        assert!(v4_err.contains("schema migration required"), "{v4_err}");
        assert!(open_probe(&v4_path, Duration::from_millis(200)).is_err());

        let future_path = dir.path().join("future_read.db");
        std::fs::copy(&db_path, &future_path).unwrap();
        {
            let c = Connection::open(&future_path).unwrap();
            c.pragma_update(None, "user_version", 999).unwrap();
        }
        let future_err = open(&future_path, false).unwrap_err().to_string();
        assert!(
            future_err.contains("unsupported future schema"),
            "{future_err}"
        );
        assert!(open_probe(&future_path, Duration::from_millis(200)).is_err());

        let rw = open(&db_path, true).unwrap();
        let rw_version: i64 = rw
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(rw_version, SCHEMA);
        let st_rw = stats(&rw).unwrap();
        assert_eq!(st_rw["schema"], SCHEMA);
    }

    #[test]
    fn chunks_au_source_id_transition_updates_fts_and_passes_integrity_check() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("chunks_au_source_id.db");
        let conn = open(&db_path, true).unwrap();
        conn.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','a.md','h1',1,'indexed','md'),(2,'r','b.md','h2',1,'deleted','md')",
            [],
        )
        .unwrap();
        add_chunk(&conn, 1, "H", None, 1, "alpha transition token", "Title").unwrap();
        assert_eq!(
            fts5_chunks(&conn, "alpha", 5, None, None, false)
                .unwrap()
                .len(),
            1
        );

        // Move chunk from indexed source 1 to deleted source 2.
        conn.execute("UPDATE chunks SET source_id=2 WHERE id=1", [])
            .unwrap();
        assert!(
            fts5_chunks(&conn, "alpha", 5, None, None, false)
                .unwrap()
                .is_empty(),
            "ghost rowid must be removed from search_fts when source_id moves to deleted source"
        );
        conn.execute_batch(
            "INSERT INTO search_fts(search_fts, rank) VALUES('integrity-check', 1);",
        )
        .unwrap();

        // Move chunk back from deleted source 2 to indexed source 1.
        conn.execute("UPDATE chunks SET source_id=1 WHERE id=1", [])
            .unwrap();
        assert_eq!(
            fts5_chunks(&conn, "alpha", 5, None, None, false)
                .unwrap()
                .len(),
            1,
            "chunk moved back to indexed source must be inserted into search_fts"
        );
        conn.execute_batch(
            "INSERT INTO search_fts(search_fts, rank) VALUES('integrity-check', 1);",
        )
        .unwrap();
    }

    #[test]
    fn v2_to_v6_migration_drops_old_records_triggers_before_recreating_fts() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("v2_to_v6.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sources(id INTEGER PRIMARY KEY,root TEXT NOT NULL,path TEXT NOT NULL UNIQUE,sha256 TEXT NOT NULL,revision INTEGER NOT NULL,status TEXT NOT NULL,extractor TEXT NOT NULL);
                 CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),heading TEXT NOT NULL,page INTEGER,line INTEGER NOT NULL,text TEXT NOT NULL);
                 CREATE VIRTUAL TABLE search_fts USING fts5(text,heading);
                 CREATE TABLE records(id INTEGER PRIMARY KEY AUTOINCREMENT,fingerprint TEXT NOT NULL UNIQUE,payload TEXT NOT NULL,payload_sha256 TEXT NOT NULL,status TEXT NOT NULL CHECK(status IN ('proposal','validated','superseded')),revision INTEGER NOT NULL,validation TEXT);
                 CREATE TABLE record_history(record_id INTEGER NOT NULL,revision INTEGER NOT NULL,snapshot TEXT NOT NULL,PRIMARY KEY(record_id,revision));
                 CREATE VIRTUAL TABLE records_fts USING fts5(payload);
                 CREATE TRIGGER records_ai AFTER INSERT ON records BEGIN INSERT INTO records_fts(rowid,payload) VALUES(new.id,new.payload); END;
                 CREATE TRIGGER records_ad AFTER DELETE ON records BEGIN DELETE FROM records_fts WHERE rowid=old.id; END;
                 CREATE TRIGGER records_au AFTER UPDATE OF payload ON records BEGIN DELETE FROM records_fts WHERE rowid=old.id; INSERT INTO records_fts(rowid,payload) VALUES(new.id,new.payload); END;
                 INSERT INTO records(fingerprint,payload,payload_sha256,status,revision) VALUES('fp1','{\"root_cause\":\"oldtrigger\"}','h1','proposal',1);
                 PRAGMA user_version = 2;",
            )
            .unwrap();
        }
        let conn = open(&db_path, true).unwrap();
        // Old v2 records_ad/au used `DELETE FROM records_fts` which fails on external-content FTS5!
        conn.execute(
            "UPDATE records SET payload='{\"root_cause\":\"newtrigger\"}' WHERE id=1",
            [],
        )
        .unwrap();
        conn.execute("DELETE FROM records WHERE id=1", []).unwrap();
        conn.execute_batch(
            "INSERT INTO records_fts(records_fts, rank) VALUES('integrity-check', 1);",
        )
        .unwrap();
    }

    #[test]
    fn search_with_record_filters_includes_trust_field() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE sources(id INTEGER PRIMARY KEY,root TEXT NOT NULL,path TEXT NOT NULL UNIQUE,sha256 TEXT NOT NULL,revision INTEGER NOT NULL,status TEXT NOT NULL,extractor TEXT NOT NULL);
             CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),heading TEXT NOT NULL,page INTEGER,line INTEGER NOT NULL,text TEXT NOT NULL,title TEXT NOT NULL DEFAULT '');",
        )
        .unwrap();
        conn.execute_batch(SEARCH_FTS_SQL).unwrap();
        conn.execute_batch(crate::records::MIGRATION).unwrap();
        conn.execute_batch(crate::semantic::MIGRATION).unwrap();
        conn.execute_batch(MEMORY_MIGRATION).unwrap();
        let filters = crate::records::Filters {
            status: Some("proposal".into()),
            ..Default::default()
        };
        let out = search(&conn, "anything", 5, &filters).unwrap();
        assert_eq!(out["trust"], json!(TRUST));
    }

    #[test]
    fn v5_to_v6_corpus_and_memory_upgrade_query_and_trigger_matrix() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("corpus_v5_matrix.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sources(id INTEGER PRIMARY KEY,root TEXT NOT NULL,path TEXT NOT NULL UNIQUE,sha256 TEXT NOT NULL,revision INTEGER NOT NULL,status TEXT NOT NULL,extractor TEXT NOT NULL);
                 CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),heading TEXT NOT NULL,page INTEGER,line INTEGER NOT NULL,text TEXT NOT NULL);
                 CREATE VIRTUAL TABLE search_fts USING fts5(text,heading, tokenize='unicode61 remove_diacritics 2');
                 CREATE TABLE records(id INTEGER PRIMARY KEY AUTOINCREMENT,fingerprint TEXT NOT NULL UNIQUE,payload TEXT NOT NULL,payload_sha256 TEXT NOT NULL,status TEXT NOT NULL CHECK(status IN ('proposal','validated','superseded')),revision INTEGER NOT NULL,validation TEXT);
                 CREATE TABLE record_history(record_id INTEGER NOT NULL,revision INTEGER NOT NULL,snapshot TEXT NOT NULL,PRIMARY KEY(record_id,revision));
                 CREATE VIRTUAL TABLE records_fts USING fts5(body,tokenize='unicode61 remove_diacritics 2');
                 CREATE TABLE memories(source_id INTEGER PRIMARY KEY REFERENCES sources(id),kind TEXT NOT NULL,scope TEXT NOT NULL,observed_at TEXT NOT NULL);
                 INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'','legacy.md','h1',1,'indexed','md');
                 INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(1,1,'Legacy',NULL,1,'legacy corpus alpha');
                 INSERT INTO search_fts(rowid,text,heading) VALUES(1,'legacy corpus alpha','Legacy');
                 INSERT INTO records(id,fingerprint,payload,payload_sha256,status,revision) VALUES(1,'fp1',json_object('root_cause','legacy record gamma'),'sha1','validated',1);
                 INSERT INTO records_fts(rowid,body) VALUES(1,'legacy record gamma');
                 PRAGMA user_version = 5;",
            )
            .unwrap();
        }
        let conn = open(&db_path, true).unwrap();
        let uv: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(uv, SCHEMA);

        // Pre-existing chunk and record remain queryable after upgrade.
        let chunk_hits: i64 = conn
            .query_row(
                "SELECT count(*) FROM search_fts WHERE search_fts MATCH 'alpha'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(chunk_hits, 1);
        let rec_hits: i64 = conn
            .query_row(
                "SELECT count(*) FROM records_fts WHERE records_fts MATCH 'gamma'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rec_hits, 1);

        // Insert triggers populate FTS5 for new rows.
        conn.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(2,'','new.md','h2',1,'indexed','md')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(2,2,'New',NULL,1,'fresh corpus omega')",
            [],
        )
        .unwrap();
        let new_hits: i64 = conn
            .query_row(
                "SELECT count(*) FROM search_fts WHERE search_fts MATCH 'omega'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(new_hits, 1);

        // Update & supersede trigger on records updates records_fts.
        conn.execute(
            "UPDATE records SET payload=json_object('root_cause','replaced record sigma'), status='superseded', revision=2 WHERE id=1",
            [],
        )
        .unwrap();
        let old_rec: i64 = conn
            .query_row(
                "SELECT count(*) FROM records_fts WHERE records_fts MATCH 'gamma'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let new_rec: i64 = conn
            .query_row(
                "SELECT count(*) FROM records_fts WHERE records_fts MATCH 'sigma'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_rec, 0);
        assert_eq!(new_rec, 1);

        // Delete triggers remove from both FTS5 tables and keep integrity-check green.
        conn.execute("DELETE FROM chunks WHERE id=2", []).unwrap();
        let deleted_chunk: i64 = conn
            .query_row(
                "SELECT count(*) FROM search_fts WHERE search_fts MATCH 'omega'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(deleted_chunk, 0);
        conn.execute("DELETE FROM records WHERE id=1", []).unwrap();
        let deleted_rec: i64 = conn
            .query_row(
                "SELECT count(*) FROM records_fts WHERE records_fts MATCH 'sigma'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(deleted_rec, 0);
        conn.execute_batch(
            "INSERT INTO search_fts(search_fts) VALUES('integrity-check');
             INSERT INTO records_fts(records_fts, rank) VALUES('integrity-check', 1);",
        )
        .unwrap();
    }

    #[test]
    fn lexical_chunks_whitespace_query_and_large_limit_succeed() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE sources(id INTEGER PRIMARY KEY,root TEXT NOT NULL,path TEXT NOT NULL UNIQUE,sha256 TEXT NOT NULL,revision INTEGER NOT NULL,status TEXT NOT NULL,extractor TEXT NOT NULL);
             CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),heading TEXT NOT NULL,page INTEGER,line INTEGER NOT NULL,text TEXT NOT NULL,title TEXT NOT NULL DEFAULT '');",
        )
        .unwrap();
        conn.execute_batch(SEARCH_FTS_SQL).unwrap();
        assert!(lexical_chunks(&conn, "   ", 5).unwrap().is_empty());
        assert!(
            lexical_chunks(&conn, "alpha", usize::MAX)
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(feature = "encryption")]
    #[test]
    fn keyed_connection_waits_for_busy_timeout_under_lock() {
        use std::cell::RefCell;
        use std::sync::mpsc;
        use std::time::Instant;

        type BusyWait = (mpsc::Sender<()>, mpsc::Receiver<()>);
        thread_local! {
            static BUSY_WAIT: RefCell<Option<BusyWait>> = const { RefCell::new(None) };
        }
        fn wait_for_writer_commit(retries: i32) -> bool {
            if retries > 0 {
                return false;
            }
            BUSY_WAIT.with(|slot| {
                slot.borrow_mut().take().is_some_and(|(hit_tx, go_rx)| {
                    let _ = hit_tx.send(());
                    go_rx.recv_timeout(Duration::from_secs(5)).is_ok()
                })
            })
        }

        fn open_keyed_with_timeout(
            path: &Path,
            key: &[u8; 32],
            timeout: Duration,
        ) -> rusqlite::Result<Connection> {
            let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            conn.busy_timeout(timeout)?;
            let raw_key = encryption::sqlcipher_raw_key(key);
            conn.key(Some(rusqlite::MAIN_DB), raw_key.as_bytes(), false)?;
            conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
                r.get::<_, i64>(0)
            })?;
            Ok(conn)
        }

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("enc_busy.db");
        let key = [0x42u8; 32];
        {
            let _c = open_encrypted(&db_path, true, &key).unwrap();
        }

        // Phase 1: short-timeout negative control fails fast with SQLITE_BUSY,
        // while a busy_handler retry proves SQLite genuinely blocks until COMMIT.
        let (locked_tx, locked_rx) = mpsc::channel();
        let (contended_tx, contended_rx) = mpsc::channel();
        let (committed_tx, committed_rx) = mpsc::channel();
        let (release_short_tx, release_short_rx) = mpsc::channel();
        let writer_path = db_path.clone();
        let writer = std::thread::spawn(move || {
            let conn = open_encrypted_existing(&writer_path, true, &key).unwrap();
            conn.execute_batch("BEGIN EXCLUSIVE;").unwrap();
            locked_tx.send(()).unwrap();
            release_short_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            contended_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            conn.execute_batch("COMMIT;").unwrap();
            committed_tx.send(()).unwrap();
        });
        locked_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        for timeout in [Duration::ZERO, Duration::from_millis(40)] {
            let started = Instant::now();
            let err = open_keyed_with_timeout(&db_path, &key, timeout).unwrap_err();
            assert_eq!(
                err.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy),
                "expected {timeout:?} timeout to fail with SQLITE_BUSY, got: {err:?}"
            );
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "short timeout {timeout:?} waited too long: {:?}",
                started.elapsed()
            );
        }
        release_short_tx.send(()).unwrap();

        let mut retry_conn =
            Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let raw_key = encryption::sqlcipher_raw_key(&key);
        retry_conn
            .key(Some(rusqlite::MAIN_DB), raw_key.as_bytes(), false)
            .unwrap();
        BUSY_WAIT.with(|slot| *slot.borrow_mut() = Some((contended_tx, committed_rx)));
        retry_conn
            .busy_handler(Some(wait_for_writer_commit))
            .unwrap();
        let count: i64 = retry_conn
            .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
            .expect("reader must succeed once writer commits after SQLITE_BUSY");
        assert!(count >= 0);
        assert!(
            BUSY_WAIT.with(|slot| slot.borrow().is_none()),
            "busy_handler must actually observe SQLITE_BUSY before commit"
        );
        writer.join().unwrap();

        // Phase 2: open_encrypted_existing succeeds under a held exclusive lock and sets BUSY.
        let (locked_tx, locked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let writer_path = db_path.clone();
        let writer = std::thread::spawn(move || {
            let conn = open_encrypted_existing(&writer_path, true, &key).unwrap();
            conn.execute_batch("BEGIN EXCLUSIVE;").unwrap();
            locked_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            conn.execute_batch("COMMIT;").unwrap();
        });
        locked_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let (entered_tx, entered_rx) = mpsc::channel();
        let reader_path = db_path.clone();
        let reader = std::thread::spawn(move || {
            entered_tx.send(()).unwrap();
            open_encrypted_existing(&reader_path, false, &key)
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        std::thread::sleep(Duration::from_millis(120));
        release_tx.send(()).unwrap();

        writer.join().unwrap();
        let reader = reader
            .join()
            .unwrap()
            .expect("open_encrypted_existing must wait for busy_timeout under lock");
        let configured_ms: i64 = reader
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        assert_eq!(configured_ms, i64::try_from(BUSY.as_millis()).unwrap());
    }

    fn explain_plan(c: &Connection, sql: &str, params: &[&dyn rusqlite::ToSql]) -> Vec<String> {
        let mut stmt = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        stmt.query_map(rusqlite::params_from_iter(params.iter().copied()), |r| {
            r.get::<_, String>(3)
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    }

    #[test]
    fn fetch_hits_and_paths_drive_from_json_each_without_source_status_outer_loop() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("plan_hits.db"), true).unwrap();
        for i in 1..=50i64 {
            c.execute(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'r',?2,?3,1,'indexed','txt')",
                params![i, format!("doc_{i}.md"), format!("sha_{i}")],
            )
            .unwrap();
            super::add_chunk(&c, i, "h", None, 1, "body", "").unwrap();
        }
        let ids_json = "[1,2,3]".to_string();
        for sql in [
            fetch_hits_by_ids_sql(false),
            fetch_hits_by_ids_sql(true),
            fetch_candidate_paths_by_ids_sql(false),
            fetch_candidate_paths_by_ids_sql(true),
        ] {
            let plan = explain_plan(&c, &sql, &[&ids_json]);
            assert!(
                !plan.iter().any(|step| step.contains("source_status")),
                "query plan must drive from json_each instead of source_status outer loop: {plan:?}"
            );
        }
    }

    #[test]
    fn personal_chunk_ids_uses_memory_scope_norm_covering_index() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("plan_mem.db"), true).unwrap();
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','memory:1','sha',1,'indexed','mem')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(1,'fact','personal','2026-01-01')",
            [],
        )
        .unwrap();
        let plan = explain_plan(&c, PERSONAL_CHUNK_IDS_SQL, &[]);
        assert!(
            plan.iter().any(|step| step.contains("memory_scope_norm")),
            "personal_chunk_ids must use memory_scope_norm covering index: {plan:?}"
        );
    }

    #[test]
    fn dropping_the_raw_memory_scope_index_changes_no_memory_query_plan() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plan_scope.db");
        let c = open(&path, true).unwrap();
        let exists = |c: &Connection| -> bool {
            c.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='memory_scope')",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert!(!exists(&c), "new stores must not build memory_scope");
        let scope = super::MEMORY_SCOPE;
        let queries = [
            PERSONAL_CHUNK_IDS_SQL.to_string(),
            format!("SELECT m.source_id FROM memories m WHERE {scope}='p'"),
            format!(
                "SELECT m.source_id FROM memories m WHERE {scope} IN ('global','p') AND m.kind='fix'"
            ),
            format!(
                "SELECT count(*) FROM memories m WHERE {}",
                super::PUBLIC_MEMORY
            ),
            "SELECT m.kind, m.scope FROM memories m WHERE m.source_id=1".to_string(),
        ];
        let plans = |c: &Connection| -> Vec<Vec<String>> {
            queries
                .iter()
                .map(|sql| explain_plan(c, sql, &[]))
                .collect()
        };
        let without = plans(&c);
        c.execute_batch("CREATE INDEX memory_scope ON memories(scope,kind)")
            .unwrap();
        assert_eq!(plans(&c), without);
        drop(c);
        let c = open(&path, true).unwrap();
        assert!(!exists(&c), "a writable open drops the old index");
    }

    #[test]
    fn canonical_heading_matches_sql_view_and_avoids_double_counting_title() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("canonical_title.db"), true).unwrap();
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','doc.md','h1',1,'indexed','md')",
            [],
        )
        .unwrap();

        let cases = [
            ("", "", "body empty"),
            ("", "OnlyHeading", "body heading only"),
            ("OnlyTitle", "", "body intro level zero"),
            ("SameName", "SameName", "body level one"),
            ("Quasar", "Quasar > Orbit", "body level two"),
            ("Quasar", "Quasar SpaceSub", "body space prefixed"),
            ("UniquePageTitle", "Section", "body direct add chunk"),
            ("Auth", "Authentication", "body word prefix"),
            ("Café", "Café > Résumé", "body unicode prefixed"),
            ("Longer Page Title", "Short", "body shorter heading"),
        ];
        for (i, (title, heading, text)) in cases.iter().enumerate() {
            add_chunk(&c, 1, heading, None, i as i64 + 1, text, title).unwrap();
            let id = c.last_insert_rowid();
            let view_heading: String = c
                .query_row(
                    "SELECT heading FROM search_fts_content WHERE id=?1",
                    [id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                view_heading,
                canonical_heading(title, heading).as_ref(),
                "SQL view and Rust canonical_heading must match for title={title:?}, heading={heading:?}"
            );
        }

        // Verify plan_chunks/text_chunks intro (level 0), level 1, and level > 1 behavior.
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(2,'r','guide.md','h2',1,'indexed','md')",
            [],
        )
        .unwrap();
        let doc = format!(
            "IntroLead {}\n\n# QuasarGuide\nMainBody {}\n\n## SubOrbit\nSectionBody\n",
            "intro ".repeat(110),
            "main ".repeat(110),
        );
        text_chunks(&c, 2, &doc, None).unwrap();
        let rows: Vec<(i64, String, String, String)> = c
            .prepare(
                "SELECT c.id, c.title, c.heading, v.heading \
                 FROM chunks c JOIN search_fts_content v ON v.id = c.id \
                 WHERE c.source_id = 2 ORDER BY c.id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(rows.len(), 3, "{rows:?}");
        // Intro chunk (level == 0): heading is empty on disk, indexed as title.
        assert_eq!(rows[0].1, "QuasarGuide");
        assert_eq!(rows[0].2, "");
        assert_eq!(rows[0].3, "QuasarGuide");
        // Level 1 chunk: not duplicated.
        assert_eq!(rows[1].2, "QuasarGuide");
        assert_eq!(rows[1].3, "QuasarGuide");
        // Level 2 chunk: heading already starts with title, not duplicated.
        assert_eq!(rows[2].2, "QuasarGuide > SubOrbit");
        assert_eq!(rows[2].3, "QuasarGuide > SubOrbit");

        let guide_hits: Vec<i64> = fts5_chunks(&c, "\"QuasarGuide\"", 10, None, None, true)
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        for (id, _, _, _) in &rows {
            assert!(
                guide_hits.contains(id),
                "FTS5 must match chunk {id} for QuasarGuide: {guide_hits:?}"
            );
        }

        // BM25 non-duplication check: level > 1 chunk with title == prefix gets identical BM25 score as title == "".
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(3,'r','bm25.md','h3',1,'indexed','md')",
            [],
        )
        .unwrap();
        add_chunk(
            &c,
            3,
            "NebulaToken > Core",
            None,
            1,
            "identical bm25 filler payload",
            "NebulaToken",
        )
        .unwrap();
        let with_title_id = c.last_insert_rowid();
        add_chunk(
            &c,
            3,
            "NebulaToken > Core",
            None,
            2,
            "identical bm25 filler payload",
            "",
        )
        .unwrap();
        let without_title_id = c.last_insert_rowid();
        let bm25_hits = fts5_chunks(&c, "\"NebulaToken\"", 10, None, None, false).unwrap();
        let score_with = bm25_hits
            .iter()
            .find(|(id, _)| *id == with_title_id)
            .expect("with_title hit")
            .1;
        let score_without = bm25_hits
            .iter()
            .find(|(id, _)| *id == without_title_id)
            .expect("without_title hit")
            .1;
        assert!(
            (score_with - score_without).abs() < 1e-12,
            "level > 1 chunk must not double-count title in FTS5 BM25: with={score_with}, without={score_without}"
        );

        c.execute_batch("INSERT INTO search_fts(search_fts, rank) VALUES('integrity-check', 1);")
            .unwrap();
    }

    #[test]
    fn pre_819_v6_store_upgrades_search_fts_canonical_heading_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pre819_v6.db");
        {
            let c = open(&path, true).unwrap();
            // Simulate a pre-#819 v6 database with the old duplicating search_fts_content view and triggers.
            c.execute_batch(
                "DROP TRIGGER IF EXISTS chunks_ai;
                 DROP TRIGGER IF EXISTS chunks_ad;
                 DROP TRIGGER IF EXISTS chunks_au;
                 DROP TRIGGER IF EXISTS sources_status_au;
                 DROP VIEW IF EXISTS search_fts_content;
                 CREATE VIEW search_fts_content AS
                 SELECT c.id, c.text,
                        CASE WHEN c.title = '' THEN c.heading ELSE c.title || ' ' || c.heading END AS heading
                 FROM chunks c
                 JOIN sources s ON s.id = c.source_id
                 WHERE s.status = 'indexed';
                 CREATE TRIGGER chunks_ai AFTER INSERT ON chunks
                 WHEN (SELECT status FROM sources WHERE id = new.source_id) = 'indexed'
                 BEGIN
                     INSERT INTO search_fts(rowid,text,heading)
                     VALUES(new.id,new.text,CASE WHEN new.title = '' THEN new.heading ELSE new.title || ' ' || new.heading END);
                 END;
                 CREATE TRIGGER chunks_ad AFTER DELETE ON chunks
                 WHEN (SELECT status FROM sources WHERE id = old.source_id) = 'indexed'
                 BEGIN
                     INSERT INTO search_fts(search_fts,rowid,text,heading)
                     VALUES('delete',old.id,old.text,CASE WHEN old.title = '' THEN old.heading ELSE old.title || ' ' || old.heading END);
                 END;
                 CREATE TRIGGER chunks_au AFTER UPDATE OF text,heading,title,source_id ON chunks
                 WHEN (SELECT status FROM sources WHERE id = old.source_id) = 'indexed'
                   OR (SELECT status FROM sources WHERE id = new.source_id) = 'indexed'
                 BEGIN
                     INSERT INTO search_fts(search_fts,rowid,text,heading)
                     SELECT 'delete',old.id,old.text,CASE WHEN old.title = '' THEN old.heading ELSE old.title || ' ' || old.heading END
                     WHERE (SELECT status FROM sources WHERE id = old.source_id) = 'indexed';
                     INSERT INTO search_fts(rowid,text,heading)
                     SELECT new.id,new.text,CASE WHEN new.title = '' THEN new.heading ELSE new.title || ' ' || new.heading END
                     WHERE (SELECT status FROM sources WHERE id = new.source_id) = 'indexed';
                 END;
                 CREATE TRIGGER sources_status_au AFTER UPDATE OF status ON sources
                 WHEN old.status <> new.status
                 BEGIN
                     INSERT INTO search_fts(search_fts,rowid,text,heading)
                     SELECT 'delete',id,text,CASE WHEN title = '' THEN heading ELSE title || ' ' || heading END
                     FROM chunks WHERE source_id = old.id AND old.status = 'indexed';
                     INSERT INTO search_fts(rowid,text,heading)
                     SELECT id,text,CASE WHEN title = '' THEN heading ELSE title || ' ' || heading END
                     FROM chunks WHERE source_id = new.id AND new.status = 'indexed';
                 END;",
            )
            .unwrap();
            c.execute(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','a.md','h1',1,'indexed','md')",
                [],
            )
            .unwrap();
            add_chunk(&c, 1, "", None, 1, "intro body", "LegacyTitle").unwrap();
            add_chunk(
                &c,
                1,
                "LegacyTitle > Sub",
                None,
                2,
                "same body",
                "LegacyTitle",
            )
            .unwrap();
            add_chunk(&c, 1, "LegacyTitle > Sub", None, 3, "same body", "").unwrap();
            let old_heading: String = c
                .query_row(
                    "SELECT heading FROM search_fts_content WHERE id = 2",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(old_heading, "LegacyTitle LegacyTitle > Sub");
        }

        // Reopening writable upgrades the view/triggers and rebuilds search_fts without bumping user_version.
        let c = open(&path, true).unwrap();
        let uv: i64 = c
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(uv, SCHEMA);
        let upgraded_intro: String = c
            .query_row(
                "SELECT heading FROM search_fts_content WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let upgraded_sub: String = c
            .query_row(
                "SELECT heading FROM search_fts_content WHERE id = 2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(upgraded_intro, "LegacyTitle");
        assert_eq!(upgraded_sub, "LegacyTitle > Sub");

        let hits = fts5_chunks(&c, "\"LegacyTitle\"", 10, None, None, false).unwrap();
        let s2 = hits.iter().find(|(id, _)| *id == 2).unwrap().1;
        let s3 = hits.iter().find(|(id, _)| *id == 3).unwrap().1;
        assert!(
            (s2 - s3).abs() < 1e-12,
            "upgraded FTS5 must no longer double-count title: s2={s2}, s3={s3}"
        );

        // Mutations after upgrade keep FTS5 triggers and integrity-check healthy.
        c.execute(
            "UPDATE chunks SET heading = 'LegacyTitle > Renamed' WHERE id = 2",
            [],
        )
        .unwrap();
        c.execute("UPDATE sources SET status = 'deleted' WHERE id = 1", [])
            .unwrap();
        c.execute("UPDATE sources SET status = 'indexed' WHERE id = 1", [])
            .unwrap();
        c.execute("DELETE FROM chunks WHERE id = 3", []).unwrap();
        c.execute_batch("INSERT INTO search_fts(search_fts, rank) VALUES('integrity-check', 1);")
            .unwrap();
    }
}
