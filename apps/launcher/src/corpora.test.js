import assert from "node:assert/strict";
import test from "node:test";
import { classifyImportFile, corpusName, corpusState, partitionOwnCorpora } from "./corpora.js";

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
