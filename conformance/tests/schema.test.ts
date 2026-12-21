import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { DbError, ErrorCode, Insert, Query, Uuid, col, float } from "@hoie/database-client";
import { startStack, type Stack } from "../harness/stack";

const LIVE_TABLES = [
  "admin_sessions",
  "clips",
  "consents",
  "data_quarantine",
  "eval_draft_clips",
  "label_candidates",
  "label_taxonomy",
  "labels",
  "model_training_source_pages",
  "model_training_sources",
  "models",
  "reports",
  "sessions",
  "source_attribution",
  "source_eval_meta",
  "source_poses",
  "sources",
  "synonym_candidates",
  "users",
];

const expectDbError = async (work: Promise<unknown>, code: ErrorCode, constraint?: string): Promise<void> => {
  try {
    await work;
  } catch (error) {
    expect(error).toBeInstanceOf(DbError);
    const dbError = error as DbError;
    expect(dbError.code).toBe(code);
    if (constraint !== undefined) expect(dbError.constraint).toBe(constraint);
    return;
  }
  throw new Error(`expected DbError(${code}${constraint ? `, ${constraint}` : ""}), but succeeded`);
};

describe("schema", () => {
  let stack: Stack;
  let clipUuid: Uuid;

  beforeAll(async () => {
    stack = await startStack({});
    // One source + clip so the label CHECK and UNIQUE tests have a real parent
    // row: a dangling clip_id would fail the foreign key instead.
    await stack.db.insert(
      Insert.into("sources")
        .set("id", "e".repeat(64))
        .set("source_key_hash", "0".repeat(64))
        .set("frame_count", 100)
        .set("sample_rate", float(10))
        .set("keypoint_format", "tkp1")
        .set("r2_key", "poses/schema.tkp1.gz")
        .onConflictDoNothing(),
    );
    const inserted = await stack.db.insert(
      Insert.into("clips")
        .set("source_id", "e".repeat(64))
        .set("start_frame", 0)
        .set("end_frame", 10)
        .returning(["id"]),
    );
    clipUuid = inserted.one().get("id") as Uuid;
  });
  afterAll(() => stack?.stop());

  test("all 19 live tables exist", async () => {
    const tables = await stack.db.client.describe();
    expect(tables.map((t) => t.name).sort()).toEqual(LIVE_TABLES);
  });

  test("the v1 taxonomy seed rows exist", async () => {
    const rows = await stack.db.query(
      Query.table("label_taxonomy")
        .filter(col("taxonomy_version").eq(1))
        .orderBy(col("raw").asc())
        .columns(["raw", "canonical", "taxonomy_version"]),
    );
    expect(rows.objects()).toEqual([
      { raw: "cartfull", canonical: "cartfull", taxonomy_version: 1 },
      { raw: "cork", canonical: "cork", taxonomy_version: 1 },
      { raw: "corkscrew", canonical: "cork", taxonomy_version: 1 },
      { raw: "gainer", canonical: "gainer", taxonomy_version: 1 },
      { raw: "hook", canonical: "hook", taxonomy_version: 1 },
      { raw: "scoot", canonical: "scoot", taxonomy_version: 1 },
    ]);
  });

  test("labels reject a trick_name with surrounding whitespace (trim check)", async () => {
    await expectDbError(
      stack.db.insert(
        Insert.into("labels")
          .set("clip_id", clipUuid)
          .set("trick_name", " cork ")
          .set("origin", "typed")
          .set("taxonomy_version", 1),
      ),
      ErrorCode.CheckViolation,
      "labels_trick_name_check",
    );
  });

  test("labels reject an empty trick_name", async () => {
    await expectDbError(
      stack.db.insert(
        Insert.into("labels")
          .set("clip_id", clipUuid)
          .set("trick_name", "")
          .set("origin", "typed")
          .set("taxonomy_version", 1),
      ),
      ErrorCode.CheckViolation,
      "labels_trick_name_check",
    );
  });

  test("sources reject a non-hex id", async () => {
    await expectDbError(
      stack.db.insert(
        Insert.into("sources")
          .set("id", "not-hex")
          .set("source_key_hash", "0".repeat(64))
          .set("frame_count", 10)
          .set("sample_rate", float(10))
          .set("keypoint_format", "tkp1")
          .set("r2_key", "poses/not-hex.tkp1.gz"),
      ),
      ErrorCode.CheckViolation,
      "sources_id_hex",
    );
  });

  test("clips reject end_frame <= start_frame", async () => {
    await expectDbError(
      stack.db.insert(
        Insert.into("clips")
          .set("source_id", "e".repeat(64))
          .set("start_frame", 10)
          .set("end_frame", 10),
      ),
      ErrorCode.CheckViolation,
      "clips_frame_order",
    );
  });

  test("labels enforce case-insensitive uniqueness per clip", async () => {
    await stack.db.insert(
      Insert.into("labels")
        .set("clip_id", clipUuid)
        .set("trick_name", "cork")
        .set("origin", "typed")
        .set("taxonomy_version", 1),
    );
    await expectDbError(
      stack.db.insert(
        Insert.into("labels")
          .set("clip_id", clipUuid)
          .set("trick_name", "CORK")
          .set("origin", "typed")
          .set("taxonomy_version", 1),
      ),
      ErrorCode.UniqueViolation,
      "labels_clip_trick_uniq",
    );
  });

  test("labels enforce foreign key to clips", async () => {
    await expectDbError(
      stack.db.insert(
        Insert.into("labels")
          .set("clip_id", Uuid.parse(crypto.randomUUID()))
          .set("trick_name", "gainer")
          .set("origin", "typed")
          .set("taxonomy_version", 1),
      ),
      ErrorCode.ForeignKeyViolation,
      "labels_clip_id_fkey",
    );
  });
});
