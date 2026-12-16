import assert from "node:assert/strict";
import test from "node:test";
import {
  CPP_MODULE_DISMISSED_KEY,
  dismissCppProject,
  formatCppOfferMessage,
  loadDismissedCppProjects,
  shouldOfferCppModule,
} from "./cppModuleOffer.js";

function memoryStorage(initial = {}) {
  const map = new Map(Object.entries(initial));
  return {
    getItem(k) {
      return map.has(k) ? map.get(k) : null;
    },
    setItem(k, v) {
      map.set(k, String(v));
    },
  };
}

test("shouldOfferCppModule returns true only when skippedCppFiles > 0, langCpp not installed, and not dismissed", () => {
  const dismissed = new Set(["D:/work/ignored-cpp"]);

  assert.equal(
    shouldOfferCppModule({
      projectPath: "D:/work/engine",
      skippedCppFiles: 12,
      langCppInstalled: false,
      dismissedProjects: dismissed,
    }),
    true,
  );

  assert.equal(
    shouldOfferCppModule({
      projectPath: "D:/work/engine",
      skippedCppFiles: 0,
      langCppInstalled: false,
      dismissedProjects: dismissed,
    }),
    false,
  );

  assert.equal(
    shouldOfferCppModule({
      projectPath: "D:/work/engine",
      skippedCppFiles: 12,
      langCppInstalled: true,
      dismissedProjects: dismissed,
    }),
    false,
  );

  assert.equal(
    shouldOfferCppModule({
      projectPath: "D:/work/ignored-cpp",
      skippedCppFiles: 12,
      langCppInstalled: false,
      dismissedProjects: dismissed,
    }),
    false,
  );

  assert.equal(
    shouldOfferCppModule({
      projectPath: "",
      skippedCppFiles: 12,
      langCppInstalled: false,
      dismissedProjects: dismissed,
    }),
    false,
  );
});

test("loadDismissedCppProjects and dismissCppProject persist per-project dismissals under footnote.code.cppModuleDismissed", () => {
  const storage = memoryStorage();
  assert.deepEqual([...loadDismissedCppProjects(storage)], []);

  const afterFirst = dismissCppProject(storage, "D:/work/cpp-a");
  assert.equal(afterFirst.has("D:/work/cpp-a"), true);
  assert.equal(afterFirst.has("D:/work/cpp-b"), false);

  const raw = storage.getItem(CPP_MODULE_DISMISSED_KEY);
  assert.deepEqual(JSON.parse(raw), ["D:/work/cpp-a"]);

  const afterSecond = dismissCppProject(storage, "D:/work/cpp-b");
  assert.equal(afterSecond.has("D:/work/cpp-a"), true);
  assert.equal(afterSecond.has("D:/work/cpp-b"), true);

  const reloaded = loadDismissedCppProjects(storage);
  assert.equal(reloaded.has("D:/work/cpp-a"), true);
  assert.equal(reloaded.has("D:/work/cpp-b"), true);
});

test("loadDismissedCppProjects handles malformed or unavailable storage safely", () => {
  const badJson = memoryStorage({ [CPP_MODULE_DISMISSED_KEY]: "{not-json" });
  assert.deepEqual([...loadDismissedCppProjects(badJson)], []);

  const nonArray = memoryStorage({ [CPP_MODULE_DISMISSED_KEY]: JSON.stringify({ a: 1 }) });
  assert.deepEqual([...loadDismissedCppProjects(nonArray)], []);

  assert.deepEqual([...loadDismissedCppProjects(null)], []);
});

test("formatCppOfferMessage formats singular and plural C++ file counts", () => {
  assert.equal(
    formatCppOfferMessage(1),
    "This project has 1 C++ file. Download the C++ module (~3.4 MB) to graph them?",
  );
  assert.equal(
    formatCppOfferMessage(14),
    "This project has 14 C++ files. Download the C++ module (~3.4 MB) to graph them?",
  );
});
