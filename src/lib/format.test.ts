import { describe, expect, it } from "vitest";
import { formatClock, fmtInt, formatRelative, formatTime } from "./format";

describe("formatClock / fmtInt", () => {
  it("formats 24h clock time in the app language", () => {
    const ts = new Date(2026, 0, 2, 14, 5, 9).getTime();
    expect(formatClock(ts)).toMatch(/^14:05:09$/);
  });

  it("groups integers in the app language", () => {
    expect(fmtInt(1_234_567)).toBe("1,234,567");
    expect(fmtInt(0)).toBe("0");
  });
});

describe("formatTime", () => {
  it("returns empty for null/0", () => {
    expect(formatTime(null)).toBe("");
    expect(formatTime(0)).toBe("");
  });

  it("formats same-day timestamps as HH:MM", () => {
    const now = new Date();
    const ts = now.getTime();
    expect(formatTime(ts)).toMatch(/^\d{2}:\d{2}$/);
  });

  it("renders a future date on another day as date + clock, never negative days ago", () => {
    const future = new Date();
    future.setDate(future.getDate() + 6);
    expect(formatTime(future.getTime())).toMatch(/^[A-Z][a-z]{2} \d{1,2} \d{2}:\d{2}$/);
    // The past keeps its relative form.
    const past = new Date();
    past.setDate(past.getDate() - 5);
    expect(formatTime(past.getTime())).toBe("5d ago");
  });

  it("labels yesterday", () => {
    const yesterday = new Date();
    yesterday.setDate(yesterday.getDate() - 1);
    expect(formatTime(yesterday.getTime())).toBe("yesterday");
  });
});

describe("formatRelative", () => {
  it("returns empty for null/0", () => {
    expect(formatRelative(null)).toBe("");
    expect(formatRelative(0)).toBe("");
  });

  it("handles seconds, minutes, hours, days, months, years", () => {
    const now = Date.now();
    expect(formatRelative(now - 30_000)).toBe("30s ago");
    expect(formatRelative(now - 5 * 60_000)).toBe("5m ago");
    expect(formatRelative(now - 3 * 3_600_000)).toBe("3h ago");
    expect(formatRelative(now - 5 * 86_400_000)).toBe("5d ago");
    expect(formatRelative(now - 40 * 86_400_000)).toBe("1mo ago");
    expect(formatRelative(now - 14 * 30 * 86_400_000)).toBe("1y ago");
  });
});