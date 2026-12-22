import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import Library from "./Library.jsx";

describe("Library polling visibility (#907)", () => {
  beforeEach(() => {
    localStorage.clear();
    location.hash = "#/library?mock=1&state=ok";
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("passes nativeVisible: true to both embedding and index-watching pollers", async () => {
    const pollSpy = vi.fn(() => () => {});
    render(<Library poll={pollSpy} />);

    // `fixtures.ok` has a doc site with `index: "building"`, triggering the 5000ms embedding poll.
    await waitFor(() => expect(pollSpy).toHaveBeenCalled());
    const embedCall = pollSpy.mock.calls.find((c) => c[1] === 5000);
    expect(embedCall).toBeTruthy();
    expect(embedCall[2]).toEqual(expect.objectContaining({ nativeVisible: true }));

    // Trigger `watchingIndex` via IndexLocalFolder to exercise the 900ms job poll.
    const indexBtn = await screen.findByRole("button", { name: "Index a local folder" });
    fireEvent.click(indexBtn);
    const confirmBtn = await screen.findByRole("button", { name: "Index this folder" });
    await waitFor(() => expect(confirmBtn.disabled).toBe(false));
    fireEvent.click(confirmBtn);

    await waitFor(() => expect(pollSpy.mock.calls.some((c) => c[1] === 900)).toBe(true));
    const watchCall = pollSpy.mock.calls.find((c) => c[1] === 900);
    expect(watchCall[2]).toEqual(expect.objectContaining({ immediate: true, nativeVisible: true }));
  });
});
