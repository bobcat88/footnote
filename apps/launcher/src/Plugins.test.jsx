import { act, cleanup, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fixtures, mockFolders } from "./fixtures.js";
import Plugins from "./Plugins.jsx";

const footnoteMock = vi.fn();
const cancelMock = vi.fn(() => Promise.resolve(true));
const testPoll = (fn) => {
  fn();
  return () => {};
};
const testListFolders = (path, opts) => Promise.resolve(mockFolders(path, opts));
const renderPlugins = () =>
  render(<Plugins exec={footnoteMock} cancel={cancelMock} poll={testPoll} listFolders={testListFolders} />);

/** Answer each engine call from a fixture state, like the `?mock=1` mode: the longest matching key wins. */
function engine(state, overrides = {}) {
  const set = { ...fixtures[state], ...overrides };
  footnoteMock.mockImplementation((...args) => {
    const key = args.join(" ");
    const hit = Object.keys(set).filter((k) => key === k || key.startsWith(`${k} `)).sort((a, b) => b.length - a.length)[0];
    if (!hit) return Promise.reject(`no sample for ${key}`);
    const val = set[hit];
    if (typeof val === "function") return val(...args);
    return typeof val?.error === "string" ? Promise.reject(val.error) : Promise.resolve(structuredClone(val));
  });
}

const calls = () => footnoteMock.mock.calls.map((c) => c.join(" "));
const card = async (name) => (await screen.findByRole("heading", { name, level: 3 })).closest("li");

describe("Plugins screen (#388)", () => {
  beforeEach(() => {
    footnoteMock.mockReset();
    cancelMock.mockClear();
  });
  afterEach(() => cleanup());

  it("lists the engine, ABI, platform and an installed, verified plugin", async () => {
    engine("ok");
    renderPlugins();
    const li = await card("Vulkan GPU acceleration");
    expect(screen.getByRole("heading", { name: "1 of 1 installed" })).toBeTruthy();
    expect(screen.getByText("windows-x64")).toBeTruthy();
    expect(within(li).getByText("Verified")).toBeTruthy();
    expect(within(li).getByText("44 MB")).toBeTruthy();
    expect(within(li).getByText(/releases\/v0\.17\.0/)).toBeTruthy();
    expect(within(li).getByText(/footnote\/gpu\/ggml-vulkan\.dll/)).toBeTruthy();
    expect(within(li).getByText("2 h ago")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Upgrade installed" })).toBeNull();
  });

  it("asks the engine for the offer, shows it in full, and sends --yes only after confirmation", async () => {
    const user = userEvent.setup();
    engine("empty");
    renderPlugins();
    const li = await card("Vulkan GPU acceleration");
    expect(within(li).getByText("Not installed")).toBeTruthy();
    await user.click(within(li).getByRole("button", { name: /Install Vulkan GPU acceleration, 44 MB/ }));
    const panel = await within(li).findByRole("group", { name: "Download Vulkan GPU acceleration?" });
    expect(calls()).toContain("plugins install gpu-vulkan");
    expect(calls().some((c) => c.includes("--yes"))).toBe(false);
    expect(within(panel).getByText("Discrete GPU with Vulkan driver present")).toBeTruthy();
    expect(within(panel).getByText(/Ed25519 signature by a pinned Footnote release key/)).toBeTruthy();
    expect(within(panel).getByText("7c4e1a9b3f20d6e8")).toBeTruthy();
    expect(within(panel).getByText(/SHA-256 of the file, pinned in this engine/)).toBeTruthy();
    expect(within(panel).getByText("https://gitlab.com/johanproust/footnote/-/releases/v0.17.0")).toBeTruthy();

    await user.click(within(panel).getByRole("button", { name: "Not now" }));
    expect(within(li).queryByRole("group")).toBeNull();
    expect(calls().some((c) => c.includes("--yes"))).toBe(false);

    await user.click(within(li).getByRole("button", { name: /Install Vulkan GPU acceleration, 44 MB/ }));
    const again = await within(li).findByRole("group", { name: "Download Vulkan GPU acceleration?" });
    await user.click(within(again).getByRole("button", { name: /Download and install · 44 MB/ }));
    await waitFor(() => expect(calls()).toContain("plugins install gpu-vulkan --yes"));
  });

  it("restores focus to the triggering button when closing consent and remove panels", async () => {
    const user = userEvent.setup();
    engine("empty");
    renderPlugins();
    const li = await card("Vulkan GPU acceleration");
    const installBtn = within(li).getByRole("button", { name: /Install Vulkan GPU acceleration, 44 MB/ });
    installBtn.focus();
    await user.click(installBtn);
    const panel = await within(li).findByRole("group", { name: "Download Vulkan GPU acceleration?" });
    await user.click(within(panel).getByRole("button", { name: "Not now" }));
    expect(within(li).queryByRole("group")).toBeNull();
    expect(document.activeElement).toBe(installBtn);
  });

  it("installs from a local file offline, with --yes --from and no download", async () => {
    const user = userEvent.setup();
    engine("empty");
    renderPlugins();
    const li = await card("Vulkan GPU acceleration");
    await user.click(within(li).getByRole("button", { name: "Install Vulkan GPU acceleration from a local file" }));
    const file = await screen.findByRole("button", { name: /^ggml-vulkan\.dll/ });
    expect(screen.queryByRole("button", { name: /ggml-vulkan\.dll\.sig/ })).toBeNull();
    await user.click(file);
    await user.click(screen.getByRole("button", { name: "Install this file" }));
    await waitFor(() => expect(calls()).toContain("plugins install gpu-vulkan --yes --from C:/Users/sample/ggml-vulkan.dll"));
    expect(calls()).not.toContain("plugins install gpu-vulkan");
  });

  it("disables Install for a plugin the company forbids, with its reason, and installs a pre-approved one through --yes and reloads", async () => {
    const user = userEvent.setup();
    let installedOcr = false;
    engine("policy", {
      "plugins list": () => {
        const list = structuredClone(fixtures.policy["plugins list"]);
        if (installedOcr) {
          list.plugins[1] = {
            ...list.plugins[1],
            installed: true,
            enabled: true,
            verified: true,
            installed_version: "0.17.0",
            abi_version: 1,
            size_bytes: 61_000_000,
            last_verified: list.plugins[0].last_verified ?? 1_700_000_000,
            path: "C:/Users/sample/AppData/Local/footnote/plugins/pdf-ocr/pdf-ocr.dll",
          };
        }
        return list;
      },
      "plugins install pdf-ocr --yes": () => {
        installedOcr = true;
        return structuredClone(fixtures.policy["plugins install pdf-ocr --yes"]);
      },
    });
    renderPlugins();
    const gpu = await card("Vulkan GPU acceleration");
    expect(within(gpu).getByText("Blocked by policy")).toBeTruthy();
    expect(within(gpu).getByText("Blocked by your company: managed laptops keep the GPU free for video calls")).toBeTruthy();
    expect(within(gpu).getByRole("button", { name: /Install Vulkan GPU acceleration, 44 MB/ }).disabled).toBe(true);
    expect(within(gpu).getByRole("button", { name: /from a local file/ }).disabled).toBe(true);

    const ocr = await card("Scanned PDF text recognition");
    expect(within(ocr).getByText("Pre-approved")).toBeTruthy();
    await user.click(within(ocr).getByRole("button", { name: /Install Scanned PDF text recognition, 61 MB/ }));
    await waitFor(() => expect(calls()).toContain("plugins install pdf-ocr --yes"));
    expect(calls()).not.toContain("plugins install pdf-ocr");
    await waitFor(() => expect(screen.getByRole("status").textContent).toMatch(/installed and verified under your company's pre-approval \(approved by IT/));
    expect(await within(ocr).findByText("Verified")).toBeTruthy();
  });

  it("upgrades a pre-approved plugin through --yes without an offer prompt", async () => {
    const user = userEvent.setup();
    const list = structuredClone(fixtures.plugin_abi_mismatch["plugins list"]);
    list.plugins[0].policy = { action: "pre_approve", reason: "IT auto-update" };
    engine("plugin_abi_mismatch", { "plugins list": list });
    renderPlugins();
    await card("Vulkan GPU acceleration");
    await user.click(screen.getByRole("button", { name: "Upgrade installed" }));
    await waitFor(() => expect(calls()).toContain("plugins upgrade --yes"));
    expect(calls()).not.toContain("plugins upgrade");
    expect(await screen.findByText(/Upgraded gpu-vulkan to 0\.18\.0/)).toBeTruthy();
    expect(screen.getByRole("status").textContent).toMatch(/Plugins upgraded and verified/);
    expect(calls().filter((c) => c === "plugins list").length).toBe(2);
  });

  it("shows upgraded results and reloads when plugins upgrade executes pre-approved updates", async () => {
    const user = userEvent.setup();
    engine("plugin_abi_mismatch", {
      "plugins upgrade": fixtures.plugin_abi_mismatch["plugins upgrade --yes"],
    });
    renderPlugins();
    await card("Vulkan GPU acceleration");
    await user.click(screen.getByRole("button", { name: "Upgrade installed" }));
    await waitFor(() => expect(screen.getByRole("status").textContent).toMatch(/Upgraded gpu-vulkan to 0\.18\.0/));
    expect(screen.getAllByText(/Upgraded gpu-vulkan to 0\.18\.0/).length).toBe(2);
    expect(screen.queryByText(/Installed plugins already match this engine/)).toBeNull();
    expect(calls().filter((c) => c === "plugins list").length).toBe(2);
  });

  it("shows an ABI mismatch and upgrades only after the pending list is confirmed", async () => {
    const user = userEvent.setup();
    engine("plugin_abi_mismatch");
    renderPlugins();
    const li = await card("Vulkan GPU acceleration");
    expect(within(li).getByText("ABI mismatch")).toBeTruthy();
    expect(within(li).getByText(/engine loads 2/)).toBeTruthy();
    await user.click(screen.getByRole("button", { name: "Upgrade installed" }));
    const panel = await screen.findByRole("group", { name: "Download 1 plugin upgrade?" });
    expect(within(panel).getByText(/0\.17\.0 → 0\.18\.0/)).toBeTruthy();
    expect(within(panel).getByText("https://gitlab.com/johanproust/footnote/-/releases/v0.18.0")).toBeTruthy();
    expect(calls()).toContain("plugins upgrade");
    expect(calls()).not.toContain("plugins upgrade --yes");
    await user.click(within(panel).getByRole("button", { name: /Download and upgrade · 44 MB/ }));
    await waitFor(() => expect(calls()).toContain("plugins upgrade --yes"));
    expect(await screen.findByText(/Upgraded gpu-vulkan to 0\.18\.0/)).toBeTruthy();
  });

  it("shows verification success and failure inline", async () => {
    const user = userEvent.setup();
    engine("ok");
    renderPlugins();
    let li = await card("Vulkan GPU acceleration");
    await user.click(within(li).getByRole("button", { name: "Verify Vulkan GPU acceleration" }));
    expect(await within(li).findByText(/gpu-vulkan verified: version 0\.17\.0, ABI 1, SHA-256 9f2c41d07be3…/)).toBeTruthy();
    cleanup();

    engine("plugin_error");
    renderPlugins();
    li = await card("Vulkan GPU acceleration");
    expect(within(li).getByText("Needs check")).toBeTruthy();
    await user.click(within(li).getByRole("button", { name: "Verify Vulkan GPU acceleration" }));
    expect((await within(li).findByRole("alert")).textContent).toMatch(/SHA-256 no longer matches/);
    await user.click(screen.getByRole("button", { name: "Verify all" }));
    await waitFor(() => expect(calls()).toContain("plugins verify"));
  });

  it("asks before removing, then offers a worker restart when a worker still holds the file", async () => {
    const user = userEvent.setup();
    engine("plugin_abi_mismatch");
    renderPlugins();
    const li = await card("Vulkan GPU acceleration");
    await user.click(within(li).getByRole("button", { name: "Remove Vulkan GPU acceleration" }));
    const ask = within(li).getByRole("group", { name: "Remove Vulkan GPU acceleration?" });
    expect(calls().some((c) => c.startsWith("plugins remove"))).toBe(false);
    await user.click(within(ask).getByRole("button", { name: "Remove" }));
    await waitFor(() => expect(calls()).toContain("plugins remove gpu-vulkan"));
    const banner = await screen.findByRole("group", { name: /still loaded by a Footnote worker/ });
    await user.click(within(banner).getByRole("button", { name: "Restart workers" }));
    await waitFor(() => expect(calls()).toContain("gpu restart"));
  });

  it("shows a running download's bytes and cancels it", async () => {
    const user = userEvent.setup();
    engine("plugin_downloading");
    renderPlugins();
    const li = await card("Vulkan GPU acceleration");
    expect(await within(li).findByText("18 MB / 44 MB")).toBeTruthy();
    expect(within(li).getByText(/· 42 %/)).toBeTruthy();
    expect(within(li).getByRole("button", { name: /Install Vulkan GPU acceleration, 44 MB/ }).disabled).toBe(true);
    await user.click(within(li).getByRole("button", { name: "Cancel" }));
    expect(cancelMock).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(within(li).queryByText("18 MB / 44 MB")).toBeNull());
    expect(screen.getByRole("status").textContent).toMatch(/Download cancelled/);
  });

  it("reports no cancel and reloads when the engine did not confirm it (#1129)", async () => {
    const user = userEvent.setup();
    engine("plugin_downloading");
    cancelMock.mockResolvedValueOnce(false);
    renderPlugins();
    const li = await card("Vulkan GPU acceleration");
    expect(await within(li).findByText("18 MB / 44 MB")).toBeTruthy();
    const listCalls = () => calls().filter((c) => c.startsWith("plugins list")).length;
    const before = listCalls();
    await user.click(within(li).getByRole("button", { name: "Cancel" }));
    expect(cancelMock).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(listCalls()).toBeGreaterThan(before));
    expect(screen.queryByText(/Download cancelled/)).toBeNull();
    expect(within(li).getByText("18 MB / 44 MB")).toBeTruthy();
  });

  it("shows the download of a plugin under the job kind the engine names", async () => {
    const list = structuredClone(fixtures.policy["plugins list"]);
    list.plugins[1] = { ...list.plugins[1], job_kind: "ocr.download" };
    engine("policy", {
      "plugins list": list,
      jobs: { jobs: [{ kind: "ocr.download", label: "pdf-ocr.bin", state: "running", unit: "bytes", done: 30_500_000, total: 61_000_000 }], total: 1, hidden: 0 },
    });
    renderPlugins();
    const li = await card("Scanned PDF text recognition");
    expect(await within(li).findByText("31 MB / 61 MB")).toBeTruthy();
    expect(within(li).getByText(/· 50 %/)).toBeTruthy();
    expect(within(await card("Vulkan GPU acceleration")).queryByText(/ MB \/ /)).toBeNull();
  });

  it("reports a failed signature check after consent", async () => {
    const user = userEvent.setup();
    engine("plugin_error", { "plugins list": fixtures.empty["plugins list"] });
    renderPlugins();
    const li = await card("Vulkan GPU acceleration");
    await user.click(within(li).getByRole("button", { name: /Install Vulkan GPU acceleration, 44 MB/ }));
    await user.click(await within(li).findByRole("button", { name: /Download and install/ }));
    expect((await within(li).findByRole("alert")).textContent).toMatch(/Ed25519 signature does not verify/);
  });

  it("polls download jobs with nativeVisible: true (#907)", async () => {
    const pollSpy = vi.fn((fn) => {
      fn();
      return () => {};
    });
    engine("plugin_downloading");
    render(<Plugins exec={footnoteMock} cancel={cancelMock} poll={pollSpy} listFolders={testListFolders} />);
    await card("Vulkan GPU acceleration");
    await waitFor(() => expect(pollSpy).toHaveBeenCalled());
    expect(pollSpy.mock.calls[0][2]).toEqual(expect.objectContaining({ nativeVisible: true }));
  });

  it("isolates a restarted download when a cancelled first download unwinds late (#1044)", async () => {
    const user = userEvent.setup();
    const deferred = () => {
      let resolve;
      let reject;
      const promise = new Promise((ok, fail) => { resolve = ok; reject = fail; });
      return { promise, resolve, reject };
    };
    const first = deferred();
    const second = deferred();
    let attempt = 0;
    engine("empty", {
      "plugins install gpu-vulkan --yes": () => {
        attempt += 1;
        return attempt === 1 ? first.promise : second.promise;
      },
    });
    renderPlugins();
    const li = await card("Vulkan GPU acceleration");

    // Start first download
    await user.click(within(li).getByRole("button", { name: /Install Vulkan GPU acceleration, 44 MB/ }));
    await user.click(await within(li).findByRole("button", { name: /Download and install/ }));
    expect(within(li).getByRole("progressbar", { name: "Downloading Vulkan GPU acceleration" })).toBeTruthy();

    // Cancel first download before its promise rejects, then start a second download
    await user.click(within(li).getByRole("button", { name: "Cancel" }));
    expect(cancelMock).toHaveBeenCalledTimes(1);
    expect(within(li).queryByRole("progressbar", { name: "Downloading Vulkan GPU acceleration" })).toBeNull();

    await user.click(within(li).getByRole("button", { name: /Install Vulkan GPU acceleration, 44 MB/ }));
    await user.click(await within(li).findByRole("button", { name: /Download and install/ }));
    expect(within(li).getByRole("progressbar", { name: "Downloading Vulkan GPU acceleration" })).toBeTruthy();
    expect(calls().filter((c) => c === "plugins list")).toHaveLength(1);

    // Late rejection from the cancelled first download must not clobber UI state or trigger reload()
    await act(async () => {
      first.reject("download cancelled");
      await Promise.resolve();
    });

    expect(within(li).getByRole("progressbar", { name: "Downloading Vulkan GPU acceleration" })).toBeTruthy();
    expect(within(li).queryByRole("alert")).toBeNull();
    expect(screen.getByRole("status").textContent).toBe("Downloading Vulkan GPU acceleration.");
    expect(calls().filter((c) => c === "plugins list")).toHaveLength(1);

    // Completing the second download finishes cleanly and reloads once
    await act(async () => {
      second.resolve({ installed: true });
      await Promise.resolve();
    });

    await waitFor(() => expect(within(li).queryByRole("progressbar", { name: "Downloading Vulkan GPU acceleration" })).toBeNull());
    expect(screen.getByRole("status").textContent).toMatch(/was installed: signature and SHA-256 verified/);
    expect(calls().filter((c) => c === "plugins list")).toHaveLength(2);
  });

  it("isolates a restarted upgrade when a cancelled upgrade unwinds late (#1044)", async () => {
    const user = userEvent.setup();
    const deferred = () => {
      let resolve;
      let reject;
      const promise = new Promise((ok, fail) => { resolve = ok; reject = fail; });
      return { promise, resolve, reject };
    };
    const first = deferred();
    const second = deferred();
    let attempt = 0;
    engine("plugin_abi_mismatch", {
      "plugins upgrade --yes": () => {
        attempt += 1;
        return attempt === 1 ? first.promise : second.promise;
      },
    });
    renderPlugins();
    const li = await card("Vulkan GPU acceleration");

    await user.click(screen.getByRole("button", { name: "Upgrade installed" }));
    await user.click(await screen.findByRole("button", { name: /Download and upgrade/ }));
    expect(within(li).getByRole("progressbar", { name: "Downloading Vulkan GPU acceleration" })).toBeTruthy();

    await user.click(within(li).getByRole("button", { name: "Cancel" }));
    expect(cancelMock).toHaveBeenCalledTimes(1);

    await user.click(screen.getByRole("button", { name: "Upgrade installed" }));
    await user.click(await screen.findByRole("button", { name: /Download and upgrade/ }));
    expect(within(li).getByRole("progressbar", { name: "Downloading Vulkan GPU acceleration" })).toBeTruthy();
    expect(calls().filter((c) => c === "plugins list")).toHaveLength(1);

    await act(async () => {
      first.reject("upgrade cancelled");
      await Promise.resolve();
    });

    expect(within(li).getByRole("progressbar", { name: "Downloading Vulkan GPU acceleration" })).toBeTruthy();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(calls().filter((c) => c === "plugins list")).toHaveLength(1);

    await act(async () => {
      second.resolve(structuredClone(fixtures.plugin_abi_mismatch["plugins upgrade --yes"]));
      await Promise.resolve();
    });

    await waitFor(() => expect(within(li).queryByRole("progressbar", { name: "Downloading Vulkan GPU acceleration" })).toBeNull());
    expect(await screen.findByText(/Upgraded gpu-vulkan to 0\.18\.0/)).toBeTruthy();
    expect(calls().filter((c) => c === "plugins list")).toHaveLength(2);
  });

  it("clears cancelled state when restarting an upgrade while an in-flight job is still present (#1044)", async () => {
    const user = userEvent.setup();
    const deferred = () => {
      let resolve;
      let reject;
      const promise = new Promise((ok, fail) => { resolve = ok; reject = fail; });
      return { promise, resolve, reject };
    };
    const first = deferred();
    const second = deferred();
    let attempt = 0;
    let jobActive = false;
    const runningJob = {
      jobs: [{ kind: "gpu.download", label: "ggml-vulkan.dll", state: "running", unit: "bytes", done: 18_500_000, total: 44_000_000 }],
      total: 1,
      hidden: 0,
    };
    engine("plugin_abi_mismatch", {
      jobs: () => Promise.resolve(jobActive ? structuredClone(runningJob) : { jobs: [], total: 0, hidden: 0 }),
      "plugins upgrade --yes": () => {
        attempt += 1;
        jobActive = true;
        return attempt === 1 ? first.promise : second.promise;
      },
    });
    renderPlugins();
    const li = await card("Vulkan GPU acceleration");

    await user.click(screen.getByRole("button", { name: "Upgrade installed" }));
    await user.click(await screen.findByRole("button", { name: /Download and upgrade/ }));
    expect(await within(li).findByText("19 MB / 44 MB")).toBeTruthy();

    // Cancel while the engine's jobs list still reports the in-flight download
    await user.click(within(li).getByRole("button", { name: "Cancel" }));
    expect(cancelMock).toHaveBeenCalledTimes(1);
    expect(within(li).queryByRole("progressbar", { name: "Downloading Vulkan GPU acceleration" })).toBeNull();

    // Restart upgrade while the in-flight job entry is still present: progress UI must reappear
    await user.click(screen.getByRole("button", { name: "Upgrade installed" }));
    await user.click(await screen.findByRole("button", { name: /Download and upgrade/ }));
    expect(await within(li).findByRole("progressbar", { name: "Downloading Vulkan GPU acceleration" })).toBeTruthy();
    expect(within(li).getByText("19 MB / 44 MB")).toBeTruthy();

    await act(async () => {
      first.reject("upgrade cancelled");
      await Promise.resolve();
    });
    expect(within(li).getByRole("progressbar", { name: "Downloading Vulkan GPU acceleration" })).toBeTruthy();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(calls().filter((c) => c === "plugins list")).toHaveLength(1);

    await act(async () => {
      jobActive = false;
      second.resolve(structuredClone(fixtures.plugin_abi_mismatch["plugins upgrade --yes"]));
      await Promise.resolve();
    });

    await waitFor(() => expect(within(li).queryByRole("progressbar", { name: "Downloading Vulkan GPU acceleration" })).toBeNull());
    expect(await screen.findByText(/Upgraded gpu-vulkan to 0\.18\.0/)).toBeTruthy();
    expect(calls().filter((c) => c === "plugins list")).toHaveLength(2);
  });
});

describe("Plugins removal after a worker restart (#1085)", () => {
  beforeEach(() => { footnoteMock.mockReset(); });
  afterEach(() => cleanup());

  const runtime = () => ({ ...structuredClone(fixtures.ok["plugins list"].plugins[0]), id: "gguf-runtime", name: "GGUF runtime" });
  const setup = async ({ restart, second }) => {
    const user = userEvent.setup();
    let removes = 0;
    engine("ok", {
      "plugins list": { ...fixtures.ok["plugins list"], plugins: [runtime()] },
      "plugins remove gguf-runtime": () => Promise.resolve(removes++ === 0
        ? { id: "gguf-runtime", removed: false, restart_required: true, live_worker_blocks_removal: true }
        : second),
      "gpu restart": { stopped: 1, removed_pending_addon: false, resumed_docs: false, ...restart },
    });
    renderPlugins();
    const li = await card("GGUF runtime");
    await user.click(within(li).getByRole("button", { name: "Remove GGUF runtime" }));
    await user.click(within(li).getByRole("button", { name: "Remove" }));
    await user.click(await screen.findByRole("button", { name: "Restart workers" }));
  };
  const removeCalls = () => calls().filter((c) => c === "plugins remove gguf-runtime").length;

  it("removes the plugin again after the restart and only then says removed", async () => {
    await setup({ restart: { live_worker_blocks_restart: false }, second: { removed: true, restart_required: false } });
    await waitFor(() => expect(screen.getByRole("status").textContent).toMatch(/GGUF runtime was removed/));
    expect(removeCalls()).toBe(2);
    expect(screen.queryByRole("button", { name: "Restart workers" })).toBeNull();
  });

  it("does not claim success while a worker blocks the restart", async () => {
    await setup({ restart: { live_worker_blocks_restart: true }, second: { removed: true } });
    expect((await screen.findByRole("alert")).textContent).toMatch(/still running/);
    expect(removeCalls()).toBe(1);
    expect(screen.getByRole("status").textContent).not.toMatch(/was removed|is removed/);
    expect(screen.getByRole("button", { name: "Restart workers" })).toBeTruthy();
  });

  it("does not claim success when the second removal leaves the file", async () => {
    await setup({ restart: { live_worker_blocks_restart: false }, second: { removed: false, restart_required: true } });
    expect((await screen.findByRole("alert")).textContent).toMatch(/still on disk/);
    expect(screen.getByRole("status").textContent).not.toMatch(/was removed|is removed/);
  });
});
