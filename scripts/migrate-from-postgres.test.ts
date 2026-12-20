// Unit and DB-backed tests for the PostgreSQL → hoie-database migration
// helpers. Unit tests need no database; DB-backed copy/idempotency tests run
// inside a rolled-back transaction when TEST_DATABASE_URL is set.

import { Client, KeyRange, Query, Timestamp, Uuid } from "@hoie/database-client";
import { afterAll, describe, expect, test } from "bun:test";
import { TEST_DATABASE_URL, inRollback } from "../db/testing";
import {
  LIVE_TABLES,
  type PgQuerySource,
  migrateFromPostgres,
  toBool,
  toBytes,
  toFloat,
  toInt,
  toOptionalInt,
  toOptionalTimestamp,
  toTextArray,
  toTimestamp,
  toUuid,
  unwrapModelJson,
  verifyRowCounts,
} from "./migrate-from-postgres";

const describeDb = TEST_DATABASE_URL ? describe : describe.skip;
const sharedDb = TEST_DATABASE_URL ? Client.lazy(TEST_DATABASE_URL) : (null as unknown as Client);
afterAll(() => {
  sharedDb?.close();
});

describe("LIVE_TABLES", () => {
  test("lists all 16 live tables in topological FK order and omits dropped segment tables", () => {
    expect(LIVE_TABLES).toHaveLength(16);
    expect(LIVE_TABLES).not.toContain("training_segments");
    expect(LIVE_TABLES).not.toContain("training_segment_labels");
    expect(LIVE_TABLES).not.toContain("segment_sources");
    // Parents precede children.
    expect(LIVE_TABLES.indexOf("users")).toBeLessThan(LIVE_TABLES.indexOf("sessions"));
    expect(LIVE_TABLES.indexOf("users")).toBeLessThan(LIVE_TABLES.indexOf("consents"));
    expect(LIVE_TABLES.indexOf("users")).toBeLessThan(LIVE_TABLES.indexOf("reports"));
    expect(LIVE_TABLES.indexOf("sources")).toBeLessThan(LIVE_TABLES.indexOf("source_attribution"));
    expect(LIVE_TABLES.indexOf("users")).toBeLessThan(LIVE_TABLES.indexOf("source_attribution"));
    expect(LIVE_TABLES.indexOf("sources")).toBeLessThan(LIVE_TABLES.indexOf("clips"));
    expect(LIVE_TABLES.indexOf("clips")).toBeLessThan(LIVE_TABLES.indexOf("labels"));
    expect(LIVE_TABLES.indexOf("models")).toBeLessThan(LIVE_TABLES.indexOf("model_training_sources"));
    expect(LIVE_TABLES.indexOf("sources")).toBeLessThan(LIVE_TABLES.indexOf("model_training_sources"));
    expect(LIVE_TABLES.indexOf("sources")).toBeLessThan(LIVE_TABLES.indexOf("model_training_source_pages"));
    expect(LIVE_TABLES.indexOf("sources")).toBeLessThan(LIVE_TABLES.indexOf("data_quarantine"));
  });
});

describe("unwrapModelJson", () => {
  test("returns null for null or undefined", () => {
    expect(unwrapModelJson(null)).toBeNull();
    expect(unwrapModelJson(undefined)).toBeNull();
  });

  test("passes plain objects and arrays through unchanged", () => {
    const obj = { keypoints: 17, nested: { a: [1, 2] } };
    expect(unwrapModelJson(obj)).toEqual(obj);
    expect(unwrapModelJson([1, "two"])).toEqual([1, "two"]);
  });

  test("unwraps JSON stored as a JSON string (single-level double-encoding)", () => {
    expect(unwrapModelJson('{"keypoints":17,"fps":10}')).toEqual({ keypoints: 17, fps: 10 });
    expect(unwrapModelJson("{}")).toEqual({});
    expect(unwrapModelJson("null")).toBeNull();
  });

  test("unwraps nested string-encoded JSON (raw jsonb text of a jsonb string)", () => {
    const doubleEncoded = JSON.stringify(JSON.stringify({ cork: { precision: 0.9, recall: 0.85 } }));
    expect(unwrapModelJson(doubleEncoded)).toEqual({ cork: { precision: 0.9, recall: 0.85 } });
  });

  test("preserves non-JSON plain strings without throwing", () => {
    expect(unwrapModelJson("plain-label")).toBe("plain-label");
  });
});

describe("toTimestamp / toOptionalTimestamp", () => {
  test("preserves full microsecond precision from RFC 3339 and Postgres UTC strings", () => {
    const ts = toTimestamp("2026-03-05T10:20:30.123456Z");
    expect(ts).toBeInstanceOf(Timestamp);
    expect(ts.toISOString()).toBe("2026-03-05T10:20:30.123456Z");

    const withOffset = toTimestamp("2026-03-05 12:20:30.000789+02:00");
    expect(withOffset.toISOString()).toBe("2026-03-05T10:20:30.000789Z");

    const shortFrac = toTimestamp("2026-03-05T10:20:30.5Z");
    expect(shortFrac.toISOString()).toBe("2026-03-05T10:20:30.500000Z");
  });

  test("accepts Date, Timestamp, and bigint microseconds", () => {
    const date = new Date("2026-10-01T00:00:00.123Z");
    expect(toTimestamp(date).toISOString()).toBe("2026-10-01T00:00:00.123000Z");

    const existing = new Timestamp(1_700_000_000_654_321n);
    expect(toTimestamp(existing)).toBe(existing);
    expect(toTimestamp(1_700_000_000_654_321n).equals(existing)).toBe(true);
  });

  test("toOptionalTimestamp returns null for null/undefined and rejects invalid strings", () => {
    expect(toOptionalTimestamp(null)).toBeNull();
    expect(toOptionalTimestamp(undefined)).toBeNull();
    expect(() => toTimestamp("not-a-timestamp")).toThrow();
  });
});

describe("toBytes", () => {
  test("converts Uint8Array, Buffer, Postgres \\x hex strings, and null", () => {
    expect(toBytes(null)).toBeNull();
    expect(toBytes(undefined)).toBeNull();
    expect(toBytes(new Uint8Array([0xde, 0xad, 0xbe, 0xef]))).toEqual(new Uint8Array([0xde, 0xad, 0xbe, 0xef]));
    expect(toBytes(Buffer.from([1, 2, 3]))).toEqual(new Uint8Array([1, 2, 3]));
    expect(toBytes("\\xdeadbeef")).toEqual(new Uint8Array([0xde, 0xad, 0xbe, 0xef]));
    expect(toBytes("\\x")).toEqual(new Uint8Array([]));
  });

  test("rejects malformed hex strings", () => {
    expect(() => toBytes("deadbeef")).toThrow();
    expect(() => toBytes("\\xabc")).toThrow();
    expect(() => toBytes("\\xzzzz")).toThrow();
  });
});

describe("toTextArray", () => {
  test("converts JS arrays, null/undefined, and Postgres text array literals", () => {
    expect(toTextArray(null)).toBeEmpty();
    expect(toTextArray(undefined)).toBeEmpty();
    expect(toTextArray(["cork", "gainer"])).toEqual(["cork", "gainer"]);
    expect(toTextArray("{}")).toEqual([]);
    expect(toTextArray("{cork,gainer}")).toEqual(["cork", "gainer"]);
    expect(toTextArray('{"cork","raiz flip","a\\"b\\\\c"}')).toEqual(["cork", "raiz flip", 'a"b\\c']);
  });

  test("rejects malformed array literals", () => {
    expect(() => toTextArray("not-an-array")).toThrow();
    expect(() => toTextArray('{"unterminated}')).toThrow();
  });
});

describe("scalar conversion helpers", () => {
  test("toUuid, toInt, toOptionalInt, toFloat, toBool", () => {
    const id = "123e4567-e89b-42d3-a456-426614174000";
    expect(toUuid(id).toString()).toBe(id);
    expect(toUuid(Uuid.parse(id)).toString()).toBe(id);

    expect(toInt(42)).toBe(42n);
    expect(toInt("9007199254740993")).toBe(9007199254740993n);
    expect(toInt(100n)).toBe(100n);
    expect(toOptionalInt(null)).toBeNull();
    expect(toOptionalInt("123")).toBe(123n);
    expect(() => toInt(1.5)).toThrow();

    expect(toFloat(10).value).toBe(10);
    expect(toFloat("29.97").value).toBeCloseTo(29.97);
    expect(() => toFloat("nope")).toThrow();

    expect(toBool(true)).toBe(true);
    expect(toBool(false)).toBe(false);
    expect(toBool("t")).toBe(true);
    expect(toBool("f")).toBe(false);
  });
});

describe("verifyRowCounts", () => {
  test("passes when every table matches exactly", () => {
    const counts = Object.fromEntries(LIVE_TABLES.map((t, i) => [t, i * 3]));
    const result = verifyRowCounts(counts, { ...counts });
    expect(result.ok).toBe(true);
    expect(result.mismatches).toEqual([]);
    expect(result.results).toHaveLength(LIVE_TABLES.length);
  });

  test("reports every mismatched or missing table", () => {
    const source = { users: 10, sources: 5, clips: 20 };
    const target = { users: 10, sources: 4 };
    const result = verifyRowCounts(source, target, ["users", "sources", "clips"]);
    expect(result.ok).toBe(false);
    expect(result.mismatches).toEqual([
      { table: "sources", source: 5, target: 4, match: false },
      { table: "clips", source: 20, target: -1, match: false },
    ]);
  });
});

describeDb("migrateFromPostgres against hoie-database", () => {
  test("copies all 16 live tables, unwraps double-encoded model JSON, generates candidate UUIDs, and is idempotent", async () =>
    inRollback(sharedDb, async (tx) => {
      const ts = "2026-10-15T12:34:56.789123Z";
      const sourceId = "a".repeat(64);
      const digest = "b".repeat(64);
      const keyHash = "c".repeat(64);
      const tokenHash = "d".repeat(64);
      const accountHash = "e".repeat(64);
      const clipId = "11111111-1111-4111-8111-111111111111";
      const labelId = "22222222-2222-4222-8222-222222222222";
      const modelId = "33333333-3333-4333-8333-333333333333";

      const pgData: Record<string, Record<string, unknown>[]> = {
        users: [
          {
            id: "user-mig-1",
            reputation: 1,
            is_blocked: false,
            created_at: ts,
            updated_at: ts,
            apple_refresh_token: new Uint8Array([1, 2, 3, 4]),
            last_active_at: ts,
          },
        ],
        sessions: [
          {
            id: "44444444-4444-4444-8444-444444444444",
            user_id: "user-mig-1",
            token_hash: tokenHash,
            created_at: ts,
            last_used_at: ts,
            expires_at: "2027-01-01T00:00:00.000000Z",
          },
        ],
        consents: [{ user_id: "user-mig-1", disclosure_version: 1, agreed_at: ts }],
        sources: [
          {
            id: sourceId,
            frame_count: 300,
            sample_rate: 30,
            keypoint_format: "tkp1",
            r2_key: `poses/${sourceId}.tkp1.gz`,
            sha256: digest,
            created_at: ts,
            updated_at: ts,
            source_key_hash: keyHash,
            holdout: true,
            ingested_at: ts,
          },
        ],
        source_attribution: [{ source_id: sourceId, user_id: "user-mig-1", attributed_at: ts }],
        clips: [
          {
            id: clipId,
            source_id: sourceId,
            start_frame: 10,
            end_frame: 50,
            auto_detected: true,
            created_at: ts,
            updated_at: ts,
            proposal_model_version: "trick-v1.0",
            suggested_names: ["cork", "gainer"],
            suggestions_withheld: false,
          },
        ],
        labels: [
          {
            id: labelId,
            clip_id: clipId,
            trick_name: "Cork",
            taxonomy_version: 1,
            created_at: ts,
            updated_at: ts,
            origin: "model",
          },
        ],
        label_taxonomy: [
          { id: "55555555-5555-4555-8555-555555555501", raw: "cork", canonical: "cork", taxonomy_version: 1, first_seen: ts },
          { id: "55555555-5555-4555-8555-555555555502", raw: "corkscrew", canonical: "cork", taxonomy_version: 1, first_seen: ts },
          { id: "55555555-5555-4555-8555-555555555503", raw: "gainer", canonical: "gainer", taxonomy_version: 1, first_seen: ts },
          { id: "55555555-5555-4555-8555-555555555504", raw: "cartfull", canonical: "cartfull", taxonomy_version: 1, first_seen: ts },
          { id: "55555555-5555-4555-8555-555555555505", raw: "hook", canonical: "hook", taxonomy_version: 1, first_seen: ts },
          { id: "55555555-5555-4555-8555-555555555506", raw: "scoot", canonical: "scoot", taxonomy_version: 1, first_seen: ts },
          { id: "55555555-5555-4555-8555-555555555507", raw: "raiz", canonical: "raiz", taxonomy_version: 2, first_seen: ts },
        ],
        label_candidates: [{ name: "aerial", account_hash: accountHash, submitted_at: ts }],
        synonym_candidates: [{ name: "screw", same_as: "cork", account_hash: accountHash, submitted_at: ts }],
        models: [
          {
            id: modelId,
            version: "trick-v1.0",
            model_type: "trick-detection",
            taxonomy_version: 1,
            r2_key: "models/trick-v1.0.zip",
            sha256: digest,
            byte_size: "1234567",
            min_client_version: "1.0.0",
            // Simulate double-encoded JSON strings from Postgres.
            input_desc: '{"keypoints":17}',
            output_desc: JSON.stringify('{"classes":["cork"]}'),
            holdout_report_r2_key: null,
            training_run_id: "run-1",
            val_metrics: '{"f1":0.92}',
            promoted_at: ts,
            created_at: ts,
            name_metrics: '{"cork":{"precision":0.95}}',
          },
        ],
        model_training_sources: [{ model_version: "trick-v1.0", source_id: sourceId }],
        model_training_source_pages: [
          { model_version: "trick-v1.0", model_sha256: digest, source_id: sourceId, staged_at: ts },
        ],
        data_quarantine: [
          {
            id: "66666666-6666-4666-8666-666666666666",
            source_id: sourceId,
            reason: "regression",
            metrics: { drop: 0.1 },
            quarantined_at: ts,
            resolved_at: null,
            resolution: null,
          },
        ],
        reports: [
          {
            id: "77777777-7777-4777-8777-777777777777",
            reporter_user_id: "user-mig-1",
            target_type: "clip",
            target_id: clipId,
            reason: "wrong trick",
            status: "open",
            created_at: ts,
          },
        ],
        admin_sessions: [
          {
            id: "88888888-8888-4888-8888-888888888888",
            token_hash: tokenHash,
            auth_sub: "sub-1",
            auth_sid: "sid-1",
            username: "admin",
            role: "admin",
            refresh_token: null,
            recheck_at: ts,
            verified_at: ts,
            created_at: ts,
            expires_at: "2027-01-01T00:00:00.000000Z",
          },
        ],
      };

      const fakePg: PgQuerySource = {
        async unsafe(sql: string) {
          const countMatch = /^SELECT count\(\*\)::bigint AS n FROM (\w+)$/.exec(sql);
          if (countMatch) {
            const table = countMatch[1]!;
            return [{ n: String((pgData[table] ?? []).length) }];
          }
          const fromMatch = / FROM (\w+)$/.exec(sql);
          if (fromMatch) {
            return pgData[fromMatch[1]!] ?? [];
          }
          throw new Error(`unexpected SQL in test: ${sql}`);
        },
      };

      const silent = { out: () => {}, err: () => {} };
      const first = await migrateFromPostgres(fakePg, tx, silent);
      expect(first.ok).toBe(true);
      expect(first.mismatches).toEqual([]);

      // Verify model JSON fields were un-double-encoded into native JSON objects.
      const model = await tx.queryOne(
        Query.table("models")
          .index("models_version_key", KeyRange.eq(["trick-v1.0"]))
          .columns(["input_desc", "output_desc", "val_metrics", "name_metrics", "byte_size"]),
      );
      expect(model.toObject()).toEqual({
        input_desc: { keypoints: 17 },
        output_desc: { classes: ["cork"] },
        val_metrics: { f1: 0.92 },
        name_metrics: { cork: { precision: 0.95 } },
        byte_size: 1234567,
      });

      // Verify candidate UUIDs were generated and timestamp precision was preserved.
      const candidate = await tx.queryOne(
        Query.table("label_candidates")
          .index("label_candidates_name_account_uniq", KeyRange.eq(["aerial"]))
          .columns(["id", "name", "submitted_at"]),
      );
      expect(candidate.get("id")).toBeInstanceOf(Uuid);
      expect(candidate.get("name")).toBe("aerial");
      expect((candidate.get("submitted_at") as Timestamp).toISOString()).toBe(ts);

      // Re-running is completely idempotent and passes verification again.
      const second = await migrateFromPostgres(fakePg, tx, silent);
      expect(second.ok).toBe(true);
      expect(second.mismatches).toEqual([]);
    }));
});
