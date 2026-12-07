import { describe, expect, it } from "vitest";
import { pollDelay } from "./poll";

const MINUTE = 60_000;
const HOUR = 60 * MINUTE;

describe("pollDelay", () => {
  it("keeps the current interval for the first minute, then halves the frequency", () => {
    expect(pollDelay(0, 2_000)).toBe(2_000);
    expect(pollDelay(MINUTE - 1, 2_000)).toBe(2_000);
    expect(pollDelay(MINUTE, 2_000)).toBe(4_000);
    expect(pollDelay(5 * MINUTE - 1, 2_000)).toBe(4_000);
    expect(pollDelay(5 * MINUTE, 2_000)).toBe(8_000);
    expect(pollDelay(10 * MINUTE - 1, 2_000)).toBe(8_000);
    expect(pollDelay(10 * MINUTE, 2_000)).toBe(16_000);
    expect(pollDelay(HOUR - 1, 2_000)).toBe(16_000);
    expect(pollDelay(HOUR, 2_000)).toBe(32_000);
    expect(pollDelay(10 * HOUR - 1, 2_000)).toBe(32_000);
  });

  it("uses each caller's own starting interval", () => {
    expect(pollDelay(0, 3_000)).toBe(3_000);
    expect(pollDelay(MINUTE, 3_000)).toBe(6_000);
    expect(pollDelay(0, 10_000)).toBe(10_000);
    expect(pollDelay(5 * MINUTE, 10_000)).toBe(40_000);
    expect(pollDelay(HOUR, 10_000)).toBe(160_000);
  });

  it("polls once an hour after ten hours", () => {
    expect(pollDelay(10 * HOUR, 2_000)).toBe(HOUR);
    expect(pollDelay(24 * HOUR, 10_000)).toBe(HOUR);
  });
});
