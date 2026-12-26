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
});
