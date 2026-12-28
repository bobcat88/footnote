import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  clampDiffImpactDepth,
  classifyCommand,
  createFootnoteClient,
  installUpdate,
  pollVisible,
  readDeadCode,
  readDiffImpact,
  restartApp,
} from "./data.js";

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
    assert.deepEqual(classifyCommand(["status", "--memory"]), { kind: "read", domain: "status" });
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
    // A GGUF model install with consent also installs the GGUF runtime plugin (#458).
    assert.ok(classifyCommand(["models", "install", "jina-v5-nano", "--yes"]).domains.includes("plugins"));
    assert.equal(classifyCommand(["skills", "sync"]).kind, "mutation");
    assert.equal(classifyCommand(["usage", "--days", "7", "--sync-prices"]).kind, "mutation");
    assert.equal(classifyCommand(["jobs"]).kind, "uncached");
    assert.equal(classifyCommand(["find", "--", "query"]).kind, "uncached");
    assert.equal(classifyCommand(["skills", "diff", "tdd"]).kind, "uncached");
    assert.equal(classifyCommand(["code-impact", "--diff", "--depth", "3", "--root", "/repo"]).kind, "uncached");
    assert.equal(classifyCommand(["code-dead", "--root", "/repo"]).kind, "uncached");
    assert.equal(classifyCommand(["readiness", "/repo", "--json"]).kind, "uncached");
    assert.equal(classifyCommand(["memory-clean", "--stale-anchors", "--root", "/repo"]).kind, "uncached");
    assert.equal(classifyCommand(["memory-clean", "--reanchor", "42", "--from", "a", "--to", "b"]).kind, "mutation");
    assert.equal(classifyCommand(["memory-clean", "--undo-reanchor", "42"]).kind, "mutation");
  });

  it("caches the plugin list and invalidates plugins on install, upgrade, remove, verify and gpu changes (#388)", () => {
    assert.deepEqual(classifyCommand(["plugins", "list"]), { kind: "read", domain: "plugins" });
    const changed = ["plugins", "status", "options"];
    // Even without `--yes`, a pre-approved plugin can install or upgrade at once, so every non-list plugins call invalidates.
    assert.deepEqual(classifyCommand(["plugins", "install", "gpu-vulkan"]), { kind: "mutation", domains: changed });
    assert.deepEqual(classifyCommand(["plugins", "upgrade"]), { kind: "mutation", domains: changed });
    assert.deepEqual(classifyCommand(["plugins", "install", "gpu-vulkan", "--yes"]).domains, changed);
    assert.deepEqual(classifyCommand(["plugins", "install", "gpu-vulkan", "--yes", "--from", "D:/x.dll"]).domains, changed);
    assert.deepEqual(classifyCommand(["plugins", "remove", "gpu-vulkan"]).domains, changed);
    assert.deepEqual(classifyCommand(["plugins", "verify"]).domains, changed);
    assert.deepEqual(classifyCommand(["plugins", "verify", "gpu-vulkan"]).domains, changed);
    assert.deepEqual(classifyCommand(["plugins", "upgrade", "--yes"]).domains, changed);
    assert.ok(classifyCommand(["gpu", "enable"]).domains.includes("plugins"));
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

  it("re-reads corpora after config set library.corpora_dir so the folder is the engine's (#1129)", async () => {
    let dir = "/old";
    const client = createFootnoteClient({
      now: () => 0,
      freshMs: 5000,
      staleMs: 30_000,
      exec: async (args) => {
        if (args[0] === "corpora" && args.length === 1) return { corpora_dir: dir };
        if (args[0] === "config" && args[1] === "set") {
          dir = "/new";
          return { ok: true };
        }
        return {};
      },
    });
    assert.equal((await client.run(["corpora"])).corpora_dir, "/old");
    await client.run(["config", "set", "library.corpora_dir", "/new"]);
    assert.equal((await client.run(["corpora"])).corpora_dir, "/new");
    assert.ok(classifyCommand(["config", "set", "library.corpora_dir", "/new"]).domains.includes("corpora"));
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

  it("invalidates cached plugins list after pre-approved install or upgrade without --yes (#388)", async () => {
    let time = 0;
    let version = 1;
    let listCalls = 0;
    const client = createFootnoteClient({
      now: () => time,
      freshMs: 1500,
      staleMs: 10_000,
      exec: async (args) => {
        if (args[0] === "plugins" && args[1] === "list") {
          listCalls++;
          return { v: version };
        }
        if (args[0] === "plugins" && (args[1] === "install" || args[1] === "upgrade")) {
          version++;
          return { installed: true, pre_approved: true };
        }
        return {};
      },
    });

    assert.equal((await client.run(["plugins", "list"])).v, 1);
    time = 200; // within freshMs -> cache hit
    assert.equal((await client.run(["plugins", "list"])).v, 1);
    assert.equal(listCalls, 1);

    await client.run(["plugins", "install", "pdf-ocr"]);
    assert.equal((await client.run(["plugins", "list"])).v, 2);
    assert.equal(listCalls, 2);

    await client.run(["plugins", "upgrade"]);
    assert.equal((await client.run(["plugins", "list"])).v, 3);
    assert.equal(listCalls, 3);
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

describe("engine call limits", () => {
  it("queues cached reads beyond maxConcurrent and starts them as slots free", async () => {
    const gates = new Map();
    let active = 0;
    let peak = 0;
    const client = createFootnoteClient({
      maxConcurrent: 2,
      exec: (args) => {
        active++;
        peak = Math.max(peak, active);
        const d = deferred();
        gates.set(args[0], d);
        return d.promise.finally(() => active--);
      },
    });
    const runs = ["status", "projects", "activity", "options"].map((c) => client.run([c]));
    await Promise.resolve();
    assert.deepEqual([...gates.keys()], ["status", "projects"]);
    gates.get("status").resolve(1);
    await runs[0];
    await new Promise((r) => setTimeout(r, 0));
    assert.deepEqual([...gates.keys()], ["status", "projects", "activity"]);
    for (const d of gates.values()) d.resolve(0);
    await new Promise((r) => setTimeout(r, 0));
    gates.get("options").resolve(4);
    await Promise.all(runs);
    assert.equal(peak, 2);
  });

  it("does not queue mutations or uncached calls", async () => {
    let calls = 0;
    const client = createFootnoteClient({ maxConcurrent: 1, exec: () => { calls++; return deferred().promise; } });
    client.run(["status"]);
    client.run(["jobs"]);
    client.run(["remember", "x"]);
    await Promise.resolve();
    assert.equal(calls, 3);
  });

  it("maxAgeMs serves a cached read without revalidating past freshMs", async () => {
    let t = 0;
    let calls = 0;
    const client = createFootnoteClient({ now: () => t, exec: async () => ++calls });
    await client.run(["options"]);
    t = 5_000;
    assert.equal(await client.run(["options"], { maxAgeMs: 10_000 }), 1);
    assert.equal(calls, 1);
    assert.equal(await client.run(["options"]), 1); // default: stale hit, background revalidate
    await new Promise((r) => setTimeout(r, 0));
    assert.equal(calls, 2);
  });

  it("shares one call between identical concurrent reads", async () => {
    let calls = 0;
    const client = createFootnoteClient({ exec: () => { calls++; return deferred().promise; } });
    client.run(["docs", "list"]);
    client.run(["docs", "list"]);
    assert.equal(calls, 1);
  });

  it("caps the SWR cache at 128 entries by default and evicts the oldest", async () => {
    const keyOf = (...args) => `\0${args.join("\0")}`;
    let time = 0;
    const client = createFootnoteClient({
      now: () => ++time,
      freshMs: 60_000,
      staleMs: 120_000,
      exec: async (args) => ({ days: args[2] }),
    });

    for (let i = 1; i <= 150; i++) {
      await client.run(["usage", "--days", String(i)]);
    }

    assert.equal(client.cache.size, 128);
    assert.equal(client.cache.has(keyOf("usage", "--days", "1")), false);
    assert.equal(client.cache.has(keyOf("usage", "--days", "22")), false);
    assert.equal(client.cache.has(keyOf("usage", "--days", "23")), true);
    assert.equal(client.cache.has(keyOf("usage", "--days", "150")), true);
  });

  it("refreshes LRU recency on fresh and SWR cache hits", async () => {
    const keyOf = (...args) => `\0${args.join("\0")}`;
    let time = 0;
    const bg = deferred();
    let reads = 0;
    const client = createFootnoteClient({
      now: () => time,
      freshMs: 100,
      staleMs: 1000,
      maxEntries: 3,
      exec: async (args) => {
        reads += 1;
        if (args[2] === "1" && time === 200) return bg.promise;
        return { days: args[2], read: reads };
      },
    });

    await client.run(["usage", "--days", "1"]);
    await client.run(["usage", "--days", "2"]);
    await client.run(["usage", "--days", "3"]);

    // Fresh hit on key 1 moves it to MRU so key 2 is evicted on insert of key 4.
    time = 50;
    await client.run(["usage", "--days", "1"]);
    await client.run(["usage", "--days", "4"]);

    assert.equal(client.cache.size, 3);
    assert.equal(client.cache.has(keyOf("usage", "--days", "2")), false);
    assert.equal(client.cache.has(keyOf("usage", "--days", "1")), true);
    assert.equal(client.cache.has(keyOf("usage", "--days", "3")), true);
    assert.equal(client.cache.has(keyOf("usage", "--days", "4")), true);

    // SWR hit on key 1 moves it to MRU so key 3 is evicted on insert of key 5.
    time = 200;
    const staleHit = await client.run(["usage", "--days", "1"]);
    assert.equal(staleHit.days, "1");
    await client.run(["usage", "--days", "5"]);

    assert.equal(client.cache.size, 3);
    assert.equal(client.cache.has(keyOf("usage", "--days", "3")), false);
    assert.equal(client.cache.has(keyOf("usage", "--days", "1")), true);
    assert.equal(client.cache.has(keyOf("usage", "--days", "4")), true);
    assert.equal(client.cache.has(keyOf("usage", "--days", "5")), true);

    bg.resolve({ days: "1", read: 99 });
    await Promise.resolve();
  });

  it("prunes expired entries on insert before evicting live entries", async () => {
    const keyOf = (...args) => `\0${args.join("\0")}`;
    let time = 0;
    const client = createFootnoteClient({
      now: () => time,
      freshMs: 100,
      staleMs: 1000,
      maxEntries: 3,
      exec: async (args) => ({ days: args[2] }),
    });

    await client.run(["usage", "--days", "1"]);
    time = 800;
    await client.run(["usage", "--days", "2"]);
    await client.run(["usage", "--days", "3"]);

    // At t=1100 key 1 is expired (>= 1000ms) while keys 2 and 3 are still within staleMs.
    time = 1100;
    await client.run(["usage", "--days", "4"]);
    assert.equal(client.cache.size, 3);
    assert.equal(client.cache.has(keyOf("usage", "--days", "1")), false);
    assert.equal(client.cache.has(keyOf("usage", "--days", "2")), true);
    assert.equal(client.cache.has(keyOf("usage", "--days", "3")), true);
    assert.equal(client.cache.has(keyOf("usage", "--days", "4")), true);

    // At t=2500 keys 2, 3, 4 are all expired; inserting key 5 sweeps them all immediately.
    time = 2500;
    await client.run(["usage", "--days", "5"]);
    assert.equal(client.cache.size, 1);
    assert.equal(client.cache.has(keyOf("usage", "--days", "5")), true);
  });
});

describe("pollVisible resume", () => {
  it("skips the resume tick when the last tick is under one period old", () => {
    const doc = makeFakeDoc(false);
    let t = 1000;
    let runs = 0;
    const stop = pollVisible(() => { runs++; }, 5000, { immediate: true, doc, now: () => t });
    assert.equal(runs, 1);
    doc.setHidden(true);
    t = 2000;
    doc.setHidden(false);
    assert.equal(runs, 1);
    t = 7000;
    doc.setHidden(true);
    doc.setHidden(false);
    assert.equal(runs, 2);
    stop();
  });
});

describe("code analysis command helpers (#652)", () => {
  it("clamps diff impact depth to 1..=5 and defaults invalid values to 3", () => {
    assert.equal(clampDiffImpactDepth(undefined), 3);
    assert.equal(clampDiffImpactDepth("abc"), 3);
    assert.equal(clampDiffImpactDepth(0), 1);
    assert.equal(clampDiffImpactDepth(-4), 1);
    assert.equal(clampDiffImpactDepth(2.9), 2);
    assert.equal(clampDiffImpactDepth(9), 5);
  });

  it("builds allowlisted code-impact --diff and code-dead invocations", async () => {
    const calls = [];
    const exec = async (...args) => {
      calls.push(args);
      return { ok: true };
    };
    await readDiffImpact("D:/repo", { depth: 4, exec });
    await readDiffImpact("D:/repo", { depth: 99, exec });
    await readDeadCode("D:/repo", { exec });
    assert.deepEqual(calls, [
      ["code-impact", "--diff", "--depth", "4", "--root", "D:/repo"],
      ["code-impact", "--diff", "--depth", "5", "--root", "D:/repo"],
      ["code-dead", "--root", "D:/repo"],
    ]);
  });
});

it("does not run native-window polls while the window is hidden or after cleanup", async () => {
  let visible = false;
  let calls = 0;
  const stop = pollVisible(() => { calls += 1; }, 10, {
    immediate: true,
    nativeVisible: true,
    isWindowVisible: async () => visible,
  });
  await new Promise((resolve) => setTimeout(resolve, 25));
  assert.equal(calls, 0);
  visible = true;
  await new Promise((resolve) => setTimeout(resolve, 25));
  assert.ok(calls > 0);
  stop();
  const stoppedCalls = calls;
  await new Promise((resolve) => setTimeout(resolve, 20));
  assert.equal(calls, stoppedCalls);
});

it("restartApp asks before it cancels a running download, and only then confirms (#1085)", async () => {
  const sent = [];
  const invoke = async (command, args) => {
    sent.push([command, args]);
    return args?.confirmed ? { live_worker_blocks_restart: false } : { download_active: true };
  };
  await assert.rejects(restartApp({ invoke, ask: () => false }), /download is still running/);
  assert.equal(sent.length, 1, "declined: nothing more is sent");
  await restartApp({ invoke, ask: () => true });
  assert.deepEqual(sent.at(-1), ["restart_app", { confirmed: true }]);
});

it("installUpdate asks before it cancels a running download, and only then confirms (#1223)", async () => {
  const sent = [];
  const invoke = async (command, args) => {
    sent.push([command, args]);
    return args?.confirmed ? { up_to_date: false } : { download_active: true };
  };
  await assert.rejects(installUpdate({ invoke, ask: () => false }), /download is still running/);
  assert.equal(sent.length, 1, "declined: nothing more is sent");
  await installUpdate({ invoke, ask: () => true });
  assert.deepEqual(sent.at(-1), ["install_update", { confirmed: true }]);
});

it("restartApp reports a restart a live worker blocked, never success (#1085)", async () => {
  const invoke = async () => ({ live_worker_blocks_restart: true });
  await assert.rejects(restartApp({ invoke }), /did not restart/);
});

it("maxStaleMs makes a poll wait for a new answer instead of the last period's (#1085)", async () => {
  let at = 0;
  let n = 0;
  const client = createFootnoteClient({ exec: async () => ++n, now: () => at, freshMs: 1_500, staleMs: 30_000 });
  const read = () => client.run(["status", "--memory"], { maxAgeMs: 10_000, maxStaleMs: 10_000 });
  assert.equal(await read(), 1);
  at = 29_999;
  assert.equal(await read(), 2);
});
