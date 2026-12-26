import { StrictMode, useState } from "react";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import CodeMap from "./CodeMap.jsx";

afterEach(() => { cleanup(); vi.restoreAllMocks(); });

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

it("keeps fastFlatLayout off by default with zero WASM fetches", () => {
  window.localStorage.removeItem("footnote.codemap.fastFlatLayout");
  const fetchSpy = vi.spyOn(globalThis, "fetch");
  const { unmount } = render(
    <CodeMap root="D:/work/atlas" project="atlas" exec={() => new Promise(() => {})} />,
  );
  expect(window.localStorage.getItem("footnote.codemap.fastFlatLayout")).toBeNull();
  expect(fetchSpy).not.toHaveBeenCalled();
  unmount();
});
