import { describe, expect, test } from "bun:test";
import {
  choiceSummary,
  forgetBody,
  newNonce,
  outcomeMessage,
  outcomeOf,
  platformOf,
  providersFor,
} from "./forget";

describe("platformOf", () => {
  test("reads iPhone, iPad, Android and desktop user agents", () => {
    expect(platformOf("Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15")).toBe("ios");
    expect(platformOf("Mozilla/5.0 (iPad; CPU OS 17_0 like Mac OS X)")).toBe("ios");
    // iPadOS asking for the desktop site looks like a Mac with a touch screen.
    expect(platformOf("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)", 5)).toBe("ios");
    expect(platformOf("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)", 0)).toBe("other");
    expect(platformOf("Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 Chrome/131.0 Mobile")).toBe("android");
    expect(platformOf("Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/131.0")).toBe("other");
  });
});

describe("providersFor", () => {
  const both = { apple_client_id: "com.example.web", google_client_id: "1-a.apps.googleusercontent.com" };
  test("puts the visitor's own phone's provider first", () => {
    expect(providersFor(both, "ios")).toEqual(["apple", "google"]);
    expect(providersFor(both, "other")).toEqual(["apple", "google"]);
    expect(providersFor(both, "android")).toEqual(["google", "apple"]);
  });
  test("offers only the configured providers", () => {
    expect(providersFor({ ...both, apple_client_id: null }, "ios")).toEqual(["google"]);
    expect(providersFor({ apple_client_id: null, google_client_id: null }, "android")).toEqual([]);
  });
});

test("forgetBody carries the raw nonce and the choice", () => {
  expect(forgetBody("google", "tok", "raw", { delete: "contributions", period: "week" })).toEqual({
    provider: "google",
    id_token: "tok",
    nonce: "raw",
    delete: "contributions",
    period: "week",
  });
  expect(forgetBody("apple", "tok", "raw", { delete: "account" })).toEqual({
    provider: "apple",
    id_token: "tok",
    nonce: "raw",
    delete: "account",
  });
});

test("choiceSummary names what is deleted", () => {
  expect(choiceSummary({ delete: "account" })).toBe("your Turnip account and everything it contributed");
  expect(choiceSummary({ delete: "contributions", period: "month" })).toBe("what you contributed in the last month");
  expect(choiceSummary({ delete: "contributions", period: "all" })).toBe("everything you contributed, keeping your account");
});

test("newNonce hashes the raw value it returns", async () => {
  const { raw, hashed } = await newNonce();
  expect(raw).toMatch(/^[A-Za-z0-9_-]{43}$/);
  const expected = new Bun.CryptoHasher("sha256").update(raw).digest("hex");
  expect(hashed).toBe(expected);
  expect((await newNonce()).raw).not.toBe(raw);
});

describe("outcomeOf", () => {
  test("reads each answer of POST /api/account/forget", () => {
    expect(outcomeOf(204, null)).toEqual({ kind: "account_deleted" });
    expect(outcomeOf(200, { sources_deleted: 3 })).toEqual({ kind: "contributions_deleted", count: 3 });
    expect(outcomeOf(404, { error: { code: "NOT_FOUND", details: { reason: "no_account" } } })).toEqual({ kind: "no_account" });
    // A 404 without the reason is the provider being off: not "no account".
    expect(outcomeOf(404, { error: { code: "NOT_FOUND", details: {} } })).toEqual({ kind: "failed" });
    expect(outcomeOf(401, {})).toEqual({ kind: "sign_in_failed" });
    expect(outcomeOf(503, {})).toEqual({ kind: "unavailable" });
    expect(outcomeOf(429, {})).toEqual({ kind: "rate_limited" });
    expect(outcomeOf(500, {})).toEqual({ kind: "failed" });
    expect(outcomeOf(200, {})).toEqual({ kind: "failed" });
  });
});

describe("outcomeMessage", () => {
  test("counts videos in the singular and plural, and says when nothing matched", () => {
    expect(outcomeMessage({ kind: "contributions_deleted", count: 1 }, "google")).toStartWith(
      "Deleted your contributions from 1 video: ",
    );
    expect(outcomeMessage({ kind: "contributions_deleted", count: 4 }, "google")).toStartWith(
      "Deleted your contributions from 4 videos: ",
    );
    expect(outcomeMessage({ kind: "contributions_deleted", count: 0 }, "google")).toStartWith("There was nothing to delete");
  });
  test("names the provider the visitor used", () => {
    expect(outcomeMessage({ kind: "no_account" }, "apple")).toContain("this Apple ID");
    expect(outcomeMessage({ kind: "no_account" }, "google")).toContain("this Google account");
    expect(outcomeMessage({ kind: "unavailable" }, "google")).toStartWith("Google can't be reached");
  });
});
