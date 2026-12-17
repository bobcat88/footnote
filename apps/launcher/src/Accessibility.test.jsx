import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import Palette from "./Palette.jsx";
import CodeMap from "./CodeMap.jsx";
import Enterprise from "./Enterprise.jsx";
import { KindIcon } from "./Memory.jsx";

describe("WCAG 2.2 AA & NVDA accessibility (#706)", () => {
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
  });

  describe("Palette", () => {
    it("renders dialog with aria-modal='true' and traps Tab focus", async () => {
      render(<Palette />);
      const dialog = screen.getByRole("dialog", { name: "Footnote Quick Palette" });
      expect(dialog.getAttribute("aria-modal")).toBe("true");

      const closeBtn = screen.getByRole("button", { name: "Close palette" });
      closeBtn.focus();
      expect(document.activeElement).toBe(closeBtn);

      // Tab from the last focusable element wraps back to the first inside the dialog
      const captureTab = screen.getByRole("tab", { name: "Capture" });
      fireEvent.click(captureTab);
      const noteRadio = screen.getByRole("radio", { name: "Note" });
      noteRadio.focus();
      expect(document.activeElement).toBe(noteRadio);
      fireEvent.keyDown(dialog, { key: "Tab" });
      expect(dialog.contains(document.activeElement)).toBe(true);
      expect(document.activeElement).not.toBe(noteRadio);
    });

    it("does not hijack focus back to input when window focuses while navigating actions", () => {
      render(<Palette />);
      const closeBtn = screen.getByRole("button", { name: "Close palette" });
      closeBtn.focus();
      expect(document.activeElement).toBe(closeBtn);

      fireEvent(window, new Event("focus"));
      expect(document.activeElement).toBe(closeBtn);
    });

    it("supports roving tabIndex and Arrow navigation on mode tabs and capture radiogroups", async () => {
      render(<Palette />);
      const searchTab = screen.getByRole("tab", { name: "Search" });
      const captureTab = screen.getByRole("tab", { name: "Capture" });
      expect(searchTab.getAttribute("tabindex")).toBe("0");
      expect(captureTab.getAttribute("tabindex")).toBe("-1");

      searchTab.focus();
      await act(async () => {
        fireEvent.keyDown(searchTab, { key: "ArrowRight" });
        await new Promise((r) => requestAnimationFrame(r));
      });
      expect(captureTab.getAttribute("aria-selected")).toBe("true");
      expect(captureTab.getAttribute("tabindex")).toBe("0");
      expect(searchTab.getAttribute("tabindex")).toBe("-1");
      expect(document.activeElement).toBe(captureTab);

      const kindGroup = screen.getByRole("radiogroup", { name: "Memory kind" });
      const radios = within(kindGroup).getAllByRole("radio");
      const activeRadio = radios.find((r) => r.getAttribute("aria-checked") === "true");
      expect(activeRadio?.getAttribute("tabindex")).toBe("0");
      activeRadio?.focus();
      await act(async () => {
        fireEvent.keyDown(activeRadio, { key: "ArrowRight" });
        await new Promise((r) => requestAnimationFrame(r));
      });
      expect(document.activeElement).not.toBe(activeRadio);
      expect(kindGroup.contains(document.activeElement)).toBe(true);
    });

    it("does not nest buttons inside role='option' in search results", async () => {
      const run = vi.fn((...args) => {
        if (args[0] === "projects") return Promise.resolve({ projects: [] });
        if (args[0] === "find") {
          return Promise.resolve({
            products: [
              {
                product: "memory",
                state: "ok",
                results: [{ id: 7, kind: "fix", scope: "repo", text: "Use instant scroll under reduced motion" }],
              },
            ],
          });
        }
        return Promise.resolve({});
      });
      render(<Palette run={run} />);
      const input = screen.getByRole("combobox");
      fireEvent.change(input, { target: { value: "reduced motion" } });

      const options = await screen.findAllByRole("option");
      expect(options.length).toBeGreaterThan(0);
      for (const opt of options) {
        expect(opt.querySelector("button")).toBeNull();
      }
    });
  });

  describe("CodeMap I/O inspector tabs", () => {
    it("wires aria-controls on tabs and aria-labelledby on a persistent role='tabpanel'", async () => {
      const exec = vi.fn((...args) => {
        if (args[0] === "code-map") {
          return Promise.resolve({ nodes: [], edges: [], languages: [] });
        }
        if (args[0] === "code-io") {
          return Promise.resolve({
            files_scanned: 1,
            truncated: false,
            items: [
              { name: "PORT", category: "env_vars", direction: "read", detail: "Server port", evidence: [] },
            ],
          });
        }
        return Promise.resolve({});
      });

      render(
        <CodeMap
          root="/tmp/repo"
          project="repo"
          ioRequested
          exec={exec}
          createLayoutEngine={() => ({
            layout: async () => ({ children: [], edges: [] }),
            terminateWorker: () => {},
          })}
        />,
      );

      const tablist = await screen.findByRole("tablist", { name: "I/O categories" });
      const tabs = within(tablist).getAllByRole("tab");
      expect(tabs.length).toBeGreaterThan(1);

      const panel = screen.getByRole("tabpanel");
      expect(panel.id).toBeTruthy();

      for (const tab of tabs) {
        expect(tab.id).toBeTruthy();
        expect(tab.getAttribute("aria-controls")).toBe(panel.id);
      }

      const selectedTab = tabs.find((t) => t.getAttribute("aria-selected") === "true");
      expect(panel.getAttribute("aria-labelledby")).toBe(selectedTab?.id);

      // Switching to an empty category tab keeps role='tabpanel' mounted and updates aria-labelledby
      const filesTab = tabs.find((t) => t.dataset.cat === "files");
      fireEvent.click(filesTab);
      const emptyPanel = screen.getByRole("tabpanel");
      expect(emptyPanel.id).toBe(panel.id);
      expect(emptyPanel.getAttribute("aria-labelledby")).toBe(filesTab.id);
    });
  });

  describe("Enterprise", () => {
    it("keeps the .ent-copy DOM node mounted across 4s tour ticks", () => {
      vi.useFakeTimers();
      const { container } = render(<Enterprise />);
      const copyNode = container.querySelector(".ent-copy");
      expect(copyNode).toBeTruthy();

      act(() => {
        vi.advanceTimersByTime(4500);
      });

      expect(container.querySelector(".ent-copy")).toBe(copyNode);
    });
  });

  describe("Memory KindIcon", () => {
    it("is keyboard-focusable with accessible img semantics", () => {
      render(<KindIcon kind="fix" />);
      const img = screen.getByRole("img", { name: "fix" });
      expect(img.getAttribute("tabindex")).toBe("0");
    });
  });
});
