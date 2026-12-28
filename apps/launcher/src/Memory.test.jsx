// `memo(Row)` holds in the Memory page and the review inbox: a row renders again only when its own props change.
// Which rows rendered is read off a getter on `kind`, which only a row's render reads (twice when open, hence the set).
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";

// A fake of the app's bridge, in place before data.js decides it is in the app: it hands the page these very objects.
const bridge = vi.hoisted(() => {
  const state = { renders: [], answers: {}, handler: null };
  window.__TAURI_INTERNALS__ = {
    invoke: async (_command, { args }) => (state.handler ? state.handler(args) : state.answers[args[0]] ?? {}),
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
  bridge.handler = null;
});

const renderedDuring = async (action) => {
  bridge.renders.length = 0;
  await act(async () => { action(); });
  return [...new Set(bridge.renders)];
};
const name = (id) => screen.getByRole("button", { name: `Memory number ${id}` });
const shown = (id) => screen.findByRole("button", { name: `Memory number ${id}` }, { timeout: 10_000 });

describe("memo(Row)", () => {
  it("renders only the rows that change on the Memory page", async () => {
    bridge.answers = {
      "memory-list": { memories: [1, 2, 3, 4, 5].map(memory), total: 5, scopes: [] },
      "memory-review": { pending: [memory(9)] },
    };
    render(<Memory />);
    await shown(5);
    await shown(9);

    const filter = screen.getByRole("textbox", { name: "Filter the memories on this page" });
    expect(await renderedDuring(() => fireEvent.change(filter, { target: { value: "memory" } }))).toEqual([]);
    expect(await renderedDuring(() => fireEvent.click(name(2)))).toEqual([2]);
    expect(name(2).getAttribute("aria-expanded")).toBe("true");
    expect(await renderedDuring(() => fireEvent.click(name(9)))).toEqual([9]);
  });

  it("renders only the row that opens in the review inbox", async () => {
    bridge.answers = { "memory-review": { pending: [memory(1), memory(2), memory(3)], counts: { pending: 3 } } };
    const { rerender } = render(<ReviewInbox initialTab="memories" projects={{ projects: [] }} />);
    await shown(3);

    expect(await renderedDuring(() => fireEvent.click(name(2)))).toEqual([2]);
    // A new project list rebuilds the inbox; the same memories do not render again.
    expect(await renderedDuring(() => rerender(<ReviewInbox initialTab="memories" projects={{ projects: [] }} />))).toEqual([]);
  });

  it("keeps concurrent row actions independently locked until each resolves (#1226)", async () => {
    const resolvers = {};
    bridge.answers = {
      "memory-list": { memories: [memory(1), memory(2)], total: 2, scopes: [] },
      "memory-review": { pending: [] },
    };
    bridge.handler = (args) => {
      if (args[0] === "forget") {
        return new Promise((resolve) => { resolvers[args[1]] = resolve; });
      }
      return bridge.answers[args[0]] ?? {};
    };

    render(<Memory />);
    await shown(1);
    await shown(2);

    // Click twice to arm and confirm Trash on both rows concurrently.
    fireEvent.click(screen.getByRole("button", { name: "Remove memory #1" }));
    fireEvent.click(screen.getByRole("button", { name: "Click again to remove memory #1" }));
    fireEvent.click(screen.getByRole("button", { name: "Remove memory #2" }));
    fireEvent.click(screen.getByRole("button", { name: "Click again to remove memory #2" }));

    const row1Busy = await screen.findByRole("button", { name: "Removing memory #1" });
    const row2Busy = await screen.findByRole("button", { name: "Removing memory #2" });
    expect(row1Busy.disabled).toBe(true);
    expect(row2Busy.disabled).toBe(true);

    // Resolving row #1 must NOT unlock row #2 while row #2 is still in flight.
    await act(async () => { resolvers["1"]({}); });
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Remove memory #1" }).disabled).toBe(false);
    });
    expect(screen.getByRole("button", { name: "Removing memory #2" }).disabled).toBe(true);

    await act(async () => { resolvers["2"]({}); });
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Remove memory #2" }).disabled).toBe(false);
    });
  });
});
