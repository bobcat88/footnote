import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { PALETTES, Select, Tip, Toasts, toast } from "./ui.jsx";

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

  it("PALETTES Daylight swatch matches styles.css tokens", () => {
    const daylight = PALETTES.find((p) => p.id === "daylight");
    expect(daylight?.sw).toEqual(["#eceff3", "#0a66d6"]);
  });
});
