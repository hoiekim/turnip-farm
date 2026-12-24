// Checks a migrated hoie-database instance against the declarative schema in
// src/server/src/schema.rs (BACKEND_DESIGN.md §3). Runs only when
// TEST_DATABASE_URL is set; see db/testing.ts.

import {
  Client,
  DbError,
  Delete,
  ErrorCode,
  Insert,
  KeyRange,
  type OnDelete,
  PRIMARY,
  Query,
  type Transaction,
  Update,
  Uuid,
  col,
  count,
  days,
  float,
  now,
} from "@hoie/database-client";
import { afterAll, describe, expect, test } from "bun:test";
import { TEST_DATABASE_URL, inRollback } from "./testing";

const SOURCE_ID = "a".repeat(64);
const DIGEST = "b".repeat(64);
const KEY_HASH = "d".repeat(64);
const ACCOUNT_HASH = "e".repeat(64);

let savepointSeq = 0;

describe.skipIf(!TEST_DATABASE_URL)("schema (BACKEND_DESIGN.md §3)", () => {
  const db = TEST_DATABASE_URL ? Client.lazy(TEST_DATABASE_URL) : (null as unknown as Client);
  afterAll(() => db?.close());

  // Runs one statement under a savepoint and returns the violated DbError code
  // and constraint name (undefined if it succeeded), leaving the enclosing
  // transaction usable.
  async function violation(
    tx: Transaction,
    statement: () => Promise<unknown>,
  ): Promise<{ code: ErrorCode; constraint: string | null } | undefined> {
    const sp = `schema_sp_${++savepointSeq}`;
    await tx.savepoint(sp);
    try {
      await statement();
      await tx.release(sp);
      return undefined;
    } catch (err) {
      await tx.rollbackTo(sp);
      await tx.release(sp);
      if (err instanceof DbError) {
        return { code: err.code, constraint: err.constraint };
      }
      throw err;
    }
  }

  // One source with one clip; returns the clip ID.
  async function insertClip(tx: Transaction): Promise<Uuid> {
    await tx.insert(
      Insert.into("sources")
        .set("id", SOURCE_ID)
        .set("source_key_hash", KEY_HASH)
        .set("frame_count", 600)
        .set("sample_rate", float(30))
        .set("r2_key", `poses/${SOURCE_ID}.tkp1.gz`),
    );
    const inserted = await tx.insert(
      Insert.into("clips")
        .set("source_id", SOURCE_ID)
        .set("start_frame", 120)
        .set("end_frame", 175)
        .returning(["id"]),
    );
    return inserted.one().get("id") as Uuid;
  }

  async function rowCount(tx: Transaction, query: Query): Promise<number> {
    return (await tx.queryOne(query.select("n", count()))).int("n");
  }

  test("has exactly the 19 live §3 tables (no dropped segment tables)", async () => {
    const tables = await db.describe();
    expect(tables.map((t) => t.name).sort()).toEqual([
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
    ]);
  });

  test("has the expected columns, primary keys, indexes, and foreign keys on all 19 tables", async () => {
    const tables = await db.describe();
    const byName = new Map(tables.map((t) => [t.name, t]));

    const expectedColumns: Record<string, string[]> = {
      users: ["id", "reputation", "is_blocked", "created_at", "updated_at", "apple_refresh_token", "last_active_at"],
      sessions: ["id", "user_id", "token_hash", "created_at", "last_used_at", "expires_at"],
      consents: ["user_id", "disclosure_version", "agreed_at"],
      sources: [
        "id",
        "frame_count",
        "sample_rate",
        "keypoint_format",
        "pose_engine",
        "r2_key",
        "sha256",
        "created_at",
        "updated_at",
        "source_key_hash",
        "holdout",
        "ingested_at",
      ],
      source_attribution: ["source_id", "user_id", "attributed_at"],
      clips: [
        "id",
        "source_id",
        "start_frame",
        "end_frame",
        "auto_detected",
        "created_at",
        "updated_at",
        "proposal_model_version",
        "suggested_names",
        "suggestions_withheld",
      ],
      labels: ["id", "clip_id", "trick_name", "taxonomy_version", "created_at", "updated_at", "origin"],
      label_taxonomy: ["id", "raw", "canonical", "taxonomy_version", "first_seen"],
      label_candidates: ["id", "name", "account_hash", "submitted_at"],
      synonym_candidates: ["id", "name", "same_as", "account_hash", "submitted_at"],
      models: [
        "id",
        "version",
        "model_type",
        "taxonomy_version",
        "r2_key",
        "sha256",
        "byte_size",
        "min_client_version",
        "input_desc",
        "output_desc",
        "holdout_report_r2_key",
        "training_run_id",
        "val_metrics",
        "promoted_at",
        "created_at",
        "name_metrics",
      ],
      model_training_sources: ["model_version", "source_id"],
      model_training_source_pages: ["model_version", "model_sha256", "source_id", "staged_at"],
      data_quarantine: ["id", "source_id", "reason", "metrics", "quarantined_at", "resolved_at", "resolution"],
      reports: ["id", "reporter_user_id", "target_type", "target_id", "reason", "status", "created_at"],
      admin_sessions: [
        "id",
        "token_hash",
        "auth_sub",
        "auth_sid",
        "username",
        "role",
        "refresh_token",
        "recheck_at",
        "verified_at",
        "created_at",
        "expires_at",
      ],
      source_poses: ["source_id", "engine", "r2_key", "sha256", "frame_count", "sample_rate", "created_at"],
      source_eval_meta: ["source_id", "label_name", "eval_group", "updated_at"],
      eval_draft_clips: ["id", "source_id", "start_frame", "end_frame", "names", "status", "updated_at"],
    };

    const expectedPks: Record<string, string[]> = {
      users: ["id"],
      sessions: ["id"],
      consents: ["user_id", "disclosure_version"],
      sources: ["id"],
      source_attribution: ["source_id"],
      clips: ["id"],
      labels: ["id"],
      label_taxonomy: ["id"],
      label_candidates: ["id"],
      synonym_candidates: ["id"],
      models: ["id"],
      model_training_sources: ["source_id", "model_version"],
      model_training_source_pages: ["model_version", "model_sha256", "source_id"],
      data_quarantine: ["id"],
      reports: ["id"],
      admin_sessions: ["id"],
      source_poses: ["source_id", "engine"],
      source_eval_meta: ["source_id"],
      eval_draft_clips: ["id"],
    };

    const expectedIndexes: Record<string, { name: string; unique: boolean }[]> = {
      users: [{ name: "users_last_active_at_idx", unique: false }],
      sessions: [
        { name: "sessions_expires_at_idx", unique: false },
        { name: "sessions_token_hash_key", unique: true },
        { name: "sessions_user_id_idx", unique: false },
      ],
      consents: [],
      sources: [{ name: "sources_created_id_idx", unique: false }],
      source_attribution: [
        { name: "source_attribution_attributed_at_idx", unique: false },
        { name: "source_attribution_user_id_idx", unique: false },
      ],
      clips: [{ name: "clips_source_id_idx", unique: false }],
      labels: [{ name: "labels_clip_trick_uniq", unique: true }],
      label_taxonomy: [
        { name: "label_taxonomy_lookup_idx", unique: false },
        { name: "label_taxonomy_raw_version_uniq", unique: true },
      ],
      label_candidates: [
        { name: "label_candidates_account_hash_idx", unique: false },
        { name: "label_candidates_name_account_uniq", unique: true },
        { name: "label_candidates_submitted_at_idx", unique: false },
      ],
      synonym_candidates: [
        { name: "synonym_candidates_account_hash_idx", unique: false },
        { name: "synonym_candidates_pair_account_uniq", unique: true },
        { name: "synonym_candidates_submitted_at_idx", unique: false },
      ],
      models: [
        { name: "models_promoted_at_idx", unique: false },
        { name: "models_version_key", unique: true },
      ],
      model_training_sources: [{ name: "model_training_sources_model_version_idx", unique: false }],
      model_training_source_pages: [{ name: "model_training_source_pages_staged_at_idx", unique: false }],
      data_quarantine: [
        { name: "data_quarantine_open_idx", unique: false },
        { name: "data_quarantine_open_uniq", unique: true },
      ],
      reports: [{ name: "reports_status_idx", unique: false }],
      admin_sessions: [
        { name: "admin_sessions_auth_sid_idx", unique: false },
        { name: "admin_sessions_auth_sub_idx", unique: false },
        { name: "admin_sessions_expires_at_idx", unique: false },
        { name: "admin_sessions_token_hash_key", unique: true },
      ],
      source_poses: [{ name: "source_poses_source_id_idx", unique: false }],
      source_eval_meta: [],
      eval_draft_clips: [{ name: "eval_draft_clips_source_id_idx", unique: false }],
    };

    const expectedForeignKeys: Record<
      string,
      { name: string; columns: string[]; refTable: string; refColumns: string[]; onDelete: OnDelete }[]
    > = {
      users: [],
      sessions: [
        { name: "sessions_user_id_fkey", columns: ["user_id"], refTable: "users", refColumns: ["id"], onDelete: "cascade" },
      ],
      consents: [
        { name: "consents_user_id_fkey", columns: ["user_id"], refTable: "users", refColumns: ["id"], onDelete: "cascade" },
      ],
      sources: [],
      source_attribution: [
        {
          name: "source_attribution_source_id_fkey",
          columns: ["source_id"],
          refTable: "sources",
          refColumns: ["id"],
          onDelete: "cascade",
        },
        {
          name: "source_attribution_user_id_fkey",
          columns: ["user_id"],
          refTable: "users",
          refColumns: ["id"],
          onDelete: "cascade",
        },
      ],
      clips: [
        { name: "clips_source_id_fkey", columns: ["source_id"], refTable: "sources", refColumns: ["id"], onDelete: "cascade" },
      ],
      labels: [
        { name: "labels_clip_id_fkey", columns: ["clip_id"], refTable: "clips", refColumns: ["id"], onDelete: "cascade" },
      ],
      label_taxonomy: [],
      label_candidates: [],
      synonym_candidates: [],
      models: [],
      model_training_sources: [
        {
          name: "model_training_sources_model_version_fkey",
          columns: ["model_version"],
          refTable: "models",
          refColumns: ["version"],
          onDelete: "restrict",
        },
        {
          name: "model_training_sources_source_id_fkey",
          columns: ["source_id"],
          refTable: "sources",
          refColumns: ["id"],
          onDelete: "cascade",
        },
      ],
      model_training_source_pages: [
        {
          name: "model_training_source_pages_source_id_fkey",
          columns: ["source_id"],
          refTable: "sources",
          refColumns: ["id"],
          onDelete: "cascade",
        },
      ],
      data_quarantine: [
        {
          name: "data_quarantine_source_id_fkey",
          columns: ["source_id"],
          refTable: "sources",
          refColumns: ["id"],
          onDelete: "cascade",
        },
      ],
      reports: [
        {
          name: "reports_reporter_user_id_fkey",
          columns: ["reporter_user_id"],
          refTable: "users",
          refColumns: ["id"],
          onDelete: "cascade",
        },
      ],
      admin_sessions: [],
      source_poses: [
        {
          name: "source_poses_source_id_fkey",
          columns: ["source_id"],
          refTable: "sources",
          refColumns: ["id"],
          onDelete: "cascade",
        },
      ],
      source_eval_meta: [
        {
          name: "source_eval_meta_source_id_fkey",
          columns: ["source_id"],
          refTable: "sources",
          refColumns: ["id"],
          onDelete: "cascade",
        },
      ],
      eval_draft_clips: [
        {
          name: "eval_draft_clips_source_id_fkey",
          columns: ["source_id"],
          refTable: "sources",
          refColumns: ["id"],
          onDelete: "cascade",
        },
      ],
    };

    for (const [tableName, cols] of Object.entries(expectedColumns)) {
      const table = byName.get(tableName);
      expect(table).toBeDefined();
      expect(table!.columns.map((c) => c.name)).toEqual(cols);
      expect(table!.primaryKey).toEqual(expectedPks[tableName]!);
      expect(
        table!.indexes
          .map((idx) => ({ name: idx.name, unique: idx.unique }))
          .sort((a, b) => a.name.localeCompare(b.name)),
      ).toEqual(expectedIndexes[tableName]!);
      expect(
        table!.foreignKeys
          .map((fk) => ({
            name: fk.name,
            columns: fk.columns,
            refTable: fk.refTable,
            refColumns: fk.refColumns,
            onDelete: fk.onDelete,
          }))
          .sort((a, b) => a.name.localeCompare(b.name)),
      ).toEqual(expectedForeignKeys[tableName]!);
    }

    // Contributions carry no account column (§1.2.17) and no removed segments_* columns.
    const sourceCols = byName.get("sources")!.columns.map((c) => c.name);
    expect(sourceCols).toContain("source_key_hash");
    expect(sourceCols).not.toContain("user_id");
    expect(sourceCols).not.toContain("segments_dirty_at");
    expect(sourceCols).not.toContain("segments_cut_at");
    expect(byName.get("data_quarantine")!.columns.map((c) => c.name)).not.toContain("user_id");
  });

  test("seeds all 6 taxonomy version 1 rows (§1.2.8)", async () => {
    const rows = await db.query(
      Query.table("label_taxonomy")
        .whole()
        .filter(col("taxonomy_version").eq(1))
        .columns(["raw", "canonical", "taxonomy_version"])
        .orderBy(col("raw").asc()),
    );
    expect(rows.rows.map((r) => [r.get("raw"), r.get("canonical"), r.int("taxonomy_version")])).toEqual([
      ["cartfull", "cartfull", 1],
      ["cork", "cork", 1],
      ["corkscrew", "cork", 1],
      ["gainer", "gainer", 1],
      ["hook", "hook", 1],
      ["scoot", "scoot", 1],
    ]);
  });

  test("sources: hex IDs, key hashes, frame_count, and digests, NULL digest until ingest", async () => {
    await inRollback(db, async (tx) => {
      await insertClip(tx);
      const insert = (id: string, sha256: string | null, keyHash = KEY_HASH, frameCount = 600) => () =>
        tx.insert(
          Insert.into("sources")
            .set("id", id)
            .set("source_key_hash", keyHash)
            .set("frame_count", frameCount)
            .set("sample_rate", float(10))
            .set("r2_key", "k")
            .set("sha256", sha256),
        );
      expect(await violation(tx, insert("A".repeat(64), null))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "sources_id_hex",
      });
      expect(await violation(tx, insert("c".repeat(63), null))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "sources_id_hex",
      });
      expect(await violation(tx, insert("c".repeat(64), null, KEY_HASH, 0))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "sources_frame_count_check",
      });
      expect(await violation(tx, insert("c".repeat(64), "B".repeat(64)))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "sources_sha_hex",
      });
      expect(await violation(tx, insert("c".repeat(64), null, "D".repeat(64)))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "sources_source_key_hash_hex",
      });
      expect(await violation(tx, insert(SOURCE_ID, null))).toEqual({
        code: ErrorCode.UniqueViolation,
        constraint: PRIMARY,
      });
      expect(await violation(tx, insert("c".repeat(64), DIGEST))).toBeUndefined();

      const source = await tx.queryOne(
        Query.table("sources")
          .key([SOURCE_ID])
          .columns(["sha256", "keypoint_format", "pose_engine", "holdout", "ingested_at"]),
      );
      expect(source.toObject()).toEqual({
        sha256: null,
        keypoint_format: "tkp1",
        pose_engine: "movenet-mp-lightning-384",
        holdout: false,
        ingested_at: null,
      });

      expect(
        await violation(tx, () =>
          tx.insert(
            Insert.into("sources")
              .set("id", "d".repeat(64))
              .set("frame_count", 10)
              .set("sample_rate", 10.0)
              .set("r2_key", `poses/${"d".repeat(64)}.tkp1.gz`)
              .set("source_key_hash", DIGEST)
              .set("pose_engine", "unknown-engine"),
          ),
        ),
      ).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "sources_pose_engine_check",
      });
    });
  });

  test("clips: windows, provenance checks, and source foreign key", async () => {
    await inRollback(db, async (tx) => {
      await insertClip(tx);
      const insert = (
        start: number,
        end: number,
        opts?: {
          sourceId?: string;
          proposalModelVersion?: string | null;
          suggestedNames?: string[];
          suggestionsWithheld?: boolean;
        },
      ) => () =>
        tx.insert(
          Insert.into("clips")
            .set("source_id", opts?.sourceId ?? SOURCE_ID)
            .set("start_frame", start)
            .set("end_frame", end)
            .set("proposal_model_version", opts?.proposalModelVersion ?? null)
            .set("suggested_names", opts?.suggestedNames ?? [])
            .set("suggestions_withheld", opts?.suggestionsWithheld ?? false),
        );
      expect(await violation(tx, insert(10, 10))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "clips_frame_order",
      });
      expect(await violation(tx, insert(-1, 10))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "clips_start_frame_check",
      });
      expect(await violation(tx, insert(0, 1, { sourceId: "c".repeat(64) }))).toEqual({
        code: ErrorCode.ForeignKeyViolation,
        constraint: "clips_source_id_fkey",
      });
      expect(await violation(tx, insert(0, 1, { suggestedNames: ["cork"] }))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "clips_suggestions_need_model",
      });
      expect(await violation(tx, insert(0, 1, { suggestionsWithheld: true }))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "clips_suggestions_need_model",
      });
      expect(await violation(tx, insert(0, 1, { proposalModelVersion: "trick-v1.0", suggestedNames: ["cork"] }))).toBeUndefined();
      expect(await violation(tx, insert(0, 1))).toBeUndefined();
    });
  });

  test("labels: case-insensitive uniqueness per clip, trimmed name, valid origin, clip FK", async () => {
    await inRollback(db, async (tx) => {
      const clipId = await insertClip(tx);
      const insert = (name: string, origin = "typed") => () =>
        tx.insert(
          Insert.into("labels")
            .set("clip_id", clipId)
            .set("trick_name", name)
            .set("taxonomy_version", 1)
            .set("origin", origin),
        );
      expect(await violation(tx, insert("Cork"))).toBeUndefined();
      expect(await violation(tx, insert("cork"))).toEqual({
        code: ErrorCode.UniqueViolation,
        constraint: "labels_clip_trick_uniq",
      });
      expect(await violation(tx, insert(" hook"))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "labels_trick_name_check",
      });
      expect(await violation(tx, insert(""))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "labels_trick_name_check",
      });
      expect(await violation(tx, insert("hook", "imported"))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "labels_origin_check",
      });
      expect(
        await violation(tx, () =>
          tx.insert(
            Insert.into("labels")
              .set("clip_id", Uuid.parse("00000000-0000-0000-0000-000000000000"))
              .set("trick_name", "gainer")
              .set("taxonomy_version", 1),
          ),
        ),
      ).toEqual({
        code: ErrorCode.ForeignKeyViolation,
        constraint: "labels_clip_id_fkey",
      });
      expect(await violation(tx, insert("hook", "vocabulary"))).toBeUndefined();

      const rows = await tx.query(
        Query.table("labels")
          .index("labels_clip_trick_uniq", KeyRange.eq([clipId]))
          .columns(["trick_name"])
          .orderBy(col("trick_name").asc()),
      );
      expect(rows.column("trick_name")).toEqual(["Cork", "hook"]);
    });
  });

  test("label_taxonomy, label_candidates, and synonym_candidates constraints", async () => {
    await inRollback(db, async (tx) => {
      expect(
        await violation(tx, () =>
          tx.insert(
            Insert.into("label_taxonomy").set("raw", "cork").set("canonical", "cork").set("taxonomy_version", 1),
          ),
        ),
      ).toEqual({
        code: ErrorCode.UniqueViolation,
        constraint: "label_taxonomy_raw_version_uniq",
      });

      const insertCandidate = (name: string, accountHash = ACCOUNT_HASH) => () =>
        tx.insert(Insert.into("label_candidates").set("name", name).set("account_hash", accountHash));
      expect(await violation(tx, insertCandidate(""))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "label_candidates_name_check",
      });
      expect(await violation(tx, insertCandidate(" raiz"))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "label_candidates_name_check",
      });
      expect(await violation(tx, insertCandidate("x".repeat(65)))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "label_candidates_name_check",
      });
      expect(await violation(tx, insertCandidate("raiz", "not-hex"))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "label_candidates_account_hash_hex",
      });
      expect(await violation(tx, insertCandidate("Raiz"))).toBeUndefined();
      expect(await violation(tx, insertCandidate("raiz"))).toEqual({
        code: ErrorCode.UniqueViolation,
        constraint: "label_candidates_name_account_uniq",
      });

      const insertSynonym = (name: string, sameAs: string, accountHash = ACCOUNT_HASH) => () =>
        tx.insert(
          Insert.into("synonym_candidates").set("name", name).set("same_as", sameAs).set("account_hash", accountHash),
        );
      expect(await violation(tx, insertSynonym("", "cork"))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "synonym_candidates_name_check",
      });
      expect(await violation(tx, insertSynonym("x".repeat(65), "cork"))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "synonym_candidates_name_check",
      });
      expect(await violation(tx, insertSynonym("screw", " cork"))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "synonym_candidates_same_as_check",
      });
      expect(await violation(tx, insertSynonym("screw", "x".repeat(65)))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "synonym_candidates_same_as_check",
      });
      expect(await violation(tx, insertSynonym("screw", "cork", "not-hex"))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "synonym_candidates_account_hash_hex",
      });
      expect(await violation(tx, insertSynonym("Screw", "Cork"))).toBeUndefined();
      expect(await violation(tx, insertSynonym("screw", "cork"))).toEqual({
        code: ErrorCode.UniqueViolation,
        constraint: "synonym_candidates_pair_account_uniq",
      });
    });
  });

  test("models: versions are unique and the artifact digest and model_type are checked", async () => {
    await inRollback(db, async (tx) => {
      const insert = (version: string, sha256: string, modelType = "trick-detection") => () =>
        tx.insert(
          Insert.into("models")
            .set("version", version)
            .set("model_type", modelType)
            .set("taxonomy_version", 1)
            .set("r2_key", "models/m.zip")
            .set("sha256", sha256),
        );
      expect(await violation(tx, insert("trick-v1.0", DIGEST))).toBeUndefined();
      expect(await violation(tx, insert("trick-v1.0", DIGEST))).toEqual({
        code: ErrorCode.UniqueViolation,
        constraint: "models_version_key",
      });
      expect(await violation(tx, insert("trick-v1.1", "z".repeat(64)))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "models_sha256_hex",
      });
      expect(await violation(tx, insert("trick-v1.1", DIGEST, "pose"))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "models_model_type_check",
      });

      const model = await tx.queryOne(
        Query.table("models")
          .index("models_version_key", KeyRange.eq(["trick-v1.0"]))
          .columns(["val_metrics", "name_metrics", "promoted_at"]),
      );
      expect(model.toObject()).toEqual({ val_metrics: {}, name_metrics: {}, promoted_at: null });
    });
  });

  test("data_quarantine: one open quarantine per source; resolution set with resolved_at (§1.2.4)", async () => {
    await inRollback(db, async (tx) => {
      await insertClip(tx);
      const quarantine = (sourceId = SOURCE_ID) => () =>
        tx.insert(Insert.into("data_quarantine").set("source_id", sourceId).set("reason", "regression"));
      expect(await violation(tx, quarantine("c".repeat(64)))).toEqual({
        code: ErrorCode.ForeignKeyViolation,
        constraint: "data_quarantine_source_id_fkey",
      });
      expect(await violation(tx, quarantine())).toBeUndefined();
      expect(await violation(tx, quarantine())).toEqual({
        code: ErrorCode.UniqueViolation,
        constraint: "data_quarantine_open_uniq",
      });

      const resolve = (resolvedAt: Date | null, resolution: string | null) => () =>
        tx.update(
          Update.table("data_quarantine")
            .index("data_quarantine_open_uniq", KeyRange.eq([SOURCE_ID]))
            .set("resolved_at", resolvedAt)
            .set("resolution", resolution),
        );
      expect(await violation(tx, resolve(null, "released"))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "quarantine_resolution_consistent",
      });
      expect(await violation(tx, resolve(new Date(), null))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "quarantine_resolution_consistent",
      });
      expect(await violation(tx, resolve(new Date(), "ignored"))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "data_quarantine_resolution_check",
      });
      expect(await violation(tx, resolve(new Date(), "released"))).toBeUndefined();

      // Once resolved, the source can be quarantined again.
      expect(await violation(tx, quarantine())).toBeUndefined();
    });
  });

  test("reports: target types, status, and reporter FK are constrained and new reports are open", async () => {
    await inRollback(db, async (tx) => {
      await tx.insert(Insert.into("users").set("id", "user-1"));
      const insert = (targetType: string, status?: string, reporter = "user-1") => () => {
        let q = Insert.into("reports")
          .set("reporter_user_id", reporter)
          .set("target_type", targetType)
          .set("target_id", "x")
          .set("reason", "wrong trick name");
        if (status !== undefined) q = q.set("status", status);
        return tx.insert(q);
      };
      expect(await violation(tx, insert("video"))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "reports_target_type_check",
      });
      expect(await violation(tx, insert("clip", "closed"))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "reports_status_check",
      });
      expect(await violation(tx, insert("clip", undefined, "missing-user"))).toEqual({
        code: ErrorCode.ForeignKeyViolation,
        constraint: "reports_reporter_user_id_fkey",
      });
      expect(await violation(tx, insert("clip"))).toBeUndefined();

      const report = await tx.queryOne(
        Query.table("reports")
          .index("reports_status_idx", KeyRange.eq(["open"]))
          .filter(col("reporter_user_id").eq("user-1"))
          .columns(["status"]),
      );
      expect(report.get("status")).toBe("open");
    });
  });

  test("sessions, consents, source_attribution, and admin_sessions constraints", async () => {
    await inRollback(db, async (tx) => {
      await tx.insert(Insert.into("users").set("id", "user-1"));
      const insertSession = (tokenHash: string, userId = "user-1") => () =>
        tx.insert(
          Insert.into("sessions")
            .set("user_id", userId)
            .set("token_hash", tokenHash)
            .set("expires_at", now().add(days(90))),
        );
      expect(await violation(tx, insertSession(KEY_HASH, "missing-user"))).toEqual({
        code: ErrorCode.ForeignKeyViolation,
        constraint: "sessions_user_id_fkey",
      });
      expect(await violation(tx, insertSession(KEY_HASH))).toBeUndefined();
      expect(await violation(tx, insertSession(KEY_HASH))).toEqual({
        code: ErrorCode.UniqueViolation,
        constraint: "sessions_token_hash_key",
      });
      expect(await violation(tx, insertSession("not-hex"))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "sessions_token_hash_hex",
      });

      const insertConsent = (version: number, userId = "user-1") => () =>
        tx.insert(Insert.into("consents").set("user_id", userId).set("disclosure_version", version));
      expect(await violation(tx, insertConsent(0))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "consents_disclosure_version_check",
      });
      expect(await violation(tx, insertConsent(1, "missing-user"))).toEqual({
        code: ErrorCode.ForeignKeyViolation,
        constraint: "consents_user_id_fkey",
      });
      expect(await violation(tx, insertConsent(1))).toBeUndefined();
      expect(await violation(tx, insertConsent(1))).toEqual({
        code: ErrorCode.UniqueViolation,
        constraint: PRIMARY,
      });

      await insertClip(tx);
      const insertAttr = (sourceId: string, userId: string) => () =>
        tx.insert(Insert.into("source_attribution").set("source_id", sourceId).set("user_id", userId));
      expect(await violation(tx, insertAttr("c".repeat(64), "user-1"))).toEqual({
        code: ErrorCode.ForeignKeyViolation,
        constraint: "source_attribution_source_id_fkey",
      });
      expect(await violation(tx, insertAttr(SOURCE_ID, "missing-user"))).toEqual({
        code: ErrorCode.ForeignKeyViolation,
        constraint: "source_attribution_user_id_fkey",
      });
      expect(await violation(tx, insertAttr(SOURCE_ID, "user-1"))).toBeUndefined();
      expect(await violation(tx, insertAttr(SOURCE_ID, "user-1"))).toEqual({
        code: ErrorCode.UniqueViolation,
        constraint: PRIMARY,
      });

      const insertAdmin = (tokenHash: string) => () =>
        tx.insert(
          Insert.into("admin_sessions")
            .set("token_hash", tokenHash)
            .set("auth_sub", "sub-1")
            .set("auth_sid", "sid-1")
            .set("username", "admin")
            .set("role", "admin")
            .set("recheck_at", now().add(days(1)))
            .set("expires_at", now().add(days(7))),
        );
      expect(await violation(tx, insertAdmin("not-hex"))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "admin_sessions_token_hash_hex",
      });
      expect(await violation(tx, insertAdmin(KEY_HASH))).toBeUndefined();
      expect(await violation(tx, insertAdmin(KEY_HASH))).toEqual({
        code: ErrorCode.UniqueViolation,
        constraint: "admin_sessions_token_hash_key",
      });
    });
  });

  test("deleting a source cascades to clips, labels, quarantine rows, and attribution", async () => {
    await inRollback(db, async (tx) => {
      const clipId = await insertClip(tx);
      await tx.insert(Insert.into("users").set("id", "user-1"));
      await tx.insert(Insert.into("labels").set("clip_id", clipId).set("trick_name", "cork").set("taxonomy_version", 1));
      await tx.insert(Insert.into("data_quarantine").set("source_id", SOURCE_ID).set("reason", "regression"));
      await tx.insert(Insert.into("source_attribution").set("source_id", SOURCE_ID).set("user_id", "user-1"));

      await tx.delete(Delete.from("sources").key([SOURCE_ID]));

      expect({
        clips: await rowCount(tx, Query.table("clips").key([clipId])),
        labels: await rowCount(tx, Query.table("labels").index("labels_clip_trick_uniq", KeyRange.eq([clipId]))),
        quarantine: await rowCount(tx, Query.table("data_quarantine").index("data_quarantine_open_uniq", KeyRange.eq([SOURCE_ID]))),
        attribution: await rowCount(tx, Query.table("source_attribution").key([SOURCE_ID])),
      }).toEqual({ clips: 0, labels: 0, quarantine: 0, attribution: 0 });
    });
  });

  test("deleting a user cascades to sessions, consents, attribution, and reports, but not to sources", async () => {
    await inRollback(db, async (tx) => {
      await insertClip(tx);
      await tx.insert(Insert.into("users").set("id", "user-1"));
      await tx.insert(
        Insert.into("sessions")
          .set("user_id", "user-1")
          .set("token_hash", KEY_HASH)
          .set("expires_at", now().add(days(1))),
      );
      await tx.insert(Insert.into("consents").set("user_id", "user-1").set("disclosure_version", 1));
      await tx.insert(Insert.into("source_attribution").set("source_id", SOURCE_ID).set("user_id", "user-1"));
      await tx.insert(
        Insert.into("reports")
          .set("reporter_user_id", "user-1")
          .set("target_type", "source")
          .set("target_id", SOURCE_ID)
          .set("reason", "r"),
      );

      await tx.delete(Delete.from("users").key(["user-1"]));

      expect({
        sessions: await rowCount(tx, Query.table("sessions").index("sessions_user_id_idx", KeyRange.eq(["user-1"]))),
        consents: await rowCount(tx, Query.table("consents").range(KeyRange.eq(["user-1"]))),
        attribution: await rowCount(tx, Query.table("source_attribution").index("source_attribution_user_id_idx", KeyRange.eq(["user-1"]))),
        reports: await rowCount(tx, Query.table("reports").index("reports_status_idx", KeyRange.eq(["open"])).filter(col("reporter_user_id").eq("user-1"))),
        sources: await rowCount(tx, Query.table("sources").key([SOURCE_ID])),
      }).toEqual({ sessions: 0, consents: 0, attribution: 0, reports: 0, sources: 1 });
    });
  });

  test("model_training_sources: source-level membership, restrict model delete, cascade source delete (§1.2.20)", async () => {
    await inRollback(db, async (tx) => {
      await insertClip(tx);
      await tx.insert(
        Insert.into("models")
          .set("version", "trick-v1.3")
          .set("taxonomy_version", 1)
          .set("r2_key", "models/trick-v1.3")
          .set("sha256", DIGEST),
      );
      const member = (version: string, sourceId: string) => () =>
        tx.insert(Insert.into("model_training_sources").set("model_version", version).set("source_id", sourceId));
      // Unknown model version and unknown source both rejected.
      expect(await violation(tx, member("trick-v9.9", SOURCE_ID))).toEqual({
        code: ErrorCode.ForeignKeyViolation,
        constraint: "model_training_sources_model_version_fkey",
      });
      expect(await violation(tx, member("trick-v1.3", "c".repeat(64)))).toEqual({
        code: ErrorCode.ForeignKeyViolation,
        constraint: "model_training_sources_source_id_fkey",
      });
      expect(await violation(tx, member("trick-v1.3", SOURCE_ID))).toBeUndefined();
      // Same (source, version) pair recorded twice is one row.
      expect(await violation(tx, member("trick-v1.3", SOURCE_ID))).toEqual({
        code: ErrorCode.UniqueViolation,
        constraint: PRIMARY,
      });
      // Model deletion is restricted while membership rows reference it.
      expect(
        await violation(tx, () =>
          tx.delete(Delete.from("models").index("models_version_key", KeyRange.eq(["trick-v1.3"]))),
        ),
      ).toEqual({
        code: ErrorCode.ForeignKeyViolation,
        constraint: "model_training_sources_model_version_fkey",
      });
      // Deleting the source cascades the membership rows; models stay.
      await tx.delete(Delete.from("sources").key([SOURCE_ID]));
      expect(await rowCount(tx, Query.table("model_training_sources").key([SOURCE_ID, "trick-v1.3"]))).toBe(0);
      expect(await rowCount(tx, Query.table("models").index("models_version_key", KeyRange.eq(["trick-v1.3"])))).toBe(1);
    });
  });

  test("model_training_source_pages: keyed by version and artifact, cascades with the source", async () => {
    await inRollback(db, async (tx) => {
      await insertClip(tx);
      const page = (sha: string, sourceId: string) => () =>
        tx.insert(
          Insert.into("model_training_source_pages")
            .set("model_version", "trick-v1.3")
            .set("model_sha256", sha)
            .set("source_id", sourceId),
        );
      expect(await violation(tx, page("nope", SOURCE_ID))).toEqual({
        code: ErrorCode.CheckViolation,
        constraint: "model_training_source_pages_sha_hex",
      });
      expect(await violation(tx, page(DIGEST, "c".repeat(64)))).toEqual({
        code: ErrorCode.ForeignKeyViolation,
        constraint: "model_training_source_pages_source_id_fkey",
      });
      expect(await violation(tx, page(DIGEST, SOURCE_ID))).toBeUndefined();
      expect(await violation(tx, page(DIGEST, SOURCE_ID))).toEqual({
        code: ErrorCode.UniqueViolation,
        constraint: PRIMARY,
      });
      await tx.delete(Delete.from("sources").key([SOURCE_ID]));
      expect(await rowCount(tx, Query.table("model_training_source_pages").key(["trick-v1.3", DIGEST, SOURCE_ID]))).toBe(0);
    });
  });
});
