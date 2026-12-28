import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { PALETTES, Scroll, Select, Tip, Toasts, toast } from "./ui.jsx";

describe("ui controls (#707)", () => {
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
  });

  it("Tip merges existing aria-describedby instead of overwriting it", () => {
    render(
      <Tip tip="Extra tooltip">
        <button type="button" aria-describedby="existing-hint">Action</button>
      </Tip>,
    );
    const btn = screen.getByRole("button", { name: "Action" });
    fireEvent.pointerEnter(btn.parentElement);
    const described = btn.getAttribute("aria-describedby") || "";
    expect(described.split(/\s+/)).toContain("existing-hint");
    expect(described.split(/\s+/).length).toBe(2);
  });

  it("Select ArrowUp focuses the last option when no option is focused (at === -1)", () => {
    render(
      <Select
        value="a"
        label="Fruit"
        options={[
          { value: "a", label: "Apple" },
          { value: "b", label: "Banana" },
          { value: "c", label: "Cherry" },
        ]}
        onChange={() => {}}
      />,
    );
    const listbox = screen.getByRole("listbox", { hidden: true });
    fireEvent.keyDown(listbox, { key: "ArrowUp" });
    expect(document.activeElement?.textContent).toContain("Cherry");
  });

  it("Toasts preserves Undo stickiness and avoids same-ms key collisions", () => {
    vi.useFakeTimers();
    render(<Toasts />);
    act(() => {
      toast("First", "ok");
      toast("Ignored repo", "ok", { action: { label: "Undo", run: () => {} } });
    });
    expect(screen.getByText("Ignored repo")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Undo" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "Dismiss" })).toBeTruthy();
    act(() => {
      vi.advanceTimersByTime(10_000);
    });
    expect(screen.getByText("Ignored repo")).toBeTruthy();
  });

  it("Toasts keeps a sticky note after a later transient one expires (#1128)", () => {
    vi.useFakeTimers();
    render(<Toasts />);
    act(() => {
      toast("Committed abc123", "ok", { sticky: true });
      toast("Copied", "ok");
    });
    expect(screen.getByText("Committed abc123")).toBeTruthy();
    expect(screen.getByText("Copied")).toBeTruthy();
    act(() => {
      vi.advanceTimersByTime(4300);
    });
    expect(screen.queryByText("Copied")).toBeNull();
    expect(screen.getByText("Committed abc123")).toBeTruthy();
  });

  it("Toasts pauses the timer on hover and focus, and resumes after (#1128)", () => {
    vi.useFakeTimers();
    render(<Toasts />);
    act(() => {
      toast("Copied", "ok");
    });
    const region = screen.getByRole("status");
    act(() => {
      vi.advanceTimersByTime(3000);
    });
    fireEvent.mouseEnter(region);
    act(() => {
      vi.advanceTimersByTime(20_000);
    });
    expect(screen.getByText("Copied")).toBeTruthy();
    fireEvent.mouseLeave(region);
    act(() => {
      vi.advanceTimersByTime(1000);
    });
    expect(screen.getByText("Copied")).toBeTruthy();
    act(() => {
      vi.advanceTimersByTime(400);
    });
    expect(screen.queryByText("Copied")).toBeNull();
    act(() => {
      toast("Again", "ok");
    });
    fireEvent.focus(region);
    act(() => {
      vi.advanceTimersByTime(20_000);
    });
    expect(screen.getByText("Again")).toBeTruthy();
  });

  it("Toasts keeps warn and error notes past 4200 ms (#1128)", () => {
    vi.useFakeTimers();
    render(<Toasts />);
    act(() => {
      toast("Careful", "warn");
      toast("Broke", "error");
    });
    act(() => {
      vi.advanceTimersByTime(4300);
    });
    expect(screen.getByText("Broke")).toBeTruthy();
    act(() => {
      vi.advanceTimersByTime(5000);
    });
    expect(screen.queryByText("Broke")).toBeNull();
  });

  it("Toasts gives a replacement normal toast its full 4200 ms after a warning toast runs 5 s (#1221)", () => {
    vi.useFakeTimers();
    render(<Toasts />);
    act(() => {
      toast("Warning note", "warn");
    });
    act(() => {
      vi.advanceTimersByTime(5000);
    });
    expect(screen.getByText("Warning note")).toBeTruthy();
    act(() => {
      toast("Fresh note", "ok");
    });
    expect(screen.getByText("Fresh note")).toBeTruthy();
    act(() => {
      vi.advanceTimersByTime(4199);
    });
    expect(screen.getByText("Fresh note")).toBeTruthy();
    act(() => {
      vi.advanceTimersByTime(2);
    });
    expect(screen.queryByText("Fresh note")).toBeNull();
  });

  it("Toasts renders stacked notes in one container without inline bottom offsets (#1221)", () => {
    vi.useFakeTimers();
    render(<Toasts />);
    act(() => {
      toast("Sticky first", "ok", { sticky: true });
      toast("Sticky second", "warn", { sticky: true });
      toast("Transient top", "ok");
    });
    const region = screen.getByRole("status");
    expect(region.classList.contains("toasts")).toBe(true);
    const items = Array.from(region.querySelectorAll(".toast"));
    expect(items).toHaveLength(3);
    for (const item of items) {
      expect(item.style.bottom).toBe("");
    }
    const css = readFileSync(join(dirname(fileURLToPath(import.meta.url)), "shell.css"), "utf8");
    expect(css).toMatch(/\.toasts\s*\{[^}]*display:\s*flex[^}]*flex-direction:\s*column/);
  });
  it("PALETTES defines all five launcher palettes including Daylight", () => {
    expect(PALETTES.map((p) => p.id)).toEqual(["afterglow", "graphite", "midnight", "ember", "daylight"]);
  });

  it("Tip does not nest <ul> inside a <span> tooltip", () => {
    render(
      <Tip tip={<ul><li>One</li><li>Two</li></ul>}>
        <button type="button">Details</button>
      </Tip>,
    );
    const btn = screen.getByRole("button", { name: "Details" });
    fireEvent.focus(btn.parentElement);
    const tooltip = screen.getByRole("tooltip", { hidden: true });
    expect(tooltip.tagName).toBe("DIV");
    expect(tooltip.closest("span.tip")).toBeNull();
  });

  it("Scroll.seek uses instant behavior when prefers-reduced-motion is reduce", async () => {
    const origMatchMedia = window.matchMedia;
    window.matchMedia = vi.fn().mockImplementation((query) => ({
      matches: query === "(prefers-reduced-motion: reduce)",
      media: query,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    }));
    const scrollToMock = vi.fn();
    try {
      const { container } = render(
        <Scroll label="Test scroll">
          <div style={{ height: 500 }}>Content</div>
        </Scroll>,
      );
      const scrollEl = container.querySelector(".scroll");
      Object.defineProperty(scrollEl, "scrollHeight", { value: 500, configurable: true });
      Object.defineProperty(scrollEl, "clientHeight", { value: 100, configurable: true });
      scrollEl.scrollTo = scrollToMock;
      await act(async () => {
        fireEvent.scroll(scrollEl);
      });
      const rail = await waitFor(() => {
        const el = container.querySelector(".rail");
        expect(el).toBeTruthy();
        return el;
      });
      rail.getBoundingClientRect = () => ({ top: 0, height: 100, left: 0, right: 10, bottom: 100, width: 10 });
      fireEvent.pointerDown(rail, { clientY: 50, pointerId: 1 });
      expect(scrollToMock).toHaveBeenCalled();
      expect(scrollToMock.mock.calls[0][0].behavior).toBe("instant");
    } finally {
      window.matchMedia = origMatchMedia;
    }
  });

  it("Tip hides open popover when its trigger becomes disabled", () => {
    const showPopover = vi.fn();
    const hidePopover = vi.fn();
    const origShow = HTMLElement.prototype.showPopover;
    const origHide = HTMLElement.prototype.hidePopover;
    HTMLElement.prototype.showPopover = showPopover;
    HTMLElement.prototype.hidePopover = hidePopover;
    try {
      const { rerender } = render(
        <Tip tip="Save changes">
          <button type="button" disabled={false}>Save</button>
        </Tip>,
      );
      const btn = screen.getByRole("button", { name: "Save" });
      fireEvent.pointerEnter(btn.parentElement);
      expect(showPopover).toHaveBeenCalled();
      hidePopover.mockClear();

      rerender(
        <Tip tip="Save changes">
          <button type="button" disabled>Save</button>
        </Tip>,
      );
      expect(hidePopover).toHaveBeenCalled();
    } finally {
      HTMLElement.prototype.showPopover = origShow;
      HTMLElement.prototype.hidePopover = origHide;
    }
  });
});
