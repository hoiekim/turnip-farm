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
} from "@hoie/database-client";

const sha256Hex = (input: string): string =>
  crypto.createHash("sha256").update(input).digest("hex");

export const SEED_IDS = {
  userId: "seed-user-demo-1",
  sourceId: "seed-source-demo-1",
  clipId1: Uuid.parse("00000000-0000-4000-8000-000000000101"),
  clipId2: Uuid.parse("00000000-0000-4000-8000-000000000102"),
  labelId1: Uuid.parse("00000000-0000-4000-8000-000000000201"),
  labelId2: Uuid.parse("00000000-0000-4000-8000-000000000202"),
  taxId1: Uuid.parse("00000000-0000-4000-8000-000000000301"),
  taxId2: Uuid.parse("00000000-0000-4000-8000-000000000302"),
  modelId: Uuid.parse("00000000-0000-4000-8000-000000000401"),
};

export const seedTurnipFarm = async (databaseUrl: string): Promise<{ clips: number; labels: number }> => {
  const client = await Client.connect(configFromUrl(databaseUrl));
  try {
    await client.insert(
      Insert.into("users")
        .columns(["id", "reputation", "is_blocked", "created_at", "updated_at", "last_active_at"])
        .values([SEED_IDS.userId, 1.0, false, now(), now(), now()])
        .onConflictDoNothing()
    );

    await client.insert(
      Insert.into("consents")
        .columns(["user_id", "disclosure_version", "agreed_at"])
        .values([SEED_IDS.userId, 1, now()])
        .onConflictDoNothing()
    );

    await client.insert(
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
          30.0,
          "tkp1",
          "seed/demo-session.tkp1",
          sha256Hex("seed-demo-session"),
          sha256Hex("seed-source-key"),
          false,
          now(),
          now(),
          now(),
        ])
        .onConflictDoNothing()
    );

    await client.insert(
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
      const res = await client.insert(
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

    const taxonomy = [
      { id: SEED_IDS.taxId1, raw: "kickflip", canonical: "kickflip" },
      { id: SEED_IDS.taxId2, raw: "ollie", canonical: "ollie" },
    ];
    for (const t of taxonomy) {
      await client.insert(
        Insert.into("label_taxonomy")
          .columns(["id", "raw", "canonical", "taxonomy_version", "first_seen"])
          .values([t.id, t.raw, t.canonical, 1, now()])
          .onConflictDoNothing()
      );
    }

    const labels = [
      { id: SEED_IDS.labelId1, clipId: SEED_IDS.clipId1, trick: "ollie" },
      { id: SEED_IDS.labelId2, clipId: SEED_IDS.clipId2, trick: "kickflip" },
    ];
    let createdLabels = 0;
    for (const l of labels) {
      const res = await client.insert(
        Insert.into("labels")
          .columns(["id", "clip_id", "trick_name", "taxonomy_version", "origin", "created_at", "updated_at"])
          .values([l.id, l.clipId, l.trick, 1, "typed", now(), now()])
          .onConflictDoNothing()
      );
      createdLabels += res.affected;
    }

    await client.insert(
      Insert.into("models")
        .columns([
          "id",
          "version",
          "model_type",
          "taxonomy_version",
          "r2_key",
          "sha256",
          "byte_size",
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
          json({ format: "tkp1", sampleRate: 30 }),
          json({ classes: ["ollie", "kickflip"] }),
        ])
        .onConflictDoNothing()
    );

    return { clips: createdClips, labels: createdLabels };
  } finally {
    await client.close();
  }
};

if (import.meta.main) {
  const databaseUrl = process.env.DATABASE_URL;
  if (!databaseUrl) {
    console.error("ERROR: DATABASE_URL is required (e.g. database://turnip:pass@localhost:5454)");
    process.exit(2);
  }
  const { clips, labels } = await seedTurnipFarm(databaseUrl);
  console.log(`Seeded turnip-farm mock data (${clips} new clips, ${labels} new labels).`);
}
