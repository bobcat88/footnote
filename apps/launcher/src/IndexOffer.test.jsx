import { cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it } from "vitest";
import IndexOffer from "./IndexOffer.jsx";

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe("IndexOffer dialog (#656)", () => {
  afterEach(() => cleanup());

  it("shows preview metrics and runs zero code-index calls before explicit confirmation", async () => {
    const user = userEvent.setup();
    const calls = [];
    const exec = async (...args) => {
      calls.push(args);
      if (args[0] === "code-index" && args[1] === "--preview") {
        return {
          canonical_root: args[2],
          files: 342,
          bytes: 1_840_000,
          truncated: false,
          large_repo: false,
          elapsed_ms: 12,
        };
      }
      return { indexed: true };
    };

    const done = [];
    render(
      <IndexOffer
        repos={[{ name: "shop-api", root: "D:/work/shop-api" }]}
        exec={exec}
        onDone={(res) => done.push(res)}
        onClose={() => {}}
      />,
    );

    await waitFor(() => {
      expect(screen.getByText(/342 eligible files/i)).toBeTruthy();
      expect(screen.getByText(/1\.8 MB/)).toBeTruthy();
    });
    expect(calls).toEqual([["code-index", "--preview", "D:/work/shop-api"]]);

    const buildBtn = screen.getByRole("button", { name: "Build graph" });
    expect(buildBtn.disabled).toBe(false);
    await user.click(buildBtn);

    await waitFor(() => {
      expect(calls).toEqual([
        ["code-index", "--preview", "D:/work/shop-api"],
        ["code-index", "D:/work/shop-api"],
      ]);
      expect(done.length).toBe(1);
      expect(done[0].succeeded.length).toBe(1);
    });
  });

  it("requires explicit extra confirmation for large or truncated repositories", async () => {
    const user = userEvent.setup();
    const calls = [];
    const exec = async (...args) => {
      calls.push(args);
      if (args[1] === "--preview") {
        return {
          canonical_root: args[2],
          files: 50_000,
          bytes: 120_000_000,
          truncated: true,
          truncated_reason: "file_cap",
          large_repo: true,
          elapsed_ms: 420,
        };
      }
      return { indexed: true };
    };

    render(
      <IndexOffer
        repos={[{ name: "monorepo", root: "D:/work/monorepo" }]}
        exec={exec}
        onDone={() => {}}
        onClose={() => {}}
      />,
    );

    await waitFor(() => {
      expect(screen.getByText(/Estimate truncated at 50,000 files/i)).toBeTruthy();
    });

    const buildBtn = screen.getByRole("button", { name: "Build graph" });
    expect(buildBtn.disabled).toBe(true);
    expect(calls).toEqual([["code-index", "--preview", "D:/work/monorepo"]]);

    const confirmBox = screen.getByRole("checkbox", {
      name: /Confirm indexing this large or truncated repository/i,
    });
    await user.click(confirmBox);
    expect(buildBtn.disabled).toBe(false);

    await user.click(buildBtn);
    await waitFor(() => {
      expect(calls).toContainEqual(["code-index", "D:/work/monorepo"]);
    });
  });

  it("persists Later and Ignore preferences without running code-index", async () => {
    const user = userEvent.setup();
    const calls = [];
    const choices = [];
    const exec = async (...args) => {
      calls.push(args);
      if (args[1] === "--preview") {
        return { canonical_root: args[2], files: 12, bytes: 4096, truncated: false, large_repo: false, elapsed_ms: 2 };
      }
      return { choice: args[1] };
    };

    const { rerender } = render(
      <IndexOffer
        repos={[{ name: "alpha", root: "D:/work/alpha" }]}
        exec={exec}
        onOfferChoice={(repo, choice) => choices.push([repo.root, choice])}
        onClose={() => {}}
      />,
    );

    await waitFor(() => expect(screen.getByText(/12 eligible files/)).toBeTruthy());
    await user.click(screen.getByRole("button", { name: "Later" }));
    await waitFor(() => {
      expect(calls).toContainEqual(["code-index-offer", "later", "D:/work/alpha"]);
      expect(choices).toContainEqual(["D:/work/alpha", "later"]);
    });

    rerender(
      <IndexOffer
        repos={[{ name: "beta", root: "D:/work/beta" }]}
        exec={exec}
        onOfferChoice={(repo, choice) => choices.push([repo.root, choice])}
        onClose={() => {}}
      />,
    );

    await waitFor(() => expect(screen.getByText(/12 eligible files/)).toBeTruthy());
    await user.click(screen.getByRole("button", { name: "Ignore this repo" }));
    await waitFor(() => {
      expect(calls).toContainEqual(["code-index-offer", "ignore", "D:/work/beta"]);
      expect(choices).toContainEqual(["D:/work/beta", "ignore"]);
    });
    expect(calls.some((c) => c[0] === "code-index" && c[1] !== "--preview")).toBe(false);
  });

  it("supports batch deselection, per-repo error reporting without hiding successes, and mid-batch cancel", async () => {
    const user = userEvent.setup();
    const firstIndex = deferred();
    const calls = [];
    const exec = async (...args) => {
      calls.push(args);
      if (args[1] === "--preview") {
        return { canonical_root: args[2], files: 20, bytes: 2048, truncated: false, large_repo: false, elapsed_ms: 3 };
      }
      if (args[0] === "code-index" && args[1] === "D:/work/a") {
        return firstIndex.promise;
      }
      if (args[0] === "code-index" && args[1] === "D:/work/b") {
        throw new Error("corrupt tree");
      }
      return { indexed: true };
    };

    const done = [];
    render(
      <IndexOffer
        repos={[
          { name: "a", root: "D:/work/a" },
          { name: "b", root: "D:/work/b" },
          { name: "c", root: "D:/work/c" },
        ]}
        exec={exec}
        onDone={(res) => done.push(res)}
        onClose={() => {}}
      />,
    );

    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Index selected (3)" }).disabled).toBe(false);
    });

    // Deselect repo c before starting.
    await user.click(screen.getByRole("checkbox", { name: "Select c" }));
    const confirmBtn = screen.getByRole("button", { name: "Index selected (2)" });
    await user.click(confirmBtn);

    // Repo a is in-flight; resolve it so repo b runs and fails.
    firstIndex.resolve({ indexed: true });

    await waitFor(() => {
      expect(done.length).toBe(1);
      expect(done[0].succeeded.map((r) => r.root)).toEqual(["D:/work/a"]);
      expect(done[0].failed.map((f) => f.repo.root)).toEqual(["D:/work/b"]);
      expect(screen.getByText(/Indexed/)).toBeTruthy();
      expect(screen.getByText(/corrupt tree/)).toBeTruthy();
    });
    expect(calls.some((c) => c[0] === "code-index" && c[1] === "D:/work/c")).toBe(false);
  });

  it("cancels remaining batch repositories when cancelled during indexing", async () => {
    const user = userEvent.setup();
    const firstIndex = deferred();
    const calls = [];
    const exec = async (...args) => {
      calls.push(args);
      if (args[1] === "--preview") {
        return { canonical_root: args[2], files: 10, bytes: 1024, truncated: false, large_repo: false, elapsed_ms: 1 };
      }
      if (args[0] === "code-index" && args[1] === "D:/work/one") {
        return firstIndex.promise;
      }
      return { indexed: true };
    };

    const done = [];
    render(
      <IndexOffer
        repos={[
          { name: "one", root: "D:/work/one" },
          { name: "two", root: "D:/work/two" },
        ]}
        exec={exec}
        onDone={(res) => done.push(res)}
        onClose={() => {}}
      />,
    );

    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Index selected (2)" }).disabled).toBe(false);
    });
    await user.click(screen.getByRole("button", { name: "Index selected (2)" }));

    await user.click(screen.getByRole("button", { name: "Cancel remaining" }));
    firstIndex.resolve({ indexed: true });

    await waitFor(() => {
      expect(done.length).toBe(1);
      expect(done[0].succeeded.map((r) => r.root)).toEqual(["D:/work/one"]);
      expect(done[0].cancelled.map((r) => r.root)).toEqual(["D:/work/two"]);
      expect(screen.getByText("Cancelled")).toBeTruthy();
    });
    expect(calls.some((c) => c[0] === "code-index" && c[1] === "D:/work/two")).toBe(false);
  });

  it("wraps large repository lists in Scroll with picker-list class", async () => {
    const repos = Array.from({ length: 25 }, (_, i) => ({
      name: `repo-${i + 1}`,
      root: `D:/work/repo-${i + 1}`,
    }));
    const exec = async (cmd, flag, root) => {
      if (cmd === "code-index" && flag === "--preview") {
        return { canonical_root: root, files: 10, bytes: 1024, truncated: false, large_repo: false, elapsed_ms: 1 };
      }
      return { indexed: true };
    };

    const { container } = render(
      <IndexOffer repos={repos} exec={exec} onDone={() => {}} onClose={() => {}} />,
    );

    await waitFor(() => {
      expect(screen.getByText("repo-25")).toBeTruthy();
    });

    const scrollWrap = container.querySelector(".scroll-wrap.picker-list");
    expect(scrollWrap).toBeTruthy();
    expect(scrollWrap.querySelector(".scroll .inbox-health-list")).toBeTruthy();
  });
});
