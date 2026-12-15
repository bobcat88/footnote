import { cleanup, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it } from "vitest";
import Code from "./Code.jsx";

const PROJECTS = {
  projects: [
    {
      name: "atlas-api",
      path: "D:/work/atlas-api",
      code_graph: true,
      exists: true,
    },
  ],
};

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe("Code analysis views (#652)", () => {
  afterEach(() => cleanup());

  it("runs zero automatic analysis on startup or tab open before user action", () => {
    const calls = [];
    const exec = async (...args) => {
      calls.push(args);
      return {};
    };

    const { rerender } = render(<Code projects={PROJECTS} view="impact" go={() => {}} exec={exec} />);
    expect(calls).toEqual([]);
    expect(screen.getByRole("button", { name: "Analyze current changes" })).toBeTruthy();

    rerender(<Code projects={PROJECTS} view="dead" go={() => {}} exec={exec} />);
    expect(calls).toEqual([]);
    expect(screen.getByRole("button", { name: "Scan unused candidates" })).toBeTruthy();
  });

  it("shows loading and then empty diff-impact state on demand", async () => {
    const user = userEvent.setup();
    const pending = deferred();
    const calls = [];
    const exec = (...args) => {
      calls.push(args);
      return pending.promise;
    };

    render(<Code projects={PROJECTS} view="impact" go={() => {}} exec={exec} />);
    const btn = screen.getByRole("button", { name: "Analyze current changes" });
    await user.click(btn);

    expect(calls).toEqual([["code-impact", "--diff", "--depth", "3", "--root", "D:/work/atlas-api"]]);
    expect(btn.disabled).toBe(true);
    expect(screen.getByRole("status", { name: "Analyzing current changes" })).toBeTruthy();

    pending.resolve({
      mode: "diff",
      depth: 3,
      origin: "compiler",
      changed_files: [],
      changed_symbols: [],
      callers: [],
      tests: [],
      files: [],
      blocks: [],
      untracked_files: [],
      stale: [],
      counts: { changed_files: 0, changed_symbols: 0, callers: 0, tests: 0, files: 0 },
    });

    await waitFor(() => {
      expect(screen.getByText(/No pending working-tree changes against/i)).toBeTruthy();
    });
    expect(screen.getByRole("button", { name: "Refresh diff impact" }).disabled).toBe(false);
  });

  it("renders diff-impact files, symbols, tests, stale-graph warning, and truncation limits", async () => {
    const user = userEvent.setup();
    const exec = async () => ({
      mode: "diff",
      depth: 3,
      origin: "compiler",
      changed_files: [{ path: "crates/store/src/orders.rs" }],
      changed_symbols: [
        { name: "save_order", kind: "function", path: "crates/store/src/orders.rs", lines: [18, 44] },
      ],
      callers: [
        { level: 1, name: "create_order", kind: "function", path: "crates/http/src/orders.rs", line: 40 },
      ],
      tests: [
        { level: 2, name: "creates_an_order", kind: "function", path: "tests/orders.rs", line: 5 },
      ],
      files: ["crates/http/src/orders.rs", "tests/orders.rs"],
      blocks: ["crates/http", "tests"],
      untracked_files: [],
      stale: ["crates/store/src/orders.rs"],
      graph: {
        reparsed: 1,
        reparsed_note: "these files were re-parsed after edits: their links are graded `resolved` until `footnote code-index` runs the precise pass again",
      },
      counts: {
        changed_files: 1,
        changed_symbols: 1,
        callers: 60,
        tests: 2,
        files: 2,
      },
    });

    render(<Code projects={PROJECTS} view="impact" go={() => {}} exec={exec} />);
    await user.click(screen.getByRole("button", { name: "Analyze current changes" }));

    await waitFor(() => {
      expect(screen.getByText("save_order")).toBeTruthy();
    });
    expect(screen.getByText("create_order")).toBeTruthy();
    expect(screen.getByText("creates_an_order")).toBeTruthy();
    expect(screen.getAllByText("crates/http/src/orders.rs").length).toBeGreaterThan(0);
    expect(screen.getByText(/Traversal limit: 3 hops/)).toBeTruthy();
    expect(screen.getByText(/Truncated to engine limit: showing 1 of 60 callers and 1 of 2 tests/)).toBeTruthy();
    expect(screen.getByText(/Changed since indexing: crates\/store\/src\/orders\.rs/)).toBeTruthy();
    expect(screen.getByText(/these files were re-parsed after edits/)).toBeTruthy();
  });

  it("renders error state when diff-impact or dead-code fails", async () => {
    const user = userEvent.setup();
    const exec = async () => Promise.reject("ENGINE_MISSING");

    render(<Code projects={PROJECTS} view="impact" go={() => {}} exec={exec} />);
    await user.click(screen.getByRole("button", { name: "Analyze current changes" }));

    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("The Footnote engine was not found.");
  });

  it("renders dead-code candidates and labels unreferenced programs as hypotheses", async () => {
    const user = userEvent.setup();
    const calls = [];
    const exec = async (...args) => {
      calls.push(args);
      return {
        programs: [
          {
            program: "ORPHAN1",
            path: "cobol/ORPHAN1.cbl",
            line: 2,
            status: "UnreferencedInTheseSources",
            status_label: "unreferenced in these sources",
            callers_count: 0,
            total_labels: 4,
            reachable_labels: 3,
            dead_candidates: [
              { name: "DEAD-PARA", is_section: false, line: 42, end_line: 48, signature: "DEAD-PARA." },
            ],
          },
        ],
        unreferenced_programs: ["ORPHAN1"],
        total_programs: 1,
        total_labels: 4,
        total_dead_candidates: 1,
      };
    };

    render(<Code projects={PROJECTS} view="dead" go={() => {}} exec={exec} />);
    await user.click(screen.getByRole("button", { name: "Scan unused candidates" }));

    await waitFor(() => {
      expect(screen.getByText("DEAD-PARA")).toBeTruthy();
    });
    expect(calls).toEqual([["code-dead", "--root", "D:/work/atlas-api"]]);
    expect(screen.getByText(/not guaranteed dead code/i)).toBeTruthy();

    const aside = screen.getByRole("heading", { name: "Unreferenced in these sources" }).closest("aside");
    expect(within(aside).getByText("ORPHAN1")).toBeTruthy();
    expect(within(aside).getByText("unreferenced in these sources")).toBeTruthy();
  });

  it("renders empty state for dead-code when no COBOL programs are indexed", async () => {
    const user = userEvent.setup();
    const exec = async () => ({
      programs: [],
      unreferenced_programs: [],
      total_programs: 0,
      total_labels: 0,
      total_dead_candidates: 0,
    });

    render(<Code projects={PROJECTS} view="dead" go={() => {}} exec={exec} />);
    await user.click(screen.getByRole("button", { name: "Scan unused candidates" }));

    await waitFor(() => {
      expect(screen.getByText("No indexed COBOL programs found in this project.")).toBeTruthy();
    });
  });
});
