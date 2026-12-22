import { cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import ProjectCard from "./ProjectCard.jsx";
import { Toasts } from "./ui.jsx";

const DIRTY_PROJECT = {
  name: "footnote-demo",
  path: "D:/work/footnote-demo",
  exists: true,
  code_graph: true,
  memories: 3,
  first_seen: "2026-11-01",
  last_seen: "2026-12-22",
  git: { uncommitted: 2 },
};

describe("ProjectCard agent-ask error handling (#860)", () => {
  afterEach(() => cleanup());

  it("surfaces agent-ask failure as a sticky warn toast instead of a success toast", async () => {
    const user = userEvent.setup();
    const exec = vi.fn((...args) => {
      if (args[0] === "agent-commit") return Promise.reject("No supported agent CLI is installed on PATH");
      if (args[0] === "agent-ask") return Promise.reject("no session recorded for footnote-demo");
      return Promise.resolve({});
    });
    const refresh = vi.fn();

    render(
      <>
        <ProjectCard p={DIRTY_PROJECT} busy={null} refresh={refresh} exec={exec} />
        <Toasts />
      </>,
    );

    await user.click(screen.getByRole("button", { name: /2 uncommitted changes in footnote-demo/ }));

    const toastEl = await waitFor(() => {
      const el = document.querySelector(".toast");
      expect(el).toBeTruthy();
      return el;
    });
    expect(toastEl.classList.contains("warn")).toBe(true);
    expect(toastEl.textContent).toContain("no session recorded for footnote-demo");
    expect(toastEl.textContent).not.toContain("commits and pushes instead");
    expect(screen.getByRole("button", { name: "Dismiss" })).toBeTruthy();
    expect(refresh).toHaveBeenCalledWith(["projects"]);
  });

  it("shows the queued confirmation toast when agent-ask succeeds after missing CLI", async () => {
    const user = userEvent.setup();
    const exec = vi.fn((...args) => {
      if (args[0] === "agent-commit") return Promise.reject("No supported agent CLI is installed on PATH");
      if (args[0] === "agent-ask") return Promise.resolve({ agent: "claude-code", session: "abc12345" });
      return Promise.resolve({});
    });

    render(
      <>
        <ProjectCard p={DIRTY_PROJECT} busy={null} refresh={vi.fn()} exec={exec} />
        <Toasts />
      </>,
    );

    await user.click(screen.getByRole("button", { name: /2 uncommitted changes in footnote-demo/ }));

    const toastEl = await waitFor(() => {
      const el = document.querySelector(".toast");
      expect(el).toBeTruthy();
      return el;
    });
    expect(toastEl.classList.contains("warn")).toBe(false);
    expect(toastEl.textContent).toContain("No agent command line found: sent to");
  });

  it("surfaces non-PATH agent-commit failures as a sticky warn toast", async () => {
    const user = userEvent.setup();
    const exec = vi.fn((...args) => {
      if (args[0] === "agent-commit") return Promise.reject("git push failed: rejected");
      return Promise.resolve({});
    });

    render(
      <>
        <ProjectCard p={DIRTY_PROJECT} busy={null} refresh={vi.fn()} exec={exec} />
        <Toasts />
      </>,
    );

    await user.click(screen.getByRole("button", { name: /2 uncommitted changes in footnote-demo/ }));

    const toastEl = await waitFor(() => {
      const el = document.querySelector(".toast");
      expect(el).toBeTruthy();
      return el;
    });
    expect(toastEl.classList.contains("warn")).toBe(true);
    expect(toastEl.textContent).toContain("git push failed: rejected");
    expect(screen.getByRole("button", { name: "Dismiss" })).toBeTruthy();
  });
});
