import { act, cleanup, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import Models from "./Models.jsx";

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((ok, fail) => {
    resolve = ok;
    reject = fail;
  });
  return { promise, resolve, reject };
}

const MODELS_LIST = {
  folder: "C:/Users/sample/AppData/Local/footnote/models",
  llama: true,
  gguf_runtime: { ready: true, size_bytes: 20_000_000 },
  models: [
    {
      name: "bekko-a8m",
      role: "Fast first-pass embeddings",
      license: "MIT",
      download_bytes: 8_000_000,
      installed: false,
      used_by_memory: false,
    },
    {
      name: "gte-small",
      role: "Second-pass embeddings",
      license: "MIT",
      download_bytes: 67_000_000,
      installed: false,
      used_by_memory: false,
    },
  ],
};

function makeHarness(installHandlers = {}, jobsHandler = () => Promise.resolve({ jobs: [] })) {
  const listCalls = [];
  const exec = vi.fn((...args) => {
    if (args[0] === "models" && args[1] === "list") {
      listCalls.push(args);
      return Promise.resolve(structuredClone(MODELS_LIST));
    }
    if (args[0] === "models" && args[1] === "install") {
      const handler = installHandlers[args[2]];
      if (handler) return handler(...args);
      return Promise.resolve({ installed: true });
    }
    if (args[0] === "jobs") return jobsHandler(...args);
    return Promise.resolve({});
  });
  const cancelDownload = vi.fn(() => Promise.resolve(true));
  const pollCallbacks = [];
  const poll = vi.fn((fn) => {
    pollCallbacks.push(fn);
    return () => {};
  });
  const refresh = vi.fn();
  return { exec, cancelDownload, poll, pollCallbacks, refresh, listCalls };
}

const card = async (name) => (await screen.findByRole("heading", { name, level: 3 })).closest("li");

describe("Models install request isolation (#860)", () => {
  afterEach(() => cleanup());

  it("ignores a late resolve from cancelled model A while model B is installing", async () => {
    const user = userEvent.setup();
    const installA = deferred();
    const installB = deferred();
    const h = makeHarness({
      "bekko-a8m": () => installA.promise,
      "gte-small": () => installB.promise,
    });

    render(<Models exec={h.exec} cancelDownload={h.cancelDownload} poll={h.poll} refresh={h.refresh} />);

    const cardA = await card("bekko-a8m");
    const cardB = await card("gte-small");
    await user.click(within(cardA).getByRole("button", { name: /Install bekko-a8m/ }));
    expect(within(cardA).getByRole("progressbar", { name: "Downloading bekko-a8m" })).toBeTruthy();

    await user.click(within(cardA).getByRole("button", { name: "Cancel" }));
    expect(h.cancelDownload).toHaveBeenCalledTimes(1);

    await user.click(within(cardB).getByRole("button", { name: /Install gte-small/ }));
    expect(within(cardB).getByRole("progressbar", { name: "Downloading gte-small" })).toBeTruthy();

    await act(async () => {
      installA.resolve({ installed: true });
      await Promise.resolve();
    });

    expect(within(cardB).getByRole("progressbar", { name: "Downloading gte-small" })).toBeTruthy();
    expect(h.refresh).not.toHaveBeenCalled();
    expect(h.listCalls).toHaveLength(1);

    await act(async () => {
      installB.resolve({ installed: true });
      await Promise.resolve();
    });

    await waitFor(() => expect(within(cardB).queryByRole("progressbar", { name: "Downloading gte-small" })).toBeNull());
    expect(h.refresh).toHaveBeenCalledTimes(1);
    expect(h.refresh).toHaveBeenCalledWith(["status", "plugins"]);
  });

  it("ignores a late reject from cancelled model A while model B is installing", async () => {
    const user = userEvent.setup();
    const installA = deferred();
    const installB = deferred();
    const h = makeHarness({
      "bekko-a8m": () => installA.promise,
      "gte-small": () => installB.promise,
    });

    render(<Models exec={h.exec} cancelDownload={h.cancelDownload} poll={h.poll} refresh={h.refresh} />);

    const cardA = await card("bekko-a8m");
    const cardB = await card("gte-small");
    await user.click(within(cardA).getByRole("button", { name: /Install bekko-a8m/ }));
    await user.click(within(cardA).getByRole("button", { name: "Cancel" }));
    await user.click(within(cardB).getByRole("button", { name: /Install gte-small/ }));

    await act(async () => {
      installA.reject("network reset");
      await Promise.resolve();
    });

    expect(within(cardB).getByRole("progressbar", { name: "Downloading gte-small" })).toBeTruthy();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.queryByText(/network reset/)).toBeNull();
  });

  it("ignores a late runtime offer from cancelled model A while model B is installing", async () => {
    const user = userEvent.setup();
    const installA = deferred();
    const installB = deferred();
    const h = makeHarness({
      "bekko-a8m": () => installA.promise,
      "gte-small": () => installB.promise,
    });

    render(<Models exec={h.exec} cancelDownload={h.cancelDownload} poll={h.poll} refresh={h.refresh} />);

    const cardA = await card("bekko-a8m");
    const cardB = await card("gte-small");
    await user.click(within(cardA).getByRole("button", { name: /Install bekko-a8m/ }));
    await user.click(within(cardA).getByRole("button", { name: "Cancel" }));
    await user.click(within(cardB).getByRole("button", { name: /Install gte-small/ }));

    await act(async () => {
      installA.resolve({ needs_consent: true, runtime: { version: "1.0.0", size_bytes: 10_000_000 } });
      await Promise.resolve();
    });

    expect(within(cardB).getByRole("progressbar", { name: "Downloading gte-small" })).toBeTruthy();
    expect(screen.queryByRole("group", { name: /Install the GGUF runtime for bekko-a8m/ })).toBeNull();
  });

  it("ignores a late jobs progress poll from model A after switching to model B", async () => {
    const user = userEvent.setup();
    const installA = deferred();
    const installB = deferred();
    const jobsA = deferred();
    let jobCall = 0;
    const h = makeHarness(
      {
        "bekko-a8m": () => installA.promise,
        "gte-small": () => installB.promise,
      },
      () => {
        jobCall += 1;
        return jobCall === 1 ? jobsA.promise : Promise.resolve({ jobs: [] });
      },
    );

    render(<Models exec={h.exec} cancelDownload={h.cancelDownload} poll={h.poll} refresh={h.refresh} />);

    const cardA = await card("bekko-a8m");
    const cardB = await card("gte-small");
    await user.click(within(cardA).getByRole("button", { name: /Install bekko-a8m/ }));
    const pollA = h.pollCallbacks[0];
    act(() => {
      pollA();
    });

    await user.click(within(cardA).getByRole("button", { name: "Cancel" }));
    await user.click(within(cardB).getByRole("button", { name: /Install gte-small/ }));

    await act(async () => {
      jobsA.resolve({
        jobs: [{ kind: "models.install", state: "running", label: "bekko-a8m model.onnx", done: 4_000_000, total: 8_000_000 }],
      });
      await Promise.resolve();
    });

    expect(within(cardB).getByRole("progressbar", { name: "Downloading gte-small" })).toBeTruthy();
    expect(within(cardB).getByText("0 / 67 MB")).toBeTruthy();
  });

  it("polls install jobs with nativeVisible: true (#907)", async () => {
    const user = userEvent.setup();
    const installA = deferred();
    const h = makeHarness({ "bekko-a8m": () => installA.promise });

    render(<Models exec={h.exec} cancelDownload={h.cancelDownload} poll={h.poll} refresh={h.refresh} />);
    const cardA = await card("bekko-a8m");
    await user.click(within(cardA).getByRole("button", { name: /Install bekko-a8m/ }));

    expect(h.poll).toHaveBeenCalledTimes(1);
    expect(h.poll.mock.calls[0][2]).toEqual(expect.objectContaining({ nativeVisible: true }));
  });

  it("reloads and never shows Cancelled when cancelDownload returns false (#1223)", async () => {
    const user = userEvent.setup();
    const installA = deferred();
    const h = makeHarness({ "bekko-a8m": () => installA.promise });
    h.cancelDownload.mockResolvedValueOnce(false);

    render(<Models exec={h.exec} cancelDownload={h.cancelDownload} poll={h.poll} refresh={h.refresh} />);
    const cardA = await card("bekko-a8m");
    await user.click(within(cardA).getByRole("button", { name: /Install bekko-a8m/ }));
    await user.click(within(cardA).getByRole("button", { name: "Cancel" }));

    await waitFor(() => expect(h.listCalls).toHaveLength(2));
    expect(within(cardA).queryByText(/Cancelled/)).toBeNull();
    expect(within(cardA).getByRole("progressbar", { name: "Downloading bekko-a8m" })).toBeTruthy();

    await act(async () => {
      installA.resolve({ installed: true });
      await Promise.resolve();
    });
    await waitFor(() => expect(within(cardA).queryByRole("progressbar", { name: "Downloading bekko-a8m" })).toBeNull());
    expect(h.refresh).toHaveBeenCalledWith(["status", "plugins"]);
  });

  it("never shows Cancelled or rejects unhandled when cancelDownload rejects (#1223)", async () => {
    const user = userEvent.setup();
    const installA = deferred();
    const h = makeHarness({ "bekko-a8m": () => installA.promise });
    h.cancelDownload.mockRejectedValueOnce(new Error("ipc failed"));

    render(<Models exec={h.exec} cancelDownload={h.cancelDownload} poll={h.poll} refresh={h.refresh} />);
    const cardA = await card("bekko-a8m");
    await user.click(within(cardA).getByRole("button", { name: /Install bekko-a8m/ }));
    await user.click(within(cardA).getByRole("button", { name: "Cancel" }));

    await waitFor(() => expect(h.cancelDownload).toHaveBeenCalledTimes(1));
    expect(within(cardA).queryByText(/Cancelled/)).toBeNull();
    expect(within(cardA).getByRole("progressbar", { name: "Downloading bekko-a8m" })).toBeTruthy();
  });
});
