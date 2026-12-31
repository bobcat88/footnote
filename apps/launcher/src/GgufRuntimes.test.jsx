import { cleanup, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import GgufRuntimes from "./GgufRuntimes.jsx";

const run = { hardware: "Test GPU", os: "Linux", cold_load_ms: 900, warm_texts_per_second: 120 };
const DEFAULT = { id: "gguf-runtime", name: "GGUF runtime (llama.cpp)", default: true, active: true, installed: true, license_notice: null, benchmark: null };
const ACME = { id: "acme", name: "Acme runtime", default: false, active: false, installed: true, trust: "publisher", publisher_key: "ab".repeat(32), license_notice: "/state/acme/license.txt", benchmark: null };

function harness(providers, answers = {}) {
  const active = providers.find((p) => p.active)?.id ?? null;
  const exec = vi.fn((...args) => {
    const key = args.join(" ");
    if (key === "plugins list") return Promise.resolve({ plugins: [], gguf_providers: { active, providers } });
    return answers[key] ? answers[key]() : Promise.resolve({ changed: true });
  });
  const onSwitched = vi.fn();
  render(<GgufRuntimes exec={exec} onSwitched={onSwitched} />);
  return { exec, onSwitched };
}
const card = async (name) => (await screen.findByRole("heading", { name, level: 3 })).closest("li");
const switched = (exec) => exec.mock.calls.filter((c) => c[1] !== "list");

describe("GGUF runtime picker (#1257)", () => {
  afterEach(() => cleanup());

  it("renders nothing for an engine without gguf_providers", async () => {
    const exec = vi.fn(() => Promise.resolve({ plugins: [] }));
    const { container } = render(<GgufRuntimes exec={exec} />);
    await vi.waitFor(() => expect(exec).toHaveBeenCalled());
    expect(container.textContent).toBe("");
  });

  it("lists the default alone, with no switch control and no benchmark", async () => {
    harness([DEFAULT]);
    const li = await card(DEFAULT.name);
    expect(within(li).getByText("Active")).toBeTruthy();
    expect(within(li).getByText(/Open-source default/)).toBeTruthy();
    expect(within(li).getByText("No matched benchmark recorded.")).toBeTruthy();
    expect(screen.queryByRole("button", { name: /Reset|Use / })).toBeNull();
  });

  it("shows two matched benchmarks side by side and hides missing fields", async () => {
    harness([{ ...DEFAULT, benchmark: run }, { ...ACME, benchmark: { ...run, cold_load_ms: 700, peak_rss_mib: 512 } }]);
    const base = await card(DEFAULT.name);
    const other = await card(ACME.name);
    expect(within(base).getByText("900 ms")).toBeTruthy();
    expect(within(base).queryByText("Peak RSS")).toBeNull();
    expect(within(other).getByText("700 ms")).toBeTruthy();
    expect(within(other).getByText("512 MiB")).toBeTruthy();
    expect(within(other).getByText("Measured on Test GPU · Linux")).toBeTruthy();
    expect(screen.queryByText(/Logit parity/)).toBeNull();
    expect(within(other).getByText("/state/acme/license.txt")).toBeTruthy();
    expect(within(other).getByText(/publisher key you chose/)).toBeTruthy();
  });

  it("says when no benchmark is recorded", async () => {
    harness([DEFAULT, ACME]);
    expect(within(await card(ACME.name)).getByText("No matched benchmark recorded.")).toBeTruthy();
  });

  it("switches only after confirmation, and Escape or Keep current cancel it", async () => {
    const user = userEvent.setup();
    const { exec, onSwitched } = harness([DEFAULT, ACME]);
    const li = await card(ACME.name);
    const use = () => within(li).getByRole("button", { name: /Use Acme runtime/ });
    await user.click(use());
    expect(document.activeElement.textContent).toBe("Keep current");
    await user.keyboard("{Escape}");
    expect(document.activeElement).toBe(use());
    await user.click(use());
    await user.click(within(li).getByRole("button", { name: "Keep current" }));
    expect(switched(exec)).toEqual([]);
    await user.click(use());
    await user.click(within(li).getByRole("button", { name: "Switch runtime" }));
    expect(switched(exec)).toEqual([["plugins", "select", "acme"]]);
    expect(await screen.findByText("Acme runtime is now the GGUF runtime.")).toBeTruthy();
    expect(onSwitched).toHaveBeenCalledTimes(1);
  });

  it("resets to the default with `plugins reset` and reports a default that was not kept", async () => {
    const user = userEvent.setup();
    const { exec } = harness([{ ...DEFAULT, active: false, installed: false }, { ...ACME, active: true }], {
      "plugins reset": () => Promise.resolve({ default_installed: false, command: "footnote plugins install gguf-runtime --yes" }),
    });
    const li = await card(DEFAULT.name);
    await user.click(within(li).getByRole("button", { name: "Reset to the default GGUF runtime" }));
    expect(switched(exec)).toEqual([]);
    await user.click(within(li).getByRole("button", { name: "Reset to default" }));
    expect(switched(exec)).toEqual([["plugins", "reset"]]);
    expect(await screen.findByText(/No copy of it was kept/)).toBeTruthy();
  });

  it("reports a failed switch and keeps the current runtime", async () => {
    const user = userEvent.setup();
    const { onSwitched } = harness([DEFAULT, ACME], { "plugins select acme": () => Promise.reject("the runtime has ABI 2") });
    const li = await card(ACME.name);
    await user.click(within(li).getByRole("button", { name: /Use Acme runtime/ }));
    await user.click(within(li).getByRole("button", { name: "Switch runtime" }));
    expect((await screen.findByRole("alert")).textContent).toContain("was not activated: the runtime has ABI 2");
    expect(within(await card(DEFAULT.name)).getByText("Active")).toBeTruthy();
    expect(document.activeElement).toBe(within(li).getByRole("button", { name: /Use Acme runtime/ }));
    expect(onSwitched).not.toHaveBeenCalled();
  });

  it("offers no switch for a broken package", async () => {
    harness([DEFAULT, { id: "bad", default: false, active: false, installed: true, error: "signature is not valid" }]);
    const li = await card("bad");
    expect(within(li).getByText(/signature is not valid/)).toBeTruthy();
    expect(within(li).queryByRole("button")).toBeNull();
  });
});
