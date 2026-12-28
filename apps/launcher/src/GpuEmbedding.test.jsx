import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import GpuEmbedding from "./GpuEmbedding.jsx";

const status = {
  embedding_device: { discrete_gpu: true, gpu_name: "RTX 4070", vulkan_driver: true, gpu_module_built: true, enabled: false },
};

function setup({ daemon }) {
  const calls = { gpu: [], restart: 0 };
  const fresh = { ...status, products: { memory: { daemon_running: daemon } } };
  render(
    <GpuEmbedding
      status={status}
      options={[]}
      jobs={[]}
      poll={() => () => {}}
      run={async (...args) => {
        if (args[0] === "gpu") calls.gpu.push(args[1]);
        return { jobs: [] };
      }}
      runFresh={async () => fresh}
      restart={async () => {
        calls.restart += 1;
        throw "restart failed";
      }}
    />,
  );
  fireEvent.click(screen.getByRole("switch", { name: "Embed documents on the GPU" }));
  return calls;
}

const restartNow = () => screen.findByRole("button", { name: "Restart now" });

describe("GpuEmbedding failed restart", () => {
  afterEach(cleanup);

  it("retries the restart, never the toggle, when a confirmed restart fails", async () => {
    const calls = setup({ daemon: true });
    fireEvent.click(await restartNow());
    await screen.findByRole("alert");
    expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
    fireEvent.click(await restartNow());
    await waitFor(() => expect(calls.restart).toBe(2));
    expect(calls.gpu).toEqual(["enable"]);
  });

  it("offers Restart now when the unprompted restart fails", async () => {
    const calls = setup({ daemon: false });
    await screen.findByRole("alert");
    expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
    fireEvent.click(await restartNow());
    await waitFor(() => expect(calls.restart).toBe(2));
    expect(calls.gpu).toEqual(["enable"]);
  });

  it("leaves no Try again behind after Later", async () => {
    const calls = setup({ daemon: true });
    fireEvent.click(await restartNow());
    await screen.findByRole("alert");
    fireEvent.click(screen.getByRole("button", { name: "Later" }));
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
    expect(calls.gpu).toEqual(["enable"]);
  });

  it("skips auto-restart when cancel returns false and the download finishes (#1223)", async () => {
    let resolveGpu;
    const calls = { restart: 0, changed: 0 };
    render(
      <GpuEmbedding
        status={status}
        options={[]}
        jobs={[]}
        poll={() => () => {}}
        run={(...args) => {
          if (args[0] === "gpu") return new Promise((res) => { resolveGpu = res; });
          return Promise.resolve({ jobs: [] });
        }}
        runFresh={async () => ({ ...status, products: { memory: { daemon_running: false } } })}
        restart={async () => { calls.restart += 1; }}
        cancel={async () => false}
        onChanged={() => { calls.changed += 1; }}
      />,
    );
    fireEvent.click(screen.getByRole("switch", { name: "Embed documents on the GPU" }));
    fireEvent.click(await screen.findByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(calls.changed).toBe(1));
    resolveGpu({});
    await restartNow();
    expect(calls.restart).toBe(0);
  });

  it("catches cancel rejection and skips auto-restart (#1223)", async () => {
    let resolveGpu;
    const calls = { restart: 0, changed: 0 };
    render(
      <GpuEmbedding
        status={status}
        options={[]}
        jobs={[]}
        poll={() => () => {}}
        run={(...args) => {
          if (args[0] === "gpu") return new Promise((res) => { resolveGpu = res; });
          return Promise.resolve({ jobs: [] });
        }}
        runFresh={async () => ({ ...status, products: { memory: { daemon_running: false } } })}
        restart={async () => { calls.restart += 1; }}
        cancel={async () => { throw new Error("cancel ipc failed"); }}
        onChanged={() => { calls.changed += 1; }}
      />,
    );
    fireEvent.click(screen.getByRole("switch", { name: "Embed documents on the GPU" }));
    fireEvent.click(await screen.findByRole("button", { name: "Cancel" }));
    expect(await screen.findByRole("alert")).toBeTruthy();
    resolveGpu({});
    await restartNow();
    expect(calls.restart).toBe(0);
  });

  it("shows no error when install rejects with cancelled while cancel is pending (#1223)", async () => {
    let rejectGpu;
    let resolveCancel;
    const calls = { changed: 0 };
    render(
      <GpuEmbedding
        status={status}
        options={[]}
        jobs={[]}
        poll={() => () => {}}
        run={(...args) => {
          if (args[0] === "gpu") return new Promise((_res, rej) => { rejectGpu = rej; });
          return Promise.resolve({ jobs: [] });
        }}
        runFresh={async () => ({ ...status, products: { memory: { daemon_running: false } } })}
        restart={async () => {}}
        cancel={() => new Promise((res) => { resolveCancel = res; })}
        onChanged={() => { calls.changed += 1; }}
      />,
    );
    fireEvent.click(screen.getByRole("switch", { name: "Embed documents on the GPU" }));
    fireEvent.click(await screen.findByRole("button", { name: "Cancel" }));
    rejectGpu(new Error("cancelled"));
    await waitFor(() => expect(calls.changed).toBe(1));
    expect(screen.queryByRole("alert")).toBeNull();
    resolveCancel(true);
    await waitFor(() => expect(screen.queryByRole("button", { name: "Cancel" })).toBeNull());
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("resets cancelling flag cleanly when cancel returns false (#1223)", async () => {
    let rejectGpu;
    const calls = { changed: 0 };
    render(
      <GpuEmbedding
        status={status}
        options={[]}
        jobs={[]}
        poll={() => () => {}}
        run={(...args) => {
          if (args[0] === "gpu") return new Promise((_res, rej) => { rejectGpu = rej; });
          return Promise.resolve({ jobs: [] });
        }}
        runFresh={async () => ({ ...status, products: { memory: { daemon_running: false } } })}
        restart={async () => {}}
        cancel={async () => false}
        onChanged={() => { calls.changed += 1; }}
      />,
    );
    fireEvent.click(screen.getByRole("switch", { name: "Embed documents on the GPU" }));
    fireEvent.click(await screen.findByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(calls.changed).toBe(1));
    rejectGpu(new Error("network failed"));
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("network failed");
  });
});
