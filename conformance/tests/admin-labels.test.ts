import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { Insert, Query, col, max } from "@hoie/database-client";
import { seedAdminSession } from "../harness/admin";
import { candidateHash } from "../harness/seed/contrib";
import { startStack, type Stack } from "../harness/stack";
import type { ApiClient } from "../harness/client";

describe("admin label candidates", () => {
  let stack: Stack;
  let admin: ApiClient;
  beforeAll(async () => {
    stack = await startStack({ admin: true });
    const seeded = await seedAdminSession(stack, {});
    admin = seeded.client;
  });
  afterAll(() => stack?.stop());

  const originHeaders = () => ({ Origin: stack.anonymous().origin });

  describe("GET /api/admin/label-candidates", () => {
    const seedCandidate = async (
      name: string,
      accounts: number,
      submittedAt = new Date("2026-01-03T04:05:06.123456Z"),
    ) => {
      for (let i = 0; i < accounts; i++) {
        const hash = await candidateHash(`cand-user-${name}-${i}`);
        await stack.db.insert(
          Insert.into("label_candidates")
            .set("name", name)
            .set("account_hash", hash)
            .set("submitted_at", submittedAt)
            .onConflictDoNothing(),
        );
      }
    };

    test("401 without a session; min validation", async () => {
      expect((await stack.anonymous().get("//api/admin/label-candidates")).status).toBe(401);
      for (const min of ["0", "-1", "abc", "1.5"]) {
        const result = await admin.get("//api/admin/label-candidates", { query: { min } });
        expect(result.status).toBe(422);
        expect(result.json).toEqual({
          error: { code: "VALIDATION_ERROR", message: "min must be a whole number from 1", details: { field: "min" } },
        });
      }
    });

    test("rows carry accounts and first_submitted_at; min filters; ordering is accounts desc", async () => {
      await seedCandidate("webster", 2);
      await seedCandidate("aerial", 1);
      await seedCandidate("backflip", 3);
      const all = await admin.get("//api/admin/label-candidates");
      expect(all.status).toBe(200);
      expect(all.headers.get("cache-control")).toBe("no-store");
      const candidates = all.body.candidates as Record<string, unknown>[];
      expect(all.body.truncated).toBe(false);
      expect(candidates.map((c) => c.name)).toEqual(["backflip", "webster", "aerial"]);
      expect(candidates[0]).toEqual({
        name: "backflip",
        accounts: 3,
        first_submitted_at: "2026-01-03T04:05:06.123000Z",
      });
      const min2 = await admin.get("//api/admin/label-candidates", { query: { min: 2 } });
      expect((min2.body.candidates as { name: string }[]).map((c) => c.name)).toEqual(["backflip", "webster"]);
      const min4 = await admin.get("//api/admin/label-candidates", { query: { min: 4 } });
      expect(min4.body.candidates).toEqual([]);
    });

    test("truncated is true past 100 candidates", async () => {
      for (let i = 0; i < 101; i++) {
        await seedCandidate(`cand-overflow-${i}`, 1);
      }
      const result = await admin.get("//api/admin/label-candidates");
      const candidates = result.body.candidates as unknown[];
      expect(candidates).toHaveLength(100);
      expect(result.body.truncated).toBe(true);
    });
  });

  describe("POST /api/admin/label-candidates/promote", () => {
    test("401 without a session; name and canonical validation", async () => {
      expect(
        (
          await stack
            .anonymous()
            .post("//api/admin/label-candidates/promote", { name: "frontflip" }, { headers: originHeaders() })
        ).status,
      ).toBe(401);
      const cases: { body: Record<string, unknown>; field: string }[] = [
        { body: { name: "" }, field: "name" },
        { body: {}, field: "name" },
        { body: { name: "x".repeat(65) }, field: "name" },
        { body: { name: "frontflip", canonical: "" }, field: "canonical" },
        { body: { name: "frontflip", canonical: "x".repeat(65) }, field: "canonical" },
        { body: { name: "frontflip", canonical: 123 }, field: "canonical" },
      ];
      for (const { body, field } of cases) {
        const result = await admin.post("//api/admin/label-candidates/promote", body, { headers: originHeaders() });
        expect(result.status).toBe(422);
        expect(result.json).toEqual({
          error: {
            code: "VALIDATION_ERROR",
            message: "name (and optional canonical) must be 1 to 64 characters",
            details: { field },
          },
        });
      }
    });

    test("already-known name answers promoted false and bumps nothing", async () => {
      const before = await stack.db.queryOne(
        Query.table("label_taxonomy").whole().select("n", max(col("taxonomy_version"))),
      );
      const result = await admin.post(
        "//api/admin/label-candidates/promote",
        { name: "Gainer" },
        { headers: originHeaders() },
      );
      expect(result.status).toBe(200);
      expect(result.body).toEqual({ promoted: false, name: "gainer", canonical: "gainer" });
      const after = await stack.db.queryOne(
        Query.table("label_taxonomy").whole().select("n", max(col("taxonomy_version"))),
      );
      expect(after.int("n")).toBe(before.int("n"));
    });

    test("promotes standalone and alias names, drops matching candidates and settled synonyms", async () => {
      const hash = await candidateHash("promote-user");
      await stack.db.insert(
        Insert.into("label_candidates")
          .columns(["name", "account_hash"])
          .values(["frontflip", hash])
          .values(["front flip", hash])
          .onConflictDoNothing(),
      );
      await stack.db.insert(
        Insert.into("synonym_candidates")
          .set("name", "front flip")
          .set("same_as", "frontflip")
          .set("account_hash", hash)
          .onConflictDoNothing(),
      );

      // Promote standalone first.
      const standalone = await admin.post(
        "//api/admin/label-candidates/promote",
        { name: "Frontflip" },
        { headers: originHeaders() },
      );
      expect(standalone.status).toBe(200);
      expect(standalone.headers.get("cache-control")).toBe("no-store");
      expect(standalone.body).toEqual({
        promoted: true,
        name: "frontflip",
        canonical: "frontflip",
        taxonomy_version: 2,
        candidates_dropped: 1,
        synonyms_dropped: 0,
      });

      // Promote alias pointing at frontflip — drops both the label candidate and the settled synonym pair.
      const alias = await admin.post(
        "//api/admin/label-candidates/promote",
        { name: "Front Flip", canonical: "frontflip" },
        { headers: originHeaders() },
      );
      expect(alias.status).toBe(200);
      expect(alias.body).toEqual({
        promoted: true,
        name: "front flip",
        canonical: "frontflip",
        taxonomy_version: 3,
        candidates_dropped: 1,
        synonyms_dropped: 1,
      });
      expect(await stack.db.count("label_candidates", col("name").lower().eq("frontflip"))).toBe(0);
      expect(await stack.db.count("label_candidates", col("name").lower().eq("front flip"))).toBe(0);
      expect(await stack.db.count("synonym_candidates", col("name").lower().eq("front flip"))).toBe(0);
    });
  });
});
