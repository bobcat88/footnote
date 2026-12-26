import { act, cleanup, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import Enterprise from "./Enterprise.jsx";

describe("Enterprise showcase tour", () => {
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
  });

  it("pauses cycling and the 4s timer while the window is blurred", () => {
    vi.useFakeTimers();
    const { container } = render(<Enterprise />);

    const active = () => container.querySelector(".ent-tile.is-active");
    expect(active()?.id).toBe("ent-tab-alias");
    expect(active()?.classList.contains("is-cycling")).toBe(true);

    act(() => {
      window.dispatchEvent(new Event("blur"));
    });
    expect(active()?.id).toBe("ent-tab-alias");
    expect(active()?.classList.contains("is-cycling")).toBe(false);

    act(() => {
      vi.advanceTimersByTime(4500);
    });
    expect(active()?.id).toBe("ent-tab-alias");

    act(() => {
      window.dispatchEvent(new Event("focus"));
    });
    expect(active()?.id).toBe("ent-tab-alias");
    expect(active()?.classList.contains("is-cycling")).toBe(true);

    act(() => {
      vi.advanceTimersByTime(4500);
    });
    expect(active()?.id).toBe("ent-tab-sso-rights");
  });
});
