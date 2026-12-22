/**
 * Idempotent mock-data seeder for automated UI and API testing.
 *
 * Requires `DATABASE_URL` pointing at a migrated `hoie-database` instance
 * (`bun run db:migrate` or a booted `turnip-farm-server`).
 *
 * Usage:
 *   DATABASE_URL=database://turnip:pass@localhost:5454 bun run seed
 */
import crypto from "crypto";
import {
  Client,
  Insert,
  Uuid,
  configFromUrl,
  json,
  now,
  type Db,
} from "@hoie/database-client";

const sha256Hex = (input: string): string =>
  crypto.createHash("sha256").update(input).digest("hex");

export const SEED_IDS = {
  userId: "seed-user-demo-1",
  sourceId: sha256Hex("seed-source-demo-1"),
  clipId1: Uuid.parse("00000000-0000-4000-8000-000000000101"),
  clipId2: Uuid.parse("00000000-0000-4000-8000-000000000102"),
  labelId1: Uuid.parse("00000000-0000-4000-8000-000000000201"),
  labelId2: Uuid.parse("00000000-0000-4000-8000-000000000202"),
  modelId: Uuid.parse("00000000-0000-4000-8000-000000000401"),
};

export const SEED_DISCLOSURE_VERSION = 3;

export const seedTurnipFarm = async (db: Db): Promise<{ clips: number; labels: number }> => {
  await db.insert(
    Insert.into("users")
      .columns(["id", "reputation", "is_blocked", "created_at", "updated_at", "last_active_at"])
      .values([SEED_IDS.userId, 1.0, false, now(), now(), now()])
      .onConflictDoNothing()
  );

  await db.insert(
    Insert.into("consents")
      .columns(["user_id", "disclosure_version", "agreed_at"])
      .values([SEED_IDS.userId, SEED_DISCLOSURE_VERSION, now()])
      .onConflictDoNothing()
  );

  await db.insert(
    Insert.into("sources")
      .columns([
        "id",
        "frame_count",
        "sample_rate",
        "keypoint_format",
        "r2_key",
        "sha256",
        "source_key_hash",
        "holdout",
        "ingested_at",
        "created_at",
        "updated_at",
      ])
      .values([
        SEED_IDS.sourceId,
        360,
        10.0,
        "tkp1",
        `poses/${SEED_IDS.sourceId}.tkp1.gz`,
        sha256Hex("seed-demo-session"),
        sha256Hex("seed-source-key"),
        false,
        now(),
        now(),
        now(),
      ])
      .onConflictDoNothing()
  );

  await db.insert(
    Insert.into("source_attribution")
      .columns(["source_id", "user_id", "attributed_at"])
      .values([SEED_IDS.sourceId, SEED_IDS.userId, now()])
      .onConflictDoNothing()
  );

  const clips = [
    { id: SEED_IDS.clipId1, start: 30, end: 120, auto: false },
    { id: SEED_IDS.clipId2, start: 180, end: 290, auto: true },
  ];
  let createdClips = 0;
  for (const c of clips) {
    const res = await db.insert(
      Insert.into("clips")
        .columns([
          "id",
          "source_id",
          "start_frame",
          "end_frame",
          "auto_detected",
          "suggestions_withheld",
          "created_at",
          "updated_at",
        ])
        .values([c.id, SEED_IDS.sourceId, c.start, c.end, c.auto, false, now(), now()])
        .onConflictDoNothing()
    );
    createdClips += res.affected;
  }

  const labels = [
    { id: SEED_IDS.labelId1, clipId: SEED_IDS.clipId1, trick: "cork" },
    { id: SEED_IDS.labelId2, clipId: SEED_IDS.clipId2, trick: "gainer" },
  ];
  let createdLabels = 0;
  for (const l of labels) {
    const res = await db.insert(
      Insert.into("labels")
        .columns(["id", "clip_id", "trick_name", "taxonomy_version", "origin", "created_at", "updated_at"])
        .values([l.id, l.clipId, l.trick, 1, "typed", now(), now()])
        .onConflictDoNothing()
    );
    createdLabels += res.affected;
  }

  await db.insert(
    Insert.into("models")
      .columns([
        "id",
        "version",
        "model_type",
        "taxonomy_version",
        "r2_key",
        "sha256",
        "byte_size",
        "promoted_at",
        "input_desc",
        "output_desc",
      ])
      .values([
        SEED_IDS.modelId,
        "seed-v1.0.0",
        "trick-detection",
        1,
        "models/seed-v1.0.0.mlmodel",
        sha256Hex("seed-model-v1"),
        102400,
        now(),
        json({ format: "tkp1", sampleRate: 10 }),
        json({ classes: ["cork", "gainer", "cartfull", "hook", "scoot"] }),
      ])
      .onConflictDoNothing()
  );

  return { clips: createdClips, labels: createdLabels };
};

if (import.meta.main) {
  const databaseUrl = process.env.DATABASE_URL;
  if (!databaseUrl) {
    console.error("ERROR: DATABASE_URL is required (e.g. database://turnip:pass@localhost:5454)");
    process.exit(2);
  }
  const client = await Client.connect(configFromUrl(databaseUrl));
  try {
    const tx = await client.begin();
    try {
      const { clips, labels } = await seedTurnipFarm(tx);
      await tx.commit();
      console.log(`Seeded turnip-farm mock data (${clips} new clips, ${labels} new labels).`);
    } catch (err) {
      if (!tx.ended) await tx.rollback();
      throw err;
    }
  } finally {
    await client.close();
  }
}
