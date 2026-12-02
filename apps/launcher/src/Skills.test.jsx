import { cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const footnoteMock = vi.fn();

vi.mock("./data.js", () => ({
  footnote: (...args) => footnoteMock(...args),
  footnoteFresh: (...args) => footnoteMock(...args),
  num: (value) => String(value),
  openReceipt: vi.fn(),
  openSkillFolder: vi.fn(),
  shortDate: (value) => value,
}));

import Skills from "./Skills.jsx";

function makeOptions(skillsValue) {
  return {
    options: [
      {
        key: "memory.skill_rewrite",
        value: true,
        locked: false,
        gain: "Agents can fix broken skill scripts",
        cost: "One extra turn after a failure",
      },
      {
        key: "memory.skills",
        value: skillsValue,
        locked: false,
        gain: "Suggest indexed skills on prompts",
      },
    ],
  };
}

function setupReads({ skillsValue = true, onSet } = {}) {
  let currentSkills = skillsValue;
  footnoteMock.mockImplementation((...args) => {
    if (args[0] === "options") {
      return Promise.resolve(makeOptions(currentSkills));
    }
    if (args[0] === "memory-review") {
      return Promise.resolve({ skills_pending: [] });
    }
    if (args[0] === "skills" && args[1] === "list") {
      return Promise.resolve({ themes: [{ theme: "rust", skills: 3 }], detected: [] });
    }
    if (args[0] === "config" && args[1] === "set" && args[2] === "memory.skills") {
      currentSkills = args[3] === "true";
      if (onSet) return onSet(args[3]);
      return Promise.resolve({});
    }
    return Promise.resolve({});
  });
}

describe("Skills screen", () => {
  beforeEach(() => {
    footnoteMock.mockReset();
  });

  afterEach(() => {
    cleanup();
  });

  it("renders Prompt skill suggestions switch as checked and enabled when memory.skills is on", async () => {
    setupReads({ skillsValue: true });
    render(<Skills />);

    const toggle = await screen.findByRole("switch", { name: "Prompt skill suggestions" });
    expect(toggle.getAttribute("aria-checked")).toBe("true");
    expect(toggle.disabled).toBe(false);
  });

  it("disables the switch while config set is pending and sends memory.skills=false on click", async () => {
    const user = userEvent.setup();
    let resolveSet;
    const pendingSet = new Promise((resolve) => {
      resolveSet = resolve;
    });
    setupReads({ skillsValue: true, onSet: () => pendingSet });
    render(<Skills />);

    const toggle = await screen.findByRole("switch", { name: "Prompt skill suggestions" });
    await user.click(toggle);

    expect(footnoteMock).toHaveBeenCalledWith("config", "set", "memory.skills", "false");
    expect(toggle.disabled).toBe(true);

    resolveSet({});
    await waitFor(() => {
      expect(toggle.disabled).toBe(false);
      expect(toggle.getAttribute("aria-checked")).toBe("false");
    });
  });

  it("toggles memory.skills via Space and Enter keyboard activation", async () => {
    const user = userEvent.setup();
    setupReads({ skillsValue: true });
    render(<Skills />);

    const toggle = await screen.findByRole("switch", { name: "Prompt skill suggestions" });
    toggle.focus();
    await user.keyboard(" ");

    await waitFor(() => {
      expect(footnoteMock).toHaveBeenCalledWith("config", "set", "memory.skills", "false");
      expect(toggle.getAttribute("aria-checked")).toBe("false");
    });

    toggle.focus();
    await user.keyboard("{Enter}");

    await waitFor(() => {
      expect(footnoteMock).toHaveBeenCalledWith("config", "set", "memory.skills", "true");
      expect(toggle.getAttribute("aria-checked")).toBe("true");
    });
  });
});
