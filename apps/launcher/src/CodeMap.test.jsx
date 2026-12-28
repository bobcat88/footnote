import { StrictMode, useState } from "react";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeAll, expect, it, vi } from "vitest";
import CodeMap from "./CodeMap.jsx";

// Preload elkjs and its 1.6 MB worker asset so the first test without a custom
// layout engine does not pay the cold import cost inside findBy/waitFor (#1246).
beforeAll(async () => {
  await Promise.all([
    import("elkjs/lib/elk-api.js"),
    import("elkjs/lib/elk-worker.min.js?worker"),
  ]);
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  window.localStorage.removeItem("footnote.codemap.fastFlatLayout");
});

it("navigates up once on Escape in StrictMode without render warnings", () => {
  const onNavigate = vi.fn();
  const errors = vi.spyOn(console, "error").mockImplementation(() => {});
  const exec = () => new Promise(() => {});
  function Parent() {
    const [, setSnapshot] = useState(null);
    return <CodeMap root="D:/work/atlas" project="atlas" exec={exec}
      restore={{ seq: 1, trail: ["engine", "block:core"] }}
      onNavigate={(snapshot) => { onNavigate(snapshot); setSnapshot(snapshot); }} />;
  }
  render(<StrictMode><Parent /></StrictMode>);
  expect(screen.getByRole("button", { name: "All blocks" })).toBeTruthy();
  fireEvent.keyDown(window, { key: "Escape" });
  expect(onNavigate).toHaveBeenCalledTimes(1);
  expect(onNavigate.mock.calls[0][0].trail).toEqual(["engine"]);
  expect(errors.mock.calls.flat().join(" ")).not.toMatch(/Cannot update a component|while rendering/i);
});

it("ignores Escape when defaultPrevented is set or a dialog/popover is open", () => {
  const onNavigate = vi.fn();
  const exec = () => new Promise(() => {});
  render(
    <CodeMap
      root="D:/work/atlas"
      project="atlas"
      exec={exec}
      restore={{ seq: 1, trail: ["engine", "block:core"] }}
      onNavigate={onNavigate}
    />,
  );
  expect(screen.getByRole("button", { name: "All blocks" })).toBeTruthy();

  // defaultPrevented Escape is ignored.
  const prevented = new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true });
  prevented.preventDefault();
  window.dispatchEvent(prevented);
  expect(onNavigate).not.toHaveBeenCalled();

  // Open <dialog open> blocks global Escape.
  const dialog = document.createElement("dialog");
  dialog.setAttribute("open", "");
  document.body.appendChild(dialog);
  try {
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onNavigate).not.toHaveBeenCalled();
  } finally {
    dialog.remove();
  }

  // Open [popover="auto"]:popover-open blocks global Escape.
  const origQuerySelector = document.querySelector.bind(document);
  const querySpy = vi.spyOn(document, "querySelector").mockImplementation((sel) => {
    if (sel.includes(":popover-open")) return document.createElement("div");
    return origQuerySelector(sel);
  });
  try {
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onNavigate).not.toHaveBeenCalled();
  } finally {
    querySpy.mockRestore();
  }

  // With no overlay and not prevented, Escape navigates up once.
  fireEvent.keyDown(window, { key: "Escape" });
  expect(onNavigate).toHaveBeenCalledTimes(1);
  expect(onNavigate.mock.calls[0][0].trail).toEqual(["engine"]);
});

it("calls terminateWorker on unmount when given a custom layout engine", async () => {
  const terminateWorker = vi.fn();
  const layout = vi.fn(() => new Promise(() => {}));
  const createLayoutEngine = vi.fn(() => ({ layout, terminateWorker }));
  const data = {
    blocks: [{ name: "src/a.js", files: 1, symbols: 2, lines: 10 }],
    links: [],
    outside: [],
  };
  const { unmount } = render(
    <CodeMap
      root="D:/work/atlas"
      project="atlas"
      exec={async () => data}
      createLayoutEngine={createLayoutEngine}
    />,
  );
  await vi.waitFor(() => expect(createLayoutEngine).toHaveBeenCalledTimes(1));
  unmount();
  expect(terminateWorker).toHaveBeenCalledTimes(1);
});

it("defaults fastFlatLayout ON with zero WASM fetches on small flat views", async () => {
  const fetchSpy = vi.spyOn(globalThis, "fetch").mockRejectedValue(new Error("unexpected fetch"));
  const data = {
    blocks: [{ name: "src/a.js", files: 1, symbols: 2, lines: 10 }],
    links: [],
    outside: [],
  };
  const exec = vi.fn(async () => data);
  const { unmount } = render(
    <CodeMap root="D:/work/atlas" project="atlas" exec={exec} />,
  );
  const toggle = await screen.findByRole("button", { name: /Fast flat/i });
  await vi.waitFor(() => expect(exec).toHaveBeenCalledTimes(1));
  await vi.waitFor(() => expect(screen.queryByText(/Laying out/i)).toBeNull());
  const alert = await screen.findByRole("alert");
  expect(alert.textContent).toMatch(/ElkWorker/i);
  expect(toggle.getAttribute("aria-pressed")).toBe("true");
  expect(window.localStorage.getItem("footnote.codemap.fastFlatLayout")).toBeNull();
  expect(fetchSpy).not.toHaveBeenCalled();
  unmount();
});

it("respects explicit off opt-out with zero WASM fetches", async () => {
  window.localStorage.setItem("footnote.codemap.fastFlatLayout", "off");
  const fetchSpy = vi.spyOn(globalThis, "fetch").mockRejectedValue(new Error("unexpected fetch"));
  const data = {
    blocks: [{ name: "src/a.js", files: 1, symbols: 2, lines: 10 }],
    links: [],
    outside: [],
  };
  const exec = vi.fn(async () => data);
  const { unmount } = render(
    <CodeMap root="D:/work/atlas" project="atlas" exec={exec} />,
  );
  const toggle = await screen.findByRole("button", { name: /Fast flat/i });
  await vi.waitFor(() => expect(exec).toHaveBeenCalledTimes(1));
  await vi.waitFor(() => expect(screen.queryByText(/Laying out/i)).toBeNull());
  const alert = await screen.findByRole("alert");
  expect(alert.textContent).toMatch(/ElkWorker/i);
  expect(toggle.getAttribute("aria-pressed")).toBe("false");
  expect(fetchSpy).not.toHaveBeenCalled();
  unmount();
});

it("toggles Fast flat layout off and back on, persists preference, clears cache, and displays WASM tag", async () => {
  const terminateWorker = vi.fn(async () => {});
  const layoutWithMeta = vi.fn(async (graph) => ({
    result: { ...graph, width: 100, height: 80, children: [], edges: [] },
    engine: "sugiyama-wasm",
  }));
  const createLayoutEngine = vi.fn(() => ({ layout: vi.fn(), layoutWithMeta, terminateWorker }));
  const data = {
    blocks: [{ name: "src", files: 1, symbols: 2, lines: 10 }],
    links: [],
    outside: [],
  };
  const { unmount } = render(
    <CodeMap
      root="D:/work/atlas"
      project="atlas"
      exec={async () => data}
      createLayoutEngine={createLayoutEngine}
    />,
  );
  const toggle = await screen.findByRole("button", { name: /Fast flat/i });
  await vi.waitFor(() => expect(layoutWithMeta).toHaveBeenCalledTimes(1));
  expect(toggle.getAttribute("aria-pressed")).toBe("true");
  await vi.waitFor(() => expect(toggle.getAttribute("data-engine")).toBe("sugiyama-wasm"));
  expect(screen.getByText("WASM")).toBeTruthy();

  fireEvent.click(toggle);
  expect(toggle.getAttribute("aria-pressed")).toBe("false");
  expect(window.localStorage.getItem("footnote.codemap.fastFlatLayout")).toBe("off");
  await vi.waitFor(() => expect(layoutWithMeta).toHaveBeenCalledTimes(2));
  expect(terminateWorker).toHaveBeenCalledTimes(1);
  expect(screen.queryByText("WASM")).toBeNull();

  fireEvent.click(toggle);
  expect(toggle.getAttribute("aria-pressed")).toBe("true");
  expect(window.localStorage.getItem("footnote.codemap.fastFlatLayout")).toBe("on");
  await vi.waitFor(() => expect(layoutWithMeta).toHaveBeenCalledTimes(3));
  expect(terminateWorker).toHaveBeenCalledTimes(2);
  await vi.waitFor(() => expect(toggle.getAttribute("data-engine")).toBe("sugiyama-wasm"));
  expect(screen.getByText("WASM")).toBeTruthy();
  unmount();
});

it("resets layout cache and tears down worker on controlled fastFlatLayout prop updates", async () => {
  const terminateWorker = vi.fn(async () => {});
  const layoutWithMeta = vi.fn(async (graph) => ({
    result: { ...graph, width: 100, height: 80, children: [], edges: [] },
    engine: "sugiyama-wasm",
  }));
  const createLayoutEngine = vi.fn(() => ({ layout: vi.fn(), layoutWithMeta, terminateWorker }));
  const data = {
    blocks: [{ name: "src", files: 1, symbols: 2, lines: 10 }],
    links: [],
    outside: [],
  };
  const exec = vi.fn(async () => data);
  const { rerender, unmount } = render(
    <CodeMap
      root="D:/work/atlas"
      project="atlas"
      exec={exec}
      createLayoutEngine={createLayoutEngine}
      fastFlatLayout={false}
    />,
  );
  await vi.waitFor(() => expect(layoutWithMeta).toHaveBeenCalledTimes(1));
  expect(terminateWorker).toHaveBeenCalledTimes(0);

  rerender(
    <CodeMap
      root="D:/work/atlas"
      project="atlas"
      exec={exec}
      createLayoutEngine={createLayoutEngine}
      fastFlatLayout={true}
    />,
  );
  await vi.waitFor(() => expect(layoutWithMeta).toHaveBeenCalledTimes(2));
  expect(terminateWorker).toHaveBeenCalledTimes(1);
  await vi.waitFor(() => expect(screen.getByText("WASM")).toBeTruthy());
  unmount();
});
