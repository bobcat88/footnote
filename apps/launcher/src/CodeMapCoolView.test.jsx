import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import CodeMap from "./CodeMap.jsx";

const worker = { terminate: vi.fn() };
const createLayoutEngine = () => ({ layout: () => new Promise(() => {}), terminateWorker: worker.terminate });

const SAMPLE_MAP = {
  root: "D:/work/atlas",
  blocks: [
    { name: "crates/core", files: 4, symbols: 80, language: "rust", description: "Core engine" },
    { name: "apps/web", files: 3, symbols: 45, language: "typescript", description: "Web UI" },
    { name: "crates/store", files: 2, symbols: 30, language: "rust", description: "Persistence" },
  ],
  links: [
    { from: "apps/web", to: "crates/core", references: 12, symbols: [{ name: "query" }] },
    { from: "crates/core", to: "crates/store", references: 7, symbols: [{ name: "save" }] },
  ],
  bridges: [],
  outside: [],
};

describe("CodeMap Constellation whole-graph toggle (#15)", () => {
  afterEach(() => {
    cleanup();
    worker.terminate.mockClear();
  });

  it("is off by default, toggles on to render constellation, highlights hover neighbors, and inspects clicked node", async () => {
    const user = userEvent.setup();
    const exec = async (cmd) => (cmd === "code-map" ? SAMPLE_MAP : {});

    const { container } = render(<CodeMap root="D:/work/atlas" project="atlas" exec={exec} createLayoutEngine={createLayoutEngine} />);

    const toggle = await screen.findByRole("button", { name: /Constellation/i });
    expect(toggle.getAttribute("aria-pressed")).toBe("false");
    expect(container.querySelector(".cmap-constellation")).toBeNull();

    await user.click(toggle);
    expect(toggle.getAttribute("aria-pressed")).toBe("true");
    expect(worker.terminate).toHaveBeenCalled();
    expect(container.querySelector(".stage > svg:not(.cmap-constellation)")).toBeNull();

    await waitFor(() => {
      expect(container.querySelector(".cmap-constellation")).not.toBeNull();
    });

    const coreNode = container.querySelector('.cm-c-node[data-id="crates/core"]');
    const webNode = container.querySelector('.cm-c-node[data-id="apps/web"]');
    const storeNode = container.querySelector('.cm-c-node[data-id="crates/store"]');
    expect(coreNode).not.toBeNull();
    expect(webNode).not.toBeNull();
    expect(storeNode).not.toBeNull();

    // Hovering apps/web highlights direct neighbor crates/core and dims unrelated crates/store
    fireEvent.mouseEnter(webNode);
    expect(coreNode.classList.contains("is-neighbor")).toBe(true);
    expect(storeNode.classList.contains("is-dim")).toBe(true);
    fireEvent.mouseLeave(webNode);

    // Clicking crates/core selects and inspects it in the detail panel
    await user.click(coreNode);
    expect(coreNode.getAttribute("aria-pressed")).toBe("true");
    expect(screen.getByRole("heading", { level: 2, name: "core" })).toBeTruthy();
  });

  it("renders a static constellation frame when prefers-reduced-motion: reduce is active", async () => {
    const user = userEvent.setup();
    const origMatchMedia = window.matchMedia;
    window.matchMedia = (query) => ({
      matches: query === "(prefers-reduced-motion: reduce)",
      media: query,
      addEventListener: () => {},
      removeEventListener: () => {},
    });

    try {
      const exec = async (cmd) => (cmd === "code-map" ? SAMPLE_MAP : {});
      const { container } = render(<CodeMap root="D:/work/atlas" project="atlas" exec={exec} createLayoutEngine={createLayoutEngine} />);

      const toggle = await screen.findByRole("button", { name: /Constellation/i });
      await user.click(toggle);

      await waitFor(() => {
        const svg = container.querySelector(".cmap-constellation");
        expect(svg).not.toBeNull();
        expect(svg.classList.contains("is-static")).toBe(true);
        expect(svg.getAttribute("data-reduced-motion")).toBe("true");
      });
    } finally {
      window.matchMedia = origMatchMedia;
    }
  });

  it("reuses the ELK worker after a settled layout and terminates it on unmount", async () => {
    const user = userEvent.setup();
    const terminate = vi.fn();
    const layoutFn = vi.fn(async () => ({ children: [], edges: [], width: 100, height: 100 }));
    const makeEngine = vi.fn(() => ({ layout: layoutFn, terminateWorker: terminate }));
    const exec = async (cmd) => (cmd === "code-map" ? SAMPLE_MAP : {});

    const { container, unmount } = render(
      <CodeMap root="D:/work/atlas" project="atlas" exec={exec} createLayoutEngine={makeEngine} />,
    );

    const toggle = await screen.findByRole("button", { name: /Constellation/i });
    await waitFor(() => {
      expect(container.querySelector(".stage > svg > g")?.children.length).toBeGreaterThan(0);
    });

    await user.click(toggle);
    expect(toggle.getAttribute("aria-pressed")).toBe("true");
    expect(terminate).not.toHaveBeenCalled();

    await user.click(toggle);
    expect(toggle.getAttribute("aria-pressed")).toBe("false");
    expect(makeEngine).toHaveBeenCalledTimes(1);
    expect(terminate).not.toHaveBeenCalled();

    unmount();
    expect(terminate).toHaveBeenCalledTimes(1);
  });
});
