import { cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import Code from "./Code.jsx";
import { CPP_MODULE_DISMISSED_KEY } from "./code/cppModuleOffer.js";

function makeProjects(skippedCppFiles = 0) {
  return {
    projects: [
      {
        name: "cpp-engine",
        path: "D:/work/cpp-engine",
        code_graph: true,
        exists: true,
        skipped_cpp_files: skippedCppFiles,
      },
    ],
  };
}

function makeStatus(langCppInstalled = false) {
  return {
    products: {
      code: {
        built: true,
        enabled: true,
        graphs: 1,
        language_modules: {
          lang_cpp: langCppInstalled,
        },
      },
    },
  };
}

function makeExec() {
  const calls = [];
  const exec = async (...args) => {
    calls.push(args);
    if (args[0] === "code-map") {
      return { root: "D:/work/cpp-engine", blocks: [], links: [], outside: [], bridges: [] };
    }
    if (args[0] === "plugins" && args[1] === "install") {
      return { installed: true, plugin: { id: args[2] } };
    }
    return {};
  };
  return { exec, calls };
}

describe("Code C++ module offer banner (#386)", () => {
  beforeEach(() => {
    localStorage.clear();
  });

  afterEach(() => {
    cleanup();
    localStorage.clear();
  });

  it("shows when skipped_cpp_files > 0 and lang_cpp is false, without auto-installing", () => {
    const { exec, calls } = makeExec();
    render(
      <Code
        projects={makeProjects(14)}
        status={makeStatus(false)}
        view="impact"
        go={() => {}}
        exec={exec}
      />,
    );

    const banner = screen.getByRole("region", { name: "Optional C++ module" });
    expect(banner.textContent).toContain("This project has 14 C++ files. Download the C++ module (~3.4 MB) to graph them?");
    expect(screen.getByRole("button", { name: "Install C++ module" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "Not now" })).toBeTruthy();
    expect(calls.some((c) => c[0] === "plugins")).toBe(false);
  });

  it("hides when Not now is clicked and remembers the dismissal across mounts", async () => {
    const user = userEvent.setup();
    const { exec, calls } = makeExec();
    const projects = makeProjects(7);
    const status = makeStatus(false);

    const { unmount } = render(
      <Code projects={projects} status={status} view="impact" go={() => {}} exec={exec} />,
    );

    await user.click(screen.getByRole("button", { name: "Not now" }));
    expect(screen.queryByRole("region", { name: "Optional C++ module" })).toBeNull();
    expect(JSON.parse(localStorage.getItem(CPP_MODULE_DISMISSED_KEY))).toEqual(["D:/work/cpp-engine"]);
    expect(calls.some((c) => c[0] === "plugins")).toBe(false);

    unmount();
    render(<Code projects={projects} status={status} view="impact" go={() => {}} exec={exec} />);
    expect(screen.queryByRole("region", { name: "Optional C++ module" })).toBeNull();
  });

  it("stays hidden when lang_cpp is already installed or skipped_cpp_files is 0", () => {
    const { exec } = makeExec();

    const { rerender } = render(
      <Code
        projects={makeProjects(9)}
        status={makeStatus(true)}
        view="impact"
        go={() => {}}
        exec={exec}
      />,
    );
    expect(screen.queryByRole("region", { name: "Optional C++ module" })).toBeNull();

    rerender(
      <Code
        projects={makeProjects(0)}
        status={makeStatus(false)}
        view="impact"
        go={() => {}}
        exec={exec}
      />,
    );
    expect(screen.queryByRole("region", { name: "Optional C++ module" })).toBeNull();
  });

  it("installs lang-cpp via the plugin install flow only when Install C++ module is clicked", async () => {
    const user = userEvent.setup();
    const { exec, calls } = makeExec();
    const refreshed = [];

    render(
      <Code
        projects={makeProjects(5)}
        status={makeStatus(false)}
        view="impact"
        go={() => {}}
        exec={exec}
        onRefresh={(domains) => refreshed.push(domains)}
      />,
    );

    expect(calls.some((c) => c[0] === "plugins")).toBe(false);
    await user.click(screen.getByRole("button", { name: "Install C++ module" }));

    await waitFor(() => {
      expect(calls).toContainEqual(["plugins", "install", "lang-cpp", "--yes"]);
    });
    await waitFor(() => {
      expect(screen.queryByRole("region", { name: "Optional C++ module" })).toBeNull();
    });
    expect(refreshed).toEqual([["status", "plugins"]]);
  });
});
