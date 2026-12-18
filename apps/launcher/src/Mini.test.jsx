import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import Mini from "./Mini.jsx";

const immediatePoll = (fn) => {
  fn();
  return () => {};
};

describe("Mini window", () => {
  const footnoteMock = vi.fn();

  beforeEach(() => {
    footnoteMock.mockReset();
    localStorage.clear();
    Element.prototype.scrollTo = vi.fn();
  });

  afterEach(() => {
    cleanup();
  });

  it("polls status --memory instead of full status and renders all cards", async () => {
    footnoteMock.mockImplementation((...args) => {
      if (args[0] === "status" && args[1] === "--memory") {
        return Promise.resolve({
          products: {
            memory: {
              built: true,
              enabled: true,
              memories: 42,
              saved_last_7_days: 5,
              recalls_last_7_days: 19,
              daemon_running: true,
              agents: [{ agent: "claude-code", hooks: true, mcp_server: true }],
            },
          },
        });
      }
      if (args[0] === "usage") {
        return Promise.resolve({ totals: { input: 100, output: 50, api_price_usd: 0.12, requests: 3 } });
      }
      if (args[0] === "projects") {
        return Promise.resolve({ projects: [{ name: "fn", code_graph: true, git: { uncommitted: 0 } }] });
      }
      if (args[0] === "options") {
        return Promise.resolve({ options: [{ key: "library.enabled", value: true }] });
      }
      return Promise.resolve({});
    });

    render(<Mini run={footnoteMock} poll={immediatePoll} />);

    expect(await screen.findByText("42")).toBeTruthy();
    expect(screen.getByText("5 saved · 19 recalls this week")).toBeTruthy();
    expect(screen.getByText("On · 1")).toBeTruthy();
    expect(screen.getByText("Docs search on · 1 code graphs")).toBeTruthy();

    expect(footnoteMock).toHaveBeenCalledWith("status", "--memory");
    expect(footnoteMock).not.toHaveBeenCalledWith("status");
  });

  it("Mini.to uses instant scroll behavior when prefers-reduced-motion is reduce", async () => {
    const origMatchMedia = window.matchMedia;
    window.matchMedia = vi.fn().mockImplementation((query) => ({
      matches: query === "(prefers-reduced-motion: reduce)",
      media: query,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    }));
    footnoteMock.mockResolvedValue({});
    try {
      render(<Mini run={footnoteMock} poll={immediatePoll} />);
      Element.prototype.scrollTo.mockClear();
      fireEvent.keyDown(window, { key: "ArrowRight" });
      expect(Element.prototype.scrollTo).toHaveBeenCalled();
      expect(Element.prototype.scrollTo.mock.calls[0][0].behavior).toBe("instant");
    } finally {
      window.matchMedia = origMatchMedia;
    }
  });

  it("wires tablist aria-controls, roving tabIndex, and matching tabpanel slides", () => {
    footnoteMock.mockResolvedValue({});
    render(<Mini run={footnoteMock} poll={immediatePoll} />);

    const tabs = screen.getAllByRole("tab");
    const panels = screen.getAllByRole("tabpanel", { hidden: true });
    expect(tabs.length).toBe(panels.length);
    expect(tabs[0].getAttribute("tabindex")).toBe("0");
    expect(tabs[1].getAttribute("tabindex")).toBe("-1");
    for (let i = 0; i < tabs.length; i++) {
      expect(tabs[i].getAttribute("aria-controls")).toBe(panels[i].id);
      expect(panels[i].id).toBeTruthy();
    }
  });

  it("ignores onScroll when track clientWidth is 0 instead of producing NaN", () => {
    footnoteMock.mockResolvedValue({});
    const { container } = render(<Mini run={footnoteMock} poll={immediatePoll} />);
    const track = container.querySelector(".mw-track");
    Object.defineProperty(track, "clientWidth", { value: 0, configurable: true });
    Object.defineProperty(track, "scrollLeft", { value: 0, configurable: true });
    fireEvent.scroll(track);
    const tabs = screen.getAllByRole("tab");
    expect(tabs.some((t) => t.getAttribute("aria-selected") === "true")).toBe(true);
  });
});
