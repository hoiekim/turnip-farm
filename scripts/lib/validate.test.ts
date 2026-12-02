import { describe, expect, test } from "bun:test";
import { isVideoId } from "./validate";

describe("argument validators", () => {
  test("video ids are 64-char lowercase hex", () => {
    expect(isVideoId("a".repeat(64))).toBe(true);
    expect(isVideoId("A".repeat(64))).toBe(false);
    expect(isVideoId("a".repeat(63))).toBe(false);
    expect(isVideoId("g".repeat(64))).toBe(false);
    expect(isVideoId(42)).toBe(false);
  });
});
