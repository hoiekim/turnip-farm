import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { Insert, KeyRange, Query, Timestamp, col, hours, now } from "@hoie/database-client";
import { generateKeyPair } from "jose";
import { APPLE_ISSUER, GOOGLE_ANDROID_CLIENT_ID } from "../harness/config";
import { nextAddress, randomSub, sha256Hex, signIn } from "../harness/apple";
import { googleUserId, randomGoogleSub, signInWithGoogle } from "../harness/google";
import { GOOGLE_CERTS_PATH, GOOGLE_HOST, GOOGLE_PROFILE } from "../harness/upstreams/google";
import { startStack, type Stack } from "../harness/stack";
import type { ApiClient } from "../harness/client";

const VALIDATION = { error: { code: "VALIDATION_ERROR", message: "id_token and nonce must be non-empty strings", details: {} } };
const UNAUTHENTICATED = { error: { code: "UNAUTHENTICATED", message: "Sign in with Google failed", details: {} } };
const UNAVAILABLE = { error: { code: "GOOGLE_UNAVAILABLE", message: "Sign in with Google is unavailable; retry later", details: {} } };
const INTERNAL = { error: { code: "INTERNAL", message: "Internal server error", details: {} } };
const NOT_FOUND = { error: { code: "NOT_FOUND", message: "Not found", details: {} } };
const SESSION = {
  session_token: expect.stringMatching(/^[A-Za-z0-9_-]{43}$/),
  expires_at: expect.stringMatching(/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$/),
};

describe("auth-google", () => {
  let stack: Stack;
  beforeAll(async () => {
    stack = await startStack();
  });
  afterAll(() => stack?.stop());

  /** Posts a sign-in attempt to `on` (the shared stack by default) without asserting success. */
  const attempt = (body: unknown, forwardedFor = nextAddress(), on: Stack = stack) =>
    on.anonymous().post("/auth/google", body, { headers: { "X-Forwarded-For": forwardedFor } });

  // Every attempt below posts nonce "raw-nonce", so ID tokens carry its
  // hash unless the test overrides the nonce claim.
  const idToken = async (sub: string, claims: Record<string, unknown> = {}, on: Stack = stack) =>
    on.upstream.google.idToken({
      sub,
      claims: { nonce: await sha256Hex(new TextEncoder().encode("raw-nonce")), ...claims },
    });

  const consent = (client: ApiClient) =>
    client.post("/consent", { disclosure_version: 3, age_confirmed: true, storefront_country: "USA" });

  test("validation: non-object, array, string, and empty bodies are 422", async () => {
    for (const body of [null, [], "x", 42, {}]) {
      const result = await stack.anonymous().request("POST", "/auth/google", {
        body: body === null ? undefined : body,
        rawBody: body === null ? "" : undefined,
        headers: { "X-Forwarded-For": nextAddress() },
      });
      expect(result.status).toBe(422);
      expect(result.json).toEqual(VALIDATION);
    }
  });

  test("validation: each missing, empty, or non-string field is 422", async () => {
    const good = { id_token: await idToken(randomGoogleSub()), nonce: "raw-nonce" };
    for (const field of ["id_token", "nonce"] as const) {
      for (const bad of [undefined, "", 42, null]) {
        const result = await attempt({ ...good, [field]: bad });
        expect(result.status).toBe(422);
        expect(result.json).toEqual(VALIDATION);
      }
    }
  });

  test("a body over the 64 KiB route cap is 422 with maxBytes", async () => {
    const result = await attempt({ id_token: "a".repeat(70_000), nonce: "raw-nonce" });
    expect(result.status).toBe(422);
    expect(result.json).toEqual({
      error: { code: "VALIDATION_ERROR", message: "The request body exceeds 65536 bytes", details: { maxBytes: 65536 } },
    });
  });

  test("success: 200 with a session; a google: user with no Apple token and nothing from Google's profile; expired sessions purged", async () => {
    const sub = randomGoogleSub();
    const userId = await googleUserId(sub);
    // The account's ID is kept only as a keyed hash, never Google's sub.
    expect(userId).toMatch(/^google:[0-9a-f]{64}$/);
    // An expired session of the same account, purged in the sign-in transaction.
    await stack.db.insert(Insert.into("users").set("id", userId));
    await stack.db.insert(
      Insert.into("sessions")
        .set("user_id", userId)
        .set("token_hash", "0".repeat(64))
        .set("expires_at", now().sub(hours(1))),
    );
    const appleCalls = stack.upstream.hub.seen("appleid.apple.com").length;
    const result = await attempt({ id_token: await idToken(sub), nonce: "raw-nonce" });
    expect(result.status).toBe(200);
    expect(result.json).toEqual(SESSION);
    const sessionToken = result.body.session_token as string;

    const user = await stack.db.get("users", [userId]);
    expect(user?.get("id")).toBe(userId);
    expect(user?.get("apple_refresh_token")).toBeNull();
    expect(user?.get("is_blocked")).toBe(false);
    // Nothing of the account's Google profile is kept: no column of the
    // row, and no log line, holds the email, the name, or the picture.
    const stored = JSON.stringify(user?.toObject(), (_key, value) => (typeof value === "bigint" ? String(value) : value));
    for (const value of Object.values(GOOGLE_PROFILE)) {
      expect(stored).not.toContain(value);
      expect(stack.logCount(value)).toBe(0);
    }
    expect(stack.logCount(sub)).toBe(0);
    expect(stored).not.toContain(sub);
    expect(await stack.db.count("users", col("id").eq(`google:${sub}`))).toBe(0);

    const session = await stack.db.queryOne(
      Query.table("sessions").index("sessions_user_id_idx", KeyRange.eq([userId])).columns(["token_hash", "expires_at"]),
    );
    expect(session.get("token_hash")).toBe(await sha256Hex(new TextEncoder().encode(sessionToken)));
    const expiresMs = (session.get("expires_at") as Timestamp).toDate().getTime() - Date.now();
    expect(expiresMs).toBeGreaterThan(89 * 24 * 60 * 60 * 1000);
    expect(expiresMs).toBeLessThanOrEqual(90 * 24 * 60 * 60 * 1000);
    expect(new Date(result.body.expires_at as string).getTime()).toBe(
      Math.floor((session.get("expires_at") as Timestamp).toDate().getTime() / 1000) * 1000,
    );
    // The expired session is gone; the new one remains.
    expect(await stack.db.count("sessions", col("user_id").eq(userId))).toBe(1);
    // Google sign-in never calls Apple; it called Google only for its keys.
    expect(stack.upstream.hub.seen("appleid.apple.com").length).toBe(appleCalls);
    for (const request of stack.upstream.hub.seen(GOOGLE_HOST)) {
      expect(`${request.method} ${request.path}`).toBe(`GET ${GOOGLE_CERTS_PATH}`);
    }
    expect(stack.upstream.hub.seen(GOOGLE_HOST).length).toBeGreaterThanOrEqual(1);
  });

  test("both spellings of Google's issuer are accepted", async () => {
    for (const iss of ["https://accounts.google.com", "accounts.google.com"]) {
      const result = await attempt({ id_token: await idToken(randomGoogleSub(), { iss }), nonce: "raw-nonce" });
      expect(result.status).toBe(200);
      expect(result.json).toEqual(SESSION);
    }
  });

  test("the session works like an Apple one: consent, then sign-out ends it", async () => {
    const { client, sessionToken } = await signInWithGoogle(stack);
    expect((await consent(client)).status).toBe(204);
    expect((await client.post("/auth/signout")).status).toBe(204);
    expect(await stack.db.count("sessions", col("token_hash").eq(await sha256Hex(new TextEncoder().encode(sessionToken))))).toBe(0);
    const after = await consent(client);
    expect(after.status).toBe(401);
    expect(after.json).toEqual({ error: { code: "UNAUTHENTICATED", message: "Invalid or expired session", details: {} } });
  });

  test("signing in again keeps one account and adds a session; the old session still works", async () => {
    const sub = randomGoogleSub();
    const first = await signInWithGoogle(stack, sub);
    const second = await signInWithGoogle(stack, sub);
    expect(second.sessionToken).not.toBe(first.sessionToken);
    expect(second.userId).toBe(await googleUserId(sub));
    expect(await stack.db.count("users", col("id").eq(await googleUserId(sub)))).toBe(1);
    expect(await stack.db.count("sessions", col("user_id").eq(await googleUserId(sub)))).toBe(2);
    expect((await consent(first.client)).status).toBe(204);
  });

  test("a Google account and an Apple account are never the same farm account", async () => {
    // The same opaque string as a Google sub and as an Apple sub: two users.
    const sub = randomSub();
    await signIn(stack, sub);
    const google = await signInWithGoogle(stack, sub);
    expect(google.userId).toBe(await googleUserId(sub));
    expect(await stack.db.count("users", col("id").inList([sub, google.userId]))).toBe(2);
  });

  test("a nonce that doesn't match the token's, or a token with none, is 401", async () => {
    const sub = randomGoogleSub();
    for (const claims of [
      { nonce: await sha256Hex(new TextEncoder().encode("another-nonce")) },
      // The raw nonce itself, unhashed, in the token.
      { nonce: "raw-nonce" },
      { nonce: undefined },
    ]) {
      const result = await attempt({ id_token: await idToken(sub, claims), nonce: "raw-nonce" });
      expect(result.status).toBe(401);
      expect(result.json).toEqual(UNAUTHENTICATED);
      expect(result.headers.get("www-authenticate")).toBe("Bearer");
    }
    expect(await stack.db.count("users", col("id").eq(await googleUserId(sub)))).toBe(0);
  });

  test("bad ID tokens are 401: expired, iat ahead, wrong iss, wrong aud, no sub, HS256, unknown kid, malformed", async () => {
    const sub = randomGoogleSub();
    const nowS = Math.floor(Date.now() / 1000);
    // Every token carries the right nonce, so each case fails only on the
    // check it names.
    const nonce = { nonce: await sha256Hex(new TextEncoder().encode("raw-nonce")) };
    const cases: { name: string; token: string | Promise<string> }[] = [
      { name: "expired", token: idToken(sub, { exp: nowS - 120 }) },
      { name: "no exp", token: idToken(sub, { exp: undefined }) },
      { name: "iat ahead", token: idToken(sub, { iat: nowS + 600 }) },
      { name: "Apple's issuer", token: idToken(sub, { iss: APPLE_ISSUER }) },
      { name: "issuer lookalike", token: idToken(sub, { iss: "https://accounts.google.com.evil.test" }) },
      // The Android client as the audience: a token the app requested
      // without naming the farm's server client.
      { name: "Android client as aud", token: idToken(sub, { aud: GOOGLE_ANDROID_CLIENT_ID }) },
      { name: "another project's aud", token: idToken(sub, { aud: "999999999999-other.apps.googleusercontent.com" }) },
      { name: "no sub", token: idToken(sub, { sub: undefined }) },
      { name: "empty sub", token: stack.upstream.google.idToken({ sub: "", claims: nonce }) },
      { name: "HS256", token: stack.upstream.google.idToken({ sub, key: new Uint8Array(32), claims: nonce }) },
      { name: "unpublished key", token: (async () => {
        const pair = await generateKeyPair("RS256", { extractable: true });
        return stack.upstream.google.idToken({ sub, kid: "g2", key: pair.privateKey, claims: nonce });
      })() },
      { name: "published kid, another key", token: (async () => {
        const pair = await generateKeyPair("RS256", { extractable: true });
        return stack.upstream.google.idToken({ sub, kid: "g1", key: pair.privateKey, claims: nonce });
      })() },
      { name: "malformed", token: "not-a-jwt" },
    ];
    for (const { name, token } of cases) {
      const result = await attempt({ id_token: await token, nonce: "raw-nonce" });
      expect({ name, status: result.status, json: result.json }).toEqual({ name, status: 401, json: UNAUTHENTICATED });
      expect(result.headers.get("www-authenticate")).toBe("Bearer");
    }
    expect(await stack.db.count("users", col("id").eq(await googleUserId(sub)))).toBe(0);
  });

  test("a blocked account still gets a session; other endpoints answer 403 ACCOUNT_BLOCKED", async () => {
    const sub = randomGoogleSub();
    await stack.db.insert(Insert.into("users").set("id", await googleUserId(sub)).set("is_blocked", true));
    const { client } = await signInWithGoogle(stack, sub);
    const result = await consent(client);
    expect(result.status).toBe(403);
    expect(result.json).toEqual({ error: { code: "ACCOUNT_BLOCKED", message: "Account blocked", details: {} } });
  });

  test("rate limit: Apple and Google sign-in share the 10/min IP bucket; another address is unaffected", async () => {
    const address = nextAddress();
    for (let i = 0; i < 5; i++) await signIn(stack, randomSub(), { forwardedFor: address });
    for (let i = 0; i < 5; i++) await signInWithGoogle(stack, randomGoogleSub(), { forwardedFor: address });
    const refused = await attempt({ id_token: await idToken(randomGoogleSub()), nonce: "raw-nonce" }, address);
    expect(refused.status).toBe(429);
    expect(refused.json).toEqual({ error: { code: "RATE_LIMITED", message: "Too many requests", details: {} } });
    expect(Number(refused.headers.get("retry-after"))).toBeGreaterThanOrEqual(1);
    // Another address has its own bucket.
    const other = await signInWithGoogle(stack, randomGoogleSub(), { forwardedFor: nextAddress() });
    expect(other.sessionToken).toMatch(/^[A-Za-z0-9_-]{43}$/);
  });

  test("a cached JWKS keeps sign-in working while Google is unreachable", async () => {
    // A sign-in first, so this server holds Google's keys.
    await signInWithGoogle(stack);
    stack.upstream.hub.setDown(GOOGLE_HOST, true);
    try {
      const result = await attempt({ id_token: await idToken(randomGoogleSub()), nonce: "raw-nonce" });
      expect(result.status).toBe(200);
      expect(result.json).toEqual(SESSION);
    } finally {
      stack.upstream.hub.setDown(GOOGLE_HOST, false);
    }
  });

  describe("Google's keys, on a fresh server", () => {
    // A fresh stack (a fresh server process) holds no keys, so each attempt
    // below fetches them; a failed fetch caches nothing, so the next attempt
    // fetches again. The server logs a failure before it answers, but its
    // stderr reaches the harness on a pipe of its own, so the line can land
    // after the response: each check waits for it first.
    let fresh: Stack;
    beforeAll(async () => {
      fresh = await startStack();
    });
    afterAll(() => fresh?.stop());

    const freshAttempt = async () =>
      attempt({ id_token: await idToken(randomGoogleSub(), {}, fresh), nonce: "raw-nonce" }, nextAddress(), fresh);

    test("unreachable, or answering 5xx, is 503 GOOGLE_UNAVAILABLE", async () => {
      fresh.upstream.hub.setDown(GOOGLE_HOST, true);
      try {
        const result = await freshAttempt();
        expect(result.status).toBe(503);
        expect(result.json).toEqual(UNAVAILABLE);
        await fresh.waitForLog("Google's JWKS endpoint is unreachable", { count: 1 });
        expect(fresh.logCount("Google's JWKS endpoint is unreachable")).toBe(1);
      } finally {
        fresh.upstream.hub.setDown(GOOGLE_HOST, false);
      }
      fresh.upstream.google.state.certs = () => new Response("unavailable", { status: 503 });
      try {
        const result = await freshAttempt();
        expect(result.status).toBe(503);
        expect(result.json).toEqual(UNAVAILABLE);
        await fresh.waitForLog("Google's JWKS endpoint answered 503", { count: 1 });
        expect(fresh.logCount("Google's JWKS endpoint answered 503")).toBe(1);
      } finally {
        fresh.upstream.google.reset();
      }
    });

    test("a 4xx, a non-JSON body, or JSON without keys is 500", async () => {
      const answers: [string, () => Response][] = [
        ["Google's JWKS endpoint answered 404", () => new Response("Not Found", { status: 404 })],
        ["Google's JWKS endpoint answered non-JSON", () => new Response("<html></html>", { status: 200 })],
        ["Google's JWKS endpoint answered without keys", () => Response.json({ certs: [] })],
      ];
      for (const [log, answer] of answers) {
        fresh.upstream.google.state.certs = answer;
        try {
          const result = await freshAttempt();
          expect(result.status).toBe(500);
          expect(result.json).toEqual(INTERNAL);
          await fresh.waitForLog(log, { count: 1 });
          expect(fresh.logCount(log)).toBe(1);
        } finally {
          fresh.upstream.google.reset();
        }
      }
    });

    test("once Google answers, the next attempt fetches the keys and signs in", async () => {
      const before = fresh.upstream.hub.seen(GOOGLE_HOST, GOOGLE_CERTS_PATH).length;
      const result = await freshAttempt();
      expect(result.status).toBe(200);
      expect(result.json).toEqual(SESSION);
      expect(fresh.upstream.hub.seen(GOOGLE_HOST, GOOGLE_CERTS_PATH).length).toBe(before + 1);
    });
  });

  describe("without GOOGLE_CLIENT_ID", () => {
    let off: Stack;
    beforeAll(async () => {
      off = await startStack({ env: { GOOGLE_CLIENT_ID: undefined } });
    });
    afterAll(() => off?.stop());

    test("POST /api/auth/google is 404, as an unknown path, and Google is never called", async () => {
      for (const body of [{ id_token: await idToken(randomGoogleSub(), {}, off), nonce: "raw-nonce" }, {}]) {
        const result = await attempt(body, nextAddress(), off);
        expect(result.status).toBe(404);
        expect(result.json).toEqual(NOT_FOUND);
      }
      expect(off.upstream.hub.seen(GOOGLE_HOST)).toEqual([]);
      // Apple sign-in is unaffected.
      expect((await signIn(off)).sessionToken).toMatch(/^[A-Za-z0-9_-]{43}$/);
    });
  });
});
