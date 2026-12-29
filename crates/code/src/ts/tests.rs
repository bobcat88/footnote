#[allow(unused_imports)]
use super::*;

#[path = "../../../../tests/support/skip.rs"]
mod test_skip;

/// A full parser build of `root` without the facts cache.
fn parse(root: &Path, project: &str) -> anyhow::Result<(Vec<Document>, usize, Vec<String>)> {
    let built = super::parse(
        root,
        project,
        candidates(root),
        &mut NoCache,
        MAX_FILES,
        MAX_TOTAL_BYTES,
        true,
    )?;
    Ok((built.docs, built.resolved, built.rules))
}

/// #517: the parser stops reading once the next file would pass the byte budget, in path order, and says so.
#[test]
fn the_byte_budget_cuts_the_files_read_in_path_order() {
    let t = tempfile::tempdir().unwrap();
    let (small, big) = (
        "x = 1
",
        "def f():
    pass
",
    );
    // `c.py` would still fit after `a.py`, but it comes after the file that does not: it is not taken in its place.
    for (name, src) in [("a.py", small), ("b.py", big), ("c.py", small)] {
        std::fs::write(t.path().join(name), src).unwrap();
    }
    let run = |max_files: usize, max_bytes: usize| {
        let built = super::parse(
            t.path(),
            "demo",
            candidates(t.path()),
            &mut NoCache,
            max_files,
            max_bytes as u64,
            false,
        )
        .unwrap();
        let paths: Vec<String> = built.seen.into_iter().map(|s| s.path).collect();
        (built.docs.len(), paths, built.truncated)
    };
    let total = small.len() * 2 + big.len();
    assert_eq!(
        run(10, total),
        (3, ["a.py", "b.py", "c.py"].map(String::from).to_vec(), None)
    );
    let (docs, paths, truncated) = run(10, small.len() + big.len() - 1);
    assert_eq!(paths, ["a.py"]);
    assert_eq!(docs, 1);
    assert_eq!(truncated, Some("source byte budget"));
    // The file count cap reports through the same field.
    let (_, paths, truncated) = run(2, total);
    assert_eq!(paths, ["a.py", "b.py"]);
    assert_eq!(truncated, Some("file count cap"));
}

/// #585: `import_counts` reads the same files as `parse` under the same caps: path order, cut at the byte budget.
#[test]
fn import_counts_stop_at_the_byte_budget() {
    let t = tempfile::tempdir().unwrap();
    let (a, b, c) = ("import numpy\n", "import pandas\nx = 1\n", "import numpy\n");
    for (name, src) in [("a.py", a), ("b.py", b), ("c.py", c)] {
        std::fs::write(t.path().join(name), src).unwrap();
    }
    let count = |max_files: usize, max_bytes: usize| {
        import_counts_with(t.path(), max_files, max_bytes as u64)
            .into_iter()
            .map(|((_, pkg), n)| (pkg, n))
            .collect::<Vec<_>>()
    };
    let all = a.len() + b.len() + c.len();
    assert_eq!(
        count(10, all),
        [("numpy".to_string(), 2), ("pandas".to_string(), 1)]
    );
    // `c.py` fits after `a.py` but follows the file that does not: it is not taken in its place.
    assert_eq!(count(10, a.len() + b.len() - 1), [("numpy".to_string(), 1)]);
    assert_eq!(count(1, all), [("numpy".to_string(), 1)]);
    assert_eq!(
        import_counts(t.path()).len(),
        2,
        "the default budget keeps all of them"
    );
}

/// #520: the import scan compiles each language's queries once and parses each file once, `require` calls included.
#[test]
fn import_counts_compile_queries_once_per_language() {
    let t = tempfile::tempdir().unwrap();
    let sources = [
        ("rs", "use serde::Serialize;\nuse anyhow::Result;\n"),
        ("py", "import numpy\nfrom requests import get\n"),
        (
            "js",
            "import React from \"react\";\nconst _ = require(\"lodash\");\n",
        ),
        (
            "ts",
            "import { z } from \"zod\";\nconst n: number = 1;\ninterface P { a: string }\nconst e = require(\"express\");\n",
        ),
        (
            "tsx",
            "import React from \"react\";\nconst C = (): JSX.Element => <div>{1}</div>;\nconst m = require('moment');\n",
        ),
    ];
    for (ext, src) in sources {
        for i in 1..=3 {
            std::fs::write(t.path().join(format!("f{i}.{ext}")), src).unwrap();
        }
    }
    let (counts, stats) = import_counts_with_stats(t.path(), MAX_FILES, MAX_TOTAL_BYTES);
    assert!(stats.imp_queries_compiled <= 5);
    assert!(stats.require_queries_compiled <= 3);
    assert_eq!(stats.parses, 15);
    let (counts2, stats2) = import_counts_with_stats(t.path(), MAX_FILES, MAX_TOTAL_BYTES);
    assert_eq!(stats2.imp_queries_compiled, 0);
    assert_eq!(stats2.require_queries_compiled, 0);
    assert_eq!(stats2.parses, 15);
    assert_eq!(counts2, counts);
    let got: Vec<(&str, &str, usize)> = counts
        .iter()
        .map(|((l, p), n)| (*l, p.as_str(), *n))
        .collect();
    assert_eq!(
        got,
        [
            ("javascript", "express", 3),
            ("javascript", "lodash", 3),
            ("javascript", "moment", 3),
            ("javascript", "react", 6),
            ("javascript", "zod", 3),
            ("python", "numpy", 3),
            ("python", "requests", 3),
            ("rust", "anyhow", 3),
            ("rust", "serde", 3),
        ]
    );
}

#[test]
fn imports_in_source_ignores_comments_and_strings_and_handles_all_languages() {
    // Rust: comments and string literals ignored; glob, bare, top-level braces, extern crate kept.
    assert_eq!(
        imports_in_source(
            "rust",
            concat!(
                "// use fake_comment::A;\n",
                "/* extern crate fake_block; */\n",
                "const S: &str = \"use fake_str::B;\";\n",
                "use std::fs;\n",
                "use crate::local;\n",
                "use rayon::prelude::*;\n",
                "use serde;\n",
                "use {tokio::sync::Mutex, clap::Parser};\n",
                "extern crate anyhow;\n",
            ),
        ),
        vec![
            ("rust", "anyhow".to_string()),
            ("rust", "clap".to_string()),
            ("rust", "rayon".to_string()),
            ("rust", "serde".to_string()),
            ("rust", "tokio".to_string()),
        ]
    );

    // Python: docstrings, comments, strings, stdlib, and relative imports ignored; star import kept.
    assert_eq!(
        imports_in_source(
            "python",
            concat!(
                "\"\"\"\nimport fake_docstring\nfrom fake_doc import X\n\"\"\"\n",
                "# import fake_comment\n",
                "s = \"from fake_str import Y\"\n",
                "import os, ast, yaml\n",
                "from .local import helper\n",
                "from fastai.vision.all import *\n",
                "from PIL import Image\n",
            ),
        ),
        vec![
            ("python", "PIL".to_string()),
            ("python", "fastai".to_string()),
            ("python", "yaml".to_string()),
        ]
    );

    // JS/TS/TSX: comments, strings, templates, node builtins, relative/alias paths ignored;
    // side-effect, re-export, dynamic import(), require(), scoped @org/pkg, hyphenated subpath kept.
    let js_src = concat!(
        "// import a from 'fake-c1';\n",
        "/* const b = require('fake-c2'); */\n",
        "const s = \"import x from 'fake-c3'\";\n",
        "const t = `require('fake-c4')`;\n",
        "import 'reflect-metadata';\n",
        "import fs from 'node:fs';\n",
        "import fsp from 'fs/promises';\n",
        "import local from './local';\n",
        "import alias from '@/components/btn';\n",
        "import { createRoot } from 'react-dom/client';\n",
        "import { useTable } from '@tanstack/react-table/build';\n",
        "export { z } from 'zod';\n",
        "const req = require('express/lib/router');\n",
        "const lazy = import('lodash.debounce');\n",
    );
    let expected_js = vec![
        ("javascript", "@tanstack/react-table".to_string()),
        ("javascript", "express".to_string()),
        ("javascript", "lodash.debounce".to_string()),
        ("javascript", "react-dom".to_string()),
        ("javascript", "reflect-metadata".to_string()),
        ("javascript", "zod".to_string()),
    ];
    assert_eq!(imports_in_source("javascript", js_src), expected_js);

    // TypeScript angle-bracket cast and `import x = require(...)` parse cleanly under `typescript`.
    assert_eq!(
        imports_in_source(
            "typescript",
            "import x = require('chalk');\nconst v = <number>1;\n",
        ),
        vec![("javascript", "chalk".to_string())]
    );

    // TSX JSX parses cleanly under `tsx`.
    assert_eq!(
        imports_in_source(
            "tsx",
            "import React from 'react';\nexport const C = () => <div />;\n",
        ),
        vec![("javascript", "react".to_string())]
    );

    // Go: comments, string literals, stdlib ignored; single and block imports kept.
    assert_eq!(
        imports_in_source(
            "go",
            concat!(
                "package main\n",
                "// import \"github.com/fake/comment\"\n",
                "import (\n",
                "\t\"fmt\"\n",
                "\t\"github.com/gin-gonic/gin\"\n",
                "\t\"gopkg.in/yaml.v3\"\n",
                ")\n",
                "const s = `import \"github.com/fake/str\"`\n",
            ),
        ),
        vec![
            ("go", "github.com/gin-gonic/gin".to_string()),
            ("go", "gopkg.in/yaml.v3".to_string()),
        ]
    );

    // Unknown language returns empty.
    assert!(imports_in_source("unknown", "import foo").is_empty());
}

#[test]
fn imports_in_source_handles_inline_comments_es2022_raw_idents_and_late_imports() {
    // JS/TS: inline comments with apostrophes and ES2022 string-named bindings do not poison extraction.
    assert_eq!(
        imports_in_source(
            "javascript",
            concat!(
                "import /* don't */ React from 'react';\n",
                "import { \"foo\" as bar } from 'pkg-in';\n",
                "export { a as \"b\" } from 'pkg-ex';\n",
            ),
        ),
        vec![
            ("javascript", "pkg-ex".to_string()),
            ("javascript", "pkg-in".to_string()),
            ("javascript", "react".to_string()),
        ]
    );
    assert_eq!(
        imports_in_source("typescript", "import x = require(\"chalk\");\n"),
        vec![("javascript", "chalk".to_string())]
    );

    // Go: inline comment before import path string does not poison extraction.
    assert_eq!(
        imports_in_source(
            "go",
            "package main\nimport /* \"x\" */ alias \"github.com/gin-gonic/gin\"\n",
        ),
        vec![("go", "github.com/gin-gonic/gin".to_string())]
    );

    // Rust: comments inside brace groups and raw crate identifiers (`r#...`) are preserved.
    assert_eq!(
        imports_in_source(
            "rust",
            concat!(
                "use {\n",
                "    // note\n",
                "    serde::Serialize,\n",
                "    /* inline */ tokio::spawn,\n",
                "};\n",
                "use r#async_trait::async_trait;\n",
                "extern crate r#futures;\n",
                "use ::clap::Parser;\n",
            ),
        ),
        vec![
            ("rust", "async_trait".to_string()),
            ("rust", "clap".to_string()),
            ("rust", "futures".to_string()),
            ("rust", "serde".to_string()),
            ("rust", "tokio".to_string()),
        ]
    );

    // Python: backslash line continuation does not emit `\\` as a package.
    assert_eq!(
        imports_in_source("python", "import requests, \\\n    yaml\n"),
        vec![
            ("python", "requests".to_string()),
            ("python", "yaml".to_string()),
        ]
    );

    // Tail-trim preserves multi-line imports and late imports past 100 KB while skipping non-import tails.
    let mut padded = String::from("import (\n\t\"fmt\"\n\t\"github.com/gin-gonic/gin\"\n)\n");
    padded.push_str(&"func f() int { return 1 }\n".repeat(4_500));
    padded.push_str("import \"gopkg.in/yaml.v3\"\n");
    assert_eq!(
        imports_in_source("go", &padded),
        vec![
            ("go", "github.com/gin-gonic/gin".to_string()),
            ("go", "gopkg.in/yaml.v3".to_string()),
        ]
    );

    // Zero import keywords skips parsing cleanly and avoids false positives on substrings (`user`).
    let no_kw = "fn user_reuse_handler() -> usize { 42 }\n".repeat(5_000);
    assert!(imports_in_source("rust", &no_kw).is_empty());

    // JS `export const ...` later in the file does not drop real `export ... from` or ASI split `from`.
    let ts_split = concat!(
        "import {\n",
        "  Button,\n",
        "}\n",
        "from 'zod'\n",
        "export const App = () => null;\n",
    );
    assert_eq!(
        imports_in_source("typescript", ts_split),
        vec![("javascript", "zod".to_string())]
    );

    // Enclosing groups with inner keyword comments, lifetimes/raw strings, nested Rust comments, and split lines.
    assert_eq!(
        imports_in_source(
            "go",
            "package main\nimport (\n\t\"fmt\"\n\t// blank import\n\t_ \"github.com/lib/pq\"\n\t\"github.com/gin-gonic/gin\"\n)\nfunc after() {}\n",
        ),
        vec![
            ("go", "github.com/gin-gonic/gin".to_string()),
            ("go", "github.com/lib/pq".to_string()),
        ]
    );
    assert_eq!(
        imports_in_source(
            "python",
            "from requests import (\n    # lazy import\n    Session,\n)\ndef after():\n    pass\n",
        ),
        vec![("python", "requests".to_string())]
    );
    assert_eq!(
        imports_in_source(
            "rust",
            "use {\n    // use this; not that\n    serde::Serialize,\n};\nfn after() {}\n",
        ),
        vec![("rust", "serde".to_string())]
    );
    assert_eq!(
        imports_in_source(
            "rust",
            "use {\n    /* /* use; */ ; */ serde::Serialize,\n};\nfn after() {}\n",
        ),
        vec![("rust", "serde".to_string())]
    );
    assert_eq!(
        imports_in_source(
            "rust",
            "fn f<'a>(x: &'a str) { let _ = r#\"(\"#; }\nuse tokio::spawn;\nfn after() {}\n",
        ),
        vec![("rust", "tokio".to_string())]
    );
    assert_eq!(
        imports_in_source(
            "javascript",
            "require(\n  // lazy require\n  'express'\n)\nconst after = 1;\n",
        ),
        vec![("javascript", "express".to_string())]
    );
    assert_eq!(
        imports_in_source(
            "javascript",
            "import(\n  // lazy dynamic\n  'pkg-dyn-c'\n)\nconst after = 1;\n",
        ),
        vec![("javascript", "pkg-dyn-c".to_string())]
    );
    assert_eq!(
        imports_in_source(
            "javascript",
            "import { Foo } from\n  'zod';\nconst after = 1;\n",
        ),
        vec![("javascript", "zod".to_string())]
    );
    assert_eq!(
        imports_in_source(
            "javascript",
            "import { Foo } from\n  // import from cdn\n  'zod';\nconst after = 1;\n",
        ),
        vec![("javascript", "zod".to_string())]
    );
    assert_eq!(
        imports_in_source(
            "javascript",
            "import\n  // side-effect import\n  'pkg-bare';\nconst after = 1;\n",
        ),
        vec![("javascript", "pkg-bare".to_string())]
    );
    assert_eq!(
        imports_in_source(
            "javascript",
            "const a = import ('lodash.debounce');\nconst after = 1;\n",
        ),
        vec![("javascript", "lodash.debounce".to_string())]
    );
    assert_eq!(
        imports_in_source(
            "javascript",
            "const b = import\n('chalk');\nconst after = 1;\n",
        ),
        vec![("javascript", "chalk".to_string())]
    );
    assert_eq!(
        imports_in_source(
            "javascript",
            "const c = import /* lazy */ ('pkg-comment');\nconst after = 1;\n",
        ),
        vec![("javascript", "pkg-comment".to_string())]
    );
    assert!(
        imports_in_source("javascript", "const x = require(dynVar, 'not-a-pkg');\n").is_empty()
    );
}

#[test]
fn pypi_name_maps_all_known_aliases_and_normalizes_fallback() {
    for (module, expected) in [
        ("yaml", "pyyaml"),
        ("PIL", "pillow"),
        ("cv2", "opencv-python"),
        ("sklearn", "scikit-learn"),
        ("skimage", "scikit-image"),
        ("bs4", "beautifulsoup4"),
        ("dotenv", "python-dotenv"),
        ("dateutil", "python-dateutil"),
        ("jwt", "pyjwt"),
        ("git", "gitpython"),
        ("attr", "attrs"),
        ("serial", "pyserial"),
        ("OpenSSL", "pyopenssl"),
        ("Crypto", "pycryptodome"),
        ("docx", "python-docx"),
        ("magic", "python-magic"),
        ("Flask", "flask"),
        ("a_b.c", "a-b-c"),
    ] {
        assert_eq!(pypi_name(module), expected);
    }
}

/// What a file's facts hold that has an order of its own (the maps and sets inside compare as sorted lists).
fn facts_key(f: &FileFacts) -> String {
    let mut imports: Vec<_> = f.imports.iter().collect();
    imports.sort();
    let mut tops: Vec<_> = f.top_imports.iter().collect();
    tops.sort();
    format!(
        "{}|{}|{}|{}|{}|{imports:?}|{tops:?}",
        serde_json::to_string(&f.defs).unwrap(),
        serde_json::to_string(&f.calls).unwrap(),
        serde_json::to_string(&f.rust_links).unwrap(),
        serde_json::to_string(&f.reexports).unwrap(),
        serde_json::to_string(&f.py_imports).unwrap(),
    )
}

#[test]
fn parallel_extraction_equals_one_fresh_worker_per_file() {
    let samples: [(&str, Lang, &str); 6] = [
        (
            "a.rs",
            Lang::Rust,
            "use crate::b::g;
struct S { v: Vec<u8> }
impl S { fn m(&self) { g(); self.v.len(); } }
fn f() { S::m(&S { v: vec![] }); }
",
        ),
        (
            "a.py",
            Lang::Python,
            "from .b import g
class C:
    def m(self):
        g()
",
        ),
        (
            "a.ts",
            Lang::Ts,
            "import { g } from './b';
export class C { m(): void { g(); new C(); } }
",
        ),
        (
            "a.js",
            Lang::Js,
            "export { g } from './b';
function h() { g(); }
",
        ),
        (
            "A.java",
            Lang::Java,
            "package a;
class A { void m() { n(1); } void n(int x) {} }
",
        ),
        (
            "a.go",
            Lang::Go,
            "package a
func F() { G() }
func G() {}
",
        ),
    ];
    // Languages interleave, so a worker reloads its grammar as it goes.
    let files: Vec<(String, Lang, Vec<u8>)> = (0..48)
        .map(|i| {
            let (n, l, src) = samples[i % samples.len()];
            (
                format!("{i}/{n}"),
                l,
                format!(
                    "{src}// {i}
"
                )
                .into_bytes(),
            )
        })
        .collect();
    let work: Vec<usize> = (0..files.len()).collect();
    let none = FxHashMap::default();
    let fresh: Vec<String> = files
        .iter()
        .map(|(_, l, src)| {
            let compiled: Compiled = compile(*l).map(|c| (*l, c)).into_iter().collect();
            facts_key(&extract(l, src, &mut Worker::new(), &compiled, None, &none))
        })
        .collect();
    assert!(fresh.iter().all(|k| k.len() > 20), "files read as empty");
    for threads in [1, 2, 5, 16] {
        let got: Vec<String> = extract_files(&files, &work, None, &none, threads)
            .iter()
            .map(facts_key)
            .collect();
        assert_eq!(got, fresh, "{threads} threads");
    }
}

#[test]
fn imports_bind_names_to_their_modules() {
    assert_eq!(
        rust_use("crate::store::{Filters, open as o, sub::Deep}"),
        [
            ("Filters".into(), "crate::store".into()),
            ("o".into(), "crate::store".into()),
            ("Deep".into(), "crate::store::sub".into())
        ]
    );
    assert_eq!(
        bindings(Lang::Js, "import express, { Router as R } from 'express'"),
        [
            ("express".into(), "express".into()),
            ("R".into(), "express".into())
        ]
    );
    assert_eq!(
        bindings(Lang::Python, "from .store import open_db, Row as R"),
        [
            ("open_db".into(), ".store".into()),
            ("R".into(), ".store".into())
        ]
    );
    assert_eq!(
        bindings(Lang::Python, "import os.path as p, json"),
        [
            ("p".into(), "os.path".into()),
            ("json".into(), "json".into())
        ]
    );
    assert_eq!(
        bindings(Lang::Go, "\"github.com/acme/kit/log\""),
        [("log".into(), "github.com/acme/kit/log".into())]
    );
    assert_eq!(
        bindings(Lang::Java, "import com.acme.store.Repo;"),
        [("Repo".into(), "com.acme.store.Repo".into())]
    );
    assert_eq!(package_of(Lang::Ts, "@scope/pkg/sub"), "@scope/pkg");
    assert_eq!(relative("src/a/b.ts", "../c.js").as_deref(), Some("src/c"));
    assert_eq!(relative("main.ts", "./ws").as_deref(), Some("ws"));
    assert_eq!(relative("main.ts", "../out"), None); // outside the project
    assert_eq!(
        package_of(Lang::Go, "github.com/acme/kit/log"),
        "github.com/acme/kit"
    );
}

#[test]
fn strip_js_ext_drops_one_js_extension() {
    let cases = [
        ("src/a.js", "src/a"),
        ("src/a.mjs", "src/a"),
        ("src/a.cjs", "src/a"),
        ("src/a.jsx", "src/a"),
        ("src/a.ts", "src/a"),
        ("src/a.mts", "src/a"),
        ("src/a.cts", "src/a"),
        ("src/a.tsx", "src/a"),
        ("src/a.d.ts", "src/a.d"),
        ("../c.js", "../c"),
        (".ts", ""),
        ("src/a.json", "src/a.json"),
        ("src/a.TS", "src/a.TS"),
        ("src/a.ts.map", "src/a.ts.map"),
        ("src.ts/a", "src.ts/a"),
        ("./ws", "./ws"),
        ("src/a.", "src/a."),
        ("ts", "ts"),
        ("", ""),
    ];
    for (path, want) in cases {
        assert_eq!(strip_js_ext(path), want, "{path}");
        // The suffix scan it replaces (#337).
        let scan = JS_EXTENSIONS
            .iter()
            .find_map(|e| path.strip_suffix(&format!(".{e}")))
            .unwrap_or(path);
        assert_eq!(strip_js_ext(path), scan, "{path}");
    }
}

#[test]
fn relative_js_import_resolves_extension_and_index_forms() {
    let files = ["src/a.ts", "src/lib/index.tsx", "index.js", "src/b.d.ts"];
    let is_file = |p: &str| files.contains(&p);
    let hit = |from: &str, spec: &str| {
        resolve_relative_js_import(from, spec, is_file).map(|t| (t.file, t.wrote_ext))
    };
    let some = |f: &str, w: bool| Some((f.to_string(), w));
    assert_eq!(hit("src/x.ts", "./a"), some("src/a.ts", false));
    assert_eq!(hit("src/x.ts", "./a.js"), some("src/a.ts", true));
    assert_eq!(hit("src/x.ts", "./a.ts"), some("src/a.ts", true));
    assert_eq!(hit("src/x.ts", "./lib"), some("src/lib/index.tsx", false));
    assert_eq!(hit("src/x.ts", "./lib/"), some("src/lib/index.tsx", false));
    assert_eq!(hit("src/lib/y.ts", ".."), None); // `src/index.*` does not exist
    assert_eq!(hit("src/x.ts", ".."), some("index.js", false));
    assert_eq!(hit("x.ts", "."), some("index.js", false));
    assert_eq!(hit("src/x.ts", "./b.d"), some("src/b.d.ts", false));
    assert_eq!(hit("src/x.ts", "./lib.js"), None); // a stem is not a directory
    assert_eq!(hit("src/x.ts", "react"), None);
    assert_eq!(hit("src/x.ts", "../../outside"), None);
}

#[test]
fn calls_resolve_through_imports_and_ambiguous_ones_stay_unlinked() {
    let t = tempfile::tempdir().unwrap();
    let w = |p: &str, s: &str| {
        let f = t.path().join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, s).unwrap();
    };
    w(
        "app/main.py",
        "from .store import save\nimport requests\n\ndef run():\n    save()\n    helper()\n    requests.get('x')\n    load()\n\ndef helper():\n    pass\n",
    );
    w(
        "app/store.py",
        "def save():\n    pass\n\ndef load():\n    pass\n",
    );
    w(
        "app/other.py",
        "def save():\n    pass\n\ndef load():\n    pass\n",
    );
    let (docs, resolved) = index(t.path(), "demo").unwrap();
    let main = docs.iter().find(|d| d.path == "app/main.py").unwrap();
    let refs: Vec<&str> = main
        .occurrences
        .iter()
        .filter(|o| o.roles == 0)
        .map(|o| o.symbol.as_str())
        .collect();
    assert!(
        refs.iter().any(|s| s.contains("app/store.py/save:")),
        "{refs:?}"
    ); // through the import, not other.py
    assert!(refs.iter().any(|s| s.contains("app/main.py/helper:"))); // same file
    assert!(
        refs.iter()
            .any(|s| s.starts_with("treesitter pkg requests . get."))
    ); // outside package
    assert!(!refs.iter().any(|s| s.contains("/load:"))); // two `load`, neither imported: no link
    assert_eq!(resolved, 2);
}

#[test]
fn rust_calls_inside_macro_arguments_are_found() {
    let t = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(t.path().join("src")).unwrap();
    std::fs::write(
            t.path().join("src/lib.rs"),
            "mod store;\nfn helper() -> u32 { 1 }\nfn run(x: Vec<u32>) {\n    assert_eq!(helper(), 1);\n    println!(\"{}\", store::open());\n    println!(\"{}\", x.len());\n}\n",
        )
        .unwrap();
    std::fs::write(
        t.path().join("src/store.rs"),
        "pub fn open() -> u32 { 2 }\n",
    )
    .unwrap();
    let (_, _, rules) = parse(t.path(), "demo").unwrap();
    let mut found: Vec<&str> = rules.iter().map(String::as_str).collect();
    found.sort();
    assert_eq!(
        found,
        [
            "src/lib.rs\t4\thelper\tsrc/lib.rs\tsame_file",
            "src/lib.rs\t5\topen\tsrc/store.rs\tmodule_path"
        ],
        "{rules:?}"
    ); // `x.len()` is a method on an unknown type: left out
}

#[test]
fn outside_git_the_walk_skips_dependency_and_dot_folders() {
    let t = tempfile::tempdir().unwrap();
    for p in ["src/a.ts", ".next-qloop/chunk.js", "node_modules/x/i.js"] {
        let f = t.path().join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, "").unwrap();
    }
    assert_eq!(candidates(t.path()), ["src/a.ts"]);
}

#[test]
fn in_git_dot_folders_and_footnoteignore_paths_are_left_out() {
    let t = tempfile::tempdir().unwrap();
    for p in [
        "src/a.ts",
        ".claude/worktrees/x/src/a.ts",
        "skills/s/run.py",
        "tools/t.py",
    ] {
        let f = t.path().join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, "").unwrap();
    }
    std::fs::write(t.path().join(IGNORE_FILE), "skills/\n").unwrap();
    let git = std::process::Command::new("git")
        .arg("init")
        .arg("-q")
        .current_dir(t.path())
        .status();
    if !git.is_ok_and(|s| s.success()) {
        test_skip::skip("git is not available");
        return; // no git on this machine: the walk path is covered above
    }
    let mut files = candidates(t.path());
    files.sort();
    assert_eq!(files, [IGNORE_FILE, "src/a.ts", "tools/t.py"]);
}

#[test]
fn typescript_files_get_definitions_and_calls() {
    let t = tempfile::tempdir().unwrap();
    std::fs::write(
            t.path().join("a.ts"),
            "export class Store {\n  save(x: number): void {\n    this.flush(x);\n  }\n  flush(x: number) {}\n}\nfunction run(s: Store) {\n  helper(1);\n  other.flush(2);\n}\nconst helper = (n: number) => n;\n",
        )
        .unwrap();
    let (_, _, rules) = parse(t.path(), "demo").unwrap();
    assert_eq!(
        rules,
        [
            "a.ts\t3\tflush\ta.ts\treceiver_type",
            "a.ts\t8\thelper\ta.ts\tsame_file"
        ],
        "{rules:?}"
    ); // `other.flush(2)` is a call on a value of unknown type: no link
}

#[test]
fn typescript_constructors_are_definitions_but_never_callees_by_name() {
    let t = tempfile::tempdir().unwrap();
    let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
    w(
        "util.ts",
        "export function wire() {}
",
    );
    w(
        "svc.ts",
        "import { wire } from './util';
export class Svc {
  constructor() {
    wire();
  }
}
",
    );
    w(
        "other.ts",
        "class A {
  constructor() {}
}
class B {
  constructor() {}
}
function go(x: A, y) {
  x.constructor();
  y.constructor();
  constructor();
}
",
    );
    let (docs, _, rules) = parse(t.path(), "demo").unwrap();
    let doc = |p: &str| docs.iter().find(|d| d.path == p).unwrap();
    // The constructor is a definition spanning its body, so a call in it has the constructor as its caller.
    let svc = doc("svc.ts");
    let ctor = svc
        .symbols
        .iter()
        .find(|s| s.display_name == "constructor")
        .expect("constructor definition");
    let span = svc
        .occurrences
        .iter()
        .find(|o| o.symbol == ctor.symbol && o.roles & DEFINITION != 0)
        .and_then(|o| o.enclosing)
        .unwrap();
    let call = svc
        .occurrences
        .iter()
        .find(|o| o.roles & DEFINITION == 0)
        .expect("the call to wire");
    assert!(
        span[0] <= call.range[0] && call.range[2] <= span[2],
        "{span:?}"
    );
    assert_eq!(rules, ["svc.ts	4	wire	util.ts	import"], "{rules:?}");
    // A call named `constructor` on a value, or bare, is linked to no constructor.
    assert!(
        doc("other.ts")
            .unresolved
            .iter()
            .all(|u| u.candidates.is_empty())
    );
}

#[test]
fn new_x_links_to_an_imported_or_same_file_class_and_unknown_ones_stay_unresolved() {
    let t = tempfile::tempdir().unwrap();
    let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
    w(
        "foo.ts",
        "export class Foo {}
export function Bar() {}
",
    );
    w(
        "zed.ts",
        "export class Zed {}
",
    );
    w(
        "lib.ts",
        "export class Foo {}
",
    );
    w(
        "main.ts",
        "import { Foo } from './foo';
import { Bar } from './foo';
import { Map2 } from 'dep';
class Local {}
function go() {
  new Foo();
  new Local();
  new Bar();
  new Zed();
  new Missing();
  new Map2();
  new Error('x');
  new ns.Foo();
}
",
    );
    let (docs, _, rules) = parse(t.path(), "demo").unwrap();
    assert_eq!(
        rules,
        [
            "main.ts	6	Foo	foo.ts	import",
            "main.ts	7	Local	main.ts	same_file"
        ],
        "{rules:?}"
    );
    // `Bar` is a function and `Zed` is not imported: both stay unlinked; `Missing`, `Error` and the package class are
    // no project class, so they are not even reported.
    let miss: Vec<&str> = docs
        .iter()
        .flat_map(|d| d.unresolved.iter().map(|u| u.name.as_str()))
        .collect();
    assert_eq!(miss, ["Zed"], "{miss:?}");
}

fn reexport_project(files: &[(&str, &str)]) -> (Vec<Document>, Vec<String>) {
    let t = tempfile::tempdir().unwrap();
    for (p, s) in files {
        let f = t.path().join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, s).unwrap();
    }
    let (docs, _, rules) = parse(t.path(), "demo").unwrap();
    (docs, rules)
}

fn unresolved_names(docs: &[Document]) -> Vec<&str> {
    let mut v: Vec<&str> = docs
        .iter()
        .flat_map(|d| d.unresolved.iter().map(|u| u.name.as_str()))
        .collect();
    v.sort_unstable();
    v
}

#[test]
fn calls_through_a_barrel_link_to_the_file_that_defines_the_name() {
    let (docs, mut rules) = reexport_project(&[
        (
            "lib/deco.ts",
            "export function Injectable() {}\nexport class Service {}\n",
        ),
        (
            "lib/util.ts",
            "export function slug() {}\nexport function other() {}\n",
        ),
        (
            "lib/index.ts",
            "export { Injectable, Service } from './deco';\nexport * from './util';\n",
        ),
        (
            "app.ts",
            "import { Injectable, slug, Service } from './lib';\nimport * as lib from './lib/index';\n@Injectable()\nclass A {}\nfunction go() { slug(); lib.other(); new Service(); }\n",
        ),
    ]);
    rules.sort();
    assert_eq!(
        rules,
        [
            "app.ts\t3\tInjectable\tlib/deco.ts\timport",
            "app.ts\t5\tService\tlib/deco.ts\timport",
            "app.ts\t5\tother\tlib/util.ts\timport",
            "app.ts\t5\tslug\tlib/util.ts\timport",
        ],
        "{rules:?}"
    );
    assert!(unresolved_names(&docs).is_empty(), "{docs:?}");
}

#[test]
fn a_renamed_re_export_links_under_its_original_definition() {
    let (_, rules) = reexport_project(&[
        (
            "a.ts",
            "export function original() {}\nexport function plain() {}\n",
        ),
        (
            "barrel.ts",
            "export { original as renamed } from './a';\nexport { plain } from './a';\n",
        ),
        ("outer.ts", "export * from './barrel';\n"),
        (
            "app.ts",
            "import { renamed, plain } from './outer';\nfunction go() { renamed(); plain(); }\n",
        ),
    ]);
    assert_eq!(
        rules,
        [
            "app.ts\t2\trenamed\ta.ts\timport",
            "app.ts\t2\tplain\ta.ts\timport"
        ],
        "{rules:?}"
    );
}

#[test]
fn a_barrel_that_reaches_two_definitions_of_a_name_abstains() {
    let (docs, rules) = reexport_project(&[
        ("a.ts", "export function dup() {}\n"),
        ("b.ts", "export function dup() {}\n"),
        ("barrel.ts", "export * from './a';\nexport * from './b';\n"),
        (
            "app.ts",
            "import { dup } from './barrel';\nfunction go() { dup(); }\n",
        ),
        ("one.ts", "export * from './a';\n"),
        ("two.ts", "export * from './b';\n"),
        (
            "mixed.ts",
            "import { dup } from './one';\nimport { dup as dup2 } from './two';\nfunction go2() { dup(); }\n",
        ),
    ]);
    assert!(rules.iter().all(|r| !r.starts_with("app.ts")), "{rules:?}");
    assert!(unresolved_names(&docs).contains(&"dup"), "{docs:?}");
    // Each of the two barrels alone hands on one definition, so a call through it still links.
    assert_eq!(rules, ["mixed.ts\t3\tdup\ta.ts\timport"], "{rules:?}");
}

#[test]
fn a_named_re_export_hides_a_star_one_and_other_names_pass() {
    let (_, rules) = reexport_project(&[
        ("a.ts", "export function f() {}\n"),
        ("b.ts", "export function f() {}\nexport function g() {}\n"),
        (
            "barrel.ts",
            "export * from './b';\nexport { f } from './a';\n",
        ),
        (
            "app.ts",
            "import { f, g } from './barrel';\nfunction go() { f(); g(); }\n",
        ),
    ]);
    assert_eq!(
        rules,
        ["app.ts\t2\tf\ta.ts\timport", "app.ts\t2\tg\tb.ts\timport"],
        "{rules:?}"
    );
}

#[test]
fn re_export_cycles_terminate_and_chains_stop_after_four_hops() {
    let (docs, rules) = reexport_project(&[
        ("x.ts", "export * from './y';\n"),
        (
            "y.ts",
            "export * from './x';\nexport { ghost } from './x';\n",
        ),
        (
            "app.ts",
            "import { ghost, spin } from './x';\nfunction go() { ghost(); spin(); }\n",
        ),
        (
            "deep/def.ts",
            "export function far() {}\nexport function near() {}\n",
        ),
        ("deep/h1.ts", "export * from './def';\n"),
        ("deep/h2.ts", "export * from './h1';\n"),
        ("deep/h3.ts", "export * from './h2';\n"),
        ("deep/h4.ts", "export * from './h3';\n"),
        (
            "deep/h5.ts",
            "export { far } from './h4';\nexport * from './h4';\n",
        ),
        (
            "use.ts",
            "import { near as n } from './deep/h4';\nimport { far } from './deep/h5';\nimport { near } from './deep/h4';\nfunction go2() { far(); near(); n(); }\n",
        ),
    ]);
    // `near` is four hops from `h4`; `far` through `h5` is five.
    assert_eq!(rules, ["use.ts\t4\tnear\tdeep/def.ts\timport"], "{rules:?}");
    assert!(unresolved_names(&docs).contains(&"far"), "{docs:?}");
}

#[test]
fn a_class_import_never_follows_re_exports_to_a_member_name() {
    let (_, rules) = reexport_project(&[
        ("util.ts", "export function create() {}\n"),
        ("foo.ts", "export class Foo { create() {} }\n"),
        (
            "barrel.ts",
            "export * from './util';\nexport * from './foo';\n",
        ),
        (
            "app.ts",
            "import { Foo } from './barrel';\nfunction go() { Foo.create(); }\n",
        ),
    ]);
    assert!(rules.is_empty(), "{rules:?}");
}

#[test]
fn python_calls_through_a_package_link_to_the_submodule_that_defines_the_name() {
    let (docs, mut rules) = reexport_project(&[
        (
            "pkg/__init__.py",
            "from .sub import Name as Name
from .util import *
from .deep import Alias as Renamed
",
        ),
        (
            "pkg/sub.py",
            "class Name:
    pass
",
        ),
        (
            "pkg/util.py",
            "__all__ = [\"slug\"]

def slug():
    pass

def hidden():
    pass
",
        ),
        (
            "pkg/extra.py",
            "def hidden():
    pass
",
        ),
        (
            "pkg/deep.py",
            "def Alias():
    pass
",
        ),
        (
            "main.py",
            "import pkg
import pkg as p
from pkg import Name, slug, Renamed

def go():
    pkg.Name()
    p.Name()
    Name()
    slug()
    pkg.slug()
    Renamed()
    pkg.hidden()
",
        ),
    ]);
    rules.sort();
    assert_eq!(
        rules,
        [
            "main.py	10	slug	pkg/util.py	import",
            "main.py	11	Renamed	pkg/deep.py	import",
            "main.py	6	Name	pkg/sub.py	import",
            "main.py	7	Name	pkg/sub.py	import",
            "main.py	8	Name	pkg/sub.py	import",
            "main.py	9	slug	pkg/util.py	import",
        ],
        "{rules:?}"
    );
    // `hidden` is not in the star-imported module's `__all__`: nothing links it.
    assert_eq!(unresolved_names(&docs), ["hidden"], "{docs:?}");
}

#[test]
fn a_python_package_that_reaches_two_definitions_of_a_name_abstains() {
    let (_, rules) = reexport_project(&[
        (
            "pkg/__init__.py",
            "from .a import Dup
from .b import Dup
from .a import One
",
        ),
        (
            "pkg/a.py",
            "class Dup:
    pass

class One:
    pass
",
        ),
        (
            "pkg/b.py",
            "class Dup:
    pass
",
        ),
        (
            "main.py",
            "import pkg
from pkg import Dup, One

def go():
    pkg.Dup()
    Dup()
    pkg.One()
    One()
",
        ),
    ]);
    let mut rules = rules;
    rules.sort();
    assert_eq!(
        rules,
        [
            "main.py	7	One	pkg/a.py	import",
            "main.py	8	One	pkg/a.py	import",
        ],
        "{rules:?}"
    );
}

#[test]
fn python_re_exports_stop_after_four_hops_and_survive_cycles() {
    let chain = |n: usize| -> Vec<(String, String)> {
        let mut v = vec![(
            "end.py".to_string(),
            "def target():
    pass
"
            .to_string(),
        )];
        for i in 0..n {
            let from = if i == 0 {
                "end".to_string()
            } else {
                format!("h{}", i - 1)
            };
            v.push((
                format!("h{i}/__init__.py"),
                format!(
                    "from {from} import target
from . import h{i}
"
                ),
            ));
        }
        v
    };
    let run = |hops: usize| {
        let mut files = chain(hops);
        files.push((
            "main.py".into(),
            format!(
                "from h{} import target

def go():
    target()
",
                hops - 1
            ),
        ));
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        reexport_project(&refs).1
    };
    // main -> h3 -> h2 -> h1 -> h0 -> end: four hops past the module `main` imports.
    assert_eq!(run(4), ["main.py	4	target	end.py	import"]);
    assert!(run(6).is_empty(), "too far");
}

#[test]
fn an_annotated_python_attribute_types_self_calls_even_when_two_classes_share_a_name() {
    let (docs, mut rules) = reexport_project(&[
        (
            "pkg/__init__.py",
            "from .app import App as App
",
        ),
        (
            "pkg/app.py",
            "class App:
    def run(self):
        pass
",
        ),
        (
            "pkg/sansio/app.py",
            "class App:
    def run(self):
        pass

    def stop(self):
        pass
",
        ),
        (
            "pkg/ctx.py",
            "from __future__ import annotations
import typing as t

if t.TYPE_CHECKING:
    from .app import App

class Ctx:
    def __init__(self, app: App, other, plain=None):
        self.app = app
        self.other = other
        self.made = App()

    def go(self):
        self.app.run()
        self.other.run()
        self.made.run()
        self.app.stop()
",
        ),
        (
            "main.py",
            "import pkg

def make():
    a = pkg.App()
    a.run()
    b = pkg.nothing()
    b.run()
",
        ),
    ]);
    rules.sort();
    assert_eq!(
        rules,
        [
            "main.py	4	App	pkg/app.py	import",
            "main.py	5	run	pkg/app.py	receiver_type",
            "pkg/ctx.py	11	App	pkg/app.py	import",
            "pkg/ctx.py	14	run	pkg/app.py	field_type",
            "pkg/ctx.py	16	run	pkg/app.py	field_type",
        ],
        "{rules:?}"
    );
    // `self.other` has no annotation, and `stop` is only on the other `App`: neither links.
    assert_eq!(
        unresolved_names(&docs),
        ["nothing", "run", "run", "stop"],
        "{docs:?}"
    );
}

#[test]
fn a_python_class_is_the_one_its_import_names_when_the_name_is_defined_twice() {
    let (_, mut rules) = reexport_project(&[
        (
            "pkg/a.py",
            "class Box:
    def open(self):
        pass

class Lid(Box):
    pass
",
        ),
        (
            "pkg/b.py",
            "class Box:
    def open(self):
        pass

    def shut(self):
        self.open()
",
        ),
        (
            "main.py",
            "from pkg.a import Box, Lid

def go(b: Box, l: Lid):
    b.open()
    l.open()
",
        ),
    ]);
    rules.sort();
    assert_eq!(
        rules,
        [
            "main.py	4	open	pkg/a.py	receiver_type",
            "main.py	5	open	pkg/a.py	receiver_type",
            "pkg/b.py	6	open	pkg/b.py	receiver_type",
        ],
        "{rules:?}"
    );
}

#[test]
fn python_locals_typed_by_a_constructor_or_an_annotation_link_through_the_package() {
    let (_, mut rules) = reexport_project(&[
        (
            "pkg/__init__.py",
            "from .box import Box as Box
",
        ),
        (
            "pkg/box.py",
            "class Box:
    def open(self):
        pass
",
        ),
        (
            "other/box.py",
            "class Box:
    def open(self):
        pass
",
        ),
        (
            "main.py",
            "import pkg
from pkg import Box

def go(p):
    a = Box()
    a.open()
    b: Box = p.get()
    b.open()
    c = p.get()
    c.open()
",
        ),
    ]);
    rules.sort();
    assert_eq!(
        rules,
        [
            "main.py	5	Box	pkg/box.py	import",
            "main.py	6	open	pkg/box.py	receiver_type",
            "main.py	8	open	pkg/box.py	receiver_type",
        ],
        "{rules:?}"
    ); // `c` has no declared type: line 10 stays unresolved
}

#[test]
fn a_decorated_python_function_makes_the_calls_in_its_decorators() {
    let (docs, _) = reexport_project(&[(
        "m.py",
        "def deco(x):
    pass

def outer():
    @deco(1)
    def inner():
        pass
",
    )]);
    let inner = docs
        .iter()
        .flat_map(|d| &d.occurrences)
        .find(|o| o.roles & DEFINITION != 0 && o.symbol.contains("/inner:"))
        .unwrap();
    // The decorator is on line 5 (index 4): inside `inner`'s span, as in a compiler's index.
    assert_eq!(inner.enclosing.map(|e| e[0]), Some(4), "{inner:?}");
}

#[test]
fn python_and_typescript_method_calls_link_through_the_receiver_type() {
    let t = tempfile::tempdir().unwrap();
    let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
    w(
        "store.py",
        "class Db:\n    def run(self):\n        pass\n\nclass Store:\n    def __init__(self):\n        self.db = Db()\n\n    def save(self) -> \"Db\":\n        self.db.run()\n        return self.db\n",
    );
    w(
        "other.py",
        "class Other:\n    def save(self):\n        pass\n\n    def run(self):\n        pass\n",
    );
    w(
        "main.py",
        "from store import Store\n\ndef main(o: Other, u):\n    s = Store()\n    s.save().run()\n    o.run()\n    u.save()\n    for s in []:\n        s.save()\n    v = [x.save() for x in []]\n",
    );
    w(
        "app.ts",
        "class Repo {\n  find(): Item { return new Item(); }\n}\nclass Item {\n  open() {}\n}\nclass Svc {\n  constructor(private repo: Repo) {}\n  async load(): Promise<Item> { return this.repo.find(); }\n  async go(r: Repo | null) {\n    this.repo.find().open();\n    (await this.load()).open();\n    const i = new Item();\n    i.open();\n    let j = r;\n    j.find();\n    for (const k of []) { k.open(); }\n  }\n}\n",
    );
    let (_, _, rules) = parse(t.path(), "demo").unwrap();
    let mut typed: Vec<&str> = rules
        .iter()
        .map(String::as_str)
        .filter(|l| l.ends_with("receiver_type") || l.ends_with("field_type"))
        .collect();
    typed.sort();
    assert_eq!(
        typed,
        [
            "app.ts\t11\tfind\tapp.ts\tfield_type",
            "app.ts\t11\topen\tapp.ts\treceiver_type",
            "app.ts\t12\tload\tapp.ts\treceiver_type",
            "app.ts\t12\topen\tapp.ts\treceiver_type",
            "app.ts\t14\topen\tapp.ts\treceiver_type",
            "app.ts\t16\tfind\tapp.ts\treceiver_type",
            "app.ts\t9\tfind\tapp.ts\tfield_type",
            "main.py\t5\trun\tstore.py\treceiver_type",
            "main.py\t5\tsave\tstore.py\treceiver_type",
            "main.py\t6\trun\tother.py\treceiver_type",
            "store.py\t10\trun\tstore.py\tfield_type",
        ],
        "{rules:?}"
    ); // `u.save()` (no annotation), loop and comprehension variables: no link
}

#[test]
fn class_field_types_resolve_self_and_this_calls_under_field_type() {
    let t = tempfile::tempdir().unwrap();
    let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
    w(
        "py_fields.py",
        "class Engine:
    def start(self):
        pass

class Logger:
    def log(self):
        pass

def make_engine() -> Engine:
    return Engine()

class BaseSvc:
    base_engine: Engine

class Svc(BaseSvc):
    declared: Engine
    def __init__(self, declared: Engine, logger: \"Logger\"):
        self.declared = declared
        self._logger = logger
        self._opt: Engine | None = None
        if declared:
            self._opt = Engine()
        self._made = make_engine()
        self._conflict = Engine()
        self._conflict = Logger()
        self._reassigned = Engine()

    def run(self):
        self.declared.start()
        self._logger.log()
        self._opt.start()
        self._made.start()
        self.base_engine.start()
        self._conflict.start()
        self._reassigned.start()

    def mutate(self):
        self._reassigned = Logger()
",
    );
    w(
        "ts_a.ts",
        "export interface Router {
  add(): void;
}
class App {
  router!: Router;
  go() {
    this.router.add();
  }
}
",
    );
    w(
        "ts_b.ts",
        "class Helper {
  run() {}
}
class Alt {
  run() {}
}
class App {
  private readonly helper: Helper;
  constructor(private readonly direct: Helper) {
    this.helper = direct;
    this.inferred = new Helper();
    this.conflict = new Helper();
  }
  go() {
    this.direct.run();
    this.helper.run();
    this.inferred.run();
    this.conflict.run();
  }
  reset() {
    this.conflict = new Alt();
  }
}
",
    );
    w(
        "FieldSvc.java",
        "class Repo {
  void save() {}
}
class AltRepo {
  void save() {}
}
class BaseJava {
  protected Repo inheritedRepo;
}
class FieldSvc extends BaseJava {
  FieldSvc() {
    this.ctorRepo = new Repo();
    this.badRepo = new Repo();
  }
  void go() {
    this.inheritedRepo.save();
    this.ctorRepo.save();
    this.badRepo.save();
  }
  void reset() {
    this.badRepo = new AltRepo();
  }
}
",
    );
    let (_, _, rules) = parse(t.path(), "demo").unwrap();
    let mut field_links: Vec<&str> = rules
        .iter()
        .map(String::as_str)
        .filter(|l| l.ends_with("field_type"))
        .collect();
    field_links.sort();
    assert_eq!(
        field_links,
        [
            "FieldSvc.java\t16\tsave\tFieldSvc.java\tfield_type",
            "FieldSvc.java\t17\tsave\tFieldSvc.java\tfield_type",
            "py_fields.py\t29\tstart\tpy_fields.py\tfield_type",
            "py_fields.py\t30\tlog\tpy_fields.py\tfield_type",
            "py_fields.py\t31\tstart\tpy_fields.py\tfield_type",
            "py_fields.py\t32\tstart\tpy_fields.py\tfield_type",
            "py_fields.py\t33\tstart\tpy_fields.py\tfield_type",
            "ts_a.ts\t7\tadd\tts_a.ts\tfield_type",
            "ts_b.ts\t15\trun\tts_b.ts\tfield_type",
            "ts_b.ts\t16\trun\tts_b.ts\tfield_type",
            "ts_b.ts\t17\trun\tts_b.ts\tfield_type",
        ],
        "{rules:?}"
    ); // conflicting/reassigned fields (`_conflict`, `_reassigned`, `conflict`, `badRepo`) stay unlinked
}

#[test]
fn a_local_takes_the_declared_return_type_of_the_one_function_it_calls() {
    let t = tempfile::tempdir().unwrap();
    let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
    w(
        "m.py",
        "class Base:
    def run(self):
        pass

class Db(Base):
    pass

class Other:
    def run(self):
        pass

def open_db() -> Db:
    return Db()

def untyped():
    return Db()

def twice() -> Db:
    pass

def twice() -> Other:
    pass

def go():
    a = open_db()
    a.run()
    b = untyped()
    b.run()
    c = twice()
    c.run()
    d = open_db()
    if a:
        d = Other()
    d.run()
    e = Db()
    e.run()
    f: Other = untyped()
    f.run()
",
    );
    w(
        "m.ts",
        "class Repo {
  find() {}
}
function makeRepo(): Repo { return new Repo(); }
async function loadRepo(): Promise<Repo> { return new Repo(); }
async function go(c: boolean) {
  const r = makeRepo();
  r.find();
  const q = await loadRepo();
  q.find();
  let s = makeRepo();
  if (c) { s = other(); }
  s.find();
}
",
    );
    let (_, _, rules) = parse(t.path(), "demo").unwrap();
    let mut got: Vec<&str> = rules
        .iter()
        .map(String::as_str)
        .filter(|l| l.contains("	run	") || l.contains("	find	"))
        .collect();
    got.sort();
    assert_eq!(
        got,
        [
            "m.py	26	run	m.py	return_type",   // inherited from Base through Db
            "m.py	36	run	m.py	receiver_type", // `e = Db()` is a constructor, not a return type
            "m.py	38	run	m.py	receiver_type", // the annotation wins over the call
            "m.ts	10	find	m.ts	return_type",
            "m.ts	8	find	m.ts	return_type",
        ],
        "{rules:?}"
    ); // no return type, two definitions of `twice`, and a variable reassigned in an `if`: no link
}

#[test]
fn java_overloads_are_told_apart_by_argument_count() {
    let t = tempfile::tempdir().unwrap();
    let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
    w(
        "A.java",
        "class Util {
  static void log(String a) {}
  static void log(String a, int b) {}
  static void same(int a) {}
  static void same(long a) {}
  static void rest(String... a) {}
  static void rest(String a, int b) {}
}
class Use {
  void go(Util u) {
    u.log(\"a\");
    u.log(\"a\", 1);
    u.same(1);
    u.rest(\"a\", 1);
  }
}
",
    );
    let (_, _, rules) = parse(t.path(), "demo").unwrap();
    let mut typed: Vec<&str> = rules.iter().map(String::as_str).collect();
    typed.sort();
    // Two `same` of one arity and a varargs `rest` stay unlinked.
    assert_eq!(
        typed,
        [
            "A.java	11	log	A.java	receiver_type",
            "A.java	12	log	A.java	receiver_type"
        ],
        "{rules:?}"
    );
}

#[test]
fn java_calls_reach_methods_inherited_from_a_superclass_or_interface() {
    let t = tempfile::tempdir().unwrap();
    let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
    w(
        "A.java",
        "interface Named {
  String name();
}
class Base implements Named {
  public String name() { return \"\"; }
  void open() {}
}
class Mid extends Base {}
class Child extends Mid {
  void go(Child c) {
    open();
    this.name();
    c.open();
  }
}
class Loose extends Elsewhere {
  void go() { open(); }
}
",
    );
    w(
        "B.java",
        "class Other {
  void open() {}
}
",
    );
    let (_, _, rules) = parse(t.path(), "demo").unwrap();
    let mut got: Vec<&str> = rules.iter().map(String::as_str).collect();
    got.sort();
    // `Loose extends Elsewhere` (outside the project): its `open()` may be Elsewhere's, so no link.
    assert_eq!(
        got,
        [
            "A.java	11	open	A.java	receiver_type",
            "A.java	12	name	A.java	receiver_type",
            "A.java	13	open	A.java	receiver_type",
        ],
        "{rules:?}"
    );
}

#[test]
fn python_and_typescript_calls_reach_inherited_methods() {
    let t = tempfile::tempdir().unwrap();
    let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
    w(
        "base.py",
        "class Base:
    def open(self):
        pass
",
    );
    w(
        "a.py",
        "from base import Base

class Child(Base):
    def go(self):
        self.open()

class Loose(Elsewhere):
    def go(self):
        self.open()
",
    );
    w(
        "base.ts",
        "export class Root { open() {} }
export interface Named { name(): string }
",
    );
    w(
        "b.ts",
        "import { Root, Named } from './base';
class Kid extends Root implements Named {
  name() { return ''; }
  go() { this.open(); }
}
class Fld extends Root {
  open: () => void = () => {};
  go() { this.open(); }
}
class Wild extends Elsewhere {
  go() { this.open(); }
}
",
    );
    let (_, _, rules) = parse(t.path(), "demo").unwrap();
    let mut got: Vec<&str> = rules.iter().map(String::as_str).collect();
    got.sort();
    // `Loose` extends something outside the project: its `open()` may be that class's, so no link.
    assert_eq!(
        got,
        [
            "a.py	5	open	base.py	receiver_type",
            "b.ts	4	open	base.ts	receiver_type",
        ],
        "{got:?}"
    );
}

#[test]
fn java_standard_library_imports_stay_outside_the_project() {
    let t = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(t.path().join("src/main/java/acme")).unwrap();
    let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
    // A project class named like `java.util.Set`, and a folder named `java` that must not make the import local.
    w(
        "src/main/java/acme/Set.java",
        "package acme;
class Set {
  void add(Object o) {}
}
",
    );
    w(
        "src/main/java/acme/C.java",
        "package acme;
import java.util.Set;
class C {
  private Set<String> s;
  void f() { s.add(\"x\"); }
}
",
    );
    let (_, _, rules) = parse(t.path(), "demo").unwrap();
    assert!(
        !rules.iter().any(|l| l.contains("receiver_type")),
        "{rules:?}"
    );
}

#[test]
fn java_method_calls_link_through_the_receiver_type() {
    let t = tempfile::tempdir().unwrap();
    let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
    w(
        "A.java",
        "class Repo {\n  Item find() { return new Item(); }\n}\nclass Item {\n  void open() {}\n}\nclass Svc {\n  private Repo repo;\n  void go(Repo r, Object u) {\n    repo.find().open();\n    this.repo.find();\n    var i = new Item();\n    i.open();\n    r.find();\n    u.open();\n    for (Item k : items()) { k.open(); }\n    Runnable f = () -> r.find();\n  }\n}\n",
    );
    w(
        "B.java",
        "class Other {\n  void open() {}\n  Item find() { return null; }\n}\n",
    );
    let (_, _, rules) = parse(t.path(), "demo").unwrap();
    let mut typed: Vec<&str> = rules
        .iter()
        .map(String::as_str)
        .filter(|l| l.ends_with("receiver_type") || l.ends_with("field_type"))
        .collect();
    typed.sort();
    assert_eq!(
        typed,
        [
            "A.java\t10\tfind\tA.java\tfield_type",
            "A.java\t10\topen\tA.java\treceiver_type",
            "A.java\t11\tfind\tA.java\tfield_type",
            "A.java\t13\topen\tA.java\treceiver_type",
            "A.java\t14\tfind\tA.java\treceiver_type",
            "A.java\t16\topen\tA.java\treceiver_type",
            "A.java\t17\tfind\tA.java\treceiver_type",
        ],
        "{rules:?}"
    ); // `u.open()` (Object): no link, though `Other.open` exists
}

#[test]
fn a_rust_type_path_links_only_to_that_types_own_method() {
    let t = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(t.path().join("src")).unwrap();
    std::fs::write(
            t.path().join("src/lib.rs"),
            "#[derive(Default)]\npub struct ByteBuf;\npub struct Phase;\nimpl Default for Phase {\n    fn default() -> Self {\n        Phase\n    }\n}\nfn run() {\n    let a = ByteBuf::default();\n    let b = Phase::default();\n    default();\n}\n",
        )
        .unwrap();
    let (_, _, rules) = parse(t.path(), "demo").unwrap();
    let typed: Vec<&str> = rules
        .iter()
        .map(String::as_str)
        .filter(|l| l.ends_with("type_path"))
        .collect();
    assert_eq!(
        typed,
        ["src/lib.rs\t11\tdefault\tsrc/lib.rs\ttype_path"],
        "{rules:?}"
    );
    // A bare `default()` is not `Phase::default`: no link.
    assert!(!rules.iter().any(|l| l.contains("\t12\t")), "{rules:?}");
}

#[test]
fn rust_method_calls_link_through_the_receiver_type() {
    let t = tempfile::tempdir().unwrap();
    let w = |p: &str, s: &str| {
        let f = t.path().join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, s).unwrap();
    };
    w(
        "src/store.rs",
        "pub struct Db;\nimpl Db {\n    pub fn run(&self) {}\n}\npub struct Store {\n    db: Db,\n}\nimpl Store {\n    pub fn open() -> anyhow::Result<Self> {\n        todo!()\n    }\n    pub fn save(&self) {\n        self.db.run();\n    }\n}\n",
    );
    w(
        "src/other.rs",
        "pub struct Other;\nimpl Other {\n    pub fn save(&self) {}\n    pub fn run(&self) {}\n}\n",
    );
    w(
        "src/main.rs",
        "fn main() {\n    let s = Store::open().unwrap();\n    s.save();\n    let s = Store::open()?;\n    s.db.run();\n    let f = |s: Other| s.save();\n    let v = Vec::new();\n    v.save();\n}\n\nfn with(o: &Other) {\n    o.run();\n}\n",
    );
    let (_, _, rules) = parse(t.path(), "demo").unwrap();
    let mut got: Vec<&str> = rules
        .iter()
        .map(String::as_str)
        .filter(|l| l.ends_with("receiver_type"))
        .collect();
    got.sort();
    assert_eq!(
        got,
        [
            "src/main.rs\t12\trun\tsrc/other.rs\treceiver_type", // parameter `o: &Other`
            "src/main.rs\t3\tsave\tsrc/store.rs\treceiver_type", // `Store::open().unwrap()`
            "src/main.rs\t5\trun\tsrc/store.rs\treceiver_type", // shadowed `s`, `?`, then field `db: Db`
            "src/main.rs\t6\tsave\tsrc/other.rs\treceiver_type", // closure parameter `s: Other` (#413)
            "src/store.rs\t13\trun\tsrc/store.rs\treceiver_type", // `self.db`
        ],
        "{rules:?}"
    );
}

/// A Cargo workspace of three crates in a temp folder: two define a `Builder` (and an `Engine` in a module), one uses them.
fn two_crate_workspace(user: &str) -> Vec<String> {
    let t = tempfile::tempdir().unwrap();
    let w = |p: &str, s: &str| {
        let f = t.path().join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, s).unwrap();
    };
    for n in ["a", "b", "c"] {
        w(
            &format!("{n}/Cargo.toml"),
            &format!(
                "[package]
name = \"{n}\"
"
            ),
        );
    }
    w(
        "a/src/lib.rs",
        "pub mod engine;
pub struct Builder;
impl Builder {
    pub fn new() -> Builder {
        Builder
    }
    pub fn build(&self) -> Engine {
        todo!()
    }
}
use crate::engine::Engine;
pub struct Wrapper;
impl Wrapper {
    pub fn wrap(&self) {}
}
",
    );
    w(
        "a/src/engine.rs",
        "pub struct Engine;
impl Engine {
    pub fn start(&self) {}
}
",
    );
    w(
        "c/src/lib.rs",
        "pub mod engine;
pub struct Builder;
impl Builder {
    pub fn new() -> Builder {
        Builder
    }
    pub fn build(&self) {}
}
",
    );
    w(
        "c/src/engine.rs",
        "pub struct Engine;
impl Engine {
    pub fn start(&self) {}
}
",
    );
    w("b/src/lib.rs", user);
    parse(t.path(), "demo").unwrap().2
}

#[test]
fn a_rust_type_imported_from_a_workspace_crate_links_to_that_crates_method() {
    let rules = two_crate_workspace(
        "use a::Builder;
use a::engine::Engine;
fn run(b: &Builder, e: &Engine) {
    b.build();
    e.start();
    Builder::new().build().start();
    let x = Builder::new();
}
",
    );
    let mut got: Vec<&str> = rules
        .iter()
        .map(String::as_str)
        .filter(|l| l.starts_with("b/"))
        .collect();
    got.sort();
    // Both `a` and `c` define `Builder` and `Engine`: the `use` path says which, and `c`'s methods never join `a`'s.
    assert_eq!(
        got,
        [
            "b/src/lib.rs	4	build	a/src/lib.rs	receiver_type",
            "b/src/lib.rs	5	start	a/src/engine.rs	receiver_type",
            "b/src/lib.rs	6	build	a/src/lib.rs	receiver_type",
            "b/src/lib.rs	6	new	a/src/lib.rs	type_path",
            "b/src/lib.rs	6	start	a/src/engine.rs	receiver_type",
            "b/src/lib.rs	7	new	a/src/lib.rs	type_path",
        ],
        "{rules:?}"
    );
}

/// The (file, line) of each definition `name` and the calls `parse` linked, for a one-crate Rust fixture.
fn rust_fixture(files: &[(&str, &str)]) -> (Vec<Document>, Vec<String>) {
    let t = tempfile::tempdir().unwrap();
    for (p, s) in files {
        let f = t.path().join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, s).unwrap();
    }
    let (docs, _, rules) = parse(t.path(), "demo").unwrap();
    (docs, rules)
}

/// The line span (0-based) of the definition named `name` in `doc`, and whether it is marked a test.
fn def_span(doc: &Document, name: &str) -> Option<([i32; 2], bool)> {
    let sym = doc.symbols.iter().find(|s| s.display_name == name)?;
    let o = doc
        .occurrences
        .iter()
        .find(|o| o.symbol == sym.symbol && o.roles & DEFINITION != 0)?;
    let e = o.enclosing?;
    Some(([e[0], e[2]], o.roles & TEST != 0))
}

const TEST_MACRO: &str = "macro_rules! t {
    ($name:ident, $f:expr) => {
        #[test]
        fn $name() {
            ($f)(Dir::new())
        }
    };
}
";

#[test]
fn a_closure_given_to_a_project_test_macro_is_a_function_with_calls_and_typed_receivers() {
    let src = format!(
        "{TEST_MACRO}pub struct Dir;
impl Dir {{
    pub fn new() -> Dir {{
        Dir
    }}
    pub fn create(&self) {{}}
}}
fn helper() {{}}
t!(case, |d: Dir| {{
    d.create();
    helper();
}});
fn after() {{
    helper();
}}
t!(quiet, || {{
    helper();
}});
t!(moved, move |d: Dir| {{
    d.create();
}});
"
    );
    let (docs, rules) = rust_fixture(&[("tests/t.rs", &src)]);
    let doc = &docs[0];
    assert_eq!(def_span(doc, "quiet"), Some(([23, 25], true)), "{doc:?}");
    assert_eq!(def_span(doc, "moved"), Some(([26, 28], true)), "{doc:?}");
    // `case` is defined at its name, spans the invocation (lines 17 to 20) and is a test.
    assert_eq!(def_span(doc, "case"), Some(([16, 19], true)), "{doc:?}");
    // No call of a function `t` is made by the macro's own name.
    assert!(doc.unresolved.is_empty(), "{:?}", doc.unresolved);
    let mut got: Vec<&str> = rules.iter().map(String::as_str).collect();
    got.sort();
    assert_eq!(
        got,
        [
            "tests/t.rs	18	create	tests/t.rs	receiver_type",
            "tests/t.rs	19	helper	tests/t.rs	same_file",
            "tests/t.rs	22	helper	tests/t.rs	same_file",
            "tests/t.rs	25	helper	tests/t.rs	same_file",
            "tests/t.rs	28	create	tests/t.rs	receiver_type",
        ],
        "{rules:?}"
    );
}

#[test]
fn a_macro_the_project_does_not_define_or_without_a_closure_makes_no_function() {
    let src = format!(
        "{TEST_MACRO}macro_rules! plain {{
    ($name:ident, $f:expr) => {{
        const $name: u32 = 0;
    }};
}}
pub struct Dir;
impl Dir {{
    pub fn create(&self) {{}}
}}
fn helper() {{}}
other!(outside, |d: Dir| {{
    d.create();
    helper();
}});
plain!(plain_one, |d: Dir| {{
    helper();
}});
t!(not_a_closure, make);
t!(two, |d: Dir| {{ helper(); }}, 1);
"
    );
    let (docs, rules) = rust_fixture(&[("tests/t.rs", &src)]);
    for name in ["outside", "plain_one", "not_a_closure", "two"] {
        assert_eq!(def_span(&docs[0], name), None, "{name}: {docs:?}");
    }
    // The closure's calls have no caller: the old macro-argument links stay what they were.
    assert!(!rules.iter().any(|l| l.contains("create")), "{rules:?}");
}

#[test]
fn a_test_macro_defined_in_another_file_or_twice_with_other_shapes() {
    let (docs, _) = rust_fixture(&[
        ("tests/macros.rs", TEST_MACRO),
        (
            "tests/a.rs",
            "t!(far, |d: Dir| { run(); });
fn run() {}
",
        ),
    ]);
    let a = docs.iter().find(|d| d.path == "tests/a.rs").unwrap();
    assert_eq!(def_span(a, "far"), Some(([0, 0], true)), "{a:?}");
    // The name `t` is also a macro that is not a test wrapper elsewhere: neither definition is trusted.
    let (docs, _) = rust_fixture(&[
        ("tests/macros.rs", TEST_MACRO),
        (
            "tests/other.rs",
            "macro_rules! t { () => {}; }
",
        ),
        (
            "tests/a.rs",
            "t!(far, |d: Dir| { run(); });
fn run() {}
",
        ),
    ]);
    let a = docs.iter().find(|d| d.path == "tests/a.rs").unwrap();
    assert_eq!(def_span(a, "far"), None, "{a:?}");
}

#[test]
fn tuple_structs_and_enum_variants_are_callees_through_their_type() {
    let (docs, rules) = rust_fixture(&[
        (
            "Cargo.toml",
            "[package]
name = \"demo\"
",
        ),
        (
            "src/lib.rs",
            "pub struct W(u32);
pub enum E {
    A(u8),
    Unit,
    Named { x: u8 },
}
pub struct Error;
pub enum Kind {
    Error(String),
}
fn run() {
    W(1);
    E::A(1);
    Kind::Error(String::new());
    let _ = Error;
}
",
        ),
        (
            "src/user.rs",
            "use crate::{E, Kind};
fn go() {
    E::A(2);
    Kind::Error(String::new());
}
",
        ),
        (
            "src/dep.rs",
            "use dependency::{E, Kind};
use std::io::Error;
fn go() {
    E::A(2);
    Kind::Error(String::new());
    Error::new();
}
",
        ),
    ]);
    let mut got: Vec<&str> = rules.iter().map(String::as_str).collect();
    got.sort();
    // `W(1)` was already a call of the struct; `E::A(1)` reaches the variant, not the unit or struct-like ones, and a
    // variant called `Error` does not make the struct `Error` ambiguous. Types a dependency or `std` provides, under the
    // same names, stay outside the project (src/dep.rs).
    assert_eq!(
        got,
        [
            "src/lib.rs	12	W	src/lib.rs	same_file",
            "src/lib.rs	13	A	src/lib.rs	type_path",
            "src/lib.rs	14	Error	src/lib.rs	type_path",
            "src/user.rs	3	A	src/lib.rs	type_path",
            "src/user.rs	4	Error	src/lib.rs	type_path",
        ],
        "{rules:?}"
    );
    let lib = docs.iter().find(|d| d.path == "src/lib.rs").unwrap();
    let names: Vec<&str> = lib
        .symbols
        .iter()
        .map(|s| s.display_name.as_str())
        .collect();
    assert!(
        names.contains(&"A") && !names.contains(&"Unit") && !names.contains(&"x"),
        "{names:?}"
    );
}

#[test]
fn a_rust_type_from_a_dependency_never_binds_to_a_project_type_of_that_name() {
    // `Wrapper` is defined once in the project (crate `a`); `other` is not a workspace crate, nor is `std`.
    let rules = two_crate_workspace(
        "use other::{Builder, Wrapper};
use std::fmt::Engine;
fn run(b: &Builder, w: &Wrapper, e: &Engine, q: &other::Wrapper) {
    b.build();
    w.wrap();
    e.start();
    q.wrap();
    Wrapper::new();
}
",
    );
    assert!(!rules.iter().any(|l| l.starts_with("b/")), "{rules:?}");
}

#[test]
fn a_rust_import_links_only_when_its_path_names_one_type() {
    let t = tempfile::tempdir().unwrap();
    let w = |p: &str, s: &str| {
        let f = t.path().join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, s).unwrap();
    };
    w(
        "a/Cargo.toml",
        "[package]
name = \"a\"
",
    );
    w(
        "b/Cargo.toml",
        "[package]
name = \"b\"
",
    );
    w(
        "a/src/lib.rs",
        "pub mod x;
pub mod y;
",
    );
    for m in ["x", "y"] {
        w(
            &format!("a/src/{m}.rs"),
            "pub struct Item;
impl Item {
    pub fn go(&self) {}
}
",
        );
    }
    let run = "fn run(i: &Item) {
    i.go();
}
";
    // Two `Item` in the crate and the path stops at the crate root: no link.
    w(
        "b/src/one.rs",
        &format!(
            "use a::Item;
{run}"
        ),
    );
    // The module names one of them.
    w(
        "b/src/two.rs",
        &format!(
            "use a::y::Item;
{run}"
        ),
    );
    // The same name imported from two modules of one file has no single identity.
    w(
        "b/src/three.rs",
        &format!(
            "use a::x::Item;
{run}mod m {{
    use a::y::Item;
}}
"
        ),
    );
    let rules = parse(t.path(), "demo").unwrap().2;
    assert_eq!(
        rules,
        ["b/src/two.rs	3	go	a/src/y.rs	receiver_type"],
        "{rules:?}"
    );
}

#[test]
fn a_rust_alias_does_not_borrow_the_name_of_another_type() {
    // `Builder` here is `a::Wrapper`: it must not link to `a::Builder::build`.
    let rules = two_crate_workspace(
        "use a::Wrapper as Builder;
fn run(b: &Builder) {
    b.build();
}
",
    );
    assert!(!rules.iter().any(|l| l.starts_with("b/")), "{rules:?}");
}

#[test]
fn a_rust_trait_default_method_links_through_the_type_that_implements_it() {
    let t = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(t.path().join("src")).unwrap();
    let src = [
        "use dep::Tr;",                                           // 1
        "pub trait Shape {",                                      // 2
        "    fn area(&self) -> u32;",                             // 3
        "    fn describe(&self) {}",                              // 4
        "    fn label(&self) {}",                                 // 5
        "}",                                                      // 6
        "pub trait Named: Shape {",                               // 7
        "    fn name(&self) {}",                                  // 8
        "}",                                                      // 9
        "pub struct Sq;",                                         // 10
        "impl Shape for Sq {",                                    // 11
        "    fn area(&self) -> u32 { 1 }",                        // 12
        "    fn label(&self) {}",                                 // 13
        "}",                                                      // 14
        "impl Named for Sq {}",                                   // 15
        "pub struct Circle;",                                     // 16
        "impl Shape for Circle {",                                // 17
        "    fn area(&self) -> u32 { 2 }",                        // 18
        "}",                                                      // 19
        "pub struct Other;",                                      // 20
        "impl Tr for Other {}",                                   // 21
        "fn run(s: &Sq, c: &Circle, n: &dyn Named, o: &Other) {", // 22
        "    s.describe();",                                      // 23
        "    s.label();",                                         // 24
        "    c.label();",                                         // 25
        "    s.name();",                                          // 26
        "    n.describe();",                                      // 27
        "    o.describe();",                                      // 28
        "}",                                                      // 29
    ]
    .join(
        "
",
    );
    std::fs::write(t.path().join("src/lib.rs"), src).unwrap();
    let (docs, _, rules) = parse(t.path(), "demo").unwrap();
    let mut links: Vec<(i32, String)> = docs[0]
        .occurrences
        .iter()
        .filter(|o| o.roles == 0 && o.range[0] >= 22)
        .map(|o| {
            let at = o.symbol.rsplit_once('/').unwrap().1;
            (o.range[0] + 1, at.trim_end_matches("().").to_string())
        })
        .collect();
    links.sort();
    // `describe` and `name` are defaults of the traits `Sq` implements (`Named: Shape` for `n`); `Sq`'s own `label` (line
    // 13, 0-based 12) wins over the default `Circle` inherits (line 5); `Other` implements a dependency's trait: no link.
    let want: Vec<(i32, String)> = [
        (23, "describe:3"),
        (24, "label:12"),
        (25, "label:4"),
        (26, "name:7"),
        (27, "describe:3"),
    ]
    .map(|(l, s)| (l, s.to_string()))
    .into();
    assert_eq!(links, want, "{rules:?}");
}

#[test]
fn unresolved_candidates_list_the_nearest_definitions_first() {
    let t = tempfile::tempdir().unwrap();
    let w = |p: &str, s: &str| {
        let f = t.path().join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, s).unwrap();
    };
    // Six crates sort before `z` and define `build`; so do two files of `z`. Cut at five by path, `z` would not show.
    for n in 1..=6 {
        w(
            &format!("a{n}/Cargo.toml"),
            &format!(
                "[package]
name = \"a{n}\"
"
            ),
        );
        w(
            &format!("a{n}/src/lib.rs"),
            "pub fn build() {}
",
        );
    }
    w(
        "z/Cargo.toml",
        "[package]
name = \"z\"
",
    );
    w(
        "z/src/lib.rs",
        "fn build() {}
fn run(x: Foo) {
    x.build();
}
",
    );
    w(
        "z/src/other.rs",
        "pub fn build() {}
",
    );
    let (docs, _, _) = parse(t.path(), "demo").unwrap();
    let doc = docs.iter().find(|d| d.path == "z/src/lib.rs").unwrap();
    let [u] = &doc.unresolved[..] else {
        panic!("{:?}", doc.unresolved.len());
    };
    assert_eq!(
        u.candidates,
        [
            "z/src/lib.rs:1",
            "z/src/other.rs:1",
            "a1/src/lib.rs:1",
            "a2/src/lib.rs:1",
            "a3/src/lib.rs:1"
        ],
    );
}

#[test]
fn receiver_tables_abstain_on_ambiguous_and_external_types_and_follow_custom_returns() {
    let t = tempfile::tempdir().unwrap();
    let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
    w("a.rs", "struct Same; impl Same { fn save(&self) {} }");
    w("b.rs", "struct Same; impl Same { fn other(&self) {} }");
    w(
        "store.rs",
        "struct Store; impl Store { fn save(&self) {} fn clone(&self) -> Other { todo!() } } struct Other; impl Other { fn save(&self) {} }",
    );
    w(
        "caller.rs",
        "use dependency::Store; fn f(s: &Store, x: &Same) { s.save(); x.save(); } fn g(s: &dependency::Other) { s.save(); }",
    );
    w("custom.rs", "fn f(s: &Store) { s.clone().save(); }");
    w(
        "unknown.rs",
        "struct Unknown; impl Unknown { fn save(&self) {} } fn f(s: &Unknown) { s.borrow().save(); }",
    );
    let (_, _, rules) = parse(t.path(), "fixture").unwrap();
    let typed: Vec<_> = rules
        .iter()
        .filter(|r| r.ends_with("receiver_type"))
        .collect();
    assert_eq!(typed.len(), 2, "{rules:?}");
    assert!(
        typed
            .iter()
            .any(|r| r.starts_with("custom.rs\t1\tsave\tstore.rs")),
        "{rules:?}"
    );
    assert!(
        typed
            .iter()
            .any(|r| r.starts_with("custom.rs\t1\tclone\tstore.rs")),
        "{rules:?}"
    );
}

#[test]
fn ignore_walker_honors_gitignore_skips_build_dirs_and_sorts() {
    let t = tempfile::tempdir().unwrap();
    std::fs::write(t.path().join(".gitignore"), "ignored_dir/\n*.gen.rs\n").unwrap();
    std::fs::create_dir_all(t.path().join("src")).unwrap();
    std::fs::create_dir_all(t.path().join("ignored_dir")).unwrap();
    std::fs::create_dir_all(t.path().join("target")).unwrap();
    std::fs::create_dir_all(t.path().join(".hidden_cache")).unwrap();
    std::fs::write(t.path().join("src/b.rs"), "fn b() {}").unwrap();
    std::fs::write(t.path().join("src/a.rs"), "fn a() {}").unwrap();
    std::fs::write(t.path().join("src/out.gen.rs"), "fn g() {}").unwrap();
    std::fs::write(t.path().join("ignored_dir/x.rs"), "fn x() {}").unwrap();
    std::fs::write(t.path().join("target/t.rs"), "fn t() {}").unwrap();
    std::fs::write(t.path().join(".hidden_cache/h.rs"), "fn h() {}").unwrap();

    let files = walk_candidates(t.path());
    assert_eq!(files, vec![".gitignore", "src/a.rs", "src/b.rs"]);
}

#[test]
fn strip_jsonc_removes_comments_and_trailing_commas_safely() {
    let raw = "\u{feff}{\n  // line comment with \"quotes\"\n  \"url\": \"https://example.com/a//b/*c*/\", /* block\n  comment */\n  \"arr\": [1, 2, ],\n  \"escaped\": \"a\\\"b, }\",\n  \"compilerOptions\": {\n    \"baseUrl\": \".\",\n    \"paths\": { \"@/*\": [\"src/*\", ], },\n  },\n}\n";
    let cleaned = strip_jsonc(raw);
    let v: serde_json::Value = serde_json::from_str(&cleaned).expect(&cleaned);
    assert_eq!(v["url"], "https://example.com/a//b/*c*/");
    assert_eq!(v["arr"], serde_json::json!([1, 2]));
    assert_eq!(v["escaped"], "a\"b, }");
    assert_eq!(v["compilerOptions"]["paths"]["@/*"][0], "src/*");
}

#[test]
fn tsconfig_and_jsconfig_path_aliases_resolve_local_imports() {
    let t = tempfile::tempdir().unwrap();
    let w = |p: &str, s: &str| {
        let f = t.path().join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, s).unwrap();
    };
    w(
        "tsconfig.base.json",
        "// shared base\n{\n  \"compilerOptions\": {\n    \"baseUrl\": \".\",\n    \"paths\": {\n      \"@shared/*\": [\"shared/*\", ],\n      \"@utils\": [\"src/utils/index.ts\"],\n    },\n  },\n}\n",
    );
    w(
        "tsconfig.json",
        "{\n  \"extends\": \"./tsconfig.base.json\",\n  \"compilerOptions\": {\n    /* local aliases */\n    \"baseUrl\": \".\",\n    \"paths\": {\n      \"@/*\": [\"src/*\"],\n      \"@shared/*\": [\"shared/*\"],\n      \"@utils\": [\"src/utils/index.ts\"],\n    },\n  },\n}\n",
    );
    w(
        "src/lib/math.ts",
        "export function add(a: number, b: number): number { return a + b; }\n",
    );
    w(
        "src/utils/index.ts",
        "export function fmt(n: number): string { return String(n); }\n",
    );
    w(
        "shared/core.ts",
        "export function ping(): number { return 1; }\n",
    );
    w(
        "src/app.ts",
        "import { add } from '@/lib/math';\nimport { fmt } from '@utils';\nimport { ping } from '@shared/core.js';\nimport { ext } from '@scope/real-pkg';\nimport { helper } from 'src/lib/helper';\nexport function run() { return fmt(add(ping(), helper())) + ext(); }\n",
    );
    w(
        "src/lib/helper.ts",
        "export function helper() { return 2; }\n",
    );

    // Nested subproject using jsconfig.json with its own baseUrl + paths.
    w(
        "apps/web/jsconfig.json",
        "{ \"compilerOptions\": { \"baseUrl\": \".\", \"paths\": { \"~/*\": [\"lib/*\"] } } }",
    );
    w(
        "apps/web/lib/greet.js",
        "export function greet() { return 'hi'; }\n",
    );
    w(
        "apps/web/pages/home.js",
        "import { greet } from '~/greet';\nexport function page() { return greet(); }\n",
    );

    // Nested subproject inheriting paths via `extends`.
    w(
        "apps/inherited/tsconfig.json",
        "{ \"extends\": \"../../tsconfig.base.json\" }\n",
    );
    w(
        "apps/inherited/index.ts",
        "import { ping } from '@shared/core';\nexport function runInherited() { return ping(); }\n",
    );

    let (docs, _, rules) = parse(t.path(), "demo").unwrap();
    let mut got: Vec<&str> = rules.iter().map(String::as_str).collect();
    got.sort();
    assert_eq!(
        got,
        [
            "apps/inherited/index.ts\t2\tping\tshared/core.ts\timport",
            "apps/web/pages/home.js\t2\tgreet\tapps/web/lib/greet.js\timport",
            "src/app.ts\t6\tadd\tsrc/lib/math.ts\timport",
            "src/app.ts\t6\tfmt\tsrc/utils/index.ts\timport",
            "src/app.ts\t6\thelper\tsrc/lib/helper.ts\timport",
            "src/app.ts\t6\tping\tshared/core.ts\timport",
        ],
        "{rules:?}"
    );

    // External scoped npm package stays in outside occurrences, while resolved aliases do not.
    let app_doc = docs.iter().find(|d| d.path == "src/app.ts").unwrap();
    let outside_syms: Vec<&str> = app_doc
        .occurrences
        .iter()
        .filter(|o| o.symbol.starts_with("treesitter pkg "))
        .map(|o| o.symbol.as_str())
        .collect();
    assert_eq!(outside_syms, ["treesitter pkg @scope/real-pkg . ext."]);

    let counts = import_counts(t.path());
    assert!(
        counts
            .iter()
            .any(|((l, p), _)| *l == "javascript" && p == "@scope/real-pkg"),
        "{counts:?}"
    );
    assert!(
        !counts.iter().any(|((_, p), _)| p.starts_with("@shared")),
        "{counts:?}"
    );
}

#[test]
fn rust_test_definitions_mark_test_role_without_false_positives() {
    let t = tempfile::tempdir().unwrap();
    let w = |p: &str, s: &str| {
        let f = t.path().join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, s).unwrap();
    };
    w(
        "src/lib.rs",
        r#"pub fn prod_top() {}
#[cfg(not(test))]
pub fn prod_not_test() {}
#[cfg(any(test, feature = "bench"))]
pub fn prod_any_test() {}
#[cfg_attr(test, allow(dead_code))]
pub fn prod_cfg_attr() {}
#[cfg(feature = "test")]
pub fn prod_feature_test() {}
#[test]
fn unit_top() {}
#[tokio::test(flavor = "multi_thread")]
async fn async_unit() {}
#[cfg(test)]
fn cfg_test_helper() {}
#[cfg(test)]
mod tests {
    fn in_tests_mod() {}
}
#[cfg(all(unix, test))]
mod custom_suite {
    fn in_custom_suite() {}
}
"#,
    );
    w(
        "src/inner_test.rs",
        "#![cfg(test)]\nfn inner_attr_helper() {}\n",
    );

    let (docs, _, _) = parse(t.path(), "demo").unwrap();
    let mut marked: Vec<(String, String, bool)> = docs
        .iter()
        .flat_map(|d| {
            d.occurrences
                .iter()
                .filter(|o| o.roles & DEFINITION != 0 && o.symbol.ends_with("()."))
                .filter_map(|o| {
                    let name = d
                        .symbols
                        .iter()
                        .find(|s| s.symbol == o.symbol)?
                        .display_name
                        .clone();
                    Some((d.path.clone(), name, o.roles & TEST != 0))
                })
        })
        .collect();
    marked.sort();
    assert_eq!(
        marked,
        [
            ("src/inner_test.rs".into(), "inner_attr_helper".into(), true),
            ("src/lib.rs".into(), "async_unit".into(), true),
            ("src/lib.rs".into(), "cfg_test_helper".into(), true),
            ("src/lib.rs".into(), "in_custom_suite".into(), true),
            ("src/lib.rs".into(), "in_tests_mod".into(), true),
            ("src/lib.rs".into(), "prod_any_test".into(), false),
            ("src/lib.rs".into(), "prod_cfg_attr".into(), false),
            ("src/lib.rs".into(), "prod_feature_test".into(), false),
            ("src/lib.rs".into(), "prod_not_test".into(), false),
            ("src/lib.rs".into(), "prod_top".into(), false),
            ("src/lib.rs".into(), "unit_top".into(), true),
        ],
        "{marked:?}"
    );
}

#[test]
fn generic_arg_rejects_close_before_open_without_panicking() {
    for t in [">::Box<", ">::Result<", "><", ">", "<", "Box<", "Box>"] {
        assert_eq!(generic_arg(t), None, "{t:?}");
        assert_eq!(unwrap_ty(&t.replace("Box", "Option")), None, "{t:?}");
        let _ = head(t); // must not panic
    }
    assert_eq!(head(">::Box<"), "Box");
    assert_eq!(generic_arg("Result<Store, E>"), Some("Store"));
    assert_eq!(head("Box<Arc<Store>>"), "Store");
}

#[test]
fn cfg_expr_depth_is_bounded_and_fails_closed() {
    let nest = |n: usize| format!("{}test{}", "all(".repeat(n), ")".repeat(n));
    assert!(cfg_expr_requires_test(&nest(1)));
    assert!(cfg_expr_requires_test(&nest(MAX_CFG_DEPTH)));
    assert!(!cfg_expr_requires_test(&nest(MAX_CFG_DEPTH + 1)));
    // Deep enough to overflow the thread stack if recursion were unbounded.
    assert!(!cfg_expr_requires_test(&nest(100_000)));
}

#[test]
fn deeply_nested_cfg_attribute_does_not_overflow_the_index() {
    let t = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(t.path().join("src")).unwrap();
    let n = 20_000;
    std::fs::write(
        t.path().join("src/lib.rs"),
        format!(
            "#[cfg({}test{})]\nfn deep() {{}}\n",
            "all(".repeat(n),
            ")".repeat(n)
        ),
    )
    .unwrap();
    assert!(parse(t.path(), "demo").is_ok());
}

#[test]
fn git_listed_and_parse_reject_symlinks_and_reparse_points() {
    let t = tempfile::tempdir().unwrap();
    let outside = t.path().join("outside");
    let repo = t.path().join("repo");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(
        outside.join("secret.rs"),
        "use leaked_dep::Client;\npub fn leaked_outside_secret() {}\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("src/ok.rs"),
        "use safe_dep::Thing;\npub fn safe_local_fn() {}\n",
    )
    .unwrap();

    let init = footnote_core::git_command(&repo)
        .unwrap()
        .arg("init")
        .output();
    assert!(init.is_ok_and(|o| o.status.success()), "git init failed");
    let _ = footnote_core::git_command(&repo)
        .unwrap()
        .args(["add", "src/ok.rs"])
        .output();

    // Directory junction (works unprivileged on Windows) or directory symlink (Unix)
    // plus file symlink when supported by the host OS.
    let linked_dir = repo.join("src").join("linked_dir");
    let linked_dir_ok = {
        #[cfg(windows)]
        {
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&linked_dir)
                .arg(&outside)
                .output()
                .is_ok_and(|o| o.status.success())
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, &linked_dir).is_ok()
        }
    };
    assert!(linked_dir_ok, "creating linked directory failed");

    let linked_file = repo.join("src").join("leak.rs");
    let file_linked = {
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(outside.join("secret.rs"), &linked_file).is_ok()
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("secret.rs"), &linked_file).is_ok()
        }
    };
    if file_linked {
        let _ = footnote_core::git_command(&repo)
            .unwrap()
            .args(["add", "src/leak.rs"])
            .output();
    }

    let found = listed(&repo);
    assert_eq!(found, vec!["src/ok.rs"], "listed leaked links: {found:?}");

    let (docs, _, _) = parse(&repo, "demo").unwrap();
    let doc_paths: Vec<&str> = docs.iter().map(|d| d.path.as_str()).collect();
    assert_eq!(doc_paths, vec!["src/ok.rs"]);
    assert!(
        !docs
            .iter()
            .flat_map(|d| d.symbols.iter())
            .any(|s| s.display_name == "leaked_outside_secret")
    );

    let pkgs: Vec<String> = import_counts(&repo)
        .into_iter()
        .map(|((_, p), _)| p)
        .collect();
    assert!(pkgs.contains(&"safe_dep".to_string()), "{pkgs:?}");
    assert!(!pkgs.contains(&"leaked_dep".to_string()), "{pkgs:?}");

    #[cfg(windows)]
    let _ = std::fs::remove_dir(&linked_dir);
}

/// Write `files` under a temp dir and parse it: the symbol names per file and the links (`file line name target rule`).
fn c_project(files: &[(&str, &str)]) -> (Vec<(String, Vec<String>)>, Vec<String>) {
    let t = tempfile::tempdir().unwrap();
    for (p, s) in files {
        let at = t.path().join(p);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, s).unwrap();
    }
    let (docs, _, mut rules) = parse(t.path(), "demo").unwrap();
    rules.sort();
    let syms = docs
        .into_iter()
        .map(|d| {
            (
                d.path,
                d.symbols.into_iter().map(|s| s.display_name).collect(),
            )
        })
        .collect();
    (syms, rules)
}

#[test]
fn c_bare_calls_link_by_scope_and_abstain_when_unsure() {
    let (_, rules) = c_project(&[
        (
            "util.h",
            "static inline int twice(int x) { return x * 2; }\nint shared(int x);\n",
        ),
        (
            "a.c",
            "#include \"util.h\"
static int local(int x) { return x; }
int shared(int x) { return local(x) + twice(x); }
int clash(int x) { return x; }
",
        ),
        (
            "c.c",
            "int third(int x) { return clash(x); }
",
        ),
        (
            "b.c",
            "#include \"util.h\"
static int local(int x) { return x + 1; }
int clash(int x) { return x + 2; }
int use(int x, int (*local_cb)(int)) {
    int unseen = 0;
    return local(x) + shared(x) + twice(x) + clash(x) + local_cb(x) + printf(\"%d\", unseen);
}
",
        ),
    ]);
    assert_eq!(
        rules,
        [
            "a.c\t3\tlocal\ta.c\tsame_file",
            "a.c\t3\ttwice\tutil.h\tincluded",
            "b.c\t6\tclash\tb.c\tsame_file",
            "b.c\t6\tlocal\tb.c\tsame_file",
            "b.c\t6\tshared\ta.c\texternal",
            "b.c\t6\ttwice\tutil.h\tincluded",
            // The prototype in the header is a reference from the header, to the one definition.
            "util.h\t2\tshared\ta.c\texternal",
        ],
        "{rules:?}"
    ); // `clash` is defined twice and `third` sees neither, `local_cb` is a parameter, `printf` is outside the project
}

#[test]
fn c_function_like_macros_are_definitions_and_lose_to_functions() {
    let (syms, rules) = c_project(&[
        (
            "m.h",
            "#define CHECK(x) ((x) ? 0 : fail())
#define both(x) ((x) + 1)
int fail(void);
",
        ),
        (
            "m.c",
            "#include \"m.h\"
int both(int x) { return x; }
int fail(void) { return 1; }
int run(int v) { return CHECK(v) + both(v); }
",
        ),
    ]);
    let m = syms.iter().find(|s| s.0 == "m.h").unwrap();
    assert_eq!(m.1, ["CHECK", "both"], "{syms:?}");
    assert!(
        rules.contains(&"m.c\t4\tCHECK\tm.h\tmacro_included".to_string()),
        "{rules:?}"
    );
    assert!(
        rules.contains(&"m.c\t4\tboth\tm.c\tsame_file".to_string()),
        "{rules:?}"
    );
}

#[test]
fn c_definitions_survive_macros_in_the_head_and_unreadable_bodies() {
    let (syms, rules) = c_project(&[(
        "z.c",
        "int ZEXPORT inflateEnd(z_streamp strm) { return helper(strm); }
LUA_API int (lua_gettop) (lua_State *L) { return helper(L); }
char *(*pick(int n))(int) { return helper_fn; }
int ZEXPORT broken(int x) {
    switch (x) {
        if (x) {
            helper(x);
        }
        else
    } while (--x);
    }
    Note: not C at all
}
int ZEXPORT after(int y) {
    if (y) {
        return helper(y);
    }
    else if (y > 1) {
        return 2;
    }
    return 0;
}
int helper(int h) { return h; }
",
    )]);
    let names = &syms[0].1;
    for want in [
        "inflateEnd",
        "lua_gettop",
        "pick",
        "broken",
        "after",
        "helper",
    ] {
        assert!(names.contains(&want.to_string()), "{want} in {names:?}");
    }
    assert!(!names.iter().any(|n| n == "if" || n == "else"), "{names:?}");
    // `after` follows the unreadable body, and the call inside it still has a caller to be linked from.
    assert!(
        rules.iter().any(|r| r.starts_with("z.c\t16\thelper\tz.c")),
        "{rules:?}"
    );
}

#[test]
fn c_function_pointer_members_are_call_targets() {
    let (syms, rules) = c_project(&[
        (
            "s.h",
            "typedef void *(*alloc_fn)(void *ud, unsigned n);
struct ops {
    int (*read)(struct ops *self, char *buf);
    alloc_fn alloc;
    int (*dup)(int);
    int name;
};
struct other { int (*dup)(int); };
",
        ),
        (
            "s.c",
            "#include \"s.h\"
int run(struct ops *o, char *b) {
    o->alloc(0, 4);
    o->dup(1);
    return o->read(o, b);
}
",
        ),
    ]);
    let h = syms.iter().find(|s| s.0 == "s.h").unwrap();
    for want in ["read", "alloc", "dup"] {
        assert!(h.1.contains(&want.to_string()), "{want} in {:?}", h.1);
    }
    assert!(!h.1.contains(&"name".to_string()), "{:?}", h.1);
    // `dup` is a member of two structs, so it is not decided.
    assert_eq!(
        rules,
        [
            "s.c\t3\talloc\ts.h\tfn_pointer_member",
            "s.c\t5\tread\ts.h\tfn_pointer_member"
        ],
        "{rules:?}"
    );
}

/// The links of a C++ project, including declaration references.
fn cpp_links(files: &[(&str, &str)]) -> Vec<String> {
    c_project(files).1
}

fn has(rules: &[String], want: &str) -> bool {
    rules.iter().any(|r| r == want)
}

#[test]
fn cpp_header_language_follows_its_folder_then_the_project() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let (syms, _) = c_project(&[
        ("lib/api.h", "int api(void);\nint api(void) { return 1; }\n"),
        ("lib/api.c", "int api2(void) { return 1; }\n"),
        ("cxx/api.h", "class A { public: int f(); };\n"),
        ("cxx/a.cpp", "int main() { return 0; }\n"),
        (
            "include/b.h",
            "class B { public: int g() { return 1; } };\n",
        ),
        ("b.cc", "int b() { return 0; }\n"),
    ]);
    let names = |p: &str| -> Vec<String> {
        syms.iter()
            .find(|s| s.0 == p)
            .map(|s| s.1.clone())
            .unwrap_or_default()
    };
    // `lib` holds a C source: its header is C (a function `api` and no class); `cxx` holds C++: a class `A`.
    assert_eq!(names("lib/api.h"), ["api"], "{syms:?}");
    assert!(names("cxx/api.h").contains(&"A".to_string()), "{syms:?}");
    // `include` has no source of its own, and the project has more C++ sources than C: C++, so `B` is a class.
    assert!(names("include/b.h").contains(&"B".to_string()), "{syms:?}");
}

#[test]
fn cpp_member_calls_follow_the_declared_type_of_the_receiver() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let rules = cpp_links(&[
        (
            "a.h",
            "class Cache { public: void put(int k) { (void)k; } void drop(); };\n\
                 class Store {\n public:\n  void save(int x);\n  int load() const;\n  Cache cache_;\n  Cache* ptr_;\n};\n",
        ),
        (
            "a.cpp",
            "#include \"a.h\"\n\
                 void Store::save(int x) { cache_.put(x); ptr_->put(x); load(); this->load(); }\n\
                 int Store::load() const { return 1; }\n\
                 void run(Store& s, Store* p) {\n  s.save(1);\n  p->load();\n  Store t;\n  t.save(2);\n  auto n = new Store();\n  n->save(3);\n  auto m = n;\n  m->load();\n  s.cache_.drop();\n}\n",
        ),
    ]);
    // A field, a pointer field, an implicit `this`, an explicit one.
    assert!(
        has(&rules, "a.cpp\t2\tput\ta.h\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        has(&rules, "a.cpp\t2\tload\ta.cpp\tthis_method"),
        "{rules:?}"
    );
    // A parameter, a pointer parameter, a local, `auto` from `new`, `auto` from a local, a chain through a field.
    assert!(
        has(&rules, "a.cpp\t5\tsave\ta.cpp\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        has(&rules, "a.cpp\t6\tload\ta.cpp\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        has(&rules, "a.cpp\t8\tsave\ta.cpp\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        has(&rules, "a.cpp\t10\tsave\ta.cpp\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        has(&rules, "a.cpp\t12\tload\ta.cpp\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        has(&rules, "a.cpp\t13\tdrop\ta.h\treceiver_type"),
        "{rules:?}"
    );
}

#[test]
fn cpp_a_header_declaration_is_a_reference_to_the_one_definition() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let rules = cpp_links(&[
        (
            "a.h",
            "class A {\n public:\n  void f(int x);\n  void f(const char* s);\n  void g();\n};\nvoid free_fn(int);\n",
        ),
        (
            "a.cpp",
            "#include \"a.h\"\nvoid A::f(int x) {}\nvoid A::f(const char* s) {}\nvoid free_fn(int) {}\n",
        ),
    ]);
    // Each declaration points at the definition of its own overload; `g` has none and does not self-loop.
    assert!(has(&rules, "a.h\t3\tf\ta.cpp\tdeclaration"), "{rules:?}");
    assert!(has(&rules, "a.h\t4\tf\ta.cpp\tdeclaration"), "{rules:?}");
    assert!(
        !rules.iter().any(|r| r.starts_with("a.h\t5\tg\t")),
        "{rules:?}"
    );
    assert!(
        has(&rules, "a.h\t7\tfree_fn\ta.cpp\tdeclaration"),
        "{rules:?}"
    );
}

#[test]
fn cpp_overloads_narrow_by_arity_and_constness_and_abstain_otherwise() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let rules = cpp_links(&[(
        "a.cpp",
        "class A {\n public:\n  int get(int a) { return a; }\n  int get(int a, int b) { return a + b; }\n  int pick() { return 1; }\n  int pick() const { return 2; }\n  void put(int a) {}\n  void put(char* a) {}\n};\n\
             void run(A& m, const A& c) {\n  m.get(1);\n  m.get(1, 2);\n  m.pick();\n  c.pick();\n  m.put(1);\n  m.put(x);\n}\n",
    )]);
    assert!(
        has(&rules, "a.cpp\t11\tget\ta.cpp\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        has(&rules, "a.cpp\t12\tget\ta.cpp\treceiver_type"),
        "{rules:?}"
    );
    // Same arity and constness the receiver decides: the mutable one for `m`, the `const` one for `c`.
    assert!(
        has(&rules, "a.cpp\t13\tpick\ta.cpp\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        has(&rules, "a.cpp\t14\tpick\ta.cpp\treceiver_type"),
        "{rules:?}"
    );
    // Argument type disambiguates `m.put(1)` to `put(int)`; untyped `m.put(x)` abstains.
    assert!(
        has(&rules, "a.cpp\t15\tput\ta.cpp\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        !rules.iter().any(|r| r.starts_with("a.cpp\t16\tput")),
        "{rules:?}"
    );
}

#[test]
fn cpp_same_named_classes_in_different_namespaces_keep_bases_and_fields() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let rules = cpp_links(&[(
        "a.cpp",
        "namespace a {\nclass BaseA { public: void base_fn() {} };\nclass PartA { public: void part_fn() {} };\nclass Foo : public BaseA {\n public:\n  PartA p_;\n  void run() { base_fn(); p_.part_fn(); }\n};\n}\n\
         namespace b {\nclass BaseB { public: void base_fn() {} };\nclass PartB { public: void part_fn() {} };\nclass Foo : public BaseB {\n public:\n  PartB p_;\n  void run() { base_fn(); p_.part_fn(); }\n};\n}\n",
    )]);
    assert!(
        has(&rules, "a.cpp\t7\tbase_fn\ta.cpp\tthis_method"),
        "{rules:?}"
    );
    assert!(
        has(&rules, "a.cpp\t7\tpart_fn\ta.cpp\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        has(&rules, "a.cpp\t16\tbase_fn\ta.cpp\tthis_method"),
        "{rules:?}"
    );
    assert!(
        has(&rules, "a.cpp\t16\tpart_fn\ta.cpp\treceiver_type"),
        "{rules:?}"
    );
}

#[test]
fn cpp_qualified_calls_namespaces_and_templates() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let rules = cpp_links(&[(
        "a.cpp",
        "namespace util { int twice(int x) { return 2 * x; } }\n\
             template <typename T> T mk(T v) { return v; }\n\
             class K { public: static int make() { return 1; } };\n\
             int sort(int);\n\
             void run() {\n  util::twice(1);\n  K::make();\n  mk<int>(3);\n  std::sort(1);\n  std::min(1, 2);\n}\n",
    )]);
    assert!(
        has(&rules, "a.cpp\t6\ttwice\ta.cpp\tsame_file"),
        "{rules:?}"
    );
    assert!(
        has(&rules, "a.cpp\t7\tmake\ta.cpp\tclass_path"),
        "{rules:?}"
    );
    // `f<T>(x)` is a call to `f`.
    assert!(has(&rules, "a.cpp\t8\tmk\ta.cpp\tsame_file"), "{rules:?}");
    // `std::sort` is not the project's `sort`.
    assert!(
        !rules.iter().any(|r| r.starts_with("a.cpp\t9\t")),
        "{rules:?}"
    );
}

#[test]
fn cpp_constructors_and_initialisers_reach_the_class_and_its_fields() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let rules = cpp_links(&[(
        "a.cpp",
        "class Base { public: Base(int x) {} };\n\
             class Part { public: Part() {} };\n\
             class D : public Base {\n public:\n  D(int x) : Base(x), part_(), n_(x) {}\n  Part part_;\n  int n_;\n};\n\
             void run() {\n  D a(1);\n  D* b = new D(2);\n  Part p = Part();\n}\n",
    )]);
    assert!(has(&rules, "a.cpp\t5\tBase\ta.cpp\tclass"), "{rules:?}");
    assert!(
        has(&rules, "a.cpp\t5\tpart_\ta.cpp\tfield_init"),
        "{rules:?}"
    );
    assert!(has(&rules, "a.cpp\t5\tn_\ta.cpp\tfield_init"), "{rules:?}");
    assert!(has(&rules, "a.cpp\t10\tD\ta.cpp\tclass"), "{rules:?}");
    assert!(has(&rules, "a.cpp\t11\tD\ta.cpp\tclass"), "{rules:?}");
    assert!(has(&rules, "a.cpp\t12\tPart\ta.cpp\tclass"), "{rules:?}");
}

#[test]
fn cpp_virtual_calls_land_on_the_declaration_the_type_shows() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let rules = cpp_links(&[(
        "a.cpp",
        "class Shape { public: virtual int area() const = 0; int twice() const { return area() * 2; } };\n\
             class Sq : public Shape { public: int area() const override { return 4; } };\n\
             int run(Shape* s, Sq q) {\n  q.twice();\n  return s->area();\n}\n",
    )]);
    // Through a `Shape*` the call reaches `Shape::area`; `Sq` inherits `twice`.
    assert!(
        has(&rules, "a.cpp\t5\tarea\ta.cpp\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        has(&rules, "a.cpp\t4\ttwice\ta.cpp\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        has(&rules, "a.cpp\t1\tarea\ta.cpp\tthis_method"),
        "{rules:?}"
    );
}

#[test]
fn cpp_same_named_classes_are_told_apart_by_nesting() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let rules = cpp_links(&[(
        "a.cpp",
        "class Iterator { public: bool Valid() const { return true; } };\n\
             class List {\n public:\n  class Iterator { public: bool Valid() const { return false; } };\n  bool ok(Iterator& i) { return i.Valid(); }\n};\n\
             bool top(Iterator& i) { return i.Valid(); }\n",
    )]);
    // Inside `List` the name is the nested class, outside it is the top-level one.
    assert!(
        has(&rules, "a.cpp\t5\tValid\ta.cpp\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        has(&rules, "a.cpp\t7\tValid\ta.cpp\treceiver_type"),
        "{rules:?}"
    );
    assert_eq!(
        rules.iter().filter(|r| r.contains("\tValid\t")).count(),
        2,
        "{rules:?}"
    );
}

#[test]
fn cpp_a_receiver_of_unknown_type_links_only_a_method_the_project_has_once() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let rules = cpp_links(&[(
        "a.cpp",
        "class A { public: int solo() { return 1; } int size() { return 1; } };\n\
             class B { public: int size() { return 2; } };\n\
             int run(std::vector<A>& items, std::vector<int>& v) {\n  items[0].solo();\n  items[0].size();\n  return v.size();\n}\n",
    )]);
    assert!(
        has(&rules, "a.cpp\t4\tsolo\ta.cpp\tunique_method"),
        "{rules:?}"
    );
    // `size` is defined by two classes, and `v` is a standard container: no link.
    assert!(!rules.iter().any(|r| r.contains("\tsize\t")), "{rules:?}");
}

#[test]
fn cpp_export_and_annotation_macros_and_asserts_do_not_hide_code() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let rules = cpp_links(&[
        ("main.cpp", "int main() { return 0; }\n"),
        (
            "a.h",
            "class API_EXPORT Widget {\n public:\n  void draw();\n  void lock() EXCLUSIVE_LOCKS_REQUIRED(mu_);\n  int n_ GUARDED_BY(mu_);\n};\n\
             void use(Widget& w) {\n  assert(w.draw());\n  TOOL_ASSERT(w.draw());\n  w.draw();\n}\n",
        ),
    ]);
    assert!(
        has(&rules, "a.h\t10\tdraw\ta.h\treceiver_type"),
        "{rules:?}"
    );
    // `lock` is a method (not a call to the macro) and the calls in an assert are not links.
    assert!(
        !rules
            .iter()
            .any(|r| r.contains("GUARDED_BY") || r.contains("EXCLUSIVE")),
        "{rules:?}"
    );
    assert!(
        !rules
            .iter()
            .any(|r| r.starts_with("a.h\t8\t") || r.starts_with("a.h\t9\t")),
        "{rules:?}"
    );
}

#[test]
fn cpp_namespaces_inline_using_and_std_filtering() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let rules = cpp_links(&[
        (
            "lib.h",
            "namespace lib {\ninline namespace v2 {\nnamespace detail {\nvoid write_it(int x) {}\n}\nvoid format_it(int x) {}\n}\n}\nclass string {};\n",
        ),
        (
            "main.cpp",
            "#include \"lib.h\"\nnamespace lib { namespace detail { void local_helper() {} } }\nvoid format_it(int x) {}\nvoid run() {\n  lib::detail::write_it(1);\n  lib::format_it(2);\n  std::string s;\n  using lib::detail::write_it;\n  write_it(3);\n}\n",
        ),
    ]);
    // `lib::detail::write_it` strips `inline namespace v2`.
    assert!(
        has(&rules, "main.cpp\t5\twrite_it\tlib.h\texternal"),
        "{rules:?}"
    );
    // `lib::format_it` does NOT match the global `format_it` in `main.cpp`.
    assert!(
        has(&rules, "main.cpp\t6\tformat_it\tlib.h\texternal"),
        "{rules:?}"
    );
    // `std::string` never links to the project's `class string`.
    assert!(!rules.iter().any(|r| r.contains("\tstring\t")), "{rules:?}");
    // `using lib::detail::write_it;` resolves bare `write_it(3)`.
    assert!(
        has(&rules, "main.cpp\t9\twrite_it\tlib.h\texternal"),
        "{rules:?}"
    );
}

#[test]
fn cpp_type_aliases_trailing_returns_and_brace_init() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let rules = cpp_links(&[
        (
            "a.h",
            "LIB_BEGIN_EXPORT\ntemplate <typename C>\nclass basic_buf {\n public:\n  int size() const { return 0; }\n};\nusing buf = basic_buf<char>;\nauto make_buf() -> buf { return buf{}; }\nLIB_END_EXPORT\n",
        ),
        (
            "a.cpp",
            "#include \"a.h\"\nvoid use() {\n  buf b{1};\n  b.size();\n  auto b2 = make_buf();\n  b2.size();\n}\n",
        ),
    ]);
    assert!(
        has(&rules, "a.cpp\t4\tsize\ta.h\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        has(&rules, "a.cpp\t6\tsize\ta.h\treceiver_type"),
        "{rules:?}"
    );
}

#[test]
fn cpp_template_overload_sets_narrow_by_include_and_namespace() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let rules = cpp_links(&[
        (
            "core.h",
            "namespace detail {\ntemplate <typename T> void write_val(T v) {}\ntemplate <typename T> void write_val(const T* v) {}\n}\n",
        ),
        (
            "test/other_test.cc",
            "namespace detail {\nvoid write_val(int v) {}\n}\n",
        ),
        (
            "user.cpp",
            "#include \"core.h\"\nvoid run() { detail::write_val(1); }\n",
        ),
    ]);
    assert!(
        has(&rules, "user.cpp\t2\twrite_val\tcore.h\texternal"),
        "{rules:?}"
    );
    assert!(
        !rules.iter().any(|r| r.contains("other_test.cc")),
        "{rules:?}"
    );
}

#[test]
fn cpp_dependent_lookup_keeps_only_visible_overload_signatures() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let rules = cpp_links(&[
        (
            "op.hpp",
            "namespace ops {\ntemplate<class T> void send(T) {}\ntemplate<class T> void send(T*) {}\n}\n",
        ),
        (
            "hidden.hpp",
            "namespace ops { template<class T> void send(T&) {} }\n",
        ),
        (
            "send.cpp",
            "#include \"op.hpp\"\ntemplate<class T> void relay(T x) { ops::send(x); }\nvoid concrete(int x) { ops::send(x); }\n",
        ),
    ]);
    assert_eq!(
        rules
            .iter()
            .filter(|r| r.as_str() == "send.cpp\t2\tsend\top.hpp\ttemplate_overload")
            .count(),
        2,
        "{rules:?}"
    );
    assert!(
        !rules
            .iter()
            .any(|r| r.contains("hidden.hpp") || r.starts_with("send.cpp\t3\tsend\t")),
        "{rules:?}"
    );
}

#[test]
fn cpp_nested_macro_assignment_follows_visible_wrappers_only() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let rules = cpp_links(&[
        (
            "log.hpp",
            "struct Log { void operator=(int) const; };\n#define LOG_IMPL(v) Log() = (v)\n#define LOG_CALL(cb,v) cb(v)\n#define LOG_VALUE(v) LOG_CALL(LOG_IMPL,v)\n#define LOOP(v) LOOP(v)\n",
        ),
        ("hidden.hpp", "#define HIDDEN(v) Log() = (v)\n"),
        (
            "log.cpp",
            "#include \"log.hpp\"\nvoid Log::operator=(int) const {}\nvoid run() { LOG_VALUE(42); LOOP(1); HIDDEN(2); }\n",
        ),
    ]);
    assert!(
        has(&rules, "log.cpp\t3\tLOG_VALUE\tlog.cpp\tmacro_operator"),
        "{rules:?}"
    );
    assert!(
        !rules
            .iter()
            .any(|r| r.contains("\tLOOP\t") || r.contains("\tHIDDEN\t")),
        "{rules:?}"
    );
}

#[test]
fn cpp_no_plugin_keeps_c_and_skips_cpp() {
    if cpp_plugin::language().is_some() {
        test_skip::skip_when_present("lang-cpp plugin is loaded");
        return;
    }
    let (syms, _) = c_project(&[
        ("a.cpp", "void cpp_fn() {}"),
        ("inc.hpp", "class Thing {};"),
        ("b.c", "void c_fn(void) {}"),
    ]);
    assert_eq!(syms, [("b.c".to_string(), vec!["c_fn".to_string()])]);
}

#[test]
fn cpp_macro_field_declarations_and_self_loops_are_ignored() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let rules = cpp_links(&[(
        "a.hpp",
        "namespace testing {\nclass Foo {\n public:\n  void orphan();\n  GTEST_DISALLOW_COPY_AND_ASSIGN_(Foo);\n};\n}\n",
    )]);
    assert!(!rules.iter().any(|r| r.contains("orphan")), "{rules:?}");
    assert!(
        !rules.iter().any(|r| r.contains("GTEST_DISALLOW")),
        "{rules:?}"
    );
}

#[test]
fn cobol_calls_link_to_labels_of_their_program_and_to_programs() {
    let (syms, rules) = c_project(&[
        (
            "app/main.cbl",
            "       IDENTIFICATION DIVISION.
       PROGRAM-ID. MAIN.
       PROCEDURE DIVISION.
       Start-It.
           PERFORM WORK THRU WORK-EXIT
           PERFORM work
           CALL 'SUB' USING X
           CALL 'ELSEWHERE'
           CALL WS-DYN
           GO TO FINISH.
       WORK.
           PERFORM FINISH.
       WORK-EXIT.
           EXIT.
       FINISH.
           GOBACK.
",
        ),
        (
            "app/SUB.CBL",
            "       PROGRAM-ID. SUB.
       PROCEDURE DIVISION.
       FINISH.
           EXIT PROGRAM.
",
        ),
        (
            "app/cpy/DATA.cpy",
            "       01  WS-REC.
           05 A PIC X.
",
        ),
    ]);
    let m = syms.iter().find(|s| s.0 == "app/main.cbl").unwrap();
    assert_eq!(m.1, ["MAIN", "Start-It", "WORK", "WORK-EXIT", "FINISH"]);
    assert_eq!(
        rules,
        [
            "app/main.cbl	10	FINISH	app/main.cbl	label",
            "app/main.cbl	12	FINISH	app/main.cbl	label",
            "app/main.cbl	5	WORK	app/main.cbl	label",
            "app/main.cbl	6	work	app/main.cbl	label",
            "app/main.cbl	7	SUB	app/SUB.CBL	program",
        ],
        "{rules:?}"
    ); // `FINISH` of `SUB` is another program's label; 'ELSEWHERE' is outside the project; `WS-DYN` is dynamic
}
/// The unresolved report of a project: (file, name) pairs.
fn unresolved_of(files: &[(&str, &str)]) -> Vec<(String, String)> {
    let t = tempfile::tempdir().unwrap();
    for (p, s) in files {
        let at = t.path().join(p);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, s).unwrap();
    }
    let (docs, _, _) = parse(t.path(), "demo").unwrap();
    let mut out: Vec<(String, String)> = docs
        .iter()
        .flat_map(|d| {
            d.unresolved
                .iter()
                .map(|u| (d.path.clone(), u.name.clone()))
        })
        .collect();
    out.sort();
    out
}

#[test]
fn cobol_copy_and_sql_include_link_to_the_copybook_file() {
    let prog = |name: &str, body: &str| {
        format!(
            "       IDENTIFICATION DIVISION.
       PROGRAM-ID. {name}.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
{body}       PROCEDURE DIVISION.
           GOBACK.
"
        )
    };
    let a = prog(
        "A",
        "       COPY custrec.
       COPY ACCTREC OF LIB1.
       COPY 'DUP'.
       COPY GHOST.
           EXEC SQL INCLUDE lgpolicy END-EXEC.
           EXEC SQL INCLUDE SQLCA END-EXEC.
       COPY SELF.
",
    );
    let b = prog(
        "B",
        "       COPY CUSTREC REPLACING ==X== BY ==Y==.
       COPY NESTED.
",
    );
    let refs: Vec<(&str, &str)> = vec![
        ("app/a.cbl", a.as_str()),
        ("app/b.cbl", b.as_str()),
        ("app/cpy/CUSTREC.cpy", "       01  CUST PIC X.\n"),
        ("app/cpy/nested.CPY", "       COPY CUSTREC.\n"),
        ("app/lgpolicy.cpy", "       01  POL PIC X.\n"),
        ("lib1/ACCTREC.cpy", "       01  ACC PIC X.\n"),
        ("lib2/ACCTREC.cpy", "       01  ACC2 PIC X.\n"),
        ("one/DUP.cpy", "       01  D1 PIC X.\n"),
        ("two/DUP.cpy", "       01  D2 PIC X.\n"),
        ("app/self.cbl", "       COPY SELF.\n"),
    ];
    let (_, rules) = c_project(&refs);
    assert_eq!(
        rules,
        [
            "app/a.cbl\t11\tSELF\tapp/self.cbl\tcopybook",
            "app/a.cbl\t5\tcustrec\tapp/cpy/CUSTREC.cpy\tcopybook",
            "app/a.cbl\t6\tACCTREC\tlib1/ACCTREC.cpy\tcopybook",
            "app/a.cbl\t9\tlgpolicy\tapp/lgpolicy.cpy\tcopybook",
            "app/b.cbl\t5\tCUSTREC\tapp/cpy/CUSTREC.cpy\tcopybook",
            "app/b.cbl\t6\tNESTED\tapp/cpy/nested.CPY\tcopybook",
            "app/cpy/nested.CPY\t1\tCUSTREC\tapp/cpy/CUSTREC.cpy\tcopybook",
        ],
        "{rules:?}"
    );
    // Reported, not dropped nor guessed: no file (`GHOST`, `SQLCA`), two files and no library (`DUP`), a file that copies itself.
    assert_eq!(
        unresolved_of(&refs),
        [
            ("app/a.cbl".to_string(), "DUP".to_string()),
            ("app/a.cbl".into(), "GHOST".into()),
            ("app/a.cbl".into(), "SQLCA".into()),
            ("app/self.cbl".into(), "SELF".into()),
        ]
    );
}

#[test]
fn cobol_exec_cics_links_literal_programs_and_keeps_missing_unresolved() {
    let caller = "       IDENTIFICATION DIVISION.
       PROGRAM-ID. CALLER.
       PROCEDURE DIVISION.
       MAIN-PARA.
           EXEC CICS LINK PROGRAM('CALLEE') COMMAREA(WS-A) END-EXEC.
           EXEC CICS XCTL PROGRAM ('FREEPROG') END-EXEC.
           EXEC CICS START TRANSID('T1') PROGRAM('CALLEE') END-EXEC.
           EXEC CICS LINK PROGRAM('MISSING') END-EXEC.
           EXEC CICS SEND MAP('M1') END-EXEC.
           GOBACK.
";
    let callee = "       IDENTIFICATION DIVISION.
       PROGRAM-ID. CALLEE.
       PROCEDURE DIVISION.
           GOBACK.
";
    let free = ">>SOURCE FORMAT IS FREE
identification division.
program-id. freeprog.
procedure division.
    goback.
";
    let refs = [
        ("app/caller.cbl", caller),
        ("app/callee.cbl", callee),
        ("app/free.cob", free),
    ];
    let (_, rules) = c_project(&refs);
    assert_eq!(
        rules,
        [
            "app/caller.cbl\t5\tCALLEE\tapp/callee.cbl\tcics_program",
            "app/caller.cbl\t6\tFREEPROG\tapp/free.cob\tcics_program",
            "app/caller.cbl\t7\tCALLEE\tapp/callee.cbl\tcics_program",
        ],
        "{rules:?}"
    );
    assert_eq!(
        unresolved_of(&refs),
        [("app/caller.cbl".to_string(), "MISSING".to_string())]
    );
}

#[test]
fn cobol_dynamic_calls_resolve_from_literal_assignments_and_keep_unknown_dynamic() {
    let caller = "       IDENTIFICATION DIVISION.
       PROGRAM-ID. MAINPGM.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
       05 LIT-SUB      PIC X(8)
          VALUE 'SUBPROG'.
       77 WS-CICS-PGM  PIC X(8) VALUE 'CICSPGM'.
       01 WS-CALL-PGM  PIC X(8).
       01 WS-UNK-PGM   PIC X(8).
       PROCEDURE DIVISION.
       MAIN-PARA.
           MOVE LIT-SUB TO WS-CALL-PGM
           CALL WS-CALL-PGM USING WS-ARG
           EXEC CICS LINK PROGRAM(WS-CICS-PGM) END-EXEC.
           EXEC CICS XCTL PROGRAM(WS-UNK-PGM) END-EXEC.
           EXEC CICS XCTL PROGRAM(TBL(IDX)) END-EXEC.
           GOBACK.
";
    let sub = "       PROGRAM-ID. SUBPROG.
       PROCEDURE DIVISION.
           GOBACK.
";
    let cics = "       PROGRAM-ID. CICSPGM.
       PROCEDURE DIVISION.
           GOBACK.
";
    let refs = [
        ("app/main.cbl", caller),
        ("app/sub.cbl", sub),
        ("app/cics.cbl", cics),
    ];
    let (_, rules) = c_project(&refs);
    assert_eq!(
        rules,
        [
            "app/main.cbl\t13\tSUBPROG\tapp/sub.cbl\tpropagated_literal",
            "app/main.cbl\t14\tCICSPGM\tapp/cics.cbl\tpropagated_literal",
        ],
        "{rules:?}"
    );
    assert_eq!(
        unresolved_of(&refs),
        [
            ("app/main.cbl".to_string(), "dynamic:TBL(IDX)".to_string()),
            ("app/main.cbl".to_string(), "dynamic:WS-UNK-PGM".to_string()),
        ]
    );
}

#[test]
fn jcl_steps_procs_and_dd_datasets_link_in_graph() {
    let prog1 = "       IDENTIFICATION DIVISION.
       PROGRAM-ID. CBTRN02C.
       PROCEDURE DIVISION.
           GOBACK.
";
    let proc_prc = "\
//REPROC   PROC
//PRC001   EXEC PGM=IEFBR14
//FILEIN   DD DISP=SHR,DSN=AWS.M2.CARDDEMO.TRANSACT.VSAM.KSDS
//         PEND
";
    let implicit_proc = "\
//BLDSTEP  EXEC PGM=CBTRN02C
//INDD     DD DISP=SHR,DSN=AWS.M2.CARDDEMO.TRANSACT.VSAM.KSDS
";
    let job_jcl = "\
//POSTTRAN JOB 'POSTTRAN',CLASS=A
//* Inline proc
//INLPROC  PROC
//INLSTEP  EXEC PGM=CBTRN02C
//         PEND
//STEP05   EXEC PROC=REPROC
//STEP10   EXEC INLPROC
//STEP15   EXEC BLDPROC
//STEP20   EXEC PGM=CBTRN02C
//TRANFILE DD DISP=SHR,
//            DSN=AWS.M2.CARDDEMO.TRANSACT.VSAM.KSDS
//DALYREJS DD DISP=(NEW,CATLG,DELETE),
//            DSNAME=AWS.M2.CARDDEMO.DALYREJS(+1)
//STEP99   EXEC MISSINGP
";
    let refs = [
        ("app/cbl/CBTRN02C.cbl", prog1),
        ("app/proc/TRANREPT.prc", proc_prc),
        ("app/proc/BLDPROC.proc", implicit_proc),
        ("app/jcl/POSTTRAN.jcl", job_jcl),
    ];
    let (syms, rules) = c_project(&refs);
    let jcl_syms = syms.iter().find(|s| s.0 == "app/jcl/POSTTRAN.jcl").unwrap();
    assert!(jcl_syms.1.contains(&"POSTTRAN".to_string()));
    assert!(jcl_syms.1.contains(&"INLPROC".to_string()));
    assert!(jcl_syms.1.contains(&"STEP20".to_string()));
    assert!(
        rules.contains(
            &"app/jcl/POSTTRAN.jcl\t4\tCBTRN02C\tapp/cbl/CBTRN02C.cbl\tjcl_program".to_string()
        ),
        "{rules:?}"
    );
    assert!(
        rules.contains(
            &"app/jcl/POSTTRAN.jcl\t6\tREPROC\tapp/proc/TRANREPT.prc\tjcl_proc".to_string()
        ),
        "{rules:?}"
    );
    assert!(
        rules.contains(
            &"app/jcl/POSTTRAN.jcl\t7\tINLPROC\tapp/jcl/POSTTRAN.jcl\tjcl_proc".to_string()
        ),
        "{rules:?}"
    );
    assert!(
        rules.contains(
            &"app/jcl/POSTTRAN.jcl\t8\tBLDPROC\tapp/proc/BLDPROC.proc\tjcl_proc".to_string()
        ),
        "{rules:?}"
    );
    assert!(
        rules.contains(
            &"app/jcl/POSTTRAN.jcl\t9\tCBTRN02C\tapp/cbl/CBTRN02C.cbl\tjcl_program".to_string()
        ),
        "{rules:?}"
    );
    assert!(
        rules.iter().any(|r| r
            .starts_with("app/jcl/POSTTRAN.jcl\t10\tAWS.M2.CARDDEMO.TRANSACT.VSAM.KSDS\t")
            && r.ends_with("\tjcl_dataset")),
        "{rules:?}"
    );
    assert!(
            rules.contains(
                &"app/jcl/POSTTRAN.jcl\t12\tAWS.M2.CARDDEMO.DALYREJS(+1)\tapp/jcl/POSTTRAN.jcl\tjcl_dataset".to_string()
            ),
            "{rules:?}"
        );
    assert_eq!(
        unresolved_of(&refs),
        [
            ("app/jcl/POSTTRAN.jcl".to_string(), "MISSINGP".to_string()),
            ("app/proc/TRANREPT.prc".to_string(), "IEFBR14".to_string()),
        ]
    );
}

#[test]
fn cobol_data_items_and_field_usage_link_in_graph() {
    let cpy = "       01  CPY-REC.
           05 CPY-FIELD       PIC X(10).
";
    let prog = "       IDENTIFICATION DIVISION.
       PROGRAM-ID. FIELDAPP.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
       COPY CPYREC.
       01  WS-RAW             PIC X(10).
       01  WS-VIEW REDEFINES WS-RAW.
           05 WS-CODE         PIC X(4) OCCURS 2.
       01  WS-SRC.
           05 ITEM-A          PIC 9(4).
           05 ITEM-B          PIC 9(4).
       01  WS-DST.
           05 ITEM-A          PIC 9(4).
           05 ITEM-B          PIC 9(4).
       01  WS-OUT             PIC 9(4).
       PROCEDURE DIVISION.
       MAIN-PARA.
           MOVE CPY-FIELD TO WS-RAW.
           COMPUTE WS-OUT = ITEM-A OF WS-SRC + 1.
           ADD ITEM-B OF WS-SRC TO WS-OUT.
           MOVE CORR WS-SRC TO WS-DST.
           IF WS-OUT > 0
               READ IN-FILE INTO WS-RAW
           END-IF.
           GOBACK.
";
    let t = tempfile::tempdir().unwrap();
    let cpy_path = t.path().join("app/cpy/CPYREC.cpy");
    let prog_path = t.path().join("app/cbl/FIELDAPP.cbl");
    std::fs::create_dir_all(cpy_path.parent().unwrap()).unwrap();
    std::fs::create_dir_all(prog_path.parent().unwrap()).unwrap();
    std::fs::write(&cpy_path, cpy).unwrap();
    std::fs::write(&prog_path, prog).unwrap();

    let (docs, _, _) = parse(t.path(), "demo").unwrap();
    let prog_doc = docs
        .iter()
        .find(|d| d.path == "app/cbl/FIELDAPP.cbl")
        .unwrap();

    // Data-item symbols carry level/PIC/REDEFINES/OCCURS metadata.
    let view_sym = prog_doc
        .symbols
        .iter()
        .find(|s| s.display_name == "WS-VIEW")
        .unwrap();
    assert_eq!(view_sym.signature, "01 WS-VIEW REDEFINES WS-RAW");
    let code_sym = prog_doc
        .symbols
        .iter()
        .find(|s| s.display_name == "WS-CODE")
        .unwrap();
    assert_eq!(code_sym.signature, "05 WS-CODE PIC X(4) OCCURS 2");

    // REDEFINES reference edge points to WS-RAW.
    let raw_sym = prog_doc
        .symbols
        .iter()
        .find(|s| s.display_name == "WS-RAW")
        .unwrap();
    assert!(
        prog_doc
            .occurrences
            .iter()
            .any(|o| { o.symbol == raw_sym.symbol && o.rule == "cobol_redefines" && o.roles == 0 })
    );

    // Copybook field CPY-FIELD is read via COPY CPYREC.
    let cpy_doc = docs
        .iter()
        .find(|d| d.path == "app/cpy/CPYREC.cpy")
        .unwrap();
    let cpy_field_sym = cpy_doc
        .symbols
        .iter()
        .find(|s| s.display_name == "CPY-FIELD")
        .unwrap();
    assert!(prog_doc.occurrences.iter().any(|o| {
        o.symbol == cpy_field_sym.symbol && (o.roles & crate::scip::READ_ACCESS) != 0
    }));

    // WS-OUT is written by COMPUTE and ADD (read & written), and read by IF.
    let out_sym = prog_doc
        .symbols
        .iter()
        .find(|s| s.display_name == "WS-OUT")
        .unwrap();
    let out_reads = prog_doc
        .occurrences
        .iter()
        .filter(|o| o.symbol == out_sym.symbol && (o.roles & crate::scip::READ_ACCESS) != 0)
        .count();
    let out_writes = prog_doc
        .occurrences
        .iter()
        .filter(|o| o.symbol == out_sym.symbol && (o.roles & crate::scip::WRITE_ACCESS) != 0)
        .count();
    assert_eq!(out_reads, 2); // ADD target + IF
    assert_eq!(out_writes, 2); // COMPUTE + ADD target

    // MOVE CORR WS-SRC TO WS-DST expands to reads on WS-SRC's children and writes on WS-DST's children.
    let dst_item_a = prog_doc
        .symbols
        .iter()
        .find(|s| s.display_name == "ITEM-A" && s.symbol.contains(":12."))
        .unwrap();
    assert!(
        prog_doc.occurrences.iter().any(|o| {
            o.symbol == dst_item_a.symbol && (o.roles & crate::scip::WRITE_ACCESS) != 0
        })
    );
}

#[test]
fn hlasm_and_cobol_cross_language_calls_link_in_graph() {
    let cob_caller = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. MAINCOB.
       PROCEDURE DIVISION.
           CALL 'ASMSUB'.
           CALL 'ALTENT'.
           STOP RUN.
";
    let cob_callee = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. COBPROG.
       PROCEDURE DIVISION.
           GOBACK.
";
    let hlasm_sub = "\
ASMSUB   CSECT
         ENTRY ALTENT
         COPY  MYMAC
         CALL  COBPROG,(PARM1)
         LINK  EP=COBPROG
         BR    14
";
    let hlasm_mac = "\
MYMAC    DSECT
FLD1     DS    CL8
";
    let x86_asm = "\
; generic x86 assembly
section .text
global _start
_start:
    mov rax, 60
    syscall
";
    let arm_s = "\
// generic ARM64 assembly
.global main
main:
    mov x0, #0
    ret
";
    let t = tempfile::tempdir().unwrap();
    let files = [
        ("app/cbl/MAINCOB.cbl", cob_caller),
        ("app/cbl/COBPROG.cbl", cob_callee),
        ("app/asm/ASMSUB.asm", hlasm_sub),
        ("app/mac/MYMAC.hlasm", hlasm_mac),
        ("native/x86.asm", x86_asm),
        ("native/arm.s", arm_s),
    ];
    for (rel, body) in files {
        let p = t.path().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
    }

    let (docs, _, _) = parse(t.path(), "demo").unwrap();
    // Generic x86/ARM files must NOT be classified or indexed as HLASM.
    assert!(!docs.iter().any(|d| d.path == "native/x86.asm"));
    assert!(!docs.iter().any(|d| d.path == "native/arm.s"));
    assert!(docs.iter().any(|d| d.path == "app/asm/ASMSUB.asm"));
    assert!(docs.iter().any(|d| d.path == "app/mac/MYMAC.hlasm"));

    let (_syms, rules) = c_project(&files);
    // COBOL CALL 'ASMSUB' -> HLASM CSECT
    assert!(
        rules.iter().any(|r| r.starts_with("app/cbl/MAINCOB.cbl\t")
            && r.ends_with("\tASMSUB\tapp/asm/ASMSUB.asm\thlasm_entry")),
        "{rules:?}"
    );
    // COBOL CALL 'ALTENT' -> HLASM ENTRY
    assert!(
        rules.iter().any(|r| r.starts_with("app/cbl/MAINCOB.cbl\t")
            && r.ends_with("\tALTENT\tapp/asm/ASMSUB.asm\thlasm_entry")),
        "{rules:?}"
    );
    // HLASM CALL COBPROG -> COBOL PROGRAM-ID
    assert!(
        rules.iter().any(|r| r.starts_with("app/asm/ASMSUB.asm\t")
            && r.ends_with("\tCOBPROG\tapp/cbl/COBPROG.cbl\thlasm_call")),
        "{rules:?}"
    );
    // HLASM LINK EP=COBPROG -> COBOL PROGRAM-ID
    assert!(
        rules.iter().any(|r| r.starts_with("app/asm/ASMSUB.asm\t")
            && r.ends_with("\tCOBPROG\tapp/cbl/COBPROG.cbl\thlasm_link")),
        "{rules:?}"
    );
    // HLASM COPY MYMAC -> HLASM macro/DSECT file
    assert!(
        rules.iter().any(|r| r.starts_with("app/asm/ASMSUB.asm\t")
            && r.ends_with("\tMYMAC\tapp/mac/MYMAC.hlasm\thlasm_copy")),
        "{rules:?}"
    );

    // End-to-end SQLite index_fast check.
    let db = t.path().join(".footnote/code.db");
    crate::index_fast(t.path(), &db).unwrap();
    let conn = crate::open_reader(&db).unwrap();
    let ref_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM refs r
                 JOIN symbols s ON s.id = r.symbol_id
                 WHERE s.name = 'ASMSUB'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(ref_count, 1);
    let cob_ref_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM refs r
                 JOIN symbols s ON s.id = r.symbol_id
                 WHERE s.name = 'COBPROG'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(cob_ref_count, 2);
    let native_docs: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM files WHERE path IN ('native/x86.asm', 'native/arm.s')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(native_docs, 0);
}

#[test]
fn ts_decorators_callable_consts_and_barrel_static_or_value_calls() {
    let (docs, rules) = reexport_project(&[
        (
            "dec.ts",
            "function makeDec() { return () => {}; }\nexport const Get = makeDec();\n",
        ),
        (
            "svc.ts",
            "export class DiscoveryService {\n  static createDecorator() { return () => {}; }\n}\n",
        ),
        (
            "factory.ts",
            "export interface INestApp { listen(): void; }\nexport class NestFactoryStatic {\n  async create<T extends INestApp = INestApp>(): Promise<T> { return null as any; }\n}\nexport const NestFactory = new NestFactoryStatic();\n",
        ),
        (
            "barrel.ts",
            "export * from './dec';\nexport * from './svc';\nexport * from './factory';\n",
        ),
        (
            "app.ts",
            "import { Get, DiscoveryService, NestFactory, type INestApp } from './barrel';\nexport const MyDec = DiscoveryService.createDecorator();\nclass Ctrl {\n  @Get()\n  handle(app: INestApp) { app.listen(); }\n}\nasync function main() {\n  const app = await NestFactory.create();\n  app.listen();\n}\n",
        ),
    ]);
    assert!(
        rules
            .iter()
            .any(|r| r == "app.ts\t2\tcreateDecorator\tsvc.ts\timport"),
        "{rules:?}"
    );
    assert!(
        rules.iter().any(|r| r == "app.ts\t4\tGet\tdec.ts\timport"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "app.ts\t5\tlisten\tfactory.ts\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "app.ts\t8\tcreate\tfactory.ts\timport"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "app.ts\t9\tlisten\tfactory.ts\treceiver_type"),
        "{rules:?}"
    );
    // `@Get()` is attributed to `Ctrl.handle`, not `Ctrl` or file scope, and `MyDec` does not steal `createDecorator`.
    let app_doc = docs.iter().find(|d| d.path == "app.ts").unwrap();
    let handle_sym = app_doc
        .symbols
        .iter()
        .find(|s| s.display_name == "handle")
        .unwrap();
    let handle_def = app_doc
        .occurrences
        .iter()
        .find(|o| o.symbol == handle_sym.symbol && o.enclosing.is_some())
        .unwrap();
    let enc = handle_def.enclosing.unwrap();
    assert!(
        enc[0] <= 3,
        "expected @Get() (line 4 -> 0-based 3) inside handle span: {enc:?}"
    );
}

#[test]
fn ts_non_unique_imports_getters_and_type_aliases() {
    let (_, rules) = reexport_project(&[
        ("a/foo.ts", "export class FooService { ping() {} }\n"),
        ("b/foo.ts", "export class FooService { ping() {} }\n"),
        (
            "iface.ts",
            "export interface BaseSer { serialize(): void; }\nexport type ProdSer = BaseSer;\n",
        ),
        (
            "host.ts",
            "import { FooService } from './a/foo';\nimport type { ProdSer } from './iface';\nexport class Host {\n  constructor(private readonly foo: FooService, private ser: ProdSer) {}\n  get inner() { return this.foo; }\n  go() {\n    this.inner.ping();\n    this.ser.serialize();\n  }\n}\n",
        ),
    ]);
    assert!(
        rules
            .iter()
            .any(|r| r == "host.ts\t7\tping\ta/foo.ts\tfield_type"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "host.ts\t8\tserialize\tiface.ts\tfield_type"),
        "{rules:?}"
    );
}

#[test]
fn ts_casts_instanceof_super_fluent_and_callable_fields() {
    let (_, rules) = reexport_project(&[
        (
            "types.ts",
            "export class Base { onBase() {} }\nexport class Err { getCode() {} }\nexport class Builder {\n  step(): this { return this; }\n  build() {}\n}\nexport interface Reply { header(): void; }\nexport class Ctx {\n  getRes<T = any>(): T { return null as any; }\n}\n",
        ),
        (
            "use.ts",
            "import { Base, Err, Builder, type Reply, Ctx } from './types';\nclass Sub extends Base {\n  protected onErr: (m: string) => void;\n  run(x: unknown, ctx: Ctx, fallback?: Err) {\n    super.onBase();\n    if (x instanceof Err) { x.getCode(); }\n    if (!(x instanceof Err)) { return; }\n    x.getCode();\n    (x as any as Err).getCode();\n    ctx.getRes<Reply>().header();\n    new Builder().step().build();\n    (fallback || x).getCode();\n    this.onErr('boom');\n  }\n}\n",
        ),
    ]);
    assert!(
        rules
            .iter()
            .any(|r| r == "use.ts\t5\tonBase\ttypes.ts\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "use.ts\t6\tgetCode\ttypes.ts\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "use.ts\t8\tgetCode\ttypes.ts\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "use.ts\t9\tgetCode\ttypes.ts\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "use.ts\t10\theader\ttypes.ts\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "use.ts\t11\tbuild\ttypes.ts\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "use.ts\t12\tgetCode\ttypes.ts\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "use.ts\t13\tonErr\tuse.ts\treceiver_type"),
        "{rules:?}"
    );
}

// ============================================================================
// Rust #383 indexer tests (grouped at end of file)
// ============================================================================

#[test]
fn rust_383_trait_signatures_and_self_calls_resolve_without_wrong_impl() {
    let (_, rules) = c_project(&[
        ("Cargo.toml", "[package]\nname = \"demo\"\n"),
        (
            "src/lib.rs",
            "pub trait Captures {
    fn get(&self, i: usize) -> Option<usize>;
    fn as_match(&self) -> usize {
        self.get(0).unwrap()
    }
}
pub struct NoCaptures;
impl Captures for NoCaptures {
    fn get(&self, _i: usize) -> Option<usize> { None }
}
pub trait Flag {
    fn is_switch(&self) -> bool;
}
pub fn check(flag: &dyn Flag) -> bool {
    flag.is_switch()
}
",
        ),
    ]);
    assert!(
        rules
            .iter()
            .any(|r| r == "src/lib.rs\t4\tget\tsrc/lib.rs\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "src/lib.rs\t15\tis_switch\tsrc/lib.rs\treceiver_type"),
        "{rules:?}"
    );
}

#[test]
fn rust_383_extern_crate_facade_and_use_alias_resolve() {
    let t = tempfile::tempdir().unwrap();
    let files = [
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/grep\", \"crates/searcher\", \"crates/app\"]\n",
        ),
        ("crates/grep/Cargo.toml", "[package]\nname = \"grep\"\n"),
        (
            "crates/grep/src/lib.rs",
            "pub extern crate grep_searcher as searcher;\n",
        ),
        (
            "crates/searcher/Cargo.toml",
            "[package]\nname = \"grep-searcher\"\n",
        ),
        ("crates/searcher/src/lib.rs", "pub mod searcher;\n"),
        (
            "crates/searcher/src/searcher/mod.rs",
            "pub enum Encoding { Utf16 }\nimpl Encoding { pub fn new(_s: &str) -> Option<Self> { None } }\n",
        ),
        ("crates/app/Cargo.toml", "[package]\nname = \"app\"\n"),
        (
            "crates/app/src/low.rs",
            "pub struct ContextSeparator;\nimpl ContextSeparator { pub fn into_bytes(self) -> Vec<u8> { vec![] } }\n",
        ),
        (
            "crates/app/src/lib.rs",
            "mod low;\nstruct Encoding;\nfn run() {\n    use crate::low::ContextSeparator as Separator;\n    let _e = grep::searcher::Encoding::new(\"utf-16\").unwrap();\n    let _f = |ctxsep: Separator| ctxsep.into_bytes();\n}\n",
        ),
    ];
    for (p, s) in files {
        let at = t.path().join(p);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, s).unwrap();
    }
    let (_, _, mut rules) = parse(t.path(), "demo").unwrap();
    rules.sort();
    assert!(
        rules.iter().any(|r| r
            == "crates/app/src/lib.rs\t5\tnew\tcrates/searcher/src/searcher/mod.rs\ttype_path"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r
                == "crates/app/src/lib.rs\t6\tinto_bytes\tcrates/app/src/low.rs\treceiver_type"),
        "{rules:?}"
    );
}

#[test]
fn rust_383_inline_mod_tuple_patterns_and_associated_type_abstention() {
    let (_, rules) = c_project(&[
        ("Cargo.toml", "[package]\nname = \"demo\"\n"),
        (
            "src/lib.rs",
            "pub enum MyErr {
    Stderr(Vec<u8>),
    Ok(u8),
}
mod convert {
    pub fn usize(s: &str) -> usize { s.len() }
}
pub struct Foo;
impl std::str::FromStr for Foo {
    type Err = MyErr;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let _n = convert::usize(s);
        Err(MyErr::Stderr(vec![]))
    }
}
pub fn inspect(e: MyErr, opt: Option<Foo>) -> usize {
    match e {
        MyErr::Stderr(ref b) => b.len(),
        MyErr::Ok(_) => 0,
    }
}
",
        ),
    ]);
    assert!(
        rules
            .iter()
            .any(|r| r == "src/lib.rs\t12\tusize\tsrc/lib.rs\tmodule_path"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "src/lib.rs\t18\tStderr\tsrc/lib.rs\ttype_path"),
        "{rules:?}"
    );
    assert!(
        !rules.iter().any(|r| r.contains("\tErr\t")),
        "associated type Err must not link as a call: {rules:?}"
    );
}

#[test]
fn rust_383_macro_chained_methods_and_control_flow_bindings() {
    let (_, rules) = c_project(&[
        ("Cargo.toml", "[package]\nname = \"demo\"\n"),
        (
            "src/lib.rs",
            "pub struct Cmd;
impl Cmd {
    pub fn arg(&mut self, _a: &str) -> &mut Self { self }
    pub fn stdout(&mut self) -> Vec<u8> { vec![] }
}
pub fn make_cmd() -> Option<Cmd> { Some(Cmd) }
pub fn run(items: Vec<Cmd>) {
    let mut cmd: Cmd = Cmd;
    assert_eq!(cmd.arg(\"a\").stdout().len(), 0);
    if let Some(mut c) = make_cmd() {
        c.stdout();
    }
    for mut item in items {
        item.stdout();
    }
}
",
        ),
    ]);
    assert!(
        rules
            .iter()
            .any(|r| r == "src/lib.rs\t9\targ\tsrc/lib.rs\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "src/lib.rs\t9\tstdout\tsrc/lib.rs\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "src/lib.rs\t11\tstdout\tsrc/lib.rs\treturn_type"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "src/lib.rs\t14\tstdout\tsrc/lib.rs\treceiver_type"),
        "{rules:?}"
    );
}

#[test]
fn python_383_flask_patterns() {
    let (_, rules) = reexport_project(&[
        (
            "src/flask/__init__.py",
            "from .app import Flask as Flask\nfrom .helpers import url_for as url_for\nfrom .globals import current_app as current_app\nfrom . import json as json\n",
        ),
        ("src/flask/helpers.py", "def url_for(ep):\n    return ep\n"),
        (
            "src/flask/json/__init__.py",
            "def dumps(obj):\n    return ''\n",
        ),
        (
            "src/flask/app.py",
            "class Flask:\n    def open_resource(self, name):\n        pass\n    def route(self, rule):\n        pass\n    def test_client(self):\n        pass\n",
        ),
        (
            "src/flask/globals.py",
            "from __future__ import annotations\nimport typing as t\nif t.TYPE_CHECKING:\n    from .app import Flask\n    T = t.TypeVar('T')\n    class ProxyMixin(t.Protocol[T]):\n        def _get_current_object(self) -> T: ...\n    class FlaskProxy(ProxyMixin[Flask], Flask): ...\ncurrent_app: FlaskProxy = LocalProxy(\n    _cv_app, 'app'\n)\n",
        ),
        (
            "src/flask/views.py",
            "class View:\n    @classmethod\n    def as_view(cls, name):\n        pass\nclass MethodView(View):\n    pass\n",
        ),
        (
            "examples/javascript/js_example/__init__.py",
            "from flask import Flask\napp = Flask(__name__)\n",
        ),
        (
            "examples/javascript/js_example/views.py",
            "from . import app\n@app.route('/')\ndef index():\n    pass\n",
        ),
        (
            "tests/test_views.py",
            "import flask\nfrom flask import current_app\nfrom flask.views import MethodView\ndef test_a():\n    class Index(MethodView):\n        pass\n    Index.as_view('x')\n    flask.url_for('a')\n    flask.json.dumps({})\n    current_app.open_resource('a')\n    app = flask.Flask(__name__)\n    app.test_client()\n",
        ),
    ]);
    assert!(
        rules
            .iter()
            .any(|r| r.contains("\tas_view\tsrc/flask/views.py\t")),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r.contains("\turl_for\tsrc/flask/helpers.py\t")),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r.contains("\tdumps\tsrc/flask/json/__init__.py\t")),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r.contains("\topen_resource\tsrc/flask/app.py\t")),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r.contains("\ttest_client\tsrc/flask/app.py\t")),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r.contains("views.py\t2\troute\tsrc/flask/app.py\t")),
        "{rules:?}"
    );
}

#[test]
fn python_383_super_with_walrus_for_subscript_and_callable_fields() {
    let (_, rules) = reexport_project(&[
        (
            "ctx.py",
            "class Base:\n    def __init__(self) -> None:\n        pass\n    def greet(self) -> None:\n        pass\nclass Sub(Base):\n    helper = Base\n    def run(self) -> None:\n        super().__init__()\n        self.helper()\n",
        ),
        (
            "app.py",
            "from contextvars import ContextVar\nclass Env:\n    def ping(self) -> None:\n        pass\nclass Holder:\n    def __init__(self, env: Env, items: list[Env], table: dict[str, Env]) -> None:\n        self.env = env\n        self.items = items\n        self.table = table\n    def check(self) -> None:\n        # comment mentioning env, should not rebind\n        self.env.ping()\n        for item in self.items:\n            item.ping()\n        self.table['k'].ping()\n_cv: ContextVar[Holder] = ContextVar('cv')\ndef use() -> None:\n    if (h := _cv.get(None)) is not None:\n        h.env.ping()\n",
        ),
    ]);
    assert!(
        rules
            .iter()
            .any(|r| r == "ctx.py\t9\t__init__\tctx.py\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "ctx.py\t10\thelper\tctx.py\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "app.py\t14\tping\tapp.py\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "app.py\t15\tping\tapp.py\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "app.py\t19\tping\tapp.py\tfield_type"),
        "{rules:?}"
    );
}

#[test]
fn ts_383_generic_calls_union_tuple_and_overload_spans() {
    let (_, rules) = reexport_project(&[(
        "a.ts",
        "export class Wrapper {\n  isStatic(): boolean { return true; }\n}\nexport interface Server {\n  reply(x: string): void;\n}\nexport class Adapter implements Server {\n  reply(x: string): void {}\n}\nexport function getPairs(): Array<[string, Wrapper]> { return []; }\nexport class Pipe {\n  validate<T>(x: T): T { return x; }\n  run(app: Adapter | Server) {\n    this.validate<string>('ok');\n    app.reply('hi');\n    const [_, host] = getPairs().shift()!;\n    host.isStatic();\n  }\n}\n",
    )]);
    assert!(
        rules
            .iter()
            .any(|r| r == "a.ts\t14\tvalidate\ta.ts\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "a.ts\t15\treply\ta.ts\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "a.ts\t17\tisStatic\ta.ts\tfield_type"),
        "{rules:?}"
    );
}

fn pairs(v: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut v = v;
    v.sort();
    v
}

fn p(a: &str, b: &str) -> (String, String) {
    (a.to_string(), b.to_string())
}

#[test]
fn rust_use_reads_nested_and_top_level_lists_758() {
    assert_eq!(
        pairs(rust_use("a::{b::{C, D}, E as F, g::{self, H}}")),
        vec![p("C", "a::b"), p("D", "a::b"), p("F", "a"), p("H", "a::g")]
    );
    assert_eq!(
        pairs(rust_use("{a::B, c::D}")),
        vec![p("B", "a"), p("D", "c")]
    );
}

#[test]
fn rust_use_alias_is_matched_whole_758() {
    let text = "a::{B as Bar2, C as Bar}";
    assert_eq!(rust_use_orig_name(text, "Bar"), Some("C"));
    assert_eq!(rust_use_orig_name(text, "Bar2"), Some("B"));
}

#[test]
fn js_import_bindings_keep_type_prefixed_names_and_string_names_758() {
    assert_eq!(
        bindings(Lang::Ts, "import typeFoo from \"x\""),
        vec![p("typeFoo", "x")]
    );
    assert_eq!(
        bindings(Lang::Ts, "import type { A } from \"x\""),
        vec![p("A", "x")]
    );
    assert_eq!(
        bindings(Lang::Ts, "import { \"foo\" as bar } from \"./m\""),
        vec![p("bar", "./m")]
    );
}

#[test]
fn go_import_bindings_handle_raw_dot_and_version_suffix_758() {
    assert_eq!(
        bindings(Lang::Go, "`github.com/acme/kit`"),
        vec![p("kit", "github.com/acme/kit")]
    );
    assert!(bindings(Lang::Go, ". \"github.com/acme/kit\"").is_empty());
    assert_eq!(
        bindings(Lang::Go, "\"github.com/acme/kit/v2\""),
        vec![p("kit", "github.com/acme/kit/v2")]
    );
}

#[test]
fn c_include_bindings_normalise_the_path_758() {
    assert_eq!(bindings(Lang::C, "\"./h.h\""), vec![p("h.h", "h.h")]);
    assert_eq!(
        bindings(Lang::C, "\"sub\\h.h\""),
        vec![p("sub/h.h", "sub/h.h")]
    );
}

#[test]
fn python_bindings_drop_comments_in_multiline_imports_758() {
    assert_eq!(
        pairs(bindings(
            Lang::Python,
            "from m import (\n    a,  # first\n    b,\n)"
        )),
        vec![p("a", "m"), p("b", "m")]
    );
}

#[test]
fn cpp_mask_ignores_comments_strings_enumerators_and_variables_758() {
    let masked = |s: &str| String::from_utf8(cpp::mask(s.as_bytes()).into_owned()).unwrap();
    // Inside a comment or a string nothing is blanked.
    let s = "// GUARDED_BY(mu)\nconst char* t = \"LIB_BEGIN_EXPORT\";\n/*\nLIB_BEGIN_EXPORT\n*/\n";
    assert_eq!(masked(s), s);
    // An enumerator on a line of its own stays.
    let e = "enum E {\n  RED_COLOR,\n  BLUE_COLOR\n};\n";
    assert_eq!(masked(e), e);
    // A variable of a macro-named struct type keeps its type.
    let v = "void f() { struct MY_TYPE var{1}; }\n";
    assert_eq!(masked(v), v);
    // The export macro of a class is still blanked.
    assert!(masked("class EXPORT_API Name {};").contains("Name"));
    assert!(!masked("class EXPORT_API Name {};").contains("EXPORT_API"));
}

#[test]
fn cpp_class_name_namespaces_nested_and_specializations_758() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let rules = cpp_links(&[(
        "a.cpp",
        "namespace a { struct Foo { void run() {} }; }\n\
             namespace b { struct Foo { void run() {} }; }\n\
             void use_a(a::Foo& x) { x.run(); }\n\
             void use_b(b::Foo& x) { x.run(); }\n\
             struct Outer { struct Inner; };\n\
             struct Outer::Inner { void go() {} };\n\
             void use_inner(Outer::Inner& i) { i.go(); }\n\
             template<typename T> struct Box { void put() {} };\n\
             template<> struct Box<int> { void put() {} };\n",
    )]);
    // Both a::Foo::run and b::Foo::run are distinct classes and resolve cleanly.
    assert!(
        has(&rules, "a.cpp\t3\trun\ta.cpp\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        has(&rules, "a.cpp\t4\trun\ta.cpp\treceiver_type"),
        "{rules:?}"
    );
    assert!(
        has(&rules, "a.cpp\t7\tgo\ta.cpp\treceiver_type"),
        "{rules:?}"
    );
    let t = tempfile::tempdir().unwrap();
    std::fs::write(
        t.path().join("spec.cpp"),
        "template<typename T> struct Box { void put() {} };\n\
         template<> struct Box<int> { void put() {} };\n",
    )
    .unwrap();
    let (docs, _, _) = parse(t.path(), "demo").unwrap();
    let box_syms: Vec<&str> = docs[0]
        .symbols
        .iter()
        .filter(|s| s.display_name.starts_with("Box"))
        .map(|s| s.display_name.as_str())
        .collect();
    assert!(
        box_syms.contains(&"Box") && box_syms.contains(&"Box<int>"),
        "{box_syms:?}"
    );
}

#[test]
fn cpp_classes_resolve_global_and_unknown_ns_758() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let rules = cpp_links(&[(
        "a.cpp",
        "class Node { public: void ping() {} };\n\
         class List {\n public:\n  class Node { public: void ping() {} };\n\
           void f(::Node* g, ext::Node* e) {\n    g->ping();\n    e->ping();\n  }\n};\n",
    )]);
    // `::Node` resolves to global `Node`, not `List::Node`.
    let g_ping = rules
        .iter()
        .find(|r| r.starts_with("a.cpp\t6\tping\t"))
        .expect("g->ping() should resolve");
    assert!(g_ping.contains("\treceiver_type"), "{g_ping}");
    // `ext::Node` is an unknown external namespace: must NOT fall back to project `Node`.
    assert!(
        !rules.iter().any(|r| r.starts_with("a.cpp\t7\tping\t")),
        "{rules:?}"
    );
}

#[test]
fn cpp_smart_ptr_const_fnptr_and_template_overload_758() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let rules = cpp_links(&[(
        "a.cpp",
        "#include <memory>\n\
         class Svc {\n public:\n  void get() {}\n  void get() const {}\n  void (*cb)(int);\n};\n\
         void run(std::unique_ptr<const Svc> p) {\n  p->get();\n}\n\
         template<typename T> void over(int x);\n\
         void over(int x) {}\n",
    )]);
    // `p->get()` on `std::unique_ptr<const Svc>` picks the `const` overload on line 5 (not ambiguous!).
    assert!(
        has(&rules, "a.cpp\t9\tget\ta.cpp\treceiver_type"),
        "{rules:?}"
    );
    // `over(int)` body must NOT swallow `template<typename T> void over(int)` declaration.
    let t = tempfile::tempdir().unwrap();
    std::fs::write(
        t.path().join("a.cpp"),
        "class Svc { public: void (*cb)(int); };\n\
         template<typename T> void over(int x);\n\
         void over(int x) {}\n",
    )
    .unwrap();
    let (docs, _, _) = parse(t.path(), "demo").unwrap();
    let cb_field = docs[0]
        .symbols
        .iter()
        .any(|s| s.display_name == "cb" && s.signature.contains("cb"));
    assert!(cb_field, "{:?}", docs[0].symbols);
    let over_count = docs[0]
        .symbols
        .iter()
        .filter(|s| s.display_name == "over")
        .count();
    assert_eq!(over_count, 2, "{:?}", docs[0].symbols);
}

#[test]
fn cpp_inline_ns_keyed_and_free_fn_isolated_758() {
    if cpp_plugin::language().is_none() {
        test_skip::skip("lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
        return;
    }
    let rules = cpp_links(&[(
        "a.cpp",
        "namespace a { inline namespace v2 { void foo() {} } }\n\
         namespace b { namespace v2 { void bar() {} } }\n\
         namespace c { void only_in_c() {} }\n\
         void run() {\n  a::foo();\n  b::bar();\n  only_in_c();\n}\n",
    )]);
    // `a::v2` is inline, so `a::foo()` resolves.
    assert!(has(&rules, "a.cpp\t5\tfoo\ta.cpp\tsame_file"), "{rules:?}");
    // `b::v2` is NOT inline (only `a::v2` is!), so `b::bar()` must NOT resolve.
    assert!(
        !rules.iter().any(|r| r.starts_with("a.cpp\t6\tbar\t")),
        "{rules:?}"
    );
    // Bare `only_in_c()` in global scope must NOT fall back into unrelated `namespace c`.
    assert!(
        !rules.iter().any(|r| r.starts_with("a.cpp\t7\tonly_in_c\t")),
        "{rules:?}"
    );
}

#[test]
fn c_error_recovery_skips_locals_758() {
    let rules = cpp_links(&[
        ("lib.h", "void cb(void);\nvoid real_fn(void);\n"),
        ("lib.c", "void cb(void) {}\nvoid real_fn(void) {}\n"),
        (
            "broken.c",
            "#include \"lib.h\"\n\
             #define M\n\
             void f(void (*cb)(void)) {\n\
             #if 0\n\
             {\n\
             #endif\n\
               cb();\n\
               real_fn();\n\
             }\n",
        ),
    ]);
    // Inside an ERROR-recovered function, parameter `cb` must NOT link to `lib.c`'s `cb`.
    assert!(
        !rules
            .iter()
            .any(|r| r.starts_with("broken.c\t") && r.contains("\tcb\t")),
        "{rules:?}"
    );
    assert!(
        has(&rules, "broken.c\t8\treal_fn\tlib.c\texternal"),
        "{rules:?}"
    );
}

#[test]
fn java_import_static_and_util_dir_758() {
    let t = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(t.path().join("src/main/java/com/acme")).unwrap();
    std::fs::create_dir_all(t.path().join("src/main/java/com/acme/java/util")).unwrap();
    let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
    w(
        "src/main/java/com/acme/Helper.java",
        "package com.acme;\npublic class Helper {\n  public static void compute() {}\n}\n",
    );
    w(
        "src/main/java/com/acme/java/util/Set.java",
        "package com.acme.java.util;\npublic class Set {\n  public void add(Object o) {}\n}\n",
    );
    w(
        "src/main/java/com/acme/App.java",
        "package com.acme;\n\
         import static com.acme.Helper.compute;\n\
         import java.util.Set;\n\
         public class App {\n\
           private Set<String> s;\n\
           void run() {\n\
             compute();\n\
             s.add(\"x\");\n\
           }\n\
         }\n",
    );
    let (_, _, rules) = parse(t.path(), "demo").unwrap();
    // Static import `compute()` resolves to `Helper.java`, not a file named `compute.java`.
    assert!(
        rules
            .iter()
            .any(|r| r.contains("\tcompute\tsrc/main/java/com/acme/Helper.java\timport")),
        "{rules:?}"
    );
    // `src/main/java/com/acme/java/util` must NOT make `java.util.Set` claim the local class.
    assert!(!rules.iter().any(|r| r.contains("\tadd\t")), "{rules:?}");
}

#[test]
fn resolve_and_rewrite_js_alias_supports_extends_baseurl_and_fails_closed() {
    let t = tempfile::tempdir().unwrap();
    let w = |p: &str, s: &str| {
        let f = t.path().join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, s).unwrap();
    };
    w(
        "tsconfig.base.json",
        "{\n  \"compilerOptions\": {\n    \"baseUrl\": \".\",\n    \"paths\": {\n      \"@/*\": [\"src/*\"],\n      \"@exact\": [\"src/lib/old.ts\"]\n    }\n  }\n}\n",
    );
    w(
        "tsconfig.json",
        "{ \"extends\": \"./tsconfig.base.json\" }\n",
    );
    w("src/lib/old.ts", "export const x = 1;\n");
    w("src/app.ts", "import { x } from '@/lib/old';\n");

    let all = candidates(t.path());
    let guard = crate::read::GuardCtx::new(t.path());
    let configs = load_tsconfigs_with_guard(&guard, &all);
    let files = ["src/lib/old.ts", "src/app.ts"];
    let is_file = |c: &str| files.contains(&c);

    // Wildcard alias inherited via `extends` resolves and rewrites cleanly with round-trip verification.
    let res = resolve_js_import(
        &configs,
        "src/app.ts",
        "@/lib/old",
        Some("src/lib/old.ts"),
        is_file,
    );
    let JsAliasResolution::Resolved(hit) = res else {
        panic!("expected Resolved, got {res:?}");
    };
    assert_eq!(hit.file, "src/lib/old.ts");
    let rewritten = rewrite_js_alias_specifier(
        &configs,
        "src/app.ts",
        "@/lib/old",
        &hit,
        "src/lib/old.ts",
        "src/utils/new.ts",
        |c| c == "src/utils/new.ts" || c == "src/app.ts",
    )
    .unwrap();
    assert_eq!(rewritten, "@/utils/new");

    // Moving outside `src/*` fails closed.
    let err_out = rewrite_js_alias_specifier(
        &configs,
        "src/app.ts",
        "@/lib/old",
        &hit,
        "src/lib/old.ts",
        "outside/new.ts",
        |c| c == "outside/new.ts" || c == "src/app.ts",
    );
    assert!(err_out.is_err(), "expected error outside alias prefix");

    // Exact alias resolves (for rename), but fails closed on rewrite (move).
    let exact_res = resolve_js_import(
        &configs,
        "src/app.ts",
        "@exact",
        Some("src/lib/old.ts"),
        is_file,
    );
    let JsAliasResolution::Resolved(exact_hit) = exact_res else {
        panic!("expected exact Resolved, got {exact_res:?}");
    };
    let err_exact = rewrite_js_alias_specifier(
        &configs,
        "src/app.ts",
        "@exact",
        &exact_hit,
        "src/lib/old.ts",
        "src/lib/new.ts",
        |c| c == "src/lib/new.ts" || c == "src/app.ts",
    );
    assert!(err_exact.is_err(), "exact alias rewrite must fail closed");
}

fn git_in(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// #1147: `<umbrella>/app` (real repo) and its linked worktree `<umbrella>/app-wip`.
fn umbrella_with_linked_worktree() -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    let app = t.path().join("app");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(app.join("main.py"), "def run():\n    pass\n").unwrap();
    git_in(&app, &["init", "-q"]);
    git_in(&app, &["add", "main.py"]);
    git_in(&app, &["commit", "-q", "-m", "init"]);
    git_in(
        &app,
        &["worktree", "add", "-q", "--detach", "../app-wip", "HEAD"],
    );
    assert!(t.path().join("app-wip/.git").is_file());
    t
}

#[test]
fn sibling_linked_worktree_is_not_indexed_as_a_duplicate_project() {
    let t = umbrella_with_linked_worktree();
    let walked = walk_candidates(t.path());
    assert!(walked.iter().any(|p| p == "app/main.py"), "{walked:?}");
    assert!(
        !walked.iter().any(|p| p.starts_with("app-wip/")),
        "linked worktree must be skipped: {walked:?}"
    );
    let (docs, _) = index(t.path(), "demo").unwrap();
    let paths: Vec<&str> = docs.iter().map(|d| d.path.as_str()).collect();
    assert_eq!(paths, ["app/main.py"], "no duplicate files or symbols");
}

#[test]
fn linked_worktree_as_root_nested_repos_and_submodules_still_index() {
    let t = umbrella_with_linked_worktree();
    // Indexing the linked worktree directly (depth 0) keeps working.
    let direct = walk_candidates(&t.path().join("app-wip"));
    assert!(direct.iter().any(|p| p == "main.py"), "{direct:?}");
    // An independent nested repo with a `.git` directory is indexed.
    let nested = t.path().join("svc");
    std::fs::create_dir_all(nested.join(".git")).unwrap();
    std::fs::write(nested.join("lib.py"), "def f():\n    pass\n").unwrap();
    // A submodule's `.git` file points into `.git/modules/`, never `.git/worktrees/`.
    let sub = t.path().join("app/subrepo");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("v.py"), "def v():\n    pass\n").unwrap();
    std::fs::write(sub.join(".git"), "gitdir: ../../.git/modules/subrepo\n").unwrap();
    std::fs::create_dir_all(t.path().join("app/.git/modules/subrepo")).unwrap();
    let walked = walk_candidates(t.path());
    assert!(walked.iter().any(|p| p == "svc/lib.py"), "{walked:?}");
    assert!(walked.iter().any(|p| p == "app/subrepo/v.py"), "{walked:?}");
    assert!(
        !walked.iter().any(|p| p.starts_with("app-wip/")),
        "{walked:?}"
    );
}

#[test]
fn sibling_worktree_predicate_checks_gitdir_shape_and_containment() {
    let t = umbrella_with_linked_worktree();
    let canon = std::fs::canonicalize(t.path()).unwrap();
    let wip = canon.join("app-wip");
    assert!(is_sibling_linked_worktree(&wip, &canon));
    assert!(!is_sibling_linked_worktree(&wip, &wip), "root itself");
    assert!(
        !is_sibling_linked_worktree(&canon.join("app"), &canon),
        ".git is a dir"
    );
    // The main repo lives outside the root: not a sibling.
    assert!(!is_sibling_linked_worktree(&wip, &canon.join("app-wip")));
    assert!(!is_sibling_linked_worktree(&wip, &canon.join("other")));
    // `.git/modules/` is a submodule, a relative `gitdir` resolves against the folder, `\` is accepted.
    let fake = canon.join("fake");
    std::fs::create_dir_all(&fake).unwrap();
    for (line, want) in [
        ("gitdir: ../app/.git/worktrees/app-wip", true),
        ("gitdir: ..\\app\\.git\\worktrees\\app-wip", true),
        ("gitdir: ../app/.git/modules/app-wip", false),
        ("gitdir: ../app/.git/worktrees", false),
        ("not a gitdir line", false),
    ] {
        std::fs::write(fake.join(".git"), format!("{line}\n")).unwrap();
        assert_eq!(is_sibling_linked_worktree(&fake, &canon), want, "{line}");
    }
}

#[test]
fn js_ts_import_attributes_and_import_require_end_to_end() {
    let extract_facts = |l: Lang, src: &str| {
        let compiled: Compiled = compile(l).map(|c| (l, c)).into_iter().collect();
        let mut w = Worker::new();
        extract(
            &l,
            src.as_bytes(),
            &mut w,
            &compiled,
            None,
            &FxHashMap::default(),
        )
    };

    // Import attributes (`with` / `assert`) and attribute re-exports across JS, TS, TSX.
    for (l, lang_str) in [
        (Lang::Js, "javascript"),
        (Lang::Ts, "typescript"),
        (Lang::Tsx, "tsx"),
    ] {
        for kw in ["with", "assert"] {
            let src = format!("import cfg from \"./config.json\" {kw} {{ type: \"json\" }};\n");
            let facts = extract_facts(l, &src);
            assert_eq!(
                facts.imports.get("cfg").map(String::as_str),
                Some("./config.json"),
                "{lang_str} {kw} imports"
            );
            assert!(
                facts.top_imports.contains("cfg"),
                "{lang_str} {kw} top_imports"
            );
            let pkg_src =
                format!("import cfg from \"my-pkg/data.json\" {kw} {{ type: \"json\" }};\n");
            assert_eq!(
                imports_in_source(lang_str, &pkg_src),
                vec![("javascript", "my-pkg".to_string())],
                "{lang_str} {kw} imports_in_source"
            );

            // `imports_in_source` extracts package deps from attribute re-exports across JS/TS/TSX,
            // including multiline and star forms recovered via `labeled_statement` + `ERROR`.
            for reexp in [
                format!("export {{ a, b as c }} from \"reexp-pkg\" {kw} {{ type: \"json\" }};\n"),
                format!("export * from \"reexp-pkg\" {kw} {{\n  type: \"json\"\n}}\n"),
                format!("export * as ns from \"reexp-pkg\" {kw} {{ type: \"json\" }};\n"),
            ] {
                assert_eq!(
                    imports_in_source(lang_str, &reexp),
                    vec![("javascript", "reexp-pkg".to_string())],
                    "{lang_str} {kw} reexport imports_in_source: {reexp:?}"
                );
            }
        }

        // JS `assert` error recovery must not corrupt subsequent statements.
        let multi = "import cfg from \"./config.json\" assert { type: \"json\" };\nimport other from \"./other\";\nexport function f() { return other(); }\n";
        let mf = extract_facts(l, multi);
        assert_eq!(
            mf.imports.get("cfg").map(String::as_str),
            Some("./config.json")
        );
        assert_eq!(mf.imports.get("other").map(String::as_str), Some("./other"));
        assert!(mf.top_imports.contains("cfg") && mf.top_imports.contains("other"));
        assert!(mf.defs.iter().any(|d| d.name == "f"));

        // Normal `labeled_statement` with a `source` property must never match the error-recovery query.
        let fp = "lbl: { const o = { source: \"./fake\" }; }\n";
        assert!(extract_facts(l, fp).reexports.is_empty());
        assert!(imports_in_source(lang_str, fp).is_empty());

        // Empty attribute object `with {}` still parses as `export_statement`, so `JS_REEXPORTS` handles it.
        let empty_attr = "export { a } from \"./x\" with {};\n";
        let ef = extract_facts(l, empty_attr);
        assert_eq!(ef.reexports.len(), 1);
        assert_eq!(ef.reexports[0].module, "./x");
    }

    // TypeScript `export type { T } from "./x" with { type: "json" }` also stays an `export_statement`.
    for l in [Lang::Ts, Lang::Tsx] {
        let tf = extract_facts(
            l,
            "export type { T } from \"./x\" with { type: \"json\" };\n",
        );
        assert_eq!(tf.reexports.len(), 1);
        assert_eq!(tf.reexports[0].module, "./x");
    }

    // TypeScript `import fs = require("./x")` and `import type x = require("./y")`:
    // both are wrapped in `import_statement` by `tree-sitter-typescript` and `tree-sitter-tsx`.
    for (l, lang_str) in [(Lang::Ts, "typescript"), (Lang::Tsx, "tsx")] {
        for (src, bound, target) in [
            ("import fs = require(\"./x\");\n", "fs", "./x"),
            ("import type x = require(\"./y\");\n", "x", "./y"),
        ] {
            let facts = extract_facts(l, src);
            assert_eq!(
                facts.imports.get(bound).map(String::as_str),
                Some(target),
                "{lang_str}: {src}"
            );
            assert!(facts.top_imports.contains(bound), "{lang_str} top: {src}");
        }
        assert_eq!(
            imports_in_source(lang_str, "import fs = require(\"chalk\");\n"),
            vec![("javascript", "chalk".to_string())]
        );
        assert_eq!(
            imports_in_source(lang_str, "import type x = require(\"zod\");\n"),
            vec![("javascript", "zod".to_string())]
        );
    }

    // `import_counts()` captures `with`, `assert`, `import = require`, and `import type = require`.
    let cdir = tempfile::tempdir().unwrap();
    std::fs::write(
        cdir.path().join("a.ts"),
        "import cfg from \"pkg-with\" with { type: \"json\" };\n\
         import cfg2 from \"pkg-assert\" assert { type: \"json\" };\n\
         import fs = require(\"pkg-req\");\n\
         import type t = require(\"pkg-type-req\");\n",
    )
    .unwrap();
    let counts = import_counts(cdir.path());
    for pkg in ["pkg_with", "pkg_assert", "pkg_req", "pkg_type_req"] {
        assert!(
            counts
                .iter()
                .any(|((lang, name), n)| *lang == "javascript" && name == pkg && *n == 1),
            "missing {pkg} in {counts:?}"
        );
    }
}

#[test]
fn attribute_reexports_link_calls_through_barrels() {
    for (ext, lang_str, lang) in [
        ("js", "javascript", Lang::Js),
        ("ts", "typescript", Lang::Ts),
        ("tsx", "tsx", Lang::Tsx),
    ] {
        let compiled: Compiled = compile(lang).map(|c| (lang, c)).into_iter().collect();
        let mut w = Worker::new();
        for kw in ["with", "assert"] {
            let def_file = format!("x.{ext}");
            let barrel_named = format!("barrel_named.{ext}");
            let barrel_star = format!("barrel_star.{ext}");
            let barrel_ns = format!("barrel_ns.{ext}");
            let barrel_multi = format!("barrel_multi.{ext}");
            let main_named = format!("main_named.{ext}");
            let main_star = format!("main_star.{ext}");
            let main_multi = format!("main_multi.{ext}");
            let named_src =
                format!("export {{ a, b as c }} from \"./x\" {kw} {{ type: \"json\" }};\n");
            let star_src = format!("export * from \"./x\" {kw} {{ type: \"json\" }};\n");
            let ns_src = format!("export * as ns from \"./x\" {kw} {{ type: \"json\" }};\n");
            let multi_src =
                format!("export {{ a, b as c }} from \"./x\" {kw} {{\n  type: \"json\"\n}}\n");
            let (docs, mut rules) = reexport_project(&[
                (
                    &def_file,
                    "export function a() {}\nexport function b() {}\n",
                ),
                (&barrel_named, &named_src),
                (&barrel_star, &star_src),
                (&barrel_ns, &ns_src),
                (&barrel_multi, &multi_src),
                (
                    &main_named,
                    "import { a, c } from \"./barrel_named\";\nexport function run() { a(); c(); }\n",
                ),
                (
                    &main_star,
                    "import { a } from \"./barrel_star\";\nexport function run() { a(); }\n",
                ),
                (
                    &main_multi,
                    "import { a } from \"./barrel_multi\";\nexport function run() { a(); }\n",
                ),
            ]);
            rules.sort();
            let expected = vec![
                format!("{main_multi}\t2\ta\t{def_file}\timport"),
                format!("{main_named}\t2\ta\t{def_file}\timport"),
                format!("{main_named}\t2\tc\t{def_file}\timport"),
                format!("{main_star}\t2\ta\t{def_file}\timport"),
            ];
            assert_eq!(rules, expected, "{lang_str} {kw}");
            assert!(
                unresolved_names(&docs).is_empty(),
                "{lang_str} {kw} unexpected unresolved: {:?}",
                unresolved_names(&docs)
            );
            // `export * as ns from "./x" with/assert { ... }` preserves namespace-export semantics:
            // skipped from `reexports` (no call-graph forwarding).
            let ns_facts = extract(
                &lang,
                ns_src.as_bytes(),
                &mut w,
                &compiled,
                None,
                &FxHashMap::default(),
            );
            assert!(
                ns_facts.reexports.is_empty(),
                "{lang_str} {kw} namespace reexport should not enter reexports: len={}",
                ns_facts.reexports.len()
            );
        }
    }
}
