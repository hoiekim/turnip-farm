import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { Insert, KeyRange, Query, Update, col, hours, now, type Uuid } from "@hoie/database-client";
import { consented, randomSub, signIn, videoId } from "../harness/apple";
import { randomGoogleSub, signInWithGoogle } from "../harness/google";
import { GOOGLE_HOST } from "../harness/upstreams/google";
import { candidateHash, seedClip, seedSource, seedStagedBlob } from "../harness/seed/contrib";
import { startStack, type Stack } from "../harness/stack";
import { encodeStagedTkp1 } from "../harness/tkp1";

describe("account", () => {
  let stack: Stack;
  beforeAll(async () => {
    stack = await startStack();
  });
  afterAll(() => stack?.stop());

  /**
   * Seeds a full account through the API and direct database inserts: an
   * Apple account (`users.id` = `sub`), or with `google` a Google one
   * (`google:<sub>`).
   */
  const seedAccount = async (sub: string, { google = false }: { google?: boolean } = {}) => {
    const { client, userId } = google ? await signInWithGoogle(stack, sub) : await signIn(stack, sub);
    await consented(client);
    const sourceId = await videoId(`account-${userId}`);
    const staged = encodeStagedTkp1({ frameCount: 10, rateHz: 10 });
    await seedSource(stack, sourceId, { userId, canonicalBytes: staged });
    await seedStagedBlob(stack, sourceId, staged);
    const clipId = await seedClip(stack, sourceId, { labels: [{ name: "cork" }] });
    // A label candidate, a synonym candidate, and a report, as the account leaves them.
    const hash = await candidateHash(userId);
    await stack.db.insert(
      Insert.into("label_candidates").set("name", "raiz").set("account_hash", hash),
    );
    await stack.db.insert(
      Insert.into("synonym_candidates")
        .set("name", "cartwheel full twist")
        .set("same_as", "cartfull")
        .set("account_hash", hash),
    );
    await stack.db.insert(
      Insert.into("reports")
        .set("reporter_user_id", userId)
        .set("target_type", "source")
        .set("target_id", sourceId)
        .set("reason", "test report"),
    );
    return { client, sourceId, clipId, userId };
  };

  const remains = async (userId: string, sourceIds: string[]) => {
    const hash = await candidateHash(userId);
    const clipIds = sourceIds.length
      ? ((
          await stack.db.query(
            Query.table("clips")
              .indexRanges("clips_source_id_idx", sourceIds.map((id) => KeyRange.eq([id])))
              .columns(["id"]),
          )
        ).column("id") as Uuid[])
      : [];
    const [
      users,
      sessions,
      apple_tokens,
      consents,
      attribution,
      sources,
      clips,
      labels,
      label_candidates,
      synonym_candidates,
      reports,
    ] = await Promise.all([
      stack.db.count("users", col("id").eq(userId)),
      stack.db.count("sessions", col("user_id").eq(userId)),
      stack.db.count("users", col("id").eq(userId).and(col("apple_refresh_token").isNotNull())),
      stack.db.count("consents", col("user_id").eq(userId)),
      stack.db.count("source_attribution", col("user_id").eq(userId)),
      sourceIds.length ? stack.db.count("sources", col("id").inList(sourceIds)) : Promise.resolve(0),
      sourceIds.length ? stack.db.count("clips", col("source_id").inList(sourceIds)) : Promise.resolve(0),
      clipIds.length ? stack.db.count("labels", col("clip_id").inList(clipIds)) : Promise.resolve(0),
      stack.db.count("label_candidates", col("account_hash").eq(hash)),
      stack.db.count("synonym_candidates", col("account_hash").eq(hash)),
      stack.db.count("reports", col("reporter_user_id").eq(userId)),
    ]);
    return {
      users,
      sessions,
      apple_tokens,
      consents,
      attribution,
      sources,
      clips,
      labels,
      label_candidates,
      synonym_candidates,
      reports,
    };
  };

  test("401 with no token and with an expired token", async () => {
    const noToken = await stack.anonymous().delete("/account");
    expect(noToken.status).toBe(401);
    const expired = randomSub();
    await stack.db.insert(Insert.into("users").set("id", expired));
    await stack.db.insert(
      Insert.into("sessions")
        .set("user_id", expired)
        .set("token_hash", "1".repeat(64))
        .set("expires_at", now().sub(hours(1))),
    );
    const result = await stack.anonymous().withBearer("B".repeat(43)).delete("/account");
    expect(result.status).toBe(401);
  });

  test("a blocked user may still delete their account", async () => {
    const sub = randomSub();
    const { client } = await signIn(stack, sub);
    await stack.db.update(Update.table("users").key([sub]).set("is_blocked", true));
    const result = await client.delete("/account");
    expect(result.status).toBe(204);
    expect(await stack.db.get("users", [sub])).toBeNull();
  });

  test("success deletes everything and revokes the Apple refresh token exactly once", async () => {
    const sub = randomSub();
    const { client, sourceId } = await seedAccount(sub);
    const revokeBefore = stack.upstream.apple.revokeRequests.length;
    const result = await client.delete("/account");
    expect(result.status).toBe(204);
    expect(await remains(sub, [sourceId])).toEqual({
      users: 0, sessions: 0, apple_tokens: 0, consents: 0, attribution: 0,
      sources: 0, clips: 0, labels: 0, label_candidates: 0, synonym_candidates: 0, reports: 0,
    });
    expect(stack.upstream.r2.get(`poses/${sourceId}.tkp1.gz`)).toBeUndefined();
    expect(stack.upstream.r2.get(`staging/${sourceId}.tkp1.gz`)).toBeUndefined();
    const revokes = stack.upstream.apple.revokeRequests.slice(revokeBefore);
    expect(revokes).toHaveLength(1);
    expect(revokes[0]!.get("token")).toBe(stack.upstream.apple.refreshTokenFor(sub)!);
    expect(revokes[0]!.get("token_type_hint")).toBe("refresh_token");
  });

  test("a Google account: deleted with everything, with no call to Apple or Google", async () => {
    const { client, sourceId, userId } = await seedAccount(randomGoogleSub(), { google: true });
    expect(userId).toMatch(/^google:[0-9a-f]{64}$/);
    const revokeBefore = stack.upstream.apple.revokeRequests.length;
    const appleBefore = stack.upstream.hub.seen("appleid.apple.com").length;
    const googleBefore = stack.upstream.hub.seen(GOOGLE_HOST).length;
    const result = await client.delete("/account");
    expect(result.status).toBe(204);
    expect(result.text).toBe("");
    expect(await remains(userId, [sourceId])).toEqual({
      users: 0, sessions: 0, apple_tokens: 0, consents: 0, attribution: 0,
      sources: 0, clips: 0, labels: 0, label_candidates: 0, synonym_candidates: 0, reports: 0,
    });
    expect(stack.upstream.r2.get(`poses/${sourceId}.tkp1.gz`)).toBeUndefined();
    expect(stack.upstream.r2.get(`staging/${sourceId}.tkp1.gz`)).toBeUndefined();
    // The farm holds no token of the account's: nothing is revoked anywhere.
    expect(stack.upstream.apple.revokeRequests.length).toBe(revokeBefore);
    expect(stack.upstream.hub.seen("appleid.apple.com").length).toBe(appleBefore);
    expect(stack.upstream.hub.seen(GOOGLE_HOST).length).toBe(googleBefore);
    expect((await client.delete("/account")).status).toBe(401);
  });

  test("an Apple revoke 5xx is 503 with nothing deleted; a retry then succeeds", async () => {
    const sub = randomSub();
    const { client, sourceId } = await seedAccount(sub);
    const restore = stack.upstream.apple.state.revoke;
    stack.upstream.apple.state.revoke = () => new Response(JSON.stringify({ error: "server_error" }), { status: 500 });
    try {
      const result = await client.delete("/account");
      expect(result.status).toBe(503);
      expect(result.json).toEqual({
        error: { code: "APPLE_UNAVAILABLE", message: "Apple is unreachable; retry later", details: {} },
      });
    } finally {
      stack.upstream.apple.state.revoke = restore;
    }
    expect(await stack.db.get("users", [sub])).not.toBeNull();
    const retry = await client.delete("/account");
    expect(retry.status).toBe(204);
    expect(await remains(sub, [sourceId])).toEqual({
      users: 0, sessions: 0, apple_tokens: 0, consents: 0, attribution: 0,
      sources: 0, clips: 0, labels: 0, label_candidates: 0, synonym_candidates: 0, reports: 0,
    });
  });

  test("an Apple revoke 400 deletes anyway", async () => {
    const sub = randomSub();
    const { client, sourceId } = await seedAccount(sub);
    const restore = stack.upstream.apple.state.revoke;
    stack.upstream.apple.state.revoke = () => new Response(JSON.stringify({ error: "invalid_request" }), { status: 400 });
    try {
      const result = await client.delete("/account");
      expect(result.status).toBe(204);
    } finally {
      stack.upstream.apple.state.revoke = restore;
    }
    expect(await stack.db.get("users", [sub])).toBeNull();
    expect(await remains(sub, [sourceId])).toEqual({
      users: 0, sessions: 0, apple_tokens: 0, consents: 0, attribution: 0,
      sources: 0, clips: 0, labels: 0, label_candidates: 0, synonym_candidates: 0, reports: 0,
    });
  });

  test("an R2 delete failure is 500 with the rows surviving; a retry succeeds", async () => {
    const sub = randomSub();
    const { client, sourceId } = await seedAccount(sub);
    stack.upstream.r2.failNext("DELETE", 500);
    const result = await client.delete("/account");
    expect(result.status).toBe(500);
    expect(result.json).toEqual({
      error: { code: "INTERNAL", message: "Could not delete the stored blobs; retry later", details: {} },
    });
    expect(await stack.db.get("users", [sub])).not.toBeNull();
    const retry = await client.delete("/account");
    expect(retry.status).toBe(204);
  });

  test("retry after success is 401 (the session is gone)", async () => {
    const sub = randomSub();
    const { client } = await seedAccount(sub);
    expect((await client.delete("/account")).status).toBe(204);
    const retry = await client.delete("/account");
    expect(retry.status).toBe(401);
  });

  test("?contributions=keep and ?contributions=delete both mean the full deletion", async () => {
    for (const query of ["?contributions=keep", "?contributions=delete"]) {
      const sub = randomSub();
      const { client, sourceId } = await seedAccount(sub);
      const result = await client.delete(`/account${query}`);
      expect(result.status).toBe(204);
      expect(await stack.db.get("users", [sub])).toBeNull();
      expect(await remains(sub, [sourceId])).toEqual({
        users: 0, sessions: 0, apple_tokens: 0, consents: 0, attribution: 0,
        sources: 0, clips: 0, labels: 0, label_candidates: 0, synonym_candidates: 0, reports: 0,
      });
    }
  });
});
