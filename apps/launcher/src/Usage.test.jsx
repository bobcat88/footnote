import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, expect, it } from "vitest";
import { DailyChart } from "./Usage.jsx";

afterEach(cleanup);

it("handles daily activity appearing and disappearing", () => {
  const props = { byDayAgent: [], agents: [], metric: "tokens" };
  const { rerender } = render(<DailyChart {...props} byDay={[]} />);
  expect(screen.getByText("No daily activity in this period.")).toBeTruthy();
  rerender(<DailyChart {...props} byDay={[{ date: "2026-12-01", input_tokens: 10 }]} />);
  expect(screen.getByRole("img", { name: /Daily processed tokens/ })).toBeTruthy();
  rerender(<DailyChart {...props} byDay={[]} />);
  expect(screen.getByText("No daily activity in this period.")).toBeTruthy();
});
