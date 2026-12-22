import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import Activity from "./Activity.jsx";
import App from "./App.jsx";
import AutoDocsPanel from "./AutoDocsPanel.jsx";
import ErrorBoundary from "./ErrorBoundary.jsx";
import { fixtures } from "./fixtures.js";
import GpuEmbedding from "./GpuEmbedding.jsx";
import Overview, { Problem } from "./Overview.jsx";
import Sidebar from "./Sidebar.jsx";

describe("launcher split-import smoke renders (#858)", () => {
  beforeEach(() => {
    localStorage.clear();
    location.hash = "#/overview?mock=1&state=ok";
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("mounts <App /> without ReferenceError", async () => {
    render(<App />);
    expect(await screen.findByRole("heading", { level: 1, name: "Overview" })).toBeTruthy();
    expect(await screen.findByText("Claude Code")).toBeTruthy();
  });

  it("mounts <Sidebar collapsed /> with RailKpiBubble and model size", () => {
    render(
      <Sidebar
        status={fixtures.ok.status}
        projects={fixtures.ok.projects}
        inboxCounts={{ total: 2 }}
        screen="overview"
        go={() => {}}
        collapsed
      />,
    );
    expect(screen.getByRole("button", { name: /Click to switch KPI/i })).toBeTruthy();
    expect(screen.getByRole("button", { name: "Code" })).toBeTruthy();
  });

  it("mounts <Sidebar /> expanded showing models on disk size", () => {
    render(
      <Sidebar
        status={fixtures.ok.status}
        projects={fixtures.ok.projects}
        inboxCounts={{ total: 2 }}
        screen="overview"
        go={() => {}}
        collapsed={false}
      />,
    );
    expect(screen.getByText(/MB of models/)).toBeTruthy();
  });

  it("mounts <Overview /> with agents and <Problem error='ENGINE_MISSING' />", async () => {
    render(
      <Overview
        status={fixtures.ok.status}
        projects={fixtures.ok.projects}
        activity={fixtures.ok.activity}
        refresh={() => {}}
        go={() => {}}
      />,
    );
    expect(screen.getByText("Claude Code")).toBeTruthy();
    expect(screen.getAllByRole("img", { name: /MCP server/i }).length).toBeGreaterThan(0);
    cleanup();

    render(<Problem error="ENGINE_MISSING" retry={() => {}} />);
    expect(screen.getByRole("alert")).toBeTruthy();
    const getBtn = screen.getByRole("button", { name: "Get Footnote" });
    fireEvent.click(getBtn);
  });

  it("mounts populated <Activity /> using clip()", async () => {
    location.hash = "#/activity?mock=1&state=ok";
    render(<Activity />);
    expect(await screen.findByText("Most recalled")).toBeTruthy();
    expect(screen.getByText("Memories given")).toBeTruthy();
  });

  it("mounts <AutoDocsPanel /> with existing project rows using clip()", () => {
    render(
      <AutoDocsPanel
        autoDocs={{
          projects: [
            {
              root: "D:/workspace/very-long-project-folder-name/footnote-sample",
              name: "footnote-sample",
              consent: "yes",
              last_run: { quarantined: 0 },
            },
          ],
        }}
        autoEnabled
        autoLocked={false}
        crawlerEnabled
        activeJobs={[]}
        onChanged={() => {}}
      />,
    );
    expect(screen.getByText("footnote-sample")).toBeTruthy();
    expect(screen.getByText("Turn off")).toBeTruthy();
  });

  it("mounts <GpuEmbedding /> while downloading and triggers toggle restart check", async () => {
    const status = {
      ...fixtures.ok.status,
      embedding_device: {
        discrete_gpu: true,
        gpu_name: "RTX 4070",
        vulkan_driver: true,
        gpu_module_built: true,
        addon_installed: false,
        enabled: false,
      },
    };
    const jobs = [
      { id: "gpu-1", kind: "gpu.download", state: "running", done: 10_000_000, total: 50_000_000 },
    ];
    const pollSpy = vi.fn(() => () => {});
    render(
      <GpuEmbedding
        status={status}
        options={[{ key: "library.embed_gpu", value: false, locked: false }]}
        jobs={jobs}
        onChanged={() => {}}
        poll={pollSpy}
      />,
    );
    expect(screen.getByText(/Downloading and verifying/)).toBeTruthy();
    expect(pollSpy).toHaveBeenCalled();
    expect(pollSpy.mock.calls[0][2]).toEqual(expect.objectContaining({ nativeVisible: true }));
    cleanup();

    render(
      <GpuEmbedding
        status={status}
        options={[{ key: "library.embed_gpu", value: false, locked: false }]}
        jobs={[]}
        onChanged={() => {}}
      />,
    );
    const toggle = screen.getByRole("switch", { name: "Embed documents on the GPU" });
    fireEvent.click(toggle);
    await waitFor(() => {
      expect(screen.queryByRole("alert")).toBeNull();
    });
  });

  it("ErrorBoundary shows fallback UI on render error and recovers on Retry", () => {
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    let shouldThrow = true;
    function Flaky() {
      if (shouldThrow) throw new Error("boom from child");
      return <p>Recovered content</p>;
    }

    render(
      <ErrorBoundary>
        <Flaky />
      </ErrorBoundary>,
    );
    expect(screen.getByRole("alert")).toBeTruthy();
    expect(screen.getByText("Something went wrong")).toBeTruthy();
    expect(screen.getByText("boom from child")).toBeTruthy();

    shouldThrow = false;
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(screen.getByText("Recovered content")).toBeTruthy();
    expect(consoleSpy).toHaveBeenCalled();
  });
});
