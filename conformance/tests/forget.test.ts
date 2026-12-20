import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { Insert, KeyRange, Query, Update, col, days, now } from "@hoie/database-client";
import { APP_BUNDLE_ID, APPLE_WEB_CLIENT_ID, GOOGLE_CLIENT_ID } from "../harness/config";
import { nextAddress, randomSub, sha256Hex, signIn, videoId } from "../harness/apple";
import { googleUserId, randomGoogleSub, signInWithGoogle } from "../harness/google";
import { GOOGLE_HOST } from "../harness/upstreams/google";
import { candidateHash, seedClip, seedSource, seedStagedBlob } from "../harness/seed/contrib";
import { startStack, type Stack } from "../harness/stack";
import { encodeStagedTkp1 } from "../harness/tkp1";

// POST /api/account/forget and GET /api/auth/web: the /forget-me page's
// deletion without the app (BACKEND_DESIGN.md §1.2.32, §7.3).

const RAW_NONCE = "raw-nonce";
const error = (code: string, message: string, details: Record<string, unknown> = {}) => ({
  error: { code, message, details },
});
const invalid = (field: string, message: string) => error("VALIDATION_ERROR", message, { field });
const NOT_FOUND = error("NOT_FOUND", "Not found");
const NO_ACCOUNT = error("NOT_FOUND", "No Turnip account for this sign-in", { reason: "no_account" });
const APPLE_FAILED = error("UNAUTHENTICATED", "Sign in with Apple failed");
const GOOGLE_FAILED = error("UNAUTHENTICATED", "Sign in with Google failed");

describe("forget", () => {
  let stack: Stack;
  beforeAll(async () => {
    stack = await startStack();
  });
  afterAll(() => stack?.stop());

  const forget = (body: unknown, on: Stack = stack, forwardedFor = nextAddress()) =>
    on.anonymous().post("/account/forget", body, { headers: { "X-Forwarded-For": forwardedFor } });

  const hashedNonce = () => sha256Hex(new TextEncoder().encode(RAW_NONCE));

  /** An identity token as Sign in with Apple for the web issues it: `aud` is the Services ID. */
  const appleWebToken = async (sub: string, claims: Record<string, unknown> = {}, on: Stack = stack) =>
    on.upstream.apple.identityToken({ sub, claims: { aud: APPLE_WEB_CLIENT_ID, nonce: await hashedNonce(), ...claims } });

  /** An ID token as Google Identity Services issues it to the page: `aud` and `azp` are the web client. */
  const googleWebToken = async (sub: string, claims: Record<string, unknown> = {}, on: Stack = stack) =>
    on.upstream.google.idToken({ sub, claims: { azp: GOOGLE_CLIENT_ID, nonce: await hashedNonce(), ...claims } });

  const body = (provider: "apple" | "google", idToken: string, rest: Record<string, unknown>) => ({
    provider,
    id_token: idToken,
    nonce: RAW_NONCE,
    ...rest,
  });

  /**
   * One contribution of `userId`: a source with its pose blob, a staged
   * blob, and a labeled clip, attributed `daysAgo` days ago.
   */
  const contribute = async (userId: string, daysAgo: number) => {
    const sourceId = await videoId(`forget-${userId}-${daysAgo}-${Math.random()}`);
    const staged = encodeStagedTkp1({ frameCount: 10, rateHz: 10 });
    await seedSource(stack, sourceId, { userId, canonicalBytes: staged });
    await seedStagedBlob(stack, sourceId, staged);
    await seedClip(stack, sourceId, { labels: [{ name: "cork" }] });
    await stack.db.update(
      Update.table("source_attribution").key([sourceId]).set("attributed_at", now().sub(days(daysAgo))),
    );
    return sourceId;
  };

  /** A label and a synonym candidate of `userId`, submitted `daysAgo` days ago. */
  const suggest = async (userId: string, daysAgo: number) => {
    const hash = await candidateHash(userId);
    await stack.db.insert(
      Insert.into("label_candidates")
        .set("name", `name-${daysAgo}`)
        .set("account_hash", hash)
        .set("submitted_at", now().sub(days(daysAgo))),
    );
    await stack.db.insert(
      Insert.into("synonym_candidates")
        .set("name", `name-${daysAgo}`)
        .set("same_as", "cork")
        .set("account_hash", hash)
        .set("submitted_at", now().sub(days(daysAgo))),
    );
  };

  /** Which of `sourceIds` still have rows, a pose blob, a staged blob, clips. */
  const surviving = async (sourceIds: string[]) => {
    const rows = (
      await stack.db.query(Query.table("sources").keys(sourceIds.map((id) => [id])).columns(["id"]))
    ).column("id") as string[];
    return sourceIds.map((id) => ({
      row: rows.includes(id),
      pose: stack.upstream.r2.get(`poses/${id}.tkp1.gz`) !== undefined,
      staged: stack.upstream.r2.get(`staging/${id}.tkp1.gz`) !== undefined,
    }));
  };
  const kept = { row: true, pose: true, staged: true };
  const gone = { row: false, pose: false, staged: false };

  const candidateCounts = async (userId: string) => {
    const hash = await candidateHash(userId);
    return {
      label: await stack.db.count("label_candidates", col("account_hash").eq(hash)),
      synonym: await stack.db.count("synonym_candidates", col("account_hash").eq(hash)),
    };
  };

  test("GET /api/auth/web names the configured client IDs", async () => {
    const result = await stack.anonymous().get("/auth/web");
    expect(result.status).toBe(200);
    expect(result.json).toEqual({ apple_client_id: APPLE_WEB_CLIENT_ID, google_client_id: GOOGLE_CLIENT_ID });
  });

  test("validation: a body that isn't an object is 422", async () => {
    for (const raw of ["", "[]", '"x"', "42", "{"]) {
      const result = await stack.anonymous().request("POST", "/account/forget", {
        rawBody: raw,
        headers: { "Content-Type": "application/json", "X-Forwarded-For": nextAddress() },
      });
      expect(result.status).toBe(422);
      expect(result.json).toEqual(error("VALIDATION_ERROR", "body must be a JSON object"));
    }
  });

  test("validation: each field, in order, is 422 naming it", async () => {
    const good = { provider: "google", id_token: "t", nonce: "n", delete: "contributions", period: "week" };
    const cases: [Record<string, unknown>, ReturnType<typeof invalid>][] = [
      [{ ...good, provider: undefined }, invalid("provider", "provider must be apple or google")],
      [{ ...good, provider: "facebook" }, invalid("provider", "provider must be apple or google")],
      [{ ...good, provider: "Google" }, invalid("provider", "provider must be apple or google")],
      [{ ...good, id_token: undefined }, invalid("id_token", "id_token must be a non-empty string")],
      [{ ...good, id_token: "" }, invalid("id_token", "id_token must be a non-empty string")],
      [{ ...good, id_token: 42 }, invalid("id_token", "id_token must be a non-empty string")],
      [{ ...good, nonce: null }, invalid("nonce", "nonce must be a non-empty string")],
      [{ ...good, nonce: "" }, invalid("nonce", "nonce must be a non-empty string")],
      [{ ...good, delete: undefined }, invalid("delete", "delete must be account or contributions")],
      [{ ...good, delete: "everything" }, invalid("delete", "delete must be account or contributions")],
      [{ ...good, period: undefined }, invalid("period", "period must be day, week, month or all")],
      [{ ...good, period: "year" }, invalid("period", "period must be day, week, month or all")],
      [{ ...good, period: 7 }, invalid("period", "period must be day, week, month or all")],
      [{ ...good, delete: "account" }, invalid("period", "period applies only when delete is contributions")],
    ];
    for (const [request, expected] of cases) {
      const result = await forget(request);
      expect(result.status).toBe(422);
      expect(result.json).toEqual(expected);
    }
  });

  test("a body over the 64 KiB route cap is 422 with maxBytes", async () => {
    const result = await forget(body("google", "a".repeat(70_000), { delete: "account" }));
    expect(result.status).toBe(422);
    expect(result.json).toEqual(
      error("VALIDATION_ERROR", "The request body exceeds 65536 bytes", { maxBytes: 65536 }),
    );
  });

  test("Apple: deleting the account deletes everything and revokes the app's refresh token, with no code exchange", async () => {
    const sub = randomSub();
    await signIn(stack, sub);
    const recent = await contribute(sub, 0);
    const old = await contribute(sub, 400);
    await suggest(sub, 0);
    const appToken = stack.upstream.apple.refreshTokenFor(sub)!;
    const tokenCalls = stack.upstream.apple.tokenRequests.length;
    const revokeCalls = stack.upstream.apple.revokeRequests.length;

    const result = await forget(body("apple", await appleWebToken(sub), { delete: "account" }));
    expect(result.status).toBe(204);
    expect(result.text).toBe("");
    expect(await stack.db.get("users", [sub])).toBeNull();
    expect(await stack.db.count("sessions", col("user_id").eq(sub))).toBe(0);
    expect(await surviving([recent, old])).toEqual([gone, gone]);
    expect(await candidateCounts(sub)).toEqual({ label: 0, synonym: 0 });
    // The web sign-in is never exchanged; the app's stored token is revoked once.
    expect(stack.upstream.apple.tokenRequests.length).toBe(tokenCalls);
    const revokes = stack.upstream.apple.revokeRequests.slice(revokeCalls);
    expect(revokes).toHaveLength(1);
    expect(revokes[0]!.get("token")).toBe(appToken);
    expect(revokes[0]!.get("client_id")).toBe(APP_BUNDLE_ID);
    // Gone means gone: the same request again finds no account.
    const again = await forget(body("apple", await appleWebToken(sub), { delete: "account" }));
    expect(again.status).toBe(404);
    expect(again.json).toEqual(NO_ACCOUNT);
  });

  test("Apple: while Apple can't revoke, nothing is deleted (503)", async () => {
    const sub = randomSub();
    await signIn(stack, sub);
    const source = await contribute(sub, 0);
    const restore = stack.upstream.apple.state.revoke;
    stack.upstream.apple.state.revoke = () => new Response(JSON.stringify({ error: "server_error" }), { status: 500 });
    try {
      const result = await forget(body("apple", await appleWebToken(sub), { delete: "account" }));
      expect(result.status).toBe(503);
      expect(result.json).toEqual(error("APPLE_UNAVAILABLE", "Apple is unreachable; retry later"));
    } finally {
      stack.upstream.apple.state.revoke = restore;
    }
    expect(await stack.db.get("users", [sub])).not.toBeNull();
    expect(await surviving([source])).toEqual([kept]);
  });

  test("Google: deleting the account deletes everything, with no call to Apple", async () => {
    const sub = randomGoogleSub();
    const { userId } = await signInWithGoogle(stack, sub);
    const source = await contribute(userId, 3);
    await suggest(userId, 3);
    const appleCalls = stack.upstream.hub.seen("appleid.apple.com").length;

    const result = await forget(body("google", await googleWebToken(sub), { delete: "account", period: null }));
    expect(result.status).toBe(204);
    expect(await stack.db.get("users", [userId])).toBeNull();
    expect(await stack.db.count("sessions", col("user_id").eq(userId))).toBe(0);
    expect(await surviving([source])).toEqual([gone]);
    expect(await candidateCounts(userId)).toEqual({ label: 0, synonym: 0 });
    expect(stack.upstream.hub.seen("appleid.apple.com").length).toBe(appleCalls);
    for (const request of stack.upstream.hub.seen(GOOGLE_HOST)) expect(request.method).toBe("GET");
  });

  test("contributions by period: day, week, month, then all; the account and its session stay", async () => {
    const sub = randomGoogleSub();
    const { client, userId } = await signInWithGoogle(stack, sub);
    // Sources last written today, 3 days, 20 days and 60 days ago.
    const today = await contribute(userId, 0);
    const threeDays = await contribute(userId, 3);
    const twentyDays = await contribute(userId, 20);
    const sixtyDays = await contribute(userId, 60);
    const all = [today, threeDays, twentyDays, sixtyDays];
    await suggest(userId, 0);
    await suggest(userId, 20);
    // Another account's source, written today, is never touched.
    const otherSub = randomGoogleSub();
    const other = await signInWithGoogle(stack, otherSub);
    const othersSource = await contribute(other.userId, 0);

    const remove = async (period: string) => {
      const result = await forget(body("google", await googleWebToken(sub), { delete: "contributions", period }));
      expect(result.status).toBe(200);
      return result.json;
    };

    expect(await remove("day")).toEqual({ sources_deleted: 1 });
    expect(await surviving(all)).toEqual([gone, kept, kept, kept]);
    expect(await candidateCounts(userId)).toEqual({ label: 1, synonym: 1 });

    expect(await remove("week")).toEqual({ sources_deleted: 1 });
    expect(await surviving(all)).toEqual([gone, gone, kept, kept]);

    expect(await remove("month")).toEqual({ sources_deleted: 1 });
    expect(await surviving(all)).toEqual([gone, gone, gone, kept]);
    expect(await candidateCounts(userId)).toEqual({ label: 0, synonym: 0 });

    expect(await remove("all")).toEqual({ sources_deleted: 1 });
    expect(await surviving(all)).toEqual([gone, gone, gone, gone]);
    expect(await remove("all")).toEqual({ sources_deleted: 0 });

    // The account, its consent-free session and the other account's source remain.
    expect(await stack.db.count("users", col("id").eq(userId))).toBe(1);
    expect((await client.post("/auth/signout", {})).status).toBe(204);
    expect(await surviving([othersSource])).toEqual([kept]);
  });

  test("Apple: deleting contributions keeps the account and its Apple token, and calls nothing but the JWKS", async () => {
    const sub = randomSub();
    await signIn(stack, sub);
    const source = await contribute(sub, 1);
    const tokenCalls = stack.upstream.apple.tokenRequests.length;
    const revokeCalls = stack.upstream.apple.revokeRequests.length;

    const result = await forget(body("apple", await appleWebToken(sub), { delete: "contributions", period: "all" }));
    expect(result.status).toBe(200);
    expect(result.json).toEqual({ sources_deleted: 1 });
    expect(await surviving([source])).toEqual([gone]);
    expect(
      await stack.db.count("users", col("id").eq(sub).and(col("apple_refresh_token").isNotNull())),
    ).toBe(1);
    expect(stack.upstream.apple.tokenRequests.length).toBe(tokenCalls);
    expect(stack.upstream.apple.revokeRequests.length).toBe(revokeCalls);
  });

  test("a blocked account may delete its contributions and itself", async () => {
    const sub = randomGoogleSub();
    const { userId } = await signInWithGoogle(stack, sub);
    const source = await contribute(userId, 0);
    await stack.db.update(Update.table("users").key([userId]).set("is_blocked", true));
    const contributions = await forget(body("google", await googleWebToken(sub), { delete: "contributions", period: "all" }));
    expect(contributions.status).toBe(200);
    expect(contributions.json).toEqual({ sources_deleted: 1 });
    expect(await surviving([source])).toEqual([gone]);
    const account = await forget(body("google", await googleWebToken(sub), { delete: "account" }));
    expect(account.status).toBe(204);
    expect(await stack.db.get("users", [userId])).toBeNull();
  });

  test("a sign-in with no account is 404 and creates none", async () => {
    const appleSub = randomSub();
    const googleSub = randomGoogleSub();
    for (const [provider, token] of [
      ["apple", await appleWebToken(appleSub)],
      ["google", await googleWebToken(googleSub)],
    ] as const) {
      for (const action of [{ delete: "account" }, { delete: "contributions", period: "all" }]) {
        const result = await forget(body(provider, token, action));
        expect(result.status).toBe(404);
        expect(result.json).toEqual(NO_ACCOUNT);
      }
    }
    expect(await stack.db.count("users", col("id").inList([appleSub, await googleUserId(googleSub)]))).toBe(0);
  });

  test("a token that fails verification or its nonce is 401, and nothing is deleted", async () => {
    const appleSub = randomSub();
    await signIn(stack, appleSub);
    const appleSource = await contribute(appleSub, 0);
    const googleSub = randomGoogleSub();
    const { userId } = await signInWithGoogle(stack, googleSub);
    const googleSource = await contribute(userId, 0);
    const action = { delete: "contributions", period: "all" };

    const appleBad = [
      // The app's own identity token, for the bundle ID, is not the page's.
      await appleWebToken(appleSub, { aud: APP_BUNDLE_ID }),
      await appleWebToken(appleSub, { iss: "https://appleid.example.com" }),
      await appleWebToken(appleSub, { exp: Math.floor(Date.now() / 1000) - 3600 }),
      await appleWebToken(appleSub, { nonce: RAW_NONCE }),
      await appleWebToken(appleSub, { nonce: undefined }),
      "not.a.jwt",
    ];
    for (const token of appleBad) {
      const result = await forget(body("apple", token, action));
      expect(result.status).toBe(401);
      expect(result.json).toEqual(APPLE_FAILED);
    }
    // A Google token sent as Apple's, and the reverse.
    const crossed = await forget(body("apple", await googleWebToken(googleSub), action));
    expect(crossed.status).toBe(401);
    expect(crossed.json).toEqual(APPLE_FAILED);

    const googleBad = [
      await googleWebToken(googleSub, { aud: "999-other.apps.googleusercontent.com" }),
      await googleWebToken(googleSub, { iss: "https://accounts.example.com" }),
      await googleWebToken(googleSub, { exp: Math.floor(Date.now() / 1000) - 3600 }),
      await googleWebToken(googleSub, { nonce: RAW_NONCE }),
      await googleWebToken(googleSub, { nonce: undefined }),
      await appleWebToken(appleSub),
    ];
    for (const token of googleBad) {
      const result = await forget(body("google", token, action));
      expect(result.status).toBe(401);
      expect(result.json).toEqual(GOOGLE_FAILED);
    }
    expect(await surviving([appleSource, googleSource])).toEqual([kept, kept]);
  });

  test("a blob store failure is 500 with the rows kept, and a retry finishes the job", async () => {
    const sub = randomGoogleSub();
    const { userId } = await signInWithGoogle(stack, sub);
    const source = await contribute(userId, 0);
    const internalErrors = stack.logCount("internal error:");
    stack.upstream.r2.failNext("DELETE", 500);
    const failed = await forget(body("google", await googleWebToken(sub), { delete: "contributions", period: "day" }));
    expect(failed.status).toBe(500);
    expect(failed.json).toEqual(error("INTERNAL", "Could not delete the contributions; retry later"));
    expect((await surviving([source]))[0]!.row).toBe(true);
    // The log line can reach the harness after the response does.
    await stack.waitForLog("internal error:", { count: internalErrors + 1 });
    expect(stack.logCount("internal error:")).toBe(internalErrors + 1);
    const retry = await forget(body("google", await googleWebToken(sub), { delete: "contributions", period: "day" }));
    expect(retry.status).toBe(200);
    expect(retry.json).toEqual({ sources_deleted: 1 });
    expect(await surviving([source])).toEqual([gone]);
  });

  test("web deletion shares the 10/min per-IP bucket with sign-in", async () => {
    const address = nextAddress();
    for (let i = 0; i < 5; i++) {
      const signInAttempt = await stack.anonymous().post("/auth/google", {}, { headers: { "X-Forwarded-For": address } });
      expect(signInAttempt.status).toBe(422);
    }
    for (let i = 0; i < 5; i++) {
      expect((await forget({}, stack, address)).status).toBe(422);
    }
    const limited = await forget({}, stack, address);
    expect(limited.status).toBe(429);
    expect(limited.json).toEqual(error("RATE_LIMITED", expect.any(String)));
    // GET /api/auth/web is in the public bucket, not this one.
    const config = await stack.anonymous().get("/auth/web", { headers: { "X-Forwarded-For": address } });
    expect(config.status).toBe(200);
  });

  describe("with no web client configured", () => {
    let off: Stack;
    beforeAll(async () => {
      off = await startStack({ env: { APPLE_WEB_CLIENT_ID: undefined, GOOGLE_CLIENT_ID: undefined } });
    });
    afterAll(() => off?.stop());

    test("GET /api/auth/web says so, and each provider is 404 before its token is read", async () => {
      const config = await off.anonymous().get("/auth/web");
      expect(config.status).toBe(200);
      expect(config.json).toEqual({ apple_client_id: null, google_client_id: null });

      const sub = randomSub();
      await signIn(off, sub);
      const jwksCalls = off.upstream.hub.seen("appleid.apple.com", "/auth/keys").length;
      for (const [provider, token] of [
        ["apple", await appleWebToken(sub, {}, off)],
        ["google", await googleWebToken(randomGoogleSub(), {}, off)],
      ] as const) {
        const result = await forget(body(provider, token, { delete: "account" }), off);
        expect(result.status).toBe(404);
        expect(result.json).toEqual(NOT_FOUND);
      }
      expect(off.upstream.hub.seen("appleid.apple.com", "/auth/keys").length).toBe(jwksCalls);
      expect(off.upstream.hub.seen(GOOGLE_HOST)).toHaveLength(0);
      expect(await off.db.get("users", [sub])).not.toBeNull();
    });
  });
});
