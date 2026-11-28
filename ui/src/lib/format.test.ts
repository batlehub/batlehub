import { describe, it, expect } from "vitest";
import { formatBytes, formatDate, formatRelative, formatCount, formatSpan } from "./format";

describe("formatBytes", () => {
  it("formats bytes below 1024 without decimals", () => {
    expect(formatBytes(0)).toBe("0 B");
    expect(formatBytes(512)).toBe("512 B");
    expect(formatBytes(1023)).toBe("1023 B");
  });

  it("formats kibibytes/mebibytes/gibibytes with one decimal", () => {
    expect(formatBytes(1024)).toBe("1.0 KiB");
    expect(formatBytes(1_048_576)).toBe("1.0 MiB");
    expect(formatBytes(1_073_741_824)).toBe("1.0 GiB");
  });

  it("returns the fallback for null/undefined", () => {
    expect(formatBytes(null)).toBe("—");
    expect(formatBytes(undefined)).toBe("—");
    expect(formatBytes(null, { fallback: "n/a" })).toBe("n/a");
  });
});

describe("formatDate", () => {
  it("formats a valid ISO date as YYYY-MM-DD HH:mm, in the local zone (RFC 0050 §6.7)", () => {
    const local = new Date(2026, 0, 2, 3, 4, 5);
    expect(formatDate(local.toISOString())).toBe("2026-01-02 03:04");
  });

  it("returns the fallback for null/undefined/invalid", () => {
    expect(formatDate(null)).toBe("—");
    expect(formatDate(undefined)).toBe("—");
    expect(formatDate("not-a-date")).toBe("—");
  });
});

describe("formatRelative", () => {
  it("returns 'Just now' for very recent timestamps", () => {
    expect(formatRelative(new Date().toISOString())).toBe("Just now");
  });

  it("returns minutes/hours/days ago for older timestamps", () => {
    expect(formatRelative(new Date(Date.now() - 5 * 60_000).toISOString())).toBe("5m ago");
    expect(formatRelative(new Date(Date.now() - 3 * 3_600_000).toISOString())).toBe("3h ago");
    expect(formatRelative(new Date(Date.now() - 2 * 86_400_000).toISOString())).toBe("2d ago");
  });

  it("reads a future instant forward, never as 'Just now' (an exemption's end)", () => {
    const ahead = (ms: number) => new Date(Date.now() + ms + 1_000).toISOString();
    expect(formatRelative(ahead(5 * 86_400_000))).toBe("in 5d");
    expect(formatRelative(ahead(3 * 3_600_000))).toBe("in 3h");
    expect(formatRelative(ahead(0))).toBe("in 1m");
  });

  it("returns the fallback for null/undefined", () => {
    expect(formatRelative(null)).toBe("Never");
    expect(formatRelative(undefined, { fallback: "n/a" })).toBe("n/a");
  });
});

describe("formatSpan", () => {
  it("keeps the exact unit instead of rounding", () => {
    expect(formatSpan(600)).toBe("10 min");
    expect(formatSpan(86_400)).toBe("1 d");
    expect(formatSpan(5_400)).toBe("90 min");
    expect(formatSpan(7_200)).toBe("2 h");
    expect(formatSpan(45)).toBe("45 s");
  });
});

describe("formatCount", () => {
  it("formats with locale thousands separators", () => {
    expect(formatCount(1234)).toBe((1234).toLocaleString());
  });

  it("returns the fallback for null/undefined", () => {
    expect(formatCount(null)).toBe("—");
    expect(formatCount(undefined, { fallback: "n/a" })).toBe("n/a");
  });

  it("marks a count the server stopped at with a +", () => {
    expect(formatCount(10000, { capped: true })).toBe(`${(10000).toLocaleString()}+`);
    expect(formatCount(10000, { capped: false })).toBe((10000).toLocaleString());
    expect(formatCount(null, { capped: true })).toBe("—");
  });
});
