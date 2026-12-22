#!/usr/bin/env bun
/**
 * Migrates the schema (idempotently) and imports a PoseModels/spike output
 * directory into turnip-farm (hoie-database + R2) for visual comparison and
 * trick-range labeling in Pose Studio (/admin).
 *
 * Existing ingested sources, clips and labels are never modified or deleted.
 * Safe to re-run whenever you evaluate a new pose or trick model: sources
 * with confirmed eval_draft_clips keep their confirmed labels unless
 * --overwrite-drafts is passed.
 *
 * Usage:
 *   bun run pose:import-spike --dir /tmp/turnip-pose-spike [--draft-labels /tmp/turnip-pose-spike/draft_labels.json]
 *   bun run pose:import-spike --dir /tmp/turnip-pose-spike --baseline movenet --dry-run
 *
 * Required env (loaded from .env by Bun):
 *   DATABASE_URL, R2_ACCOUNT_ID, R2_ACCESS_KEY_ID, R2_SECRET_ACCESS_KEY, R2_BUCKET
 */

import { createHash, createHmac, randomUUID } from "node:crypto";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { basename, join } from "node:path";
import { Client, Delete, Insert, KeyRange, Query, Update } from "@hoie/database-client";
import {
  CANONICAL_HZ,
  TKP1_FRAME_BYTES,
  TKP1_HEADER_BYTES,
  TKP1_KEYPOINT_COUNT,
  TKP1_VERSION,
} from "../src/client/admin/tkp1-codec";

interface SavedPoseFrame {
  frameIndex: number;
  timestamp: number;
  keypoints: [number, number, number][];
}

interface SavedPoseFile {
  width: number;
  height: number;
  frames: SavedPoseFrame[];
}

interface DraftTrick {
  start_frame?: number;
  end_frame?: number;
  window: [number, number];
  names?: string[];
  draft?: boolean;
}

interface DraftLabelsManifest {
  clips: {
    video: string;
    group?: string;
    tricks?: DraftTrick[] | null;
  }[];
}

function sha256Hex(data: Uint8Array | string): string {
  return createHash("sha256").update(data).digest("hex");
}

function hmacSha256(key: Buffer | string, data: string): Buffer {
  return createHmac("sha256", key).update(data).digest();
}

/** Encodes a SavedPoseFile's frames into canonical TKP1 bytes (POSE_FORMAT.md). */
export function encodeTkp1(frames: SavedPoseFrame[], sampleRateHz = CANONICAL_HZ): Uint8Array<ArrayBuffer> {
  const n = Math.max(1, frames.length);
  const buf = new ArrayBuffer(TKP1_HEADER_BYTES + n * TKP1_FRAME_BYTES);
  const bytes = new Uint8Array(buf);
  const view = new DataView(buf);

  bytes[0] = 0x54; // 'T'
  bytes[1] = 0x4b; // 'K'
  bytes[2] = 0x50; // 'P'
  bytes[3] = 0x31; // '1'
  view.setUint16(4, TKP1_VERSION, true);
  view.setUint16(6, TKP1_KEYPOINT_COUNT, true);
  view.setUint32(8, n, true);
  view.setUint32(12, 0, true); // reserved
  view.setFloat32(16, sampleRateHz, true);
  view.setUint32(20, 0, true); // flags

  for (let i = 0; i < frames.length; i++) {
    const kps = frames[i]!.keypoints;
    const base = TKP1_HEADER_BYTES + i * TKP1_FRAME_BYTES;
    for (let k = 0; k < TKP1_KEYPOINT_COUNT; k++) {
      const kp = kps[k] ?? [0, 0, 0];
      const off = base + k * 12;
      view.setFloat32(off, kp[0] ?? 0, true);
      view.setFloat32(off + 4, kp[1] ?? 0, true);
      view.setFloat32(off + 8, kp[2] ?? 0, true);
    }
  }
  return bytes;
}

/** Deterministic 64-hex eval source ID from video filename. */
export function evalSourceId(videoName: string): string {
  return sha256Hex(`turnip:eval:${videoName}`);
}

/** Minimal SigV4 PUT to Cloudflare R2 (no extra npm dependency needed). */
async function r2Put(
  cfg: { accountId: string; accessKeyId: string; secretAccessKey: string; bucket: string },
  key: string,
  body: Uint8Array<ArrayBuffer>,
): Promise<void> {
  const host = `${cfg.accountId}.r2.cloudflarestorage.com`;
  const encodedKey = key
    .split("/")
    .map((seg) => encodeURIComponent(seg))
    .join("/");
  const canonicalUri = `/${cfg.bucket}/${encodedKey}`;
  const now = new Date();
  const amzDate = now.toISOString().replace(/[:-]|\.\d{3}/g, "");
  const dateStamp = amzDate.slice(0, 8);
  const payloadHash = sha256Hex(body);

  const canonicalHeaders =
    `content-type:application/gzip\n` +
    `host:${host}\n` +
    `x-amz-content-sha256:${payloadHash}\n` +
    `x-amz-date:${amzDate}\n`;
  const signedHeaders = "content-type;host;x-amz-content-sha256;x-amz-date";
  const canonicalRequest = [
    "PUT",
    canonicalUri,
    "",
    canonicalHeaders,
    signedHeaders,
    payloadHash,
  ].join("\n");

  const credentialScope = `${dateStamp}/auto/s3/aws4_request`;
  const stringToSign = [
    "AWS4-HMAC-SHA256",
    amzDate,
    credentialScope,
    sha256Hex(canonicalRequest),
  ].join("\n");

  const kDate = hmacSha256(`AWS4${cfg.secretAccessKey}`, dateStamp);
  const kRegion = hmacSha256(kDate, "auto");
  const kService = hmacSha256(kRegion, "s3");
  const kSigning = hmacSha256(kService, "aws4_request");
  const signature = createHmac("sha256", kSigning).update(stringToSign).digest("hex");

  const authorization =
    `AWS4-HMAC-SHA256 Credential=${cfg.accessKeyId}/${credentialScope}, ` +
    `SignedHeaders=${signedHeaders}, Signature=${signature}`;

  const res = await fetch(`https://${host}${canonicalUri}`, {
    method: "PUT",
    headers: {
      "content-type": "application/gzip",
      "x-amz-content-sha256": payloadHash,
      "x-amz-date": amzDate,
      authorization,
    },
    body,
  });
  if (!res.ok) {
    const text = await res.text().catch(() => "");
    throw new Error(`R2 PUT ${key} failed (${res.status}): ${text.slice(0, 200)}`);
  }
}

function parseArgs(argv: string[]) {
  let dir = "";
  let draftLabels = "";
  let baseline = "movenet";
  let dryRun = false;
  let skipMigrate = false;
  let overwriteDrafts = false;
  let holdout = true;
  let peopleOnly = false;

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]!;
    if (arg === "--dir") dir = argv[++i] ?? "";
    else if (arg === "--draft-labels") draftLabels = argv[++i] ?? "";
    else if (arg === "--baseline") baseline = argv[++i] ?? "movenet";
    else if (arg === "--dry-run") dryRun = true;
    else if (arg === "--skip-migrate") skipMigrate = true;
    else if (arg === "--overwrite-drafts") overwriteDrafts = true;
    else if (arg === "--no-holdout") holdout = false;
    else if (arg === "--people-only") peopleOnly = true;
    else if (arg === "--help" || arg === "-h") {
      console.log(
        "Usage: bun run pose:import-spike --dir <spike-out-dir> [--draft-labels <path>] [--baseline movenet] [--dry-run] [--skip-migrate] [--overwrite-drafts] [--no-holdout] [--people-only]",
      );
      process.exit(0);
    } else {
      throw new Error(`Unknown argument: ${arg}`);
    }
  }
  if (!dir) throw new Error("--dir <spike-out-dir> is required");
  return { dir, draftLabels, baseline, dryRun, skipMigrate, overwriteDrafts, holdout, peopleOnly };
}

function discoverEngines(spikeDir: string): string[] {
  const engines: string[] = [];
  for (const entry of readdirSync(spikeDir).sort()) {
    const full = join(spikeDir, entry);
    if (!statSync(full).isDirectory()) continue;
    try {
      if (statSync(join(full, "pose")).isDirectory()) engines.push(entry);
    } catch {
      // Not an engine directory.
    }
  }
  return engines;
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  const engines = discoverEngines(args.dir);
  if (engines.length === 0) {
    throw new Error(`No engine directories with pose/ found under ${args.dir}`);
  }
  const baselineEngine = engines.includes(args.baseline) ? args.baseline : engines[0]!;

  // Discover videos from the baseline engine's pose/ directory.
  const baselinePoseDir = join(args.dir, baselineEngine, "pose");
  const videos = readdirSync(baselinePoseDir)
    .filter((f) => f.endsWith(".json"))
    .sort()
    .map((f) => f.slice(0, -".json".length));
  if (videos.length === 0) {
    throw new Error(`No pose/*.json files found in ${baselinePoseDir}`);
  }

  // Load optional draft_labels.json (explicit or auto-discovered in spikeDir).
  const draftPath = args.draftLabels || join(args.dir, "draft_labels.json");
  const draftByVideo = new Map<string, { group: string; tricks: DraftTrick[] }>();
  try {
    const manifest = JSON.parse(readFileSync(draftPath, "utf8")) as DraftLabelsManifest;
    for (const clip of manifest.clips ?? []) {
      draftByVideo.set(clip.video, {
        group: clip.group || (clip.video.startsWith("turnip-recording") ? "app-recording" : "camera-roll"),
        tricks: clip.tricks ?? [],
      });
    }
    console.log(`Loaded draft labels from ${draftPath} (${draftByVideo.size} videos)`);
  } catch {
    console.log("No draft_labels.json found; importing poses without draft trick windows.");
  }

  console.log(
    `Found ${videos.length} videos across ${engines.length} engines (baseline: ${baselineEngine}): ${engines.join(", ")}`,
  );

  if (args.dryRun) {
    for (const video of videos) {
      const id = evalSourceId(video);
      const draft = draftByVideo.get(video);
      console.log(
        `[dry-run] ${video} -> ${id.slice(0, 12)} (${engines.length} engines, ${draft?.tricks.length ?? 0} draft tricks)`,
      );
    }
    return;
  }

  const databaseUrl = process.env.DATABASE_URL;
  const r2Cfg = {
    accountId: process.env.R2_ACCOUNT_ID ?? "",
    accessKeyId: process.env.R2_ACCESS_KEY_ID ?? "",
    secretAccessKey: process.env.R2_SECRET_ACCESS_KEY ?? "",
    bucket: process.env.R2_BUCKET ?? "",
  };
  if (!r2Cfg.accountId || !r2Cfg.accessKeyId || !r2Cfg.secretAccessKey || !r2Cfg.bucket) {
    throw new Error("R2_ACCOUNT_ID, R2_ACCESS_KEY_ID, R2_SECRET_ACCESS_KEY, R2_BUCKET are required");
  }

  if (args.peopleOnly) {
    const tasks: { key: string; path: string }[] = [];
    for (const video of videos) {
      const sourceId = evalSourceId(video);
      for (const engine of engines) {
        const peoplePath = join(args.dir, engine, "people", `${video}.jsonl.gz`);
        try {
          if (statSync(peoplePath).isFile()) {
            tasks.push({ key: `poses/${sourceId}/${engine}.people.jsonl.gz`, path: peoplePath });
          }
        } catch {
          // Optional multi-person file missing for this engine/video.
        }
      }
    }
    let idx = 0;
    let uploaded = 0;
    const worker = async () => {
      while (true) {
        const i = idx++;
        if (i >= tasks.length) return;
        const t = tasks[i]!;
        const bytes = new Uint8Array(readFileSync(t.path));
        await r2Put(r2Cfg, t.key, bytes);
        uploaded++;
        if (uploaded % 25 === 0 || uploaded === tasks.length) {
          console.log(`Uploaded ${uploaded}/${tasks.length} multi-person blobs to R2`);
        }
      }
    };
    await Promise.all(Array.from({ length: 12 }, () => worker()));
    console.log(`Done: ${uploaded} multi-person people.jsonl.gz blobs uploaded to R2.`);
    return;
  }

  if (!databaseUrl) throw new Error("DATABASE_URL is required");

  if (!args.skipMigrate) {
    console.log("Running idempotent schema migration (turnip-farm-server migrate)...");
    const proc = Bun.spawnSync(["bun", "run", "db:migrate"], {
      stdout: "inherit",
      stderr: "inherit",
    });
    if (proc.exitCode !== 0) {
      throw new Error(`db:migrate failed with exit code ${proc.exitCode}`);
    }
  }

  const db = await Client.connect(databaseUrl);
  try {
    const dummyKeyHash = sha256Hex("turnip-farm:eval-import");
    let uploadedBlobs = 0;
    let seededDrafts = 0;

    for (const video of videos) {
      const sourceId = evalSourceId(video);
      const baselineJson = JSON.parse(
        readFileSync(join(args.dir, baselineEngine, "pose", `${video}.json`), "utf8"),
      ) as SavedPoseFile;
      const frameCount = Math.max(1, baselineJson.frames.length);
      const canonicalBytes = Bun.gzipSync(encodeTkp1(baselineJson.frames, CANONICAL_HZ));
      const canonicalSha = sha256Hex(canonicalBytes);
      const canonicalKey = `poses/${sourceId}.tkp1.gz`;

      // 1. Upload canonical blob and upsert source row (preserving existing sources).
      await r2Put(r2Cfg, canonicalKey, canonicalBytes);
      uploadedBlobs++;

      await db.exclusive(async (tx) => {
        const existing = await tx.queryOpt(
          Query.table("sources").key([sourceId]).columns(["id"]),
        );
        if (!existing) {
          await tx.insert(
            Insert.into("sources")
              .set("id", sourceId)
              .set("frame_count", frameCount)
              .set("sample_rate", CANONICAL_HZ)
              .set("keypoint_format", "tkp1")
              .set("r2_key", canonicalKey)
              .set("sha256", canonicalSha)
              .set("source_key_hash", dummyKeyHash)
              .set("holdout", args.holdout),
          );
        } else {
          await tx.update(
            Update.table("sources")
              .key([sourceId])
              .set("frame_count", frameCount)
              .set("sha256", canonicalSha)
              .set("holdout", args.holdout),
          );
        }

        const evalGroup =
          draftByVideo.get(video)?.group ??
          (video.startsWith("turnip-recording") ? "app-recording" : "camera-roll");
        await tx.delete(Delete.from("source_eval_meta").key([sourceId]));
        await tx.insert(
          Insert.into("source_eval_meta")
            .set("source_id", sourceId)
            .set("label_name", basename(video))
            .set("eval_group", evalGroup),
        );
      });

      // 2. Upload each engine's TKP1 blob and upsert source_poses.
      for (const engine of engines) {
        const posePath = join(args.dir, engine, "pose", `${video}.json`);
        let saved: SavedPoseFile;
        try {
          saved = JSON.parse(readFileSync(posePath, "utf8")) as SavedPoseFile;
        } catch {
          continue;
        }
        const gz = Bun.gzipSync(encodeTkp1(saved.frames, CANONICAL_HZ));
        const sha = sha256Hex(gz);
        const r2Key = `poses/${sourceId}/${engine}.tkp1.gz`;
        await r2Put(r2Cfg, r2Key, gz);
        uploadedBlobs++;

        const peoplePath = join(args.dir, engine, "people", `${video}.jsonl.gz`);
        try {
          if (statSync(peoplePath).isFile()) {
            const peopleBytes = new Uint8Array(readFileSync(peoplePath));
            await r2Put(r2Cfg, `poses/${sourceId}/${engine}.people.jsonl.gz`, peopleBytes);
            uploadedBlobs++;
          }
        } catch {
          // Optional multi-person file absent.
        }

        await db.exclusive(async (tx) => {
          await tx.delete(Delete.from("source_poses").key([sourceId, engine]));
          await tx.insert(
            Insert.into("source_poses")
              .set("source_id", sourceId)
              .set("engine", engine)
              .set("r2_key", r2Key)
              .set("sha256", sha)
              .set("frame_count", Math.max(1, saved.frames.length))
              .set("sample_rate", CANONICAL_HZ),
          );
        });
      }

      // 3. Seed draft eval_draft_clips if present and not already confirmed.
      const draft = draftByVideo.get(video);
      if (draft && draft.tricks.length > 0) {
        await db.exclusive(async (tx) => {
          const existingClips = await tx.query(
            Query.table("eval_draft_clips")
              .index("eval_draft_clips_source_id_idx", KeyRange.eq([sourceId]))
              .columns(["id", "status"]),
          );
          let hasConfirmed = false;
          for (const r of existingClips) {
            if (r.get("status") === "confirmed") hasConfirmed = true;
          }
          if (hasConfirmed && !args.overwriteDrafts) return;

          await tx.delete(
            Delete.from("eval_draft_clips").index("eval_draft_clips_source_id_idx", KeyRange.eq([sourceId])),
          );
          for (const t of draft.tricks) {
            const startFrame = Math.max(
              0,
              Math.min(frameCount - 1, t.start_frame ?? Math.round(t.window[0] * CANONICAL_HZ)),
            );
            const endFrame = Math.max(
              startFrame + 1,
              Math.min(frameCount, t.end_frame ?? Math.round(t.window[1] * CANONICAL_HZ)),
            );
            const names = (t.names ?? []).map((n) => n.trim()).filter(Boolean);
            await tx.insert(
              Insert.into("eval_draft_clips")
                .set("id", randomUUID())
                .set("source_id", sourceId)
                .set("start_frame", startFrame)
                .set("end_frame", endFrame)
                .set("names", names)
                .set("status", t.draft === false ? "confirmed" : "draft"),
            );
            seededDrafts++;
          }
        });
      }

      console.log(`Imported ${video} (${sourceId.slice(0, 12)}): ${engines.length} engines`);
    }

    console.log(
      `Done: ${videos.length} sources, ${uploadedBlobs} pose blobs uploaded to R2, ${seededDrafts} draft trick clips seeded.`,
    );
  } finally {
    db.close();
  }
}

if (import.meta.main) {
  await main();
}
