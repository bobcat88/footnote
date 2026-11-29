import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  REFRESH_DOMAINS,
  classifyCommand,
  createFootnoteClient,
  footnote,
  invalidateCache,
  latestOnly,
  pollVisible,
} from "./data.js";
import { fixtures } from "./fixtures.js";

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makeFakeDoc(initialHidden = false) {
  const listeners = new Map();
  return {
    hidden: initialHidden,
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, new Set());
      listeners.get(type).add(fn);
    },
    removeEventListener(type, fn) {
      listeners.get(type)?.delete(fn);
    },
    setHidden(next) {
      this.hidden = next;
      for (const fn of listeners.get("visibilitychange") ?? []) fn();
    },
    listenerCount(type) {
      return listeners.get(type)?.size ?? 0;
    },
  };
}

describe("classifyCommand", () => {
  it("classifies documented read-only commands into cache domains", () => {
    assert.deepEqual(classifyCommand(["status"]), { kind: "read", domain: "status" });
    assert.deepEqual(classifyCommand(["projects"]), { kind: "read", domain: "projects" });
    assert.deepEqual(classifyCommand(["projects", "--quick"]), { kind: "read", domain: "projects" });
    assert.deepEqual(classifyCommand(["activity", "--days", "30"]), { kind: "read", domain: "activity" });
    assert.deepEqual(classifyCommand(["options"]), { kind: "read", domain: "options" });
    assert.deepEqual(classifyCommand(["models", "list"]), { kind: "read", domain: "models" });
    assert.deepEqual(classifyCommand(["corpora"]), { kind: "read", domain: "corpora" });
    assert.deepEqual(classifyCommand(["docs", "list"]), { kind: "read", domain: "docs" });
    assert.deepEqual(classifyCommand(["docs", "auto"]), { kind: "read", domain: "docs" });
    assert.deepEqual(classifyCommand(["skills", "list"]), { kind: "read", domain: "skills" });
    assert.deepEqual(classifyCommand(["usage", "--days", "7"]), { kind: "read", domain: "usage" });
    assert.deepEqual(classifyCommand(["code-map", "--root", "/repo"]), { kind: "read", domain: "code-map" });
  });

  it("classifies mutating and uncached commands accurately", () => {
    assert.equal(classifyCommand(["config", "set", "memory.skills", "true"]).kind, "mutation");
    assert.equal(classifyCommand(["forget", "42"]).kind, "mutation");
    assert.equal(classifyCommand(["memory-restore", "7"]).kind, "mutation");
    assert.equal(classifyCommand(["projects", "ignore", "app"]).kind, "mutation");
    assert.equal(classifyCommand(["corpora", "remove", "/a.db"]).kind, "mutation");
    // Building a keyword index (#425) changes the Index column of both lists.
    assert.deepEqual(classifyCommand(["docs", "reindex", "react", "--version", "19"]).domains, ["docs", "corpora", "status"]);
    assert.deepEqual(classifyCommand(["corpora", "reindex", "D:/docs/atlas.db"]).domains, ["corpora", "status", "docs"]);
    assert.equal(classifyCommand(["docs", "auto", "--yes", "/repo"]).kind, "mutation");
    assert.equal(classifyCommand(["models", "install", "gte-small"]).kind, "mutation");
    assert.equal(classifyCommand(["skills", "sync"]).kind, "mutation");
    assert.equal(classifyCommand(["usage", "--days", "7", "--sync-prices"]).kind, "mutation");
    assert.equal(classifyCommand(["jobs"]).kind, "uncached");
    assert.equal(classifyCommand(["find", "--", "query"]).kind, "uncached");
    assert.equal(classifyCommand(["skills", "diff", "tdd"]).kind, "uncached");
  });
});

describe("createFootnoteClient SWR cache, dedup, and invalidation", () => {
  it("returns fresh cache hits within freshMs and keys distinct flags separately", async () => {
    let time = 1000;
    const calls = [];
    const client = createFootnoteClient({
      now: () => time,
      freshMs: 1500,
      staleMs: 10_000,
      exec: async (args) => {
        calls.push(args);
        return { cmd: args.join(" "), at: time };
      },
    });

    const a1 = await client.run(["usage", "--days", "7"]);
    time = 2000;
    const a2 = await client.run(["usage", "--days", "7"]);
    const b1 = await client.run(["usage", "--days", "30"]);

    assert.equal(a1, a2);
    assert.equal(calls.length, 2);
    assert.deepEqual(calls, [["usage", "--days", "7"], ["usage", "--days", "30"]]);
    assert.equal(b1.cmd, "usage --days 30");
    assert.equal(client.stats.hits, 1);
  });

  it("serves stale data immediately during SWR window and revalidates in background", async () => {
    let time = 0;
    const bg = deferred();
    let count = 0;
    const client = createFootnoteClient({
      now: () => time,
      freshMs: 1000,
      staleMs: 10_000,
      exec: (args) => {
        count++;
        if (count === 1) return Promise.resolve({ v: 1, args });
        return bg.promise;
      },
    });

    const first = await client.run(["corpora"]);
    assert.equal(first.v, 1);
    assert.equal(count, 1);

    time = 3000; // between freshMs (1000) and staleMs (10000)
    const staleHit = await client.run(["corpora"]);
    assert.equal(staleHit.v, 1);
    assert.equal(client.stats.swrHits, 1);
    assert.equal(count, 2); // background revalidation kicked off while returning v1 immediately

    bg.resolve({ v: 2 });
    await Promise.resolve();
    await Promise.resolve();

    const updated = await client.run(["corpora"]);
    assert.equal(updated.v, 2);
    assert.equal(count, 2);
  });

  it("refetches synchronously once past staleMs", async () => {
    let time = 0;
    let count = 0;
    const client = createFootnoteClient({
      now: () => time,
      freshMs: 1000,
      staleMs: 5000,
      exec: async () => ({ v: ++count }),
    });

    assert.equal((await client.run(["options"])).v, 1);
    time = 6000; // >= staleMs
    assert.equal((await client.run(["options"])).v, 2);
    assert.equal(count, 2);
  });

  it("deduplicates concurrent identical in-flight read calls", async () => {
    const gate = deferred();
    const calls = [];
    const client = createFootnoteClient({
      exec: (args) => {
        calls.push(args);
        if (args[1] === "--days") return Promise.resolve({ days: args[2] });
        return gate.promise;
      },
    });

    const p1 = client.run(["projects"]);
    const p2 = client.run(["projects"]);
    const p3 = client.run(["activity", "--days", "7"]);
    assert.equal(calls.length, 2);

    gate.resolve({ projects: ["a"] });
    const [r1, r2, r3] = await Promise.all([p1, p2, p3]);
    assert.deepEqual(r1, { projects: ["a"] });
    assert.equal(r1, r2);
    assert.deepEqual(r3, { days: "7" });
    assert.equal(client.stats.dedupHits, 1);
  });

  it("invalidates affected domains on successful mutations and prevents stale read overwrite", async () => {
    let time = 100;
    let version = 1;
    const staleRead = deferred();
    const calls = [];
    const client = createFootnoteClient({
      now: () => time,
      freshMs: 5000,
      staleMs: 30_000,
      exec: async (args) => {
        calls.push(args);
        if (args[0] === "corpora" && args.length === 1) {
          if (calls.filter((c) => c[0] === "corpora" && c.length === 1).length === 2) {
            return staleRead.promise;
          }
          return { v: version };
        }
        if (args[0] === "projects" && args.length === 1) return { p: 1 };
        if (args[0] === "corpora" && args[1] === "remove") {
          version = 2;
          return { ok: true };
        }
        if (args[0] === "config" && args[1] === "set") return Promise.reject(new Error("policy locked"));
        return {};
      },
    });

    // Warm corpora at t=100 and projects at t=4000 so at t=7000 corpora enters SWR while projects stays fresh.
    assert.equal((await client.run(["corpora"])).v, 1);
    time = 4000;
    assert.equal((await client.run(["projects"])).p, 1);

    // Trigger background SWR read that lags behind a mutation.
    time = 7000;
    const swrOld = await client.run(["corpora"]);
    assert.equal(swrOld.v, 1);

    // Failed config mutation does not wipe projects/corpora.
    await assert.rejects(client.run(["config", "set", "library.embed_paused", "true"]), /policy locked/);

    // Successful corpora mutation bumps corpora/status/docs generation and invalidates.
    await client.run(["corpora", "remove", "/tmp/c.db"]);

    // Old in-flight read resolves late with stale v1 — must NOT overwrite cache.
    staleRead.resolve({ v: 1 });
    await Promise.resolve();
    await Promise.resolve();

    // Next corpora read fetches live v2, while unaffected projects remains cached.
    const nextCorpora = await client.run(["corpora"]);
    const nextProjects = await client.run(["projects"]);
    assert.equal(nextCorpora.v, 2);
    assert.equal(nextProjects.p, 1);
    assert.equal(calls.filter((c) => c[0] === "projects").length, 1);
  });

  it("always fetches live when force is true and never caches uncached commands", async () => {
    let time = 0;
    let seq = 0;
    const client = createFootnoteClient({
      now: () => time,
      freshMs: 10_000,
      staleMs: 30_000,
      exec: async () => ({ seq: ++seq }),
    });

    assert.equal((await client.run(["status"])).seq, 1);
    assert.equal((await client.run(["status"])).seq, 1);
    assert.equal((await client.run(["status"], { force: true })).seq, 2);
    assert.equal((await client.run(["status"])).seq, 2);

    assert.equal((await client.run(["jobs"])).seq, 3);
    assert.equal((await client.run(["jobs"])).seq, 4);
  });
});

describe("pollVisible", () => {
  it("pauses ticks when hidden, resumes on visibilitychange, and guards overlapping in-flight work", async () => {
    const doc = makeFakeDoc(true);
    let runs = 0;
    const gates = [];

    const stop = pollVisible(
      () => {
        runs++;
        const d = deferred();
        gates.push(d);
        return d.promise;
      },
      25,
      { immediate: true, tickOnResume: true, doc },
    );

    // Starts hidden: should not tick yet.
    assert.equal(runs, 0);
    await new Promise((r) => setTimeout(r, 40));
    assert.equal(runs, 0);

    // Becomes visible: runs immediately, then blocks overlapping interval ticks while in flight.
    doc.setHidden(false);
    assert.equal(runs, 1);
    await new Promise((r) => setTimeout(r, 70));
    assert.equal(runs, 1);

    // Finish first call; next interval runs.
    gates.shift().resolve();
    await new Promise((r) => setTimeout(r, 45));
    assert.ok(runs >= 2, `expected resumed ticks >= 2, got ${runs}`);

    // Hide again and clean up.
    doc.setHidden(true);
    const snapshot = runs;
    await new Promise((r) => setTimeout(r, 40));
    assert.equal(runs, snapshot);

    stop();
    assert.equal(doc.listenerCount("visibilitychange"), 0);
  });
});

describe("Refresh (#298)", () => {
  it("drops the review screens' cached reads, so a skill change replaced outside the window shows", async () => {
    // The engine's sample answers (`?mock=1`), whose pending change is then replaced as an agent would, behind the cache.
    globalThis.location = new URL("http://localhost/?mock=1&state=ok");
    const pending = fixtures.ok["memory-review"].skills_pending[0];
    const shown = pending.revision;
    const revision = async () => (await footnote("memory-review")).skills_pending[0].revision;
    try {
      assert.equal(await revision(), shown);
      pending.revision = shown + 1;
      assert.equal(await revision(), shown, "the cache still serves the replaced revision");
      invalidateCache(REFRESH_DOMAINS);
      assert.equal(await revision(), shown + 1);
    } finally {
      pending.revision = shown;
      delete globalThis.location;
    }
  });

  it("keeps a read started before it from writing its older answer back into the cache", async () => {
    const answers = [deferred(), deferred()];
    let calls = 0;
    const client = createFootnoteClient({
      now: () => 0,
      freshMs: 10_000,
      staleMs: 30_000,
      exec: () => answers[calls++].promise,
    });
    const before = client.run(["memory-review"]);
    client.invalidate(REFRESH_DOMAINS);
    const after = client.run(["memory-review"]);
    assert.equal(calls, 2, "the read after Refresh goes to the engine");
    answers[1].resolve({ revision: 3 });
    assert.deepEqual(await after, { revision: 3 });
    answers[0].resolve({ revision: 2 });
    assert.deepEqual(await before, { revision: 2 }, "its caller still gets its answer");
    assert.deepEqual(await client.run(["memory-review"]), { revision: 3 }, "the cache keeps the fresh answer");
    assert.equal(calls, 2);
  });
});

describe("latestOnly", () => {
  it("tells each read whether a newer one started since, per key (#298)", () => {
    const start = latestOnly();
    const first = start();
    assert.equal(first(), true);
    const second = start();
    assert.equal(first(), false, "a newer read started");
    assert.equal(second(), true);
    const foo = start("foo@global#3");
    const bar = start("bar@global#1");
    assert.equal(foo(), true, "another key does not supersede it");
    start("foo@global#3");
    assert.equal(foo(), false);
    assert.equal(bar(), true);
    assert.equal(second(), true, "keys are counted apart from the unkeyed reads");
  });
});
