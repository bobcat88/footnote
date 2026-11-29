import assert from "node:assert/strict";
import test from "node:test";
import { fixtures } from "./fixtures.js";
import {
  activeIndexJobs,
  canBuildIndex,
  classifyImportFile,
  corporaDirView,
  corpusName,
  corpusState,
  folderIndexing,
  indexState,
  partitionOwnCorpora,
  siteCrawling,
} from "./corpora.js";

test("partitionOwnCorpora excludes doc DBs and counts missing entries", () => {
  const docs = [{ db: "C:\\Users\\sample\\AppData\\Local\\footnote\\docs\\react\\19.db" }];
  const corpora = [
    { path: "C:/Users/sample/AppData/Local/footnote/docs/react/19.db", exists: true },
    { path: "D:/docs/atlas.db", exists: true },
    { path: "C:/wt/bench/work/run1/ens/k.db", exists: false },
    { path: "E:/old/handbook.db", exists: false },
  ];
  const { own, missingCount } = partitionOwnCorpora(corpora, docs);
  assert.equal(own.length, 3);
  assert.equal(missingCount, 2);
  assert.equal(corpusName("D:/docs/atlas.db"), "atlas");
  assert.equal(corpusName("C:/docs/rust-perf-book/latest.db"), "rust-perf-book (latest)");
});

test("classifyImportFile accepts local .db and .fnbundle paths only", () => {
  assert.equal(classifyImportFile("D:/docs/atlas.db"), "db");
  assert.equal(classifyImportFile("D:\\docs\\ATLAS.DB"), "db");
  assert.equal(classifyImportFile("C:/bundles/sqlite-guide-3.47.fnbundle"), "bundle");
  assert.equal(classifyImportFile("C:/bundles/REACT.FNBUNDLE"), "bundle");
  assert.equal(classifyImportFile("D:/docs/notes.sqlite"), null);
  assert.equal(classifyImportFile("D:/docs/readme.txt"), null);
  assert.equal(classifyImportFile("D:/docs/.db"), null);
  assert.equal(classifyImportFile("https://example.com/a.fnbundle"), null);
  assert.equal(classifyImportFile(""), null);
});

test("a corpus that could not be checked is shown as unreadable and not counted as missing", () => {
  const corpora = [
    { path: "D:/docs/atlas.db", exists: true },
    { path: "E:/old/handbook.db", exists: false },
    { path: "Z:/library/specs.db", exists: null },
  ];
  const { own, missingCount } = partitionOwnCorpora(corpora, []);
  assert.equal(missingCount, 1);
  assert.deepEqual(own.map((c) => corpusState(c).label), ["On disk", "Missing", "Unreadable"]);
  assert.match(corpusState({ exists: null }).tip, /keeps it/);
});

test("corporaDirView resolves default, custom, and policy-locked folders and activeIndexJobs filters running indexers", () => {
  const def = corporaDirView([{ key: "library.corpora_dir", value: "", locked: false }], { corpora_dir: "C:/state/corpora" });
  assert.deepEqual(def, { path: "C:/state/corpora", isCustom: false, locked: false, reason: null });

  const custom = corporaDirView([{ key: "library.corpora_dir", value: "D:/TeamCorpora", locked: false }], { corpora_dir: "D:/TeamCorpora" });
  assert.deepEqual(custom, { path: "D:/TeamCorpora", isCustom: true, locked: false, reason: null });

  const locked = corporaDirView(
    [{ key: "library.corpora_dir", value: "E:/PolicyCorpora", locked: true, reason: "managed laptops" }],
    { corpora_dir: "E:/PolicyCorpora", corpora_dir_locked: true, corpora_dir_reason: "managed laptops" },
  );
  assert.deepEqual(locked, { path: "E:/PolicyCorpora", isCustom: true, locked: true, reason: "managed laptops" });

  assert.deepEqual(
    activeIndexJobs([
      { id: "1", kind: "library.index", state: "running", label: "notes" },
      { id: "2", kind: "library.index", state: "done", label: "old" },
      { id: "3", kind: "docs.embed", state: "running", label: "react" },
    ]).map((j) => j.id),
    ["1"],
  );
});

test("indexState labels and explains each keyword index state (#425)", () => {
  assert.deepEqual(
    ["built", "stale", "missing", "building", null, undefined].map((i) => indexState(i).label),
    ["Built", "Stale", "Missing", "Building", "–", "–"],
  );
  assert.equal(indexState("missing").tone, "warn");
  assert.equal(indexState("built").tone, "");
  assert.match(indexState("missing").tip, /slower full-text scan/);
  assert.match(indexState("stale").tip, /behind/);
  // A build this window started reads as building whatever the last list said.
  assert.equal(indexState("missing", true).label, "Building");
  for (const i of ["built", "stale", "missing", "building", null]) assert.ok(indexState(i).tip.length > 0, i);
});

test("canBuildIndex is off while busy, crawling, building or without an index", () => {
  assert.equal(canBuildIndex("missing"), true);
  assert.equal(canBuildIndex("built"), true, "rebuilding a current index only checks it");
  assert.equal(canBuildIndex("stale", { busy: true }), false);
  assert.equal(canBuildIndex("stale", { crawling: true }), false);
  assert.equal(canBuildIndex("stale", { building: true }), false);
  assert.equal(canBuildIndex("building"), false);
  assert.equal(canBuildIndex(null), false);
  assert.equal(canBuildIndex(undefined), false);
});

test("siteCrawling and folderIndexing read running jobs only", () => {
  const jobs = [
    { kind: "docs.crawl", state: "running", label: "react" },
    { kind: "docs.crawl", state: "done", label: "vue" },
    { kind: "library.index", state: "running", label: "handbook" },
    { kind: "library.index", state: "failed", label: "atlas" },
  ];
  assert.equal(siteCrawling(jobs, "react"), true);
  assert.equal(siteCrawling(jobs, "vue"), false);
  assert.equal(siteCrawling(null, "react"), false);
  assert.equal(folderIndexing(jobs, "C:\\Users\\me\\corpora\\handbook.db"), true);
  assert.equal(folderIndexing(jobs, "C:/Users/me/corpora/handbook-3fa9c1.db"), true);
  assert.equal(folderIndexing(jobs, "C:/Users/me/corpora/handbooks.db"), false);
  // Another folder whose slug only starts the same is not blocked.
  assert.equal(folderIndexing(jobs, "C:/Users/me/corpora/handbook-notes.db"), false);
  assert.equal(folderIndexing(jobs, "C:/Users/me/corpora/handbook-3fa9c1x.db"), false);
  assert.equal(folderIndexing(jobs, "D:/docs/atlas.db"), false);
});

test("fixtures give every doc row and on-disk folder corpus an index state", () => {
  const states = new Set(["built", "stale", "missing", "building"]);
  const docs = fixtures.ok["docs list"].docs;
  assert.ok(docs.every((d) => states.has(d.index)), "every doc row");
  assert.deepEqual([...new Set(docs.map((d) => d.index))].sort(), [...states].sort(), "one of each state");
  const { own } = partitionOwnCorpora(fixtures.ok.corpora.corpora, docs);
  assert.ok(own.filter((c) => c.exists === true).every((c) => states.has(c.index)), "every folder corpus on disk");
});
