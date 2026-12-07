/**
 * Seeding helpers for contribution data. Prefer the API for anything an
 * endpoint creates; these are for rows no endpoint creates (expired
 * sessions, old timestamps, `sha256` values, quarantine rows) and for
 * read-back assertions.
 */
import { randomBytes } from "node:crypto";
import { Insert, PRIMARY, Uuid, float } from "@hoie/database-client";
import { REFRESH_TOKEN_KEY_B64 } from "../config";
import type { ApiClient } from "../client";
import type { Stack } from "../stack";
import { sha256Hex } from "../tkp1";
import { sourceKey as newSourceKey } from "../apple";

/** The HMAC-SHA-256 account hash for label/synonym candidates, recomputed from the harness refresh-token key (BACKEND_DESIGN.md §1.2.25). */
let candidateKeyPromise: Promise<CryptoKey> | undefined;
export const candidateHash = async (userId: string): Promise<string> => {
  candidateKeyPromise ??= (async () => {
    const raw = Buffer.from(REFRESH_TOKEN_KEY_B64, "base64");
    const base = await crypto.subtle.importKey("raw", raw as unknown as Uint8Array<ArrayBuffer>, "HKDF", false, ["deriveKey"]);
    return crypto.subtle.deriveKey(
      { name: "HKDF", hash: "SHA-256", salt: new Uint8Array(0), info: new TextEncoder().encode("turnip-farm label candidates v1") },
      base,
      { name: "HMAC", hash: "SHA-256", length: 256 },
      false,
      ["sign"],
    );
  })();
  const mac = await crypto.subtle.sign("HMAC", await candidateKeyPromise, new TextEncoder().encode(userId));
  return Buffer.from(mac).toString("hex");
};

export const seedSession = async (
  stack: Stack,
  userId: string,
  options: { isBlocked?: boolean; lastUsedAt?: Date; lastActiveAt?: Date; expiresInSec?: number } = {},
): Promise<{ client: ApiClient; token: string; userId: string }> => {
  const token = randomBytes(32).toString("base64url");
  const now = new Date();
  await stack.db.insert(
    Insert.into("users")
      .set("id", userId)
      .set("is_blocked", options.isBlocked ?? false)
      .set("last_active_at", options.lastActiveAt ?? now)
      .onConflictUpdate(PRIMARY)
      .updateExcluded(["is_blocked", "last_active_at"]),
  );
  await stack.db.insert(
    Insert.into("sessions")
      .set("user_id", userId)
      .set("token_hash", await sha256Hex(new TextEncoder().encode(token)))
      .set("last_used_at", options.lastUsedAt ?? now)
      .set("expires_at", new Date(now.getTime() + (options.expiresInSec ?? 90 * 24 * 60 * 60) * 1000)),
  );
  return { client: stack.anonymous().withBearer(token), token, userId };
};

/** Inserts a blocked user (no session). */
export const seedBlockedUser = async (stack: Stack, userId: string): Promise<void> => {
  await stack.db.insert(
    Insert.into("users")
      .set("id", userId)
      .set("is_blocked", true)
      .onConflictUpdate(PRIMARY)
      .update("is_blocked", true),
  );
};

/** Records a consent row for a user. */
export const seedConsent = async (stack: Stack, userId: string, disclosureVersion = 3): Promise<void> => {
  await stack.db.insert(
    Insert.into("consents")
      .set("user_id", userId)
      .set("disclosure_version", disclosureVersion)
      .onConflictDoNothing(),
  );
};

export interface SeedSourceOptions {
  userId?: string;
  sourceKey?: string;
  frameCount?: number;
  sampleRate?: number;
  /** Canonical blob bytes (already gzipped); stored in FakeR2 and hashed into `sha256`. */
  canonicalBytes?: Buffer;
  /** Explicit sha256 without storing bytes (e.g. a blob the fake does not hold). */
  sha256?: string | null;
  holdout?: boolean;
  createdAt?: Date;
  /** Attribute the source to `userId` (default: yes when userId is given). */
  attribute?: boolean;
}

export interface SeededSource {
  sourceId: string;
  sourceKey: string;
  r2Key: string;
}

/**
 * Inserts a `sources` row directly, with an optional canonical blob in
 * FakeR2 and an attribution row. The source key is returned (the API
 * never reveals it again).
 */
export const seedSource = async (stack: Stack, sourceId: string, options: SeedSourceOptions = {}): Promise<SeededSource> => {
  const key = options.sourceKey ?? newSourceKey();
  const r2Key = `poses/${sourceId}.tkp1.gz`;
  let sha256: string | null = options.sha256 ?? null;
  if (options.canonicalBytes) {
    sha256 = await sha256Hex(options.canonicalBytes);
    stack.upstream.r2.put(r2Key, options.canonicalBytes, sha256, "application/gzip");
  }
  const createdAt = options.createdAt ?? new Date();
  await stack.db.insert(
    Insert.into("sources")
      .set("id", sourceId)
      .set("frame_count", options.frameCount ?? 100)
      .set("sample_rate", float(options.sampleRate ?? 10))
      .set("keypoint_format", "tkp1")
      .set("r2_key", r2Key)
      .set("sha256", sha256)
      .set("source_key_hash", await sha256Hex(new TextEncoder().encode(key)))
      .set("holdout", options.holdout ?? false)
      .set("created_at", createdAt)
      .set("updated_at", createdAt),
  );
  if (options.userId !== undefined && (options.attribute ?? true)) {
    await stack.db.insert(
      Insert.into("source_attribution")
        .set("source_id", sourceId)
        .set("user_id", options.userId)
        .onConflictUpdate(PRIMARY)
        .updateExcluded(["user_id"]),
    );
  }
  return { sourceId, sourceKey: key, r2Key };
};

/** Puts a staged blob in FakeR2, the way a client upload would. Returns its checksum. */
export const seedStagedBlob = async (stack: Stack, sourceId: string, bytes: Buffer): Promise<string> => {
  const checksum = await sha256Hex(bytes);
  stack.upstream.r2.put(`staging/${sourceId}.tkp1.gz`, bytes, Buffer.from(checksum, "hex").toString("base64"), "application/gzip");
  return checksum;
};

export interface SeedClipOptions {
  startFrame?: number;
  endFrame?: number;
  autoDetected?: boolean;
  labels?: { name: string; origin?: string; taxonomyVersion?: number }[];
  proposalModelVersion?: string | null;
  suggestedNames?: string[];
  suggestionsWithheld?: boolean;
  createdAt?: Date;
}

/** Inserts a clip row (and its labels) directly. Returns the clip id. */
export const seedClip = async (stack: Stack, sourceId: string, options: SeedClipOptions = {}): Promise<string> => {
  const clipId = crypto.randomUUID();
  const clipUuid = Uuid.parse(clipId);
  const suggested = options.suggestedNames ?? [];
  const createdAt = options.createdAt ?? new Date();
  await stack.db.insert(
    Insert.into("clips")
      .set("id", clipUuid)
      .set("source_id", sourceId)
      .set("start_frame", options.startFrame ?? 0)
      .set("end_frame", options.endFrame ?? 10)
      .set("auto_detected", options.autoDetected ?? false)
      .set("proposal_model_version", options.proposalModelVersion ?? null)
      .set("suggested_names", suggested)
      .set("suggestions_withheld", options.suggestionsWithheld ?? false)
      .set("created_at", createdAt)
      .set("updated_at", createdAt),
  );
  for (const label of options.labels ?? []) {
    await stack.db.insert(
      Insert.into("labels")
        .set("clip_id", clipUuid)
        .set("trick_name", label.name)
        .set("origin", label.origin ?? "typed")
        .set("taxonomy_version", label.taxonomyVersion ?? 1),
    );
  }
  return clipId;
};
