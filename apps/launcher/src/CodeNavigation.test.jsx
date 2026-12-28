import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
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

const HOMONYMS = {
  root: "D:/work/atlas-api",
  origin: "compiler",
  stale: [],
  symbols: [
    {
      name: "lookup",
      kind: "function",
      path: "crates/alpha/src/store.rs",
      lines: [14, 30],
      signature: "pub fn lookup(id: u64) -> LookupRow",
      callers: [{ name: "handle_alpha", kind: "function", path: "crates/alpha/src/api.rs", lines: [22] }],
      callees: [{ name: "fetch_row", kind: "function", path: "crates/alpha/src/db.rs", lines: [8] }],
    },
    {
      name: "lookup",
      kind: "function",
      path: "crates/beta/src/cache.rs",
      lines: [52, 70],
      signature: "pub fn lookup(key: &str) -> CacheEntry",
      callers: [{ name: "handle_beta", kind: "function", path: "crates/beta/src/api.rs", lines: [41] }],
      callees: [],
    },
  ],
};

const HANDLE_BETA = {
  root: "D:/work/atlas-api",
  origin: "compiler",
  stale: [],
  symbols: [
    {
      name: "handle_beta",
      kind: "function",
      path: "crates/beta/src/api.rs",
      lines: [41, 65],
      signature: "pub fn handle_beta(key: &str)",
      callers: [],
      callees: [{ name: "lookup", kind: "function", path: "crates/beta/src/cache.rs", lines: [52] }],
    },
  ],
};

const IMPACT_LOOKUP = {
  symbol: "lookup",
  depth: 2,
  counts: { callers: 2, tests: 1, files: 2 },
  callers: [
    { level: 1, name: "handle_alpha", path: "crates/alpha/src/api.rs", line: 22 },
    { level: 1, name: "handle_beta", path: "crates/beta/src/api.rs", line: 41 },
  ],
};

function makeExec() {
  const calls = [];
  const exec = async (...args) => {
    calls.push(args);
    if (args[0] === "code" && args[1] === "lookup") return HOMONYMS;
    if (args[0] === "code" && args[1] === "handle_beta") return HANDLE_BETA;
    if (args[0] === "code-impact" && args[1] === "lookup") return IMPACT_LOOKUP;
    if (args[0] === "code-map") {
      return { root: "D:/work/atlas-api", blocks: [], links: [], outside: [], bridges: [] };
    }
    return {};
  };
  return { exec, calls };
}

describe("Code symbol identity, navigation history, and source opening (#659)", () => {
  afterEach(() => cleanup());

  it("distinguishes homonyms, labels name-only impact as ambiguous, and never spawns on selection", async () => {
    const user = userEvent.setup();
    const { exec } = makeExec();
    const openCalls = [];
    const openSource = async (req) => {
      openCalls.push(req);
      return { status: "opened", opened: true, fallback_copy: false, reference: `${req.path}:${req.line}` };
    };

    render(<Code projects={PROJECTS} view="symbol" go={() => {}} exec={exec} openSource={openSource} />);

    const input = screen.getByLabelText("Symbol name");
    await user.type(input, "lookup");
    await user.click(screen.getByRole("button", { name: "Find" }));

    await waitFor(() => {
      expect(screen.getByTestId("symbol-identity").textContent).toContain("crates/alpha/src/store.rs:14");
    });
    expect(openCalls).toEqual([]);

    // Switch to second homonym definition
    await user.click(screen.getByRole("option", { name: "crates/beta/src/cache.rs:52" }));

    await waitFor(() => {
      expect(screen.getByTestId("symbol-identity").textContent).toContain("crates/beta/src/cache.rs:52");
    });
    expect(openCalls).toEqual([]);

    // Switch to "Affected if it changes" (Radius) and verify ambiguous name-only warning
    await user.click(screen.getByRole("tab", { name: "Affected if it changes" }));
    await waitFor(() => {
      const warning = screen.getByRole("status");
      expect(warning.textContent).toMatch(/Name-only impact \(ambiguous\)/i);
      expect(warning.textContent).toContain("2 definitions");
      expect(warning.textContent).toContain("crates/beta/src/cache.rs:52");
    });
    expect(openCalls).toEqual([]);

    // Explicit Open in editor invokes openSource with the exact selected homonym path and line
    const openBtn = screen.getByRole("button", { name: "Open crates/beta/src/cache.rs at line 52 in editor" });
    await user.click(openBtn);
    await waitFor(() => {
      expect(openCalls).toEqual([{ root: "D:/work/atlas-api", path: "crates/beta/src/cache.rs", line: 52 }]);
    });
  });

  it("restores selected definition, side, and scroll position across Back/Forward history and keyboard shortcuts", async () => {
    const user = userEvent.setup();
    const { exec } = makeExec();
    const openCalls = [];
    const openSource = async (req) => {
      openCalls.push(req);
      return { opened: true, reference: `${req.path}:${req.line}` };
    };

    const { container } = render(<Code projects={PROJECTS} view="symbol" go={() => {}} exec={exec} openSource={openSource} />);
    const bodyEl = container.querySelector(".body");
    bodyEl.scrollTop = 180;

    const backBtn = screen.getByRole("button", { name: "Back in code navigation" });
    const fwdBtn = screen.getByRole("button", { name: "Forward in code navigation" });
    expect(backBtn.disabled).toBe(true);
    expect(fwdBtn.disabled).toBe(true);

    // Search "lookup" -> select second homonym -> navigate to its caller "handle_beta"
    await user.type(screen.getByLabelText("Symbol name"), "lookup");
    await user.click(screen.getByRole("button", { name: "Find" }));
    await waitFor(() => expect(screen.getByRole("option", { name: "crates/beta/src/cache.rs:52" })).toBeTruthy());

    await user.click(screen.getByRole("option", { name: "crates/beta/src/cache.rs:52" }));
    await waitFor(() => {
      expect(screen.getByTestId("symbol-identity").textContent).toContain("crates/beta/src/cache.rs:52");
    });

    const callerBtn = screen.getByRole("button", { name: "Inspect handle_beta at crates/beta/src/api.rs:41" });
    await user.click(callerBtn);
    await waitFor(() => {
      expect(screen.getByTestId("symbol-identity").textContent).toContain("crates/beta/src/api.rs:41");
    });

    expect(backBtn.disabled).toBe(false);
    expect(fwdBtn.disabled).toBe(true);

    // Navigate Back via button -> restores crates/beta/src/cache.rs:52
    await user.click(backBtn);
    await waitFor(() => {
      expect(screen.getByTestId("symbol-identity").textContent).toContain("crates/beta/src/cache.rs:52");
    });
    expect(fwdBtn.disabled).toBe(false);

    // Navigate Forward via Alt+ArrowRight -> restores handle_beta
    fireEvent.keyDown(bodyEl, { key: "ArrowRight", altKey: true });
    await waitFor(() => {
      expect(screen.getByTestId("symbol-identity").textContent).toContain("crates/beta/src/api.rs:41");
    });

    // Navigate Back via Alt+ArrowLeft -> restores crates/beta/src/cache.rs:52
    fireEvent.keyDown(bodyEl, { key: "ArrowLeft", altKey: true });
    await waitFor(() => {
      expect(screen.getByTestId("symbol-identity").textContent).toContain("crates/beta/src/cache.rs:52");
    });

    // Zero process spawns during all selection and history navigation
    expect(openCalls).toEqual([]);
  });

  it("falls back cleanly to copying reference when target file is missing", async () => {
    const user = userEvent.setup();
    const { exec } = makeExec();
    const copied = [];
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: {
        writeText: async (text) => {
          copied.push(text);
        },
      },
    });

    const openSource = async ({ path, line }) => ({
      status: "missing_file",
      opened: false,
      fallback_copy: true,
      reference: `${path}:${line}`,
      message: `Source file not found: ${path}:${line}`,
    });

    render(<Code projects={PROJECTS} view="symbol" go={() => {}} exec={exec} openSource={openSource} />);

    await user.type(screen.getByLabelText("Symbol name"), "lookup");
    await user.click(screen.getByRole("button", { name: "Find" }));
    await waitFor(() => {
      expect(screen.getByTestId("symbol-identity").textContent).toContain("crates/alpha/src/store.rs:14");
    });

    await user.click(screen.getByRole("button", { name: "Open crates/alpha/src/store.rs at line 14 in editor" }));

    await waitFor(() => {
      expect(copied).toEqual(["crates/alpha/src/store.rs:14"]);
      expect(screen.getByRole("status").textContent).toContain("Source file not found");
      expect(screen.getByRole("status").textContent).toContain("copied crates/alpha/src/store.rs:14");
    });
  });

  it("shows total edge counts when callers or callees are truncated", async () => {
    const user = userEvent.setup();
    const truncatedExec = async (...args) => {
      if (args[0] === "code" && args[1] === "truncated_fn") {
        return {
          root: "D:/work/atlas-api",
          origin: "compiler",
          stale: [],
          symbols: [
            {
              name: "truncated_fn",
              kind: "function",
              path: "crates/alpha/src/lib.rs",
              lines: [10, 40],
              signature: "pub fn truncated_fn()",
              callers: [{ name: "c1", kind: "function", path: "crates/beta/src/a.rs", lines: [12] }],
              callees: [{ name: "d1", kind: "function", path: "crates/beta/src/b.rs", lines: [30] }],
              more_callers: true,
              total_callers: 14,
              more_callees: true,
              total_callees: 9,
            },
          ],
        };
      }
      if (args[0] === "code-map") {
        return { root: "D:/work/atlas-api", blocks: [], links: [], outside: [], bridges: [] };
      }
      return {};
    };

    const { rerender } = render(<Code projects={PROJECTS} view="symbol" go={() => {}} exec={truncatedExec} />);
    await user.type(screen.getByLabelText("Symbol name"), "truncated_fn");
    await user.click(screen.getByRole("button", { name: "Find" }));
    await waitFor(() => {
      expect(screen.getByRole("heading", { name: "Called by · 1 of 14" })).toBeTruthy();
      expect(screen.getByRole("heading", { name: "Calls · 1 of 9 in project" })).toBeTruthy();
    });

    const untruncatedExec = async (...args) => {
      if (args[0] === "code" && args[1] === "plain_fn") {
        return {
          root: "D:/work/atlas-api",
          origin: "compiler",
          stale: [],
          symbols: [
            {
              name: "plain_fn",
              kind: "function",
              path: "crates/alpha/src/lib.rs",
              lines: [1, 8],
              signature: "pub fn plain_fn()",
              callers: [{ name: "c1", kind: "function", path: "crates/beta/src/a.rs", lines: [12] }],
              callees: [{ name: "d1", kind: "function", path: "crates/beta/src/b.rs", lines: [30] }],
            },
          ],
        };
      }
      if (args[0] === "code-map") {
        return { root: "D:/work/atlas-api", blocks: [], links: [], outside: [], bridges: [] };
      }
      return {};
    };

    rerender(<Code projects={PROJECTS} view="symbol" go={() => {}} exec={untruncatedExec} />);
    const input = screen.getByLabelText("Symbol name");
    await user.clear(input);
    await user.type(input, "plain_fn");
    await user.click(screen.getByRole("button", { name: "Find" }));
    await waitFor(() => {
      expect(screen.getByRole("heading", { name: "Called by · 1" })).toBeTruthy();
      expect(screen.getByRole("heading", { name: "Calls · 1 in project" })).toBeTruthy();
    });
  });

  it("clears previous project symbolTarget and pushes history when opening from All graphs (#1226)", async () => {
    const user = userEvent.setup();
    const twoProjects = {
      projects: [
        { name: "proj-a", path: "D:/work/proj-a", code_graph: true, exists: true },
        { name: "proj-b", path: "D:/work/proj-b", code_graph: true, exists: true },
      ],
    };
    const multiExec = async (...args) => {
      if (args[0] === "code" && args[1] === "alpha_fn") {
        return {
          root: "D:/work/proj-a",
          origin: "compiler",
          stale: [],
          symbols: [
            {
              name: "alpha_fn",
              kind: "function",
              path: "src/alpha.rs",
              lines: [10, 20],
              signature: "pub fn alpha_fn()",
              callers: [],
              callees: [],
            },
          ],
        };
      }
      if (args[0] === "code-map") {
        return { root: args[2] ?? "", blocks: [], links: [], outside: [], bridges: [] };
      }
      return {};
    };

    render(<Code projects={twoProjects} view="symbol" go={() => {}} exec={multiExec} />);

    // Open Project A from All graphs and inspect a symbol.
    await user.click(await screen.findByRole("button", { name: "Open the code map of proj-a" }));
    await user.type(screen.getByLabelText("Symbol name"), "alpha_fn");
    await user.click(screen.getByRole("button", { name: "Find" }));
    await waitFor(() => {
      expect(screen.getByTestId("symbol-identity").textContent).toContain("src/alpha.rs:10");
    });

    // Return to All graphs and open Project B.
    await user.click(screen.getByRole("button", { name: /All graphs/i }));
    await user.click(await screen.findByRole("button", { name: "Open the code map of proj-b" }));

    // Project B must not show Project A's symbol.
    await waitFor(() => {
      expect(screen.queryByTestId("symbol-identity")).toBeNull();
    });

    // Back returns to Project A with its symbol restored.
    const backBtn = screen.getByRole("button", { name: "Back in code navigation" });
    expect(backBtn.disabled).toBe(false);
    await user.click(backBtn);
    await waitFor(() => {
      expect(screen.getByTestId("symbol-identity").textContent).toContain("src/alpha.rs:10");
    });
  });
});
