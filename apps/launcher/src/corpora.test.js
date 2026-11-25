import assert from "node:assert/strict";
import test from "node:test";
import { corpusName, partitionOwnCorpora } from "./corpora.js";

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
