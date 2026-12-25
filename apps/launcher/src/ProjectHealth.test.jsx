import { cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it } from "vitest";
import ProjectHealth from "./ProjectHealth.jsx";

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

const PROJECTS = {
  projects: [
    { name: "alpha", root: "D:/work/alpha", exists: true, code_graph: true },
    { name: "beta", root: "D:/work/beta", exists: true, code_graph: false },
  ],
};

function readinessFixture(codeGraphState, detail, evidence = null, fix = null) {
  return {
    version: 1,
    root: "D:/work/alpha",
    level: codeGraphState === "used" && !fix ? 4 : 2,
    summary: {
      passed: codeGraphState === "used" && !fix ? 38 : 20,
      failed: codeGraphState === "used" && !fix ? 2 : 20,
      total: 40,
      code_graph: codeGraphState,
    },
    criteria: [
      {
        id: "code_graph",
        area: "code_quality",
        level: 3,
        passed: codeGraphState === "used" && !fix,
        evidence,
        detail,
        fix,
      },
    ],
  };
}

describe("ProjectHealth (#661)", () => {
  afterEach(() => cleanup());

  it("is strictly on-demand and runs zero commands on mount", () => {
    const calls = [];
    const exec = async (...args) => {
      calls.push(args);
      return {};
    };
    render(<ProjectHealth projects={PROJECTS} exec={exec} />);
    expect(calls).toEqual([]);
    expect(screen.getByText(/On-demand only/i)).toBeTruthy();
  });

  it("shows loading state while diagnostics are in flight", async () => {
    const user = userEvent.setup();
    const rDef = deferred();
    const sDef = deferred();
    const exec = async (cmd) => (cmd === "readiness" ? rDef.promise : sDef.promise);

    render(<ProjectHealth projects={PROJECTS} exec={exec} />);
    const btn = screen.getByRole("button", { name: /Check health/i });
    await user.click(btn);

    expect(screen.getByText(/Running readiness and stale-anchor diagnostics/i)).toBeTruthy();
    expect(btn.disabled).toBe(true);

    rDef.resolve(readinessFixture("used", "longest verified function `run` spans 22 lines", "src/main.rs:42"));
    sDef.resolve({ counts: { checked_memories: 2, checked_anchors: 3, stale_anchors: 0 }, stale: [] });

    await waitFor(() => {
      expect(screen.getByText("Fresh")).toBeTruthy();
      expect(screen.getByText("src/main.rs:42")).toBeTruthy();
      expect(screen.getByText(/No stale code anchors found/i)).toBeTruthy();
    });
  });

  it("distinguishes absent, inaccessible, and stale code graph states", async () => {
    const user = userEvent.setup();
    let mode = "absent";
    const exec = async (cmd) => {
      if (cmd === "readiness") {
        if (mode === "absent") return readinessFixture("absent", "no code graph found for this repository", null, "footnote code-index .");
        if (mode === "inaccessible") return readinessFixture("unavailable", "code graph could not be opened read-only");
        return readinessFixture("used", "code graph is stale for `src/lib.rs`; re-run footnote code-index", "src/lib.rs:10", "footnote code-index .");
      }
      return { counts: { checked_memories: 0, checked_anchors: 0, stale_anchors: 0 }, stale: [] };
    };

    render(<ProjectHealth projects={PROJECTS} exec={exec} />);
    await user.click(screen.getByRole("button", { name: /Check health/i }));
    await waitFor(() => expect(screen.getByText("Absent")).toBeTruthy());

    mode = "inaccessible";
    await user.click(screen.getByRole("button", { name: /Re-check/i }));
    await waitFor(() => expect(screen.getByText("Inaccessible")).toBeTruthy());

    mode = "stale";
    await user.click(screen.getByRole("button", { name: /Re-check/i }));
    await waitFor(() => {
      expect(screen.getByText("Stale")).toBeTruthy();
      expect(screen.getByText("src/lib.rs:10")).toBeTruthy();
    });
  });

  it("renders error state when both diagnostics fail and partial state when one fails", async () => {
    const user = userEvent.setup();
    let failReadiness = true;
    const exec = async (cmd) => {
      if (cmd === "readiness" && failReadiness) throw new Error("readiness boom");
      if (cmd === "memory-clean") throw new Error("memory db locked");
      return readinessFixture("used", "ok", "src/app.rs:5");
    };

    render(<ProjectHealth projects={PROJECTS} exec={exec} />);
    await user.click(screen.getByRole("button", { name: /Check health/i }));
    await waitFor(() => {
      const alert = screen.getByRole("alert");
      expect(alert.textContent).toContain("Diagnostics failed");
      expect(alert.textContent).toContain("readiness boom");
      expect(alert.textContent).toContain("memory db locked");
    });

    failReadiness = false;
    await user.click(screen.getByRole("button", { name: /Check health/i }));
    await waitFor(() => {
      expect(screen.getByText("Fresh")).toBeTruthy();
      expect(screen.getByRole("alert").textContent).toContain("memory db locked");
    });
  });

  it("distinguishes disappeared, renamed, and modified anchors and supports re-anchor confirmation and undo", async () => {
    const user = userEvent.setup();
    const calls = [];
    let staleList = [
      {
        id: 11,
        scope: "alpha",
        text: "Auth handler uses old_token",
        stale_anchors: [
          { anchor: "src/deleted.rs", kind: "path", reason: "missing_path", suggestions: [] },
          { anchor: "src/old_auth.rs", kind: "path", reason: "missing_path", suggestions: ["src/new_auth.rs"] },
          { anchor: "verify_token", kind: "symbol", reason: "symbol_removed_in_modified_file", suggestions: ["check_token"] },
        ],
      },
    ];

    const exec = async (...args) => {
      calls.push(args);
      if (args[0] === "readiness") {
        return readinessFixture("used", "ok", "src/main.rs:1");
      }
      if (args[0] === "memory-clean" && args[1] === "--stale-anchors") {
        return { counts: { checked_memories: 1, checked_anchors: 3, stale_anchors: staleList[0]?.stale_anchors.length ?? 0 }, stale: staleList };
      }
      if (args[0] === "memory-clean" && args[1] === "--reanchor") {
        staleList = [];
        return { action: "reanchor", id: 11, from: args[5], to: args[7] };
      }
      if (args[0] === "memory-clean" && args[1] === "--undo-reanchor") {
        staleList = [
          {
            id: 11,
            scope: "alpha",
            text: "Auth handler uses old_token",
            stale_anchors: [{ anchor: "src/old_auth.rs", kind: "path", reason: "missing_path", suggestions: ["src/new_auth.rs"] }],
          },
        ];
        return { action: "undo_reanchor", id: 11 };
      }
      return {};
    };

    render(<ProjectHealth projects={PROJECTS} exec={exec} />);
    await user.click(screen.getByRole("button", { name: /Check health/i }));

    await waitFor(() => {
      expect(screen.getByText("Disappeared")).toBeTruthy();
      expect(screen.getByText("Renamed")).toBeTruthy();
      expect(screen.getByText("Modified")).toBeTruthy();
    });

    const proposeButtons = screen.getAllByRole("button", { name: "Propose re-anchor" });
    await user.click(proposeButtons[1]);

    const dialog = screen.getByRole("region", { name: "Confirm re-anchor" });
    expect(dialog.textContent).toContain("src/old_auth.rs");
    expect(screen.getByLabelText("Proposed new anchor").value).toBe("src/new_auth.rs");
    expect(calls.some((c) => c[1] === "--reanchor")).toBe(false);

    await user.click(screen.getByRole("button", { name: "Confirm re-anchor" }));
    await waitFor(() => {
      expect(calls).toContainEqual(["memory-clean", "--reanchor", "11", "--from", "src/old_auth.rs", "--to", "src/new_auth.rs"]);
      expect(screen.getByRole("button", { name: /Undo re-anchor/i })).toBeTruthy();
    });

    await user.click(screen.getByRole("button", { name: /Undo re-anchor/i }));
    await waitFor(() => {
      expect(calls).toContainEqual(["memory-clean", "--undo-reanchor", "11"]);
      expect(screen.getByText("Renamed")).toBeTruthy();
    });
  });

  it("clears stale diagnostic output when switching projects", async () => {
    const user = userEvent.setup();
    const exec = async (cmd) => {
      if (cmd === "readiness") return readinessFixture("used", "ok", "src/main.rs:1");
      return { counts: { checked_memories: 1, checked_anchors: 1, stale_anchors: 0 }, stale: [] };
    };

    render(<ProjectHealth projects={PROJECTS} exec={exec} />);
    await user.click(screen.getByRole("button", { name: /Check health/i }));
    await waitFor(() => expect(screen.getByText("Fresh")).toBeTruthy());

    await user.click(screen.getByRole("option", { name: "beta", hidden: true }));

    expect(screen.queryByText("Fresh")).toBeNull();
    expect(screen.queryByTestId("stale-anchors-block")).toBeNull();
    expect(screen.getByText(/On-demand only/i)).toBeTruthy();
  });
});
