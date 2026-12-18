import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { buildActivityGrid, hh } from "./activityGrid.js";
import { fixtures } from "./fixtures.js";
import ActivityWeek from "./ActivityWeek.jsx";

const fmtNum = (n) => String(n);

const activity = fixtures.ok.activity;
const grid = buildActivityGrid(activity);
const chart = () => screen.getByRole("img", { name: /^Activity this week:/ });
const tooltip = () => screen.getByRole("tooltip");
const live = (c) => c.querySelector("[aria-live=polite]");
const active = (c) => c.querySelectorAll("circle.h.active");
const at = (d, h) => `${grid.rows[d].wd} ${grid.rows[d].short} · ${hh(h)}:00`;

describe("Overview activity grid (WCAG 2.5.8)", () => {
  afterEach(() => cleanup());

  it("is one focusable chart, not 168 tiny buttons", () => {
    const { container } = render(<ActivityWeek activity={activity} formatNum={fmtNum} />);
    const circles = container.querySelectorAll("circle");
    expect(circles.length).toBeGreaterThanOrEqual(168);
    for (const c of circles) {
      expect(c.getAttribute("role")).toBeNull();
      expect(c.getAttribute("tabindex")).toBeNull();
    }
    expect(container.querySelectorAll("[tabindex='0']")).toHaveLength(1);
    expect(chart().getAttribute("tabindex")).toBe("0");
  });

  it("focus lands on the busiest hour, arrows move it, Escape dismisses it", () => {
    const { container } = render(<ActivityWeek activity={activity} formatNum={fmtNum} />);
    expect(grid.peak).toBeTruthy();
    const { day, hour } = grid.peak;
    const days = grid.rows.length;

    fireEvent.focus(chart());
    expect(tooltip().textContent).toContain(at(day, hour));
    expect(tooltip().className).toContain(" on");
    expect(chart().getAttribute("aria-describedby")).toBe(tooltip().id);
    expect(live(container).textContent).toContain("busiest hour");
    expect(active(container)).toHaveLength(1);
    expect(active(container)[0].dataset).toMatchObject({ d: String(day), h: String(hour) });

    fireEvent.keyDown(chart(), { key: "ArrowRight" });
    expect(tooltip().textContent).toContain(at(day, (hour + 1) % 24));
    fireEvent.keyDown(chart(), { key: "ArrowLeft" });
    expect(tooltip().textContent).toContain(at(day, hour));
    fireEvent.keyDown(chart(), { key: "ArrowDown" });
    expect(tooltip().textContent).toContain(at((day + 1) % days, hour));
    expect(live(container).textContent).toContain(`${grid.rows[(day + 1) % days].wd} ${grid.rows[(day + 1) % days].short} ${hh(hour)}:00`);
    fireEvent.keyDown(chart(), { key: "ArrowUp" });
    fireEvent.keyDown(chart(), { key: "ArrowUp" });
    expect(tooltip().textContent).toContain(at((day + days - 1) % days, hour));
    fireEvent.keyDown(chart(), { key: "End" });
    expect(tooltip().textContent).toContain(at((day + days - 1) % days, 23));

    fireEvent.keyDown(chart(), { key: "Escape" });
    expect(tooltip().className).not.toContain(" on");
    expect(active(container)).toHaveLength(0);
    expect(live(container).textContent).toBe("");
  });

  it("hovering anywhere in an hour's slot shows that hour", () => {
    const { container } = render(<ActivityWeek activity={activity} formatNum={fmtNum} />);
    const hit = container.querySelector(`circle.h[data-d="2"][data-h="5"]`).closest("g");
    fireEvent.pointerEnter(hit.querySelector("rect.act-hit"));
    expect(tooltip().textContent).toContain(at(2, 5));
    expect(live(container).textContent).toBe("");
    fireEvent.pointerLeave(container.querySelector(".act-col"));
    expect(tooltip().className).not.toContain(" on");
  });
});
