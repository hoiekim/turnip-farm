import { describe, expect, test } from "bun:test";
import { Insert, KeyRange, Query, Update, col, days, hours, minutes, now } from "@hoie/database-client";
import { randomSub, signIn, videoId } from "../harness/apple";
import { subCalendarMonths } from "../harness/database";
import { candidateHash, seedSession, seedSource } from "../harness/seed/contrib";
import { startStack } from "../harness/stack";

describe("retention", () => {
  test("reports older than 30 days are purged at startup; fresh ones survive", async () => {
    const userId = randomSub();
    const stack = await startStack({
      beforeStart: async (s) => {
        const targetId = await videoId(`retention-report-${userId}`);
        await s.db.insert(Insert.into("users").set("id", userId));
        await s.db.insert(
          Insert.into("reports")
            .columns(["reporter_user_id", "target_type", "target_id", "reason", "created_at"])
            .values([userId, "source", targetId, "old", now().sub(days(31))])
            .values([userId, "source", targetId, "fresh", now().sub(days(1))]),
        );
      },
    });
    try {
      expect(await stack.db.count("reports")).toBe(1);
      const remaining = await stack.db.queryOpt(
        Query.table("reports").index("reports_status_idx", KeyRange.eq(["open"])).columns(["reason"]),
      );
      expect(remaining?.get("reason")).toBe("fresh");
    } finally {
      await stack.stop();
    }
  });

  test("retention runs again on the interval, not just at startup", async () => {
    const userId = randomSub();
    const stack = await startStack({ retentionIntervalMs: 100 });
    try {
      // Seeded after the server is up, so the startup purge cannot have
      // removed it: only a repeat retention run on the interval can.
      await stack.db.insert(Insert.into("users").set("id", userId));
      await stack.db.insert(
        Insert.into("reports")
          .set("reporter_user_id", userId)
          .set("target_type", "source")
          .set("target_id", await videoId(`retention-repeat-${userId}`))
          .set("reason", "old")
          .set("created_at", now().sub(days(31))),
      );
      expect(await stack.db.count("reports")).toBe(1);
      await stack.waitFor(async () => (await stack.db.count("reports")) === 0, {
        what: "the interval retention run to purge the expired report",
      });
      expect(await stack.db.count("reports")).toBe(0);
    } finally {
      await stack.stop();
    }
  });

  test("label and synonym candidates older than 30 days are purged at startup", async () => {
    const hash = await candidateHash("retention-candidate-user");
    const stack = await startStack({
      beforeStart: async (s) => {
        await s.db.insert(
          Insert.into("label_candidates")
            .columns(["name", "account_hash", "submitted_at"])
            .values(["old-trick", hash, now().sub(days(31))])
            .values(["fresh-trick", hash, now().sub(days(1))]),
        );
        await s.db.insert(
          Insert.into("synonym_candidates")
            .columns(["name", "same_as", "account_hash", "submitted_at"])
            .values(["old-name", "old-alias", hash, now().sub(days(31))])
            .values(["fresh-name", "fresh-alias", hash, now().sub(days(1))]),
        );
      },
    });
    try {
      expect(await stack.db.count("label_candidates")).toBe(1);
      expect(await stack.db.count("synonym_candidates")).toBe(1);
      const remaining = await stack.db.queryOpt(
        Query.table("label_candidates")
          .index("label_candidates_name_account_uniq", KeyRange.eq(["fresh-trick"]))
          .columns(["name"]),
      );
      expect(remaining?.get("name")).toBe("fresh-trick");
    } finally {
      await stack.stop();
    }
  });

  test("attribution older than 30 days is purged only for accounts that never agreed to disclosure 3+", async () => {
    const noConsent = randomSub();
    const consented = randomSub();
    const stack = await startStack({
      beforeStart: async (s) => {
        const first = await seedSession(s, noConsent);
        const second = await seedSession(s, consented);
        const one = await seedSource(s, await videoId(`retention-attr-${noConsent}`), { userId: first.userId });
        const two = await seedSource(s, await videoId(`retention-attr-${consented}`), { userId: second.userId });
        await s.db.update(
          Update.table("source_attribution")
            .keys([[one.sourceId], [two.sourceId]])
            .set("attributed_at", now().sub(days(31))),
        );
        await s.db.insert(Insert.into("consents").set("user_id", consented).set("disclosure_version", 3));
      },
    });
    try {
      expect(await stack.db.count("source_attribution")).toBe(1);
      const kept = await stack.db.queryOpt(
        Query.table("source_attribution").index("source_attribution_user_id_idx", KeyRange.eq([consented])).columns(["user_id"]),
      );
      expect(kept?.get("user_id")).toBe(consented);
    } finally {
      await stack.stop();
    }
  });

  test("stale training-source pages older than a day are purged at startup", async () => {
    const stack = await startStack({
      beforeStart: async (s) => {
        const { userId } = await seedSession(s, randomSub());
        const staleId = await videoId(`retention-page-stale-${userId}`);
        const freshId = await videoId(`retention-page-fresh-${userId}`);
        await seedSource(s, staleId, { userId });
        await seedSource(s, freshId, { userId });
        await s.db.insert(
          Insert.into("models")
            .set("version", "9.9.9")
            .set("taxonomy_version", 1)
            .set("r2_key", "models/9.9.9.bin")
            .set("sha256", "0".repeat(64)),
        );
        await s.db.insert(
          Insert.into("model_training_source_pages")
            .columns(["model_version", "model_sha256", "source_id", "staged_at"])
            .values(["9.9.9", "0".repeat(64), staleId, now().sub(hours(25))])
            .values(["9.9.9", "0".repeat(64), freshId, now().sub(hours(1))]),
        );
      },
    });
    try {
      expect(await stack.db.count("model_training_source_pages")).toBe(1);
    } finally {
      await stack.stop();
    }
  });

  test("expired admin sessions are purged at startup; live ones survive", async () => {
    const stack = await startStack({
      beforeStart: async (s) => {
        await s.db.insert(
          Insert.into("admin_sessions")
            .columns(["token_hash", "auth_sub", "auth_sid", "username", "role", "recheck_at", "verified_at", "expires_at"])
            .values(["a".repeat(64), "sub-old", "sid-old", "maintainer", "admin", now(), now(), now().sub(minutes(1))])
            .values(["b".repeat(64), "sub-new", "sid-new", "maintainer", "admin", now(), now(), now().add(hours(1))]),
        );
      },
    });
    try {
      expect(await stack.db.count("admin_sessions")).toBe(1);
      const live = await stack.db.queryOpt(Query.table("admin_sessions").whole().columns(["auth_sub"]));
      expect(live?.get("auth_sub")).toBe("sub-new");
    } finally {
      await stack.stop();
    }
  });

  test("an idle account is deleted with its sources and its Apple refresh token is revoked", async () => {
    const stack = await startStack({});
    try {
      const { userId } = await signIn(stack, randomSub());
      const sub = userId;
      const sourceId = await videoId(`retention-idle-${userId}`);
      await seedSource(stack, sourceId, { userId });
      const serverNow = await stack.db.now();
      await stack.db.update(
        Update.table("users")
          .key([userId])
          .set("last_active_at", subCalendarMonths(serverNow, 25)),
      );
      await stack.restart();
      expect(await stack.db.count("users", col("id").eq(userId))).toBe(0);
      expect(await stack.db.count("sources", col("id").eq(sourceId))).toBe(0);
      const forms = stack.upstream.apple.revokeForms();
      expect(forms).toHaveLength(1);
      expect(forms[0]!.token).toBe(stack.upstream.apple.refreshTokenFor(sub)!);
      // The line was logged by the restart's startup retention: wait for
      // the first occurrence, not one more (the no-count default).
      await stack.waitForLog("idle accounts: 1 deleted, 0 failed", { count: 1 });
    } finally {
      await stack.stop();
    }
  });

  test("an idle account survives when the Apple revoke fails, and is deleted once it succeeds", async () => {
    const stack = await startStack({});
    try {
      const { userId } = await signIn(stack, randomSub());
      const serverNow = await stack.db.now();
      await stack.db.update(
        Update.table("users")
          .key([userId])
          .set("last_active_at", subCalendarMonths(serverNow, 25)),
      );
      stack.upstream.apple.state.revoke = () => new Response(null, { status: 500 });
      await stack.restart();
      expect(await stack.db.count("users", col("id").eq(userId))).toBe(1);
      // The line was logged by the restart's startup retention, so this
      // waits for the first occurrence — not one more, which is the
      // no-count default (stack.ts waitForLog).
      await stack.waitForLog("idle accounts: 0 deleted, 1 failed", { count: 1 });
      stack.upstream.apple.state.revoke = () => new Response(null, { status: 200 });
      await stack.restart();
      expect(await stack.db.count("users", col("id").eq(userId))).toBe(0);
    } finally {
      await stack.stop();
    }
  });

  test("an account idle 23 months survives", async () => {
    const stack = await startStack({});
    try {
      const { userId } = await signIn(stack, randomSub());
      const serverNow = await stack.db.now();
      await stack.db.update(
        Update.table("users")
          .key([userId])
          .set("last_active_at", subCalendarMonths(serverNow, 23)),
      );
      await stack.restart();
      expect(await stack.db.count("users", col("id").eq(userId))).toBe(1);
      expect(stack.upstream.apple.revokeForms()).toHaveLength(0);
    } finally {
      await stack.stop();
    }
  });
});
