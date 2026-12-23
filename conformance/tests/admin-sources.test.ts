import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { Insert, KeyRange, Query, Timestamp, Update, col, hours, max, now, type Uuid } from "@hoie/database-client";
import { ADMIN_COOKIE, seedAdminSession } from "../harness/admin";
import { randomSub, sourceKey, videoId } from "../harness/apple";
import { candidateHash, seedClip, seedSession, seedSource } from "../harness/seed/contrib";
import { seedQuarantine } from "../harness/seed/pipeline";
import { startStack, type Stack } from "../harness/stack";
import { encodeStagedTkp1, sha256Hex } from "../harness/tkp1";
import type { ApiClient } from "../harness/client";
import { enforceHeaderPolicyOnResponse } from "../harness/header-policy";

describe("admin sources", () => {
  let stack: Stack;
  let admin: ApiClient;
  let adminToken: string;
  beforeAll(async () => {
    stack = await startStack({ admin: true });
    const seeded = await seedAdminSession(stack, {});
    admin = seeded.client;
    adminToken = seeded.token;
  });
  afterAll(() => stack?.stop());

  const originHeaders = () => ({ Origin: stack.anonymous().origin });

  const setupSource = async (options: {
    holdout?: boolean;
    ingestedAt?: Date | null;
    labels?: { name: string; origin?: string }[];
    createdAt?: Date;
  } = {}) => {
    const { userId } = await seedSession(stack, randomSub());
    const sourceId = await videoId(`admin-sources-${userId}`);
    const key = sourceKey();
    const staged = encodeStagedTkp1({ frameCount: 10, rateHz: 10 });
    await seedSource(stack, sourceId, {
      userId,
      sourceKey: key,
      frameCount: 100,
      canonicalBytes: staged,
      holdout: options.holdout ?? false,
      createdAt: options.createdAt,
    });
    if (options.ingestedAt !== undefined) {
      await stack.db.update(Update.table("sources").key([sourceId]).set("ingested_at", options.ingestedAt));
    }
    const clipId = options.labels
      ? await seedClip(stack, sourceId, { startFrame: 0, endFrame: 10, labels: options.labels })
      : undefined;
    return { userId, sourceId, key, staged, clipId };
  };

  describe("GET /api/admin/sources", () => {
    test("401 without a session", async () => {
      const result = await stack.anonymous().get("//api/admin/sources");
      expect(result.status).toBe(401);
    });

    test("holdout and cursor validation", async () => {
      const badHoldout = await admin.get("//api/admin/sources?holdout=yes");
      expect(badHoldout.status).toBe(422);
      expect(badHoldout.json).toEqual({
        error: { code: "VALIDATION_ERROR", message: "holdout must be all, true or false", details: { field: "holdout" } },
      });
      const badCursor = await admin.get("//api/admin/sources?cursor=garbage");
      expect(badCursor.status).toBe(422);
      expect(badCursor.json).toEqual({
        error: { code: "VALIDATION_ERROR", message: "cursor must be a next_cursor from a previous page", details: { field: "cursor" } },
      });
    });

    test("row shape: fields, clips with sorted distinct names, ingested and quarantined flags", async () => {
      const ingestedAt = new Date("2026-01-02T03:04:05.123456Z");
      const { sourceId, clipId } = await setupSource({
        ingestedAt,
        labels: [
          { name: "gainer", origin: "vocabulary" },
          { name: "cork", origin: "typed" },
        ],
      });
      const quarantined = await setupSource({});
      await seedQuarantine(stack, quarantined.sourceId, { reason: "regression" });
      const un_ingested = await setupSource({});
      await stack.db.update(Update.table("sources").key([un_ingested.sourceId]).set("sha256", null));
      const result = await admin.get(`//api/admin/sources?holdout=all`);
      expect(result.status).toBe(200);
      expect(result.headers.get("cache-control")).toBe("no-store");
      const sources = result.body.sources as Record<string, unknown>[];
      // Whole rows: every field the endpoint answers, and nothing else.
      const seeded = {
        created_at: expect.stringMatching(/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{6}Z$/),
        frame_count: 100,
        sample_rate: 10,
        holdout: false,
        label_name: null,
        eval_group: null,
        engines: [],
        eval_clips: [],
      };
      expect(sources.find((s) => s.id === sourceId)).toEqual({
        id: sourceId,
        ...seeded,
        ingested: true,
        ingested_at: "2026-01-02T03:04:05.123000Z",
        quarantined: false,
        clips: [{ id: clipId, start_frame: 0, end_frame: 10, names: ["cork", "gainer"] }],
      });
      expect(sources.find((s) => s.id === quarantined.sourceId)).toEqual({
        id: quarantined.sourceId,
        ...seeded,
        ingested: true,
        ingested_at: null,
        quarantined: true,
        clips: [],
      });
      expect(sources.find((s) => s.id === un_ingested.sourceId)).toEqual({
        id: un_ingested.sourceId,
        ...seeded,
        ingested: false,
        ingested_at: null,
        quarantined: false,
        clips: [],
      });
    });

    test("holdout filter: true, false, and all", async () => {
      const holdout = await setupSource({ holdout: true });
      const plain = await setupSource({ holdout: false });
      const onlyHoldout = await admin.get("//api/admin/sources?holdout=true");
      const holdoutIds = (onlyHoldout.body.sources as { id: string }[]).map((s) => s.id);
      expect(holdoutIds).toContain(holdout.sourceId);
      expect(holdoutIds).not.toContain(plain.sourceId);
      const onlyPlain = await admin.get("//api/admin/sources?holdout=false");
      const plainIds = (onlyPlain.body.sources as { id: string }[]).map((s) => s.id);
      expect(plainIds).toContain(plain.sourceId);
      expect(plainIds).not.toContain(holdout.sourceId);
      const all = await admin.get("//api/admin/sources?holdout=all");
      const allIds = (all.body.sources as { id: string }[]).map((s) => s.id);
      expect(allIds).toContain(holdout.sourceId);
      expect(allIds).toContain(plain.sourceId);
    });

    test("paging: 51 sources come back 50 + 1, newest first, via next_cursor", async () => {
      // Distinct created_at values in the near future, one second apart,
      // so the 51 sources are the newest rows and the order is exact.
      const base = Date.now();
      const ids: string[] = [];
      for (let i = 0; i < 51; i++) {
        const { sourceId } = await setupSource({ createdAt: new Date(base + (i + 1) * 1000) });
        ids.push(sourceId);
      }
      const page1 = await admin.get("//api/admin/sources");
      expect(page1.status).toBe(200);
      const sources1 = page1.body.sources as { id: string }[];
      expect(sources1).toHaveLength(50);
      expect(typeof page1.body.next_cursor).toBe("string");
      // Newest first: the last-seeded source is first.
      expect(sources1[0]!.id).toBe(ids[50]);
      // The cursor is opaque: round-trip it verbatim, never decode it.
      const cursor = page1.body.next_cursor as string;
      const page2 = await admin.get("//api/admin/sources", { query: { cursor } });
      const sources2 = page2.body.sources as { id: string }[];
      // The second page holds the oldest of the 51 plus the sources earlier
      // tests in this file seeded; it is the last page either way.
      expect(sources2.map((s) => s.id)).toContain(ids[0]);
      expect(page2.body.next_cursor).toBeNull();
      // The two pages together hold exactly the 51 seeded sources (plus any
      // this file seeded earlier — filter to the ones this test made), with
      // no row repeated across the pages.
      const pageIds = [...sources1, ...sources2].map((s) => s.id);
      expect(new Set(pageIds).size).toBe(pageIds.length);
      for (const id of ids) expect(pageIds).toContain(id);
    });
  });

  describe("PUT/DELETE /api/admin/sources/:id/holdout", () => {
    test("404 for a bad id and an unknown id", async () => {
      const bad = await admin.put("//api/admin/sources/not-an-id/holdout", {}, { headers: originHeaders() });
      expect(bad.status).toBe(404);
      const unknown = await admin.put(`//api/admin/sources/${await videoId("admin-holdout-unknown")}/holdout`, {}, { headers: originHeaders() });
      expect(unknown.status).toBe(404);
      const unknownDel = await admin.delete(`//api/admin/sources/${await videoId("admin-holdout-unknown")}/holdout`, { headers: originHeaders() });
      expect(unknownDel.status).toBe(404);
    });

    test("PUT sets holdout, DELETE clears it; changed is false the second time; updated_at moves", async () => {
      const { sourceId } = await setupSource({ holdout: false, labels: [{ name: "cork", origin: "typed" }] });
      // Backdate the row an hour so the PUT must move updated_at to pass:
      // a server that never touched it would leave the old timestamp.
      const hourAgo = now().sub(hours(1));
      await stack.db.update(Update.table("sources").key([sourceId]).set("updated_at", hourAgo));
      await stack.db.update(
        Update.table("clips").index("clips_source_id_idx", KeyRange.eq([sourceId])).set("updated_at", hourAgo),
      );
      const clipIds = (
        await stack.db.query(
          Query.table("clips").index("clips_source_id_idx", KeyRange.eq([sourceId])).columns(["id"]),
        )
      ).column("id") as Uuid[];
      if (clipIds.length > 0) {
        await stack.db.update(
          Update.table("labels")
            .indexRanges("labels_clip_trick_uniq", clipIds.map((id) => KeyRange.eq([id])))
            .set("updated_at", hourAgo),
        );
      }
      const before = await stack.db.queryOne(
        Query.table("sources").key([sourceId]).columns(["updated_at"]),
      );
      // The export cursor taken before the PUT: the row must reappear past
      // it once the PUT moves updated_at to now.
      const exportBefore = await stack.pipeline().get("/labels/export");
      const cursorBefore = exportBefore.body.next_cursor as string;
      expect(typeof cursorBefore).toBe("string");
      const put = await admin.put(`//api/admin/sources/${sourceId}/holdout`, {}, { headers: originHeaders() });
      expect(put.status).toBe(200);
      expect(put.body).toEqual({ source_id: sourceId, holdout: true, changed: true });
      expect(put.headers.get("cache-control")).toBe("no-store");
      const afterPut = await stack.db.queryOne(
        Query.table("sources").key([sourceId]).columns(["updated_at", "holdout"]),
      );
      expect(afterPut.get("holdout")).toBe(true);
      expect((afterPut.get("updated_at") as Timestamp).micros).toBeGreaterThan(
        (before.get("updated_at") as Timestamp).micros,
      );
      const exportAfter = await stack.pipeline().get("/labels/export", { query: { since: cursorBefore } });
      const rowsAfter = exportAfter.body.rows as { source_id: string }[];
      expect(rowsAfter.map((r) => r.source_id)).toContain(sourceId);
      const putAgain = await admin.put(`//api/admin/sources/${sourceId}/holdout`, {}, { headers: originHeaders() });
      expect(putAgain.body).toEqual({ source_id: sourceId, holdout: true, changed: false });
      const del = await admin.delete(`//api/admin/sources/${sourceId}/holdout`, { headers: originHeaders() });
      expect(del.status).toBe(200);
      expect(del.body).toEqual({ source_id: sourceId, holdout: false, changed: true });
      const delAgain = await admin.delete(`//api/admin/sources/${sourceId}/holdout`, { headers: originHeaders() });
      expect(delAgain.body).toEqual({ source_id: sourceId, holdout: false, changed: false });
    });
  });

  describe("GET /api/admin/sources/:id/pose", () => {
    test("401 without a session, 404 for a bad id and an unknown id", async () => {
      const { sourceId } = await setupSource({});
      expect((await stack.anonymous().get(`//api/admin/sources/${sourceId}/pose`)).status).toBe(401);
      expect((await admin.get(`//api/admin/sources/not-an-id/pose`)).status).toBe(404);
      expect((await admin.get(`//api/admin/sources/${await videoId("admin-pose-unknown")}/pose`)).status).toBe(404);
    });

    test("sha256 NULL is 422 BLOB_MISSING; a missing fake blob is 422 BLOB_MISSING", async () => {
      const un_ingested = await setupSource({});
      await stack.db.update(Update.table("sources").key([un_ingested.sourceId]).set("sha256", null));
      const missing = await admin.get(`//api/admin/sources/${un_ingested.sourceId}/pose`);
      expect(missing.status).toBe(422);
      expect(missing.json).toEqual({
        error: { code: "BLOB_MISSING", message: "The pose blob is not ingested yet", details: {} },
      });
      const { sourceId } = await setupSource({});
      await stack.db.update(
        Update.table("sources")
          .key([sourceId])
          .set("sha256", await sha256Hex(encodeStagedTkp1({ frameCount: 10, rateHz: 10 }))),
      );
      stack.upstream.r2.delete(`poses/${sourceId}.tkp1.gz`);
      const gone = await admin.get(`//api/admin/sources/${sourceId}/pose`);
      expect(gone.status).toBe(422);
      expect(gone.json).toEqual({
        error: { code: "BLOB_MISSING", message: "The pose blob is not in storage", details: {} },
      });
    });

    test("a blob streaming past 64 MiB cuts the response short", async () => {
      // The cap is raised by the stream, not by `get_stream`: the response
      // is still a 200 and its body ends short (see the comments in
      // `handle_get_admin_source_pose`, src/server/src/pipeline/admin.rs).
      // So the pin is that the body read fails after at most one chunk past
      // the cap — never a complete body, never a 422.
      const { sourceId } = await setupSource({});
      stack.upstream.r2.lieAboutLength(`poses/${sourceId}.tkp1.gz`, 64 * 1024 * 1024 + 1);
      const res = await fetch(`${stack.anonymous().origin}/api/admin/sources/${sourceId}/pose`, {
        headers: { Cookie: `${ADMIN_COOKIE}=${adminToken}` },
      });
      expect(res.status).toBe(200);
      expect(res.headers.get("content-type")).toBe("application/gzip");
      // Read with raw fetch to see the stream fail, so the client's header check is run here.
      enforceHeaderPolicyOnResponse("GET", `/api/admin/sources/${sourceId}/pose`, res, "(streamed)");
      const reader = res.body!.getReader();
      let total = 0;
      let errored = false;
      try {
        for (;;) {
          const { done, value } = await reader.read();
          if (done) break;
          total += value.byteLength;
        }
      } catch {
        errored = true;
      }
      expect(errored).toBe(true);
      expect(total).toBeLessThanOrEqual(64 * 1024 * 1024 + 1024 * 1024);
    });

    test("success streams the exact bytes with application/gzip, nosniff, and no-store", async () => {
      const { sourceId, staged } = await setupSource({});
      const res = await fetch(`${stack.anonymous().origin}/api/admin/sources/${sourceId}/pose`, {
        headers: { Cookie: `${ADMIN_COOKIE}=${adminToken}` },
      });
      expect(res.status).toBe(200);
      expect(res.headers.get("content-type")).toBe("application/gzip");
      expect(res.headers.get("x-content-type-options")).toBe("nosniff");
      expect(res.headers.get("cache-control")).toBe("no-store");
      const body = Buffer.from(await res.arrayBuffer());
      expect(body.equals(staged)).toBe(true);
      // Read with raw fetch for the exact bytes, so the client's header check is run here.
      enforceHeaderPolicyOnResponse("GET", `/api/admin/sources/${sourceId}/pose`, res, body.length > 0 ? "(binary)" : "");
    });
  });

  describe("GET /api/admin/synonyms", () => {
    const seedPair = async (name: string, sameAs: string, accounts: number, submittedAt = new Date("2026-01-02T03:04:05.123456Z")) => {
      for (let i = 0; i < accounts; i++) {
        const hash = await candidateHash(`synonym-user-${name}-${sameAs}-${i}`);
        await stack.db.insert(
          Insert.into("synonym_candidates")
            .set("name", name)
            .set("same_as", sameAs)
            .set("account_hash", hash)
            .set("submitted_at", submittedAt)
            .onConflictDoNothing(),
        );
      }
    };

    test("401 without a session; min validation", async () => {
      expect((await stack.anonymous().get("//api/admin/synonyms")).status).toBe(401);
      for (const min of ["0", "-1", "abc", "1.5"]) {
        const result = await admin.get("//api/admin/synonyms", { query: { min } });
        expect(result.status).toBe(422);
        expect(result.json).toEqual({
          error: { code: "VALIDATION_ERROR", message: "min must be a whole number from 1", details: { field: "min" } },
        });
      }
    });

    test("rows carry accounts, canonicals, and first_submitted_at; min filters; ordering is accounts desc", async () => {
      await seedPair("cartwheel full twist", "cartfull", 2);
      await seedPair("raiz flip", "raiz", 1);
      await seedPair("double backflip", "gainer", 3);
      const all = await admin.get("//api/admin/synonyms");
      expect(all.status).toBe(200);
      expect(all.headers.get("cache-control")).toBe("no-store");
      const synonyms = all.body.synonyms as Record<string, unknown>[];
      expect(all.body.truncated).toBe(false);
      expect(synonyms.map((s) => s.name)).toEqual(["double backflip", "cartwheel full twist", "raiz flip"]);
      const top = synonyms[0]!;
      expect(top).toEqual({
        name: "double backflip",
        same_as: "gainer",
        accounts: 3,
        name_canonical: null,
        same_as_canonical: "gainer",
        first_submitted_at: "2026-01-02T03:04:05.123000Z",
      });
      const cartwheel = synonyms.find((s) => s.name === "cartwheel full twist")!;
      expect(cartwheel.same_as_canonical).toBe("cartfull");
      const min2 = await admin.get("//api/admin/synonyms", { query: { min: 2 } });
      const min2Names = (min2.body.synonyms as { name: string }[]).map((s) => s.name);
      expect(min2Names).toEqual(["double backflip", "cartwheel full twist"]);
      const min4 = await admin.get("//api/admin/synonyms", { query: { min: 4 } });
      expect(min4.body.synonyms).toEqual([]);
    });

    test("truncated is true past 100 pairs", async () => {
      for (let i = 0; i < 101; i++) {
        await seedPair(`trick-${i}`, `canonical-${i}`, 1);
      }
      const result = await admin.get("//api/admin/synonyms");
      const synonyms = result.body.synonyms as unknown[];
      expect(synonyms).toHaveLength(100);
      expect(result.body.truncated).toBe(true);
    });
  });

  describe("POST /api/admin/merges", () => {
    test("401 without a session; name validation names the bad side", async () => {
      // The Origin header is needed to reach the session check: without it
      // the admin write is 403 before any session lookup.
      expect((await stack.anonymous().post("//api/admin/merges", { name: "a", same_as: "b" }, { headers: originHeaders() })).status).toBe(401);
      const cases: { body: Record<string, unknown>; field: string }[] = [
        { body: { name: "", same_as: "b" }, field: "name" },
        { body: { same_as: "b" }, field: "name" },
        { body: { name: "x".repeat(65), same_as: "b" }, field: "name" },
        { body: { name: "a", same_as: "" }, field: "same_as" },
        { body: { name: "a" }, field: "same_as" },
        { body: { name: "a", same_as: "x".repeat(65) }, field: "same_as" },
        { body: { name: "cork", same_as: "CORK" }, field: "same_as" },
        { body: { name: "cork", same_as: " cork " }, field: "same_as" },
      ];
      for (const { body, field } of cases) {
        const result = await admin.post("//api/admin/merges", body, { headers: originHeaders() });
        expect(result.status).toBe(422);
        expect(result.json).toEqual({
          error: {
            code: "VALIDATION_ERROR",
            message: "name and same_as must be two different names of 1 to 64 characters",
            details: { field },
          },
        });
      }
    });

    test("two names already one trick answer merged false and change nothing", async () => {
      const before = await stack.db.queryOne(
        Query.table("label_taxonomy").whole().select("n", max(col("taxonomy_version"))),
      );
      const result = await admin.post("//api/admin/merges", { name: "cork", same_as: "corkscrew" }, { headers: originHeaders() });
      expect(result.status).toBe(200);
      expect(result.body).toEqual({ merged: false, name: "cork", canonical: "cork" });
      const after = await stack.db.queryOne(
        Query.table("label_taxonomy").whole().select("n", max(col("taxonomy_version"))),
      );
      expect(after.int("n")).toBe(before.int("n"));
    });

    test("a real merge remaps at a new version and drops the candidates it settles", async () => {
      // Names chosen to not collide with the synonyms tests above, whose
      // "raiz flip" → "raiz" pair would otherwise be dropped by this merge
      // too and change synonyms_dropped.
      const hash = await candidateHash("merge-user");
      await stack.db.insert(
        Insert.into("label_candidates").set("name", "sideflip").set("account_hash", hash),
      );
      await stack.db.insert(
        Insert.into("synonym_candidates")
          .columns(["name", "same_as", "account_hash"])
          .values(["sideflip", "side flip", hash])
          .values(["side flip", "sideflip", hash]),
      );
      const result = await admin.post("//api/admin/merges", { name: "sideflip", same_as: "side flip" }, { headers: originHeaders() });
      expect(result.status).toBe(200);
      expect(result.body).toEqual({
        merged: true,
        name: "sideflip",
        canonical: "side flip",
        taxonomy_version: 2,
        remapped: 1,
        synonyms_dropped: 2,
        candidates_dropped: 1,
      });
      const rows = await stack.db.query(
        Query.table("label_taxonomy")
          .whole()
          .filter(col("taxonomy_version").eq(2))
          .orderBy(col("raw").asc())
          .columns(["raw", "canonical", "taxonomy_version"]),
      );
      expect(rows.objects()).toEqual([
        { raw: "side flip", canonical: "side flip", taxonomy_version: 2 },
        { raw: "sideflip", canonical: "side flip", taxonomy_version: 2 },
      ]);
      expect(await stack.db.count("label_candidates", col("name").lower().eq("sideflip"))).toBe(0);
      expect(await stack.db.count("synonym_candidates", col("name").lower().eq("sideflip"))).toBe(0);
    });

    test("merging a canonical remaps every raw that resolved to it", async () => {
      // The previous merge test already bumped the version to 2, so this
      // merge lands at version 3.
      const result = await admin.post("//api/admin/merges", { name: "cork", same_as: "gainer" }, { headers: originHeaders() });
      expect(result.status).toBe(200);
      expect(result.body).toEqual({
        merged: true,
        name: "cork",
        canonical: "gainer",
        taxonomy_version: 3,
        remapped: 2,
        synonyms_dropped: 0,
        candidates_dropped: 0,
      });
      const rows = await stack.db.query(
        Query.table("label_taxonomy")
          .whole()
          .filter(col("taxonomy_version").eq(3))
          .orderBy(col("raw").asc())
          .columns(["raw", "canonical"]),
      );
      expect(rows.objects()).toEqual([
        { raw: "cork", canonical: "gainer" },
        { raw: "corkscrew", canonical: "gainer" },
      ]);
    });
  });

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
        (await stack.anonymous().post("//api/admin/label-candidates/promote", { name: "frontflip" }, { headers: originHeaders() }))
          .status,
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
        taxonomy_version: expect.any(Number),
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
        taxonomy_version: (standalone.body.taxonomy_version as number) + 1,
        candidates_dropped: 1,
        synonyms_dropped: 1,
      });
      expect(await stack.db.count("label_candidates", col("name").lower().eq("frontflip"))).toBe(0);
      expect(await stack.db.count("label_candidates", col("name").lower().eq("front flip"))).toBe(0);
      expect(await stack.db.count("synonym_candidates", col("name").lower().eq("front flip"))).toBe(0);
    });
  });

  describe("Pose Studio: engine poses, eval clips, and labels export", () => {
    test("GET /api/admin/sources/:id/pose?engine= streams alternate engine blob and rejects unknown/overlong engines", async () => {
      const { sourceId } = await setupSource({});
      const engineBlob = new Uint8Array([0x1f, 0x8b, 0x08, 0x00, 0x01, 0x02, 0x03]);
      const engineKey = `poses/${sourceId}/rtmpose-s+cal.tkp1.gz`;
      stack.upstream.r2.put(engineKey, Buffer.from(engineBlob));
      await stack.db.insert(
        Insert.into("source_poses")
          .set("source_id", sourceId)
          .set("engine", "rtmpose-s+cal")
          .set("r2_key", engineKey)
          .set("sha256", "c".repeat(64))
          .set("frame_count", 100)
          .set("sample_rate", 10.0),
      );

      const ok = await fetch(
        `${stack.anonymous().origin}/api/admin/sources/${sourceId}/pose?engine=rtmpose-s%2Bcal`,
        { headers: { Cookie: `${ADMIN_COOKIE}=${adminToken}` } },
      );
      expect(ok.status).toBe(200);
      expect(ok.headers.get("content-type")).toBe("application/gzip");
      expect(new Uint8Array(await ok.arrayBuffer())).toEqual(engineBlob);

      const unknown = await admin.get(`//api/admin/sources/${sourceId}/pose?engine=nope`);
      expect(unknown.status).toBe(404);

      const tooLong = await admin.get(`//api/admin/sources/${sourceId}/pose?engine=${"a".repeat(65)}`);
      expect(tooLong.status).toBe(422);

      // Invalid format is rejected with 422 VALIDATION_ERROR.
      const badFormat = await admin.get(`//api/admin/sources/${sourceId}/pose?engine=rtmpose-s%2Bcal&format=bogus`);
      expect(badFormat.status).toBe(422);
      expect(badFormat.json).toEqual({
        error: { code: "VALIDATION_ERROR", message: "format must be 'tkp1' or 'people'", details: { field: "format" } },
      });

      // Explicit format=tkp1 streams the .tkp1.gz bytes.
      const tkp1Res = await fetch(
        `${stack.anonymous().origin}/api/admin/sources/${sourceId}/pose?engine=rtmpose-s%2Bcal&format=tkp1`,
        { headers: { Cookie: `${ADMIN_COOKIE}=${adminToken}` } },
      );
      expect(tkp1Res.status).toBe(200);
      expect(new Uint8Array(await tkp1Res.arrayBuffer())).toEqual(engineBlob);

      // Missing multi-person sidecar returns 404 NOT_FOUND (not 422 BLOB_MISSING).
      const missingPeople = await admin.get(`//api/admin/sources/${sourceId}/pose?engine=rtmpose-s%2Bcal&format=people`);
      expect(missingPeople.status).toBe(404);

      // Present multi-person sidecar streams exact bytes with application/gzip, nosniff, and no-store.
      const peopleBlob = new Uint8Array([0x1f, 0x8b, 0x08, 0x00, 0x09, 0x08, 0x07]);
      const peopleKey = `poses/${sourceId}/rtmpose-s+cal.people.jsonl.gz`;
      stack.upstream.r2.put(peopleKey, Buffer.from(peopleBlob));
      const peopleRes = await fetch(
        `${stack.anonymous().origin}/api/admin/sources/${sourceId}/pose?engine=rtmpose-s%2Bcal&format=people`,
        { headers: { Cookie: `${ADMIN_COOKIE}=${adminToken}` } },
      );
      expect(peopleRes.status).toBe(200);
      expect(peopleRes.headers.get("content-type")).toBe("application/gzip");
      expect(peopleRes.headers.get("x-content-type-options")).toBe("nosniff");
      expect(peopleRes.headers.get("cache-control")).toBe("no-store");
      expect(new Uint8Array(await peopleRes.arrayBuffer())).toEqual(peopleBlob);
    });

    test("PUT /api/admin/sources/:id/eval-clips validates, saves, surfaces in GET /api/admin/sources, and exports via GET /api/admin/labels-export", async () => {
      const { sourceId } = await setupSource({ holdout: true });

      // Anonymous is rejected.
      const anon = await stack.anonymous().put(
        `//api/admin/sources/${sourceId}/eval-clips`,
        { eval_clips: [] },
        { headers: originHeaders() },
      );
      expect(anon.status).toBe(401);

      // Partial metadata (label_name without eval_group) is rejected with 422.
      const partialMeta = await admin.put(
        `//api/admin/sources/${sourceId}/eval-clips`,
        { eval_clips: [], label_name: "IMG_9999.MOV" },
        { headers: originHeaders() },
      );
      expect(partialMeta.status).toBe(422);

      // Out-of-bounds end_frame (> frame_count = 100) is rejected with 422.
      const oob = await admin.put(
        `//api/admin/sources/${sourceId}/eval-clips`,
        { eval_clips: [{ start_frame: 10, end_frame: 101, names: ["cork"], status: "draft" }] },
        { headers: originHeaders() },
      );
      expect(oob.status).toBe(422);

      // Valid save with one confirmed and one draft clip + eval metadata.
      const saved = await admin.put(
        `//api/admin/sources/${sourceId}/eval-clips`,
        {
          label_name: "IMG_9999.MOV",
          eval_group: "camera-roll",
          eval_clips: [
            { start_frame: 10, end_frame: 25, names: ["cork"], status: "confirmed" },
            { start_frame: 40, end_frame: 60, names: ["gainer"], status: "draft" },
          ],
        },
        { headers: originHeaders() },
      );
      expect(saved.status).toBe(200);
      expect((saved.body.eval_clips as unknown[]).length).toBe(2);

      // GET /api/admin/sources exposes label_name, eval_group, and eval_clips.
      const listed = await admin.get("//api/admin/sources?holdout=true");
      expect(listed.status).toBe(200);
      const row = (listed.body.sources as Record<string, unknown>[]).find((s) => s.id === sourceId)!;
      expect(row.label_name).toBe("IMG_9999.MOV");
      expect(row.eval_group).toBe("camera-roll");
      expect((row.eval_clips as unknown[]).length).toBe(2);

      // GET /api/admin/labels-export excludes drafts by default, includes them with include_drafts=true.
      const confirmedOnly = await admin.get("//api/admin/labels-export");
      expect(confirmedOnly.status).toBe(200);
      const confirmedClip = (confirmedOnly.body.clips as { video: string; group: string; tricks: unknown[] }[]).find(
        (c) => c.video === "IMG_9999.MOV",
      )!;
      expect(confirmedClip).toEqual({
        video: "IMG_9999.MOV",
        group: "camera-roll",
        tricks: [{ window: [1, 2.5], names: ["cork"] }],
      });

      const withDrafts = await admin.get("//api/admin/labels-export?include_drafts=true");
      expect(withDrafts.status).toBe(200);
      const draftClip = (withDrafts.body.clips as { video: string; group: string; tricks: unknown[] }[]).find(
        (c) => c.video === "IMG_9999.MOV",
      )!;
      expect(draftClip).toEqual({
        video: "IMG_9999.MOV",
        group: "camera-roll",
        tricks: [
          { window: [1, 2.5], names: ["cork"] },
          { window: [4, 6], names: ["gainer"], draft: true },
        ],
      });

      // Invalid include_drafts query param returns 422.
      const badExport = await admin.get("//api/admin/labels-export?include_drafts=maybe");
      expect(badExport.status).toBe(422);
    });
  });
});
