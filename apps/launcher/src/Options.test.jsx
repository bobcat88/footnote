import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { Options } from "./App.jsx";

afterEach(cleanup);

function toggle(menu, state) {
  const event = new Event("toggle", { bubbles: true });
  Object.defineProperty(event, "newState", { value: state });
  fireEvent(menu, event);
}

describe("Options settings", () => {
  it("reads only on opening and refreshes external changes on reopening", async () => {
    let enabled = false;
    const readHotkey = vi.fn(() => Promise.resolve({ enabled, registered: enabled }));
    const run = vi.fn(() => Promise.resolve({ value: enabled }));
    render(<Options readHotkey={readHotkey} run={run} />);
    const menu = screen.getByRole("dialog", { name: "Options", hidden: true });
    expect(readHotkey).not.toHaveBeenCalled();
    expect(run).not.toHaveBeenCalled();
    toggle(menu, "open");
    await waitFor(() => expect(screen.getByRole("switch", { name: /Global Quick Palette/, hidden: true }).disabled).toBe(false));
    expect(readHotkey).toHaveBeenCalledTimes(1);
    expect(run).toHaveBeenCalledTimes(1);
    expect(screen.getByRole("switch", { name: /Global Quick Palette/, hidden: true }).getAttribute("aria-checked")).toBe("false");
    expect(screen.getByRole("switch", { name: "Check for updates automatically", hidden: true }).getAttribute("aria-checked")).toBe("false");
    enabled = true;
    toggle(menu, "closed");
    toggle(menu, "open");
    await waitFor(() => expect(screen.getByRole("switch", { name: /Global Quick Palette/, hidden: true }).getAttribute("aria-checked")).toBe("true"));
    expect(screen.getByRole("switch", { name: "Check for updates automatically", hidden: true }).getAttribute("aria-checked")).toBe("true");
    expect(readHotkey).toHaveBeenCalledTimes(2);
    expect(run).toHaveBeenCalledTimes(2);
  });

  it("keeps controls disabled while loading, focuses the palette, and reports write errors", async () => {
    let resolveHotkey;
    const readHotkey = () => new Promise((resolve) => { resolveHotkey = resolve; });
    const run = vi.fn(() => Promise.resolve({ value: true }));
    const writeHotkey = vi.fn(() => Promise.reject("write failed"));
    render(<Options readHotkey={readHotkey} run={run} writeHotkey={writeHotkey} />);
    const menu = screen.getByRole("dialog", { name: "Options", hidden: true });
    toggle(menu, "open");
    const control = screen.getByRole("switch", { name: /Global Quick Palette/, hidden: true });
    expect(control.disabled).toBe(true);
    await waitFor(() => expect(document.activeElement?.getAttribute("role")).toBe("radio"));
    await act(async () => resolveHotkey({ enabled: false, registered: false }));
    await waitFor(() => expect(control.disabled).toBe(false));
    fireEvent.click(control);
    expect((await screen.findByRole("alert", { hidden: true })).textContent).toContain("write failed");
  });

  it("retains the previous values after a failed refresh", async () => {
    const readHotkey = vi.fn().mockResolvedValueOnce({ enabled: true, registered: true }).mockRejectedValueOnce("read failed");
    const run = vi.fn().mockResolvedValueOnce({ value: false }).mockRejectedValueOnce("read failed");
    render(<Options readHotkey={readHotkey} run={run} />);
    const menu = screen.getByRole("dialog", { name: "Options", hidden: true });
    toggle(menu, "open");
    const control = screen.getByRole("switch", { name: /Global Quick Palette/, hidden: true });
    await waitFor(() => expect(control.getAttribute("aria-checked")).toBe("true"));
    toggle(menu, "closed");
    toggle(menu, "open");
    await waitFor(() => expect(control.disabled).toBe(false));
    expect(control.getAttribute("aria-checked")).toBe("true");
    expect(screen.getByRole("switch", { name: "Check for updates automatically", hidden: true }).getAttribute("aria-checked")).toBe("false");
  });

  it("uses a single tab stop on the palette radiogroup and moves focus and selection with all four arrow keys", async () => {
    const readHotkey = vi.fn(() => Promise.resolve({ enabled: false, registered: false }));
    const run = vi.fn(() => Promise.resolve({ value: false }));
    render(<Options readHotkey={readHotkey} run={run} />);
    const group = screen.getByRole("radiogroup", { name: "Palette", hidden: true });
    const getRadios = () => within(group).getAllByRole("radio", { hidden: true });

    let radios = getRadios();
    expect(radios.length).toBe(5);
    expect(radios.filter((r) => r.getAttribute("tabindex") === "0")).toHaveLength(1);
    expect(radios.filter((r) => r.getAttribute("tabindex") === "-1")).toHaveLength(4);
    expect(radios[0].getAttribute("aria-checked")).toBe("true");
    expect(radios[0].getAttribute("tabindex")).toBe("0");

    radios[0].focus();
    const steps = [
      ["ArrowRight", 1],
      ["ArrowDown", 2],
      ["ArrowLeft", 1],
      ["ArrowUp", 0],
    ];
    for (const [key, expectedIdx] of steps) {
      await act(async () => {
        fireEvent.keyDown(document.activeElement, { key });
        await new Promise((r) => requestAnimationFrame(r));
      });
      radios = getRadios();
      expect(radios[expectedIdx].getAttribute("aria-checked")).toBe("true");
      expect(radios[expectedIdx].getAttribute("tabindex")).toBe("0");
      expect(radios.filter((r) => r.getAttribute("tabindex") === "0")).toHaveLength(1);
      expect(document.activeElement).toBe(radios[expectedIdx]);
    }
  });
});
