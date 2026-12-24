// `memo(Row)` holds in the Memory page and the review inbox: a row renders again only when its own props change.
// Which rows rendered is read off a getter on `kind`, which only a row's render reads (twice when open, hence the set).
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";

// A fake of the app's bridge, in place before data.js decides it is in the app: it hands the page these very objects.
const bridge = vi.hoisted(() => {
  const state = { renders: [], answers: {} };
  window.__TAURI_INTERNALS__ = {
    invoke: async (_command, { args }) => state.answers[args[0]] ?? {},
  };
  return state;
});

const memory = (id) => ({
  id,
  scope: "global",
  text: `Memory number ${id}`,
  observed_at: "2026-12-01",
  tags: [],
  get kind() {
    bridge.renders.push(id);
    return "fact";
  },
});

let Memory, ReviewInbox, invalidateCache;
beforeAll(async () => {
  ({ invalidateCache } = await import("./data.js"));
  Memory = (await import("./Memory.jsx")).default;
  ReviewInbox = (await import("./ReviewInbox.jsx")).default;
});

afterEach(() => {
  cleanup();
  invalidateCache(["memory", "skills", "docs", "corpora", "options"]);
  bridge.renders.length = 0;
});

const settle = () => act(() => new Promise((resolve) => setTimeout(resolve, 0)));
const renderedDuring = async (action) => {
  bridge.renders.length = 0;
  await act(async () => { action(); });
  return [...new Set(bridge.renders)];
};
const name = (id) => screen.getByRole("button", { name: `Memory number ${id}` });

describe("memo(Row)", () => {
  it("renders only the rows that change on the Memory page", async () => {
    bridge.answers = {
      "memory-list": { memories: [1, 2, 3, 4, 5].map(memory), total: 5, scopes: [] },
      "memory-review": { pending: [memory(9)] },
    };
    render(<Memory />);
    await settle();
    expect(name(5)).toBeTruthy();
    expect(name(9)).toBeTruthy();

    const filter = screen.getByRole("textbox", { name: "Filter the memories on this page" });
    expect(await renderedDuring(() => fireEvent.change(filter, { target: { value: "memory" } }))).toEqual([]);
    expect(await renderedDuring(() => fireEvent.click(name(2)))).toEqual([2]);
    expect(name(2).getAttribute("aria-expanded")).toBe("true");
    expect(await renderedDuring(() => fireEvent.click(name(9)))).toEqual([9]);
  });

  it("renders only the row that opens in the review inbox", async () => {
    bridge.answers = { "memory-review": { pending: [memory(1), memory(2), memory(3)], counts: { pending: 3 } } };
    const { rerender } = render(<ReviewInbox initialTab="memories" projects={{ projects: [] }} />);
    await settle();
    expect(name(3)).toBeTruthy();

    expect(await renderedDuring(() => fireEvent.click(name(2)))).toEqual([2]);
    // A new project list rebuilds the inbox; the same memories do not render again.
    expect(await renderedDuring(() => rerender(<ReviewInbox initialTab="memories" projects={{ projects: [] }} />))).toEqual([]);
  });
});
