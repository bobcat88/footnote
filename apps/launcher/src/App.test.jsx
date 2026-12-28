import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import App, { Updater } from "./App.jsx";

// Preload the lazy Projects screen so the first test does not pay the one-time
// transform/import cost inside findByRole's timeout window under CPU load (#1246).
beforeAll(async () => {
  await import("./Projects.jsx");
});

const footnoteRecentMock = vi.fn();

function MockSkills({ onChange }) {
  return (
    <button type="button" onClick={onChange}>
      Trigger status refresh
    </button>
  );
}

const SAMPLE_STATUS = {
  version: "0.34.6",
  products: {
    memory: { built: true, enabled: true, memories: 12, saved_last_7_days: 3, recalls_last_7_days: 9, agents: [] },
    library: { built: true, enabled: true },
    code: { built: true, enabled: true, graphs: 1 },
  },
};

const SAMPLE_PROJECTS = {
  projects: [
    {
      name: "alpha",
      path: "D:/work/alpha",
      exists: true,
      code_graph: true,
      memories: 4,
      first_seen: "2026-11-01",
      last_seen: "2026-12-22",
      git: { uncommitted: 0 },
    },
  ],
  ignored: [],
};

const SAMPLE_ACTIVITY = { days: [], most_used: [] };

function makeLoader(resultsByScope) {
  return vi.fn(async (reads) => {
    const data = [];
    const errors = [];
    let hasSuccess = false;
    for (const [scope] of reads) {
      const entry = resultsByScope[scope];
      if (entry && "error" in entry) {
        data.push(undefined);
        errors.push(entry.error);
      } else {
        data.push(entry?.data);
        errors.push(undefined);
        hasSuccess = true;
      }
    }
    const firstError = errors.find(Boolean);
    if (!hasSuccess && firstError) return { error: firstError, errors };
    if (firstError) return { data, errors, error: firstError };
    return { data };
  });
}

describe("App per-scope error handling (#860)", () => {
  beforeEach(() => {
    localStorage.clear();
    location.hash = "";
    footnoteRecentMock.mockReset();
    footnoteRecentMock.mockResolvedValue({});
  });

  afterEach(() => {
    cleanup();
    localStorage.clear();
    location.hash = "";
  });

  it("keeps Projects screen visible when only activity fails", async () => {
    location.hash = "#/projects";
    const loadScopes = makeLoader({
      status: { data: SAMPLE_STATUS },
      projects: { data: SAMPLE_PROJECTS },
      activity: { error: "activity timed out" },
    });

    render(<App loadScopes={loadScopes} readRecent={footnoteRecentMock} />);

    expect(await screen.findByRole("heading", { name: "alpha", level: 3 }, { timeout: 5000 })).toBeTruthy();
    expect(screen.queryByRole("heading", { name: "Footnote could not read its data" })).toBeNull();
  });

  it("keeps Models screen mounted when status and activity fail with non-missing errors", async () => {
    location.hash = "#/models";
    const loadScopes = makeLoader({
      status: { error: "status timed out" },
      projects: { data: SAMPLE_PROJECTS },
      activity: { error: "activity timed out" },
    });

    render(<App loadScopes={loadScopes} readRecent={footnoteRecentMock} />);

    await waitFor(() => expect(loadScopes).toHaveBeenCalled());
    await waitFor(() => {
      expect(screen.queryByRole("heading", { name: "Footnote could not read its data" })).toBeNull();
      expect(screen.queryByText(/status timed out/)).toBeNull();
    });
  });

  it("shows Problem on Overview when its required activity scope fails", async () => {
    location.hash = "#/overview";
    const loadScopes = makeLoader({
      status: { data: SAMPLE_STATUS },
      projects: { data: SAMPLE_PROJECTS },
      activity: { error: "activity timed out" },
    });

    render(<App loadScopes={loadScopes} readRecent={footnoteRecentMock} />);

    expect(await screen.findByRole("heading", { name: "Footnote could not read its data" })).toBeTruthy();
    expect(screen.getByText("activity timed out")).toBeTruthy();
  });

  it("shows Problem on Projects when the projects scope fails", async () => {
    location.hash = "#/projects";
    const loadScopes = makeLoader({
      status: { data: SAMPLE_STATUS },
      projects: { error: "projects db locked" },
      activity: { data: SAMPLE_ACTIVITY },
    });

    render(<App loadScopes={loadScopes} readRecent={footnoteRecentMock} />);

    expect(await screen.findByRole("heading", { name: "Footnote could not read its data" })).toBeTruthy();
    expect(screen.getByText("projects db locked")).toBeTruthy();
  });

  it("shows Problem on Code when a required scope fails, but not when only activity fails", async () => {
    location.hash = "#/code";
    const activityOnlyFail = makeLoader({
      status: { data: SAMPLE_STATUS },
      projects: { data: SAMPLE_PROJECTS },
      activity: { error: "activity timed out" },
    });

    const { unmount } = render(<App loadScopes={activityOnlyFail} readRecent={footnoteRecentMock} />);
    await waitFor(() => expect(activityOnlyFail).toHaveBeenCalled());
    await waitFor(() => {
      expect(screen.queryByRole("heading", { name: "Footnote could not read its data" })).toBeNull();
      expect(screen.queryByText("activity timed out")).toBeNull();
    });
    unmount();

    const projectsFail = makeLoader({
      status: { data: SAMPLE_STATUS },
      projects: { error: "projects db locked" },
      activity: { data: SAMPLE_ACTIVITY },
    });
    render(<App loadScopes={projectsFail} readRecent={footnoteRecentMock} />);
    expect(await screen.findByRole("heading", { name: "Footnote could not read its data" })).toBeTruthy();
    expect(screen.getByText("projects db locked")).toBeTruthy();
  });

  it("replaces screens globally when any scope reports ENGINE_MISSING", async () => {
    location.hash = "#/projects";
    const loadScopes = makeLoader({
      status: { data: SAMPLE_STATUS },
      projects: { data: SAMPLE_PROJECTS },
      activity: { error: "ENGINE_MISSING" },
    });

    render(<App loadScopes={loadScopes} readRecent={footnoteRecentMock} />);

    expect(await screen.findByRole("heading", { name: "The Footnote engine was not found" })).toBeTruthy();
  });

  it("keeps Enterprise screen accessible even on ENGINE_MISSING", async () => {
    location.hash = "#/enterprise";
    const loadScopes = makeLoader({
      status: { error: "ENGINE_MISSING" },
      projects: { error: "ENGINE_MISSING" },
      activity: { error: "ENGINE_MISSING" },
    });

    render(<App loadScopes={loadScopes} readRecent={footnoteRecentMock} />);

    await waitFor(() => expect(loadScopes).toHaveBeenCalled());
    expect(screen.queryByRole("heading", { name: "The Footnote engine was not found" })).toBeNull();
  });
});

describe("App inbox badge refresh (#1222)", () => {
  beforeEach(() => {
    localStorage.clear();
    location.hash = "#/skills";
    footnoteRecentMock.mockReset();
  });

  afterEach(() => {
    cleanup();
    localStorage.clear();
    location.hash = "";
  });

  it("waits for status, projects, and activity before reading the inbox on initial load", async () => {
    let resolveInitial;
    const loadScopes = vi.fn(() => new Promise((resolve) => {
      resolveInitial = resolve;
    }));
    footnoteRecentMock.mockImplementation(async (_maxAgeMs, cmd) => {
      if (cmd === "memory-review") return { pending: [{ id: 1 }], skills_pending: [] };
      return {};
    });

    render(<App loadScopes={loadScopes} readRecent={footnoteRecentMock} SkillsView={MockSkills} />);

    await waitFor(() => {
      expect(loadScopes).toHaveBeenCalledWith(
        [["status"], ["projects"], ["activity"]],
        { force: false },
      );
    });
    // Initial 3-scope read is still in flight; inbox must not have been queried yet.
    expect(footnoteRecentMock).not.toHaveBeenCalled();

    resolveInitial({ data: [SAMPLE_STATUS, SAMPLE_PROJECTS, SAMPLE_ACTIVITY] });

    await waitFor(() => {
      expect(footnoteRecentMock).toHaveBeenCalled();
    });
    const inboxNav = await screen.findByRole("button", { name: /Review Inbox/i });
    await waitFor(() => {
      expect(inboxNav.textContent).toContain("1");
    });
  });

  it("refreshes inbox badge after a status-only refresh following initial load", async () => {
    let pendingCount = 1;
    footnoteRecentMock.mockImplementation(async (_maxAgeMs, cmd) => {
      if (cmd === "memory-review") {
        const pending = Array.from({ length: pendingCount }, (_, i) => ({ id: i + 1 }));
        return { pending, skills_pending: [] };
      }
      return {};
    });
    const loadScopes = makeLoader({
      status: { data: SAMPLE_STATUS },
      projects: { data: SAMPLE_PROJECTS },
      activity: { data: SAMPLE_ACTIVITY },
    });

    render(<App loadScopes={loadScopes} readRecent={footnoteRecentMock} SkillsView={MockSkills} />);

    const inboxNav = await screen.findByRole("button", { name: /Review Inbox/i });
    await waitFor(() => {
      expect(inboxNav.textContent).toContain("1");
    });
    const callsAfterInit = footnoteRecentMock.mock.calls.length;
    expect(callsAfterInit).toBeGreaterThan(0);

    // Simulate a status-only refresh (e.g. Skills onChange) after pending count changes.
    pendingCount = 3;
    const trigger = await screen.findByRole("button", { name: "Trigger status refresh" });
    fireEvent.click(trigger);

    await waitFor(() => {
      expect(loadScopes).toHaveBeenCalledWith([["status"]], { force: true });
    });
    await waitFor(() => {
      expect(footnoteRecentMock.mock.calls.length).toBeGreaterThan(callsAfterInit);
    });
    await waitFor(() => {
      expect(inboxNav.textContent).toContain("3");
    });
  });
});

describe("Updater active-download confirmation (#1223)", () => {
  afterEach(() => cleanup());

  it("returns to ready state when the user declines updating during a download", async () => {
    const exec = vi.fn(async (...args) => {
      if (args[0] === "config") return { value: false };
      if (args[0] === "update" && args[1] === "--check") return { newer: true, latest: "0.48.0", notes: "" };
      if (args[0] === "update" && args[1] === "--download") return { up_to_date: false };
      return { jobs: [] };
    });
    const install = vi.fn(async () => {
      throw "Footnote did not update: the download is still running.";
    });

    render(<Updater version="0.47.1" exec={exec} install={install} />);
    fireEvent.click(screen.getByRole("button", { name: /check/i }));
    const dlBtn = await screen.findByRole("button", { name: /Download 0\.48\.0/i });
    fireEvent.click(dlBtn);
    const restartBtn = await screen.findByRole("button", { name: /Restart to update to 0\.48\.0/i });
    fireEvent.click(restartBtn);

    await waitFor(() => expect(install).toHaveBeenCalledTimes(1));
    expect(await screen.findByRole("button", { name: /Restart to update to 0\.48\.0/i })).toBeTruthy();
  });
});

describe("App update error banner (#1227)", () => {
  beforeEach(() => {
    localStorage.clear();
    location.hash = "#/projects";
    footnoteRecentMock.mockReset();
    footnoteRecentMock.mockResolvedValue({});
  });

  afterEach(() => {
    cleanup();
    localStorage.clear();
    location.hash = "";
  });

  it("renders a complete sentence when installer exit_code is null", async () => {
    const loadScopes = makeLoader({
      status: { data: SAMPLE_STATUS },
      projects: { data: SAMPLE_PROJECTS },
      activity: { data: SAMPLE_ACTIVITY },
    });
    const readUpdateError = vi.fn().mockResolvedValue({ version: "0.48.0", exit_code: null });

    render(<App loadScopes={loadScopes} readRecent={footnoteRecentMock} readUpdateError={readUpdateError} />);

    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("Footnote update 0.48.0 failed (the installer could not start). Please try the update again.");
  });

  it("includes installer exit code when exit_code is present", async () => {
    const loadScopes = makeLoader({
      status: { data: SAMPLE_STATUS },
      projects: { data: SAMPLE_PROJECTS },
      activity: { data: SAMPLE_ACTIVITY },
    });
    const readUpdateError = vi.fn().mockResolvedValue({ version: "0.48.0", exit_code: 17 });

    render(<App loadScopes={loadScopes} readRecent={footnoteRecentMock} readUpdateError={readUpdateError} />);

    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("Footnote update 0.48.0 failed (installer exit code 17). Please try the update again.");
  });
});
