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
