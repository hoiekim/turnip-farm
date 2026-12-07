/**
 * Seeding helpers for pipeline data: models, quarantine rows, extra
 * taxonomy versions, training-source pages.
 */
import { Insert, json } from "@hoie/database-client";
import type { Stack } from "../stack";
import { sha256Hex } from "../tkp1";

export interface SeedModelOptions {
  taxonomyVersion?: number;
  r2Key?: string;
  sha256?: string;
  byteSize?: number | null;
  minClientVersion?: string | null;
  inputDesc?: Record<string, unknown> | null;
  outputDesc?: Record<string, unknown> | null;
  valMetrics?: Record<string, unknown>;
  nameMetrics?: Record<string, unknown>;
  holdoutReportR2Key?: string | null;
  trainingRunId?: string | null;
  /** Promote at this time (default: now); null leaves the model unpromoted. */
  promotedAt?: Date | null;
  trainingSourceIds?: string[];
}

/** Inserts a `models` row (and its training sources) directly. Returns the model id. */
export const seedModel = async (stack: Stack, version: string, options: SeedModelOptions = {}): Promise<string> => {
  const sha256 = options.sha256 ?? (await sha256Hex(new TextEncoder().encode(`model:${version}`)));
  const inserted = await stack.db.insert(
    Insert.into("models")
      .set("version", version)
      .set("taxonomy_version", options.taxonomyVersion ?? 1)
      .set("r2_key", options.r2Key ?? `models/${version}.onnx`)
      .set("sha256", sha256)
      .set("byte_size", options.byteSize === undefined ? 12345 : options.byteSize)
      .set("min_client_version", options.minClientVersion ?? null)
      .set("input_desc", options.inputDesc ? json(options.inputDesc) : null)
      .set("output_desc", options.outputDesc ? json(options.outputDesc) : null)
      .set("val_metrics", json(options.valMetrics ?? {}))
      .set("name_metrics", json(options.nameMetrics ?? {}))
      .set("holdout_report_r2_key", options.holdoutReportR2Key ?? null)
      .set("training_run_id", options.trainingRunId ?? null)
      .set("promoted_at", options.promotedAt === undefined ? new Date() : options.promotedAt)
      .returning(["id"]),
  );
  for (const sourceId of options.trainingSourceIds ?? []) {
    await stack.db.insert(
      Insert.into("model_training_sources")
        .set("model_version", version)
        .set("source_id", sourceId)
        .onConflictDoNothing(),
    );
  }
  return String(inserted.one().get("id"));
};

/** Inserts an open `data_quarantine` row directly. Returns the quarantine id. */
export const seedQuarantine = async (
  stack: Stack,
  sourceId: string,
  options: { reason?: string; metrics?: Record<string, unknown> | null; resolvedAt?: Date | null; resolution?: string | null } = {},
): Promise<string> => {
  const inserted = await stack.db.insert(
    Insert.into("data_quarantine")
      .set("source_id", sourceId)
      .set("reason", options.reason ?? "regression")
      .set("metrics", options.metrics ? json(options.metrics) : null)
      .set("resolved_at", options.resolvedAt ?? null)
      .set("resolution", options.resolution ?? null)
      .returning(["id"]),
  );
  return String(inserted.one().get("id"));
};

/** Inserts one `label_taxonomy` row (an extra version or a rename). */
export const seedTaxonomyRow = async (stack: Stack, raw: string, canonical: string, version: number): Promise<void> => {
  await stack.db.insert(
    Insert.into("label_taxonomy")
      .set("raw", raw)
      .set("canonical", canonical)
      .set("taxonomy_version", version)
      .onConflictDoNothing(),
  );
};

/** Inserts one staged `model_training_source_pages` row. */
export const seedTrainingSourcePage = async (
  stack: Stack,
  version: string,
  modelSha256: string,
  sourceId: string,
  stagedAt?: Date,
): Promise<void> => {
  await stack.db.insert(
    Insert.into("model_training_source_pages")
      .set("model_version", version)
      .set("model_sha256", modelSha256)
      .set("source_id", sourceId)
      .set("staged_at", stagedAt ?? new Date())
      .onConflictDoNothing(),
  );
};
