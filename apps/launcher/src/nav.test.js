import { describe, it } from "node:test";
import assert from "node:assert/strict";
import {
  HOTKEY_SCREENS,
  NAV_GROUPS,
  ROUTE_ALIASES,
  SCREENS,
  SETUP_ITEMS,
  countInboxPending,
  hotkeyTarget,
  parseExplicitLauncherRoute,
  parseLauncherRoute,
  resolveLauncherRoute,
} from "./nav.js";

describe("launcher navigation structure (#150)", () => {
  it("organizes daily screens into three human-agent IHM loop groups plus Setup", () => {
    assert.deepEqual(
      NAV_GROUPS.map((g) => ({ id: g.id, items: g.items.map((i) => i.id) })),
      [
        { id: "project-map", items: ["overview", "search", "code", "library"] },
        { id: "review-inbox", items: ["inbox", "memory", "skills"] },
        { id: "telemetry-roi", items: ["usage", "activity"] },
      ],
    );
    assert.deepEqual(
      SETUP_ITEMS.map((i) => i.id),
      ["models", "plugins", "projects", "enterprise"],
    );
  });

  it("maps every navigation and setup item to valid SCREENS metadata", () => {
    const allIds = [
      ...NAV_GROUPS.flatMap((g) => g.items.map((i) => i.id)),
      ...SETUP_ITEMS.map((i) => i.id),
    ];
    assert.equal(new Set(allIds).size, Object.keys(SCREENS).length);
    for (const id of allIds) {
      assert.ok(SCREENS[id]?.title, `Missing title for screen ${id}`);
    }
  });
});

describe("route compatibility & aliases", () => {
  it("preserves every legacy #/<screen> route and #/inbox + #/review alias", () => {
    const legacy = [
      "overview",
      "search",
      "memory",
      "library",
      "code",
      "projects",
      "models",
      "activity",
      "usage",
      "skills",
      "enterprise",
      "inbox",
      "plugins",
    ];
    for (const screen of legacy) {
      assert.deepEqual(parseLauncherRoute(`#/${screen}`), [screen]);
    }
    assert.equal(ROUTE_ALIASES.review, "inbox");
    assert.deepEqual(parseLauncherRoute("#/review"), ["inbox"]);
    assert.deepEqual(parseLauncherRoute("#/review/skills"), ["inbox", "skills"]);
    assert.deepEqual(parseExplicitLauncherRoute("#/inbox/memories"), ["inbox", "memories"]);
    assert.deepEqual(resolveLauncherRoute("", "#/review"), ["inbox"]);
    assert.deepEqual(resolveLauncherRoute("#/library", "#/inbox"), ["library"]);
  });
});

describe("keyboard hotkeys", () => {
  it("keeps Ctrl+1..9 and Ctrl+K targets unchanged", () => {
    assert.deepEqual(HOTKEY_SCREENS, [
      "overview",
      "search",
      "memory",
      "library",
      "code",
      "projects",
      "models",
      "activity",
      "usage",
    ]);
    assert.equal(hotkeyTarget("k"), "search");
    assert.equal(hotkeyTarget("K"), "search");
    assert.equal(hotkeyTarget("1"), "overview");
    assert.equal(hotkeyTarget("3"), "memory");
    assert.equal(hotkeyTarget("9"), "usage");
    assert.equal(hotkeyTarget("0"), null);
  });
});

describe("countInboxPending", () => {
  it("aggregates pending memories, skill edits, auto-docs prompts, missing corpora, and missing code graphs", () => {
    const counts = countInboxPending({
      review: {
        pending: [{ id: 88 }],
        skills_pending: [{ name: "css-transitions" }, { name: "release-checklist" }],
      },
      autoDocs: {
        crawler_enabled: true,
        projects: [{ name: "demo", root: "/work/demo", consent: "pending", libraries: ["react"] }],
      },
      corpora: {
        corpora: [
          { path: "/docs/a", exists: true },
          { path: "/docs/gone", exists: false },
        ],
      },
      docs: { docs: [] },
      projects: {
        projects: [
          { name: "app-a", exists: true, code_graph: true },
          { name: "app-b", exists: true, code_graph: false },
          { name: "missing-proj", exists: false, code_graph: false },
        ],
      },
      status: { products: { code: { built: true, enabled: true } } },
    });

    assert.deepEqual(counts, {
      memories: 1,
      skills: 2,
      autoDocs: 1,
      missingCorpora: 1,
      missingCodeGraphs: 1,
      indexHealth: 2,
      total: 6,
    });
  });

  it("ignores auto-docs when crawler is off and skips code-graph prompts when Code is unavailable", () => {
    const counts = countInboxPending({
      review: { pending: [], skills_pending: [] },
      autoDocs: {
        projects: [{ name: "demo", root: "/work/demo", consent: "pending", libraries: ["react"] }],
      },
      options: { options: [{ key: "library.crawler_enabled", value: false }] },
      projects: {
        projects: [{ name: "app-b", exists: true, code_graph: false }],
      },
      status: { products: { code: { built: false, enabled: true } } },
    });

    assert.deepEqual(counts, {
      memories: 0,
      skills: 0,
      autoDocs: 0,
      missingCorpora: 0,
      missingCodeGraphs: 0,
      indexHealth: 0,
      total: 0,
    });
  });
});
