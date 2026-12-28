import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import Palette from "./Palette.jsx";

const KEY = "footnote.palette.captureDraft";
const run = () => Promise.resolve({ projects: [] });
const remember = vi.fn(() => Promise.resolve({ stored: [{ id: 7, scope: "global", kind: "fact", text: "x" }] }));
const storageProto = () => Object.getPrototypeOf(localStorage);
const box = () => screen.getByRole("combobox");

describe("Quick Palette Capture draft (#1127)", () => {
  beforeEach(() => {
    localStorage.clear();
    history.replaceState(null, "", "/?mode=capture");
  });
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("restores the draft after unmount and remount", () => {
    const first = render(<Palette run={run} remember={remember} />);
    fireEvent.change(box(), { target: { value: "remember the milk" } });
    first.unmount();
    render(<Palette run={run} remember={remember} />);
    expect(box().value).toBe("remember the milk");
  });

  it("clears the stored draft after a successful save", async () => {
    render(<Palette run={run} remember={remember} />);
    fireEvent.change(box(), { target: { value: "a durable fact" } });
    expect(localStorage.getItem(KEY)).toBe("a durable fact");
    fireEvent.keyDown(box(), { key: "Enter" });
    await waitFor(() => expect(localStorage.getItem(KEY)).toBeNull());
    expect(box().value).toBe("");
  });

  it("keeps Capture working when localStorage throws", () => {
    const boom = () => { throw new Error("denied"); };
    vi.spyOn(storageProto(), "getItem").mockImplementation(boom);
    vi.spyOn(storageProto(), "setItem").mockImplementation(boom);
    vi.spyOn(storageProto(), "removeItem").mockImplementation(boom);
    render(<Palette run={run} remember={remember} />);
    fireEvent.change(box(), { target: { value: "still works" } });
    expect(box().value).toBe("still works");
    fireEvent.change(box(), { target: { value: "" } });
    expect(box().value).toBe("");
  });

  it("keeps newly typed capture text and draft when an earlier save resolves (#1226)", async () => {
    let resolveSave;
    const slowRemember = vi.fn(() => new Promise((resolve) => { resolveSave = resolve; }));
    render(<Palette run={run} remember={slowRemember} />);

    fireEvent.change(box(), { target: { value: "first note" } });
    fireEvent.keyDown(box(), { key: "Enter" });
    expect(slowRemember).toHaveBeenCalledTimes(1);

    fireEvent.change(box(), { target: { value: "second note typed in flight" } });
    expect(box().value).toBe("second note typed in flight");
    expect(localStorage.getItem(KEY)).toBe("second note typed in flight");

    resolveSave({ stored: [{ id: 8, scope: "global", kind: "fact", text: "first note" }] });
    await waitFor(() => expect(screen.getByText(/Saved memory #8/i)).toBeTruthy());

    expect(box().value).toBe("second note typed in flight");
    expect(localStorage.getItem(KEY)).toBe("second note typed in flight");
  });
});
