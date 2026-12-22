// Pose decoding and playback math for the admin player. The blob is the
// canonical .tkp1.gz the farm stores (POSE_FORMAT.md), decoded with
// tkp1-codec.ts. No DOM here, so the tests run under bun test.

import { CANONICAL_HZ, TKP1_KEYPOINT_COUNT, decodeTkp1, isGapFrame } from "./tkp1-codec";

export { CANONICAL_HZ };

/**
 * The largest decompressed blob the player accepts: the farm's own cap on a
 * canonical blob (MAX_CANONICAL_BLOB_BYTES), about ten hours at 10 Hz.
 */
export const MAX_POSE_BYTES = 64 * 1024 * 1024;

/**
 * A keypoint is drawn only when its confidence is strictly above this:
 * the app's own rule (turnip-ios `PoseKeypoint.confidenceThreshold`, used
 * as `confidence > threshold` by its pose overlays), so the page shows
 * what the app showed.
 */
export const CONFIDENCE_FLOOR = 0.3;

/** COCO keypoint pairs drawn as bones (POSE_FORMAT.md §4 indices): the app's `PoseOverlayView.edges`. */
export const SKELETON_EDGES: readonly (readonly [number, number])[] = [
  [0, 1], [0, 2], [1, 3], [2, 4], // face
  [5, 6], [5, 11], [6, 12], [11, 12], // torso
  [5, 7], [7, 9], [6, 8], [8, 10], // arms
  [11, 13], [13, 15], [12, 14], [14, 16], // legs
];

export interface Pose {
  frameCount: number;
  /** frameCount × 17 × (x, y, confidence), row-major. */
  values: Float32Array;
  /** gaps[i] is true when frame i is missing (POSE_FORMAT.md §7). */
  gaps: boolean[];
}

export class PoseError extends Error {
  override name = "PoseError";
}

/** Gunzips with a hard cap on the output, so a bad blob can't fill memory. */
export async function gunzipCapped(gzipped: Uint8Array<ArrayBuffer>, maxBytes = MAX_POSE_BYTES): Promise<Uint8Array<ArrayBuffer>> {
  const chunks: Uint8Array[] = [];
  let total = 0;
  try {
    const reader = new Blob([gzipped]).stream().pipeThrough(new DecompressionStream("gzip")).getReader();
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      total += value.byteLength;
      if (total > maxBytes) {
        await reader.cancel().catch(() => {});
        throw new PoseError(`the pose blob decompresses past ${maxBytes} bytes`);
      }
      chunks.push(value);
    }
  } catch (err) {
    if (err instanceof PoseError) throw err;
    throw new PoseError("the pose blob is not valid gzip");
  }
  const out = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    out.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return out;
}

/** Decodes a .tkp1.gz blob; throws PoseError (or the codec's Tkp1Error). */
export async function decodePose(gzipped: Uint8Array<ArrayBuffer>): Promise<Pose> {
  const decoded = decodeTkp1(await gunzipCapped(gzipped));
  const stride = TKP1_KEYPOINT_COUNT * 3;
  const values = new Float32Array(decoded.frameCount * stride);
  const gaps: boolean[] = [];
  decoded.frames.forEach((frame, i) => {
    gaps.push(isGapFrame(frame));
    const view = new DataView(frame.buffer, frame.byteOffset, frame.byteLength);
    for (let c = 0; c < stride; c++) values[i * stride + c] = view.getFloat32(c * 4, true);
  });
  return { frameCount: decoded.frameCount, values, gaps };
}

export type Skeleton =
  | { gap: true }
  | {
      gap: false;
      /** One entry per keypoint: its (x, y), or null when at or below the floor. */
      points: ({ x: number; y: number } | null)[];
      /** The SKELETON_EDGES whose both ends are drawn. */
      edges: (readonly [number, number])[];
    };

/** What to draw for one frame. */
// The comparison is in float32, as the app's Swift `Float` one is: the
// stored confidences are float32, and float32 0.3 is a little above the
// double 0.3, so a keypoint at exactly the floor would otherwise be drawn.
export function skeletonAt(pose: Pose, frame: number, floor = CONFIDENCE_FLOOR): Skeleton {
  if (pose.gaps[frame] !== false) return { gap: true };
  const base = frame * TKP1_KEYPOINT_COUNT * 3;
  const points: ({ x: number; y: number } | null)[] = [];
  for (let k = 0; k < TKP1_KEYPOINT_COUNT; k++) {
    const confidence = pose.values[base + k * 3 + 2]!;
    points.push(
      confidence > Math.fround(floor) ? { x: pose.values[base + k * 3]!, y: pose.values[base + k * 3 + 1]! } : null,
    );
  }
  const edges = SKELETON_EDGES.filter(([a, b]) => points[a] !== null && points[b] !== null);
  return { gap: false, points, edges };
}

/**
 * Advances a playback position, in frames (fractional), by dtMs of wall
 * time at the given speed. Stops at the last frame; returns the new
 * position and whether playback reached the end.
 */
export function advance(position: number, dtMs: number, speed: number, frameCount: number): { position: number; ended: boolean } {
  const last = Math.max(0, frameCount - 1);
  const next = position + (dtMs / 1000) * CANONICAL_HZ * speed;
  return next >= last ? { position: last, ended: true } : { position: next, ended: false };
}

/** Seconds as m:ss.s. */
export function formatSeconds(seconds: number): string {
  const tenths = Math.round(seconds * 10);
  const m = Math.floor(tenths / 600);
  const s = (tenths - m * 600) / 10;
  return `${m}:${s.toFixed(1).padStart(4, "0")}`;
}

/** Runs of consecutive gap frames, as [start, end) frame ranges. */
export function gapRuns(gaps: boolean[]): [number, number][] {
  const runs: [number, number][] = [];
  let start = -1;
  gaps.forEach((gap, i) => {
    if (gap && start < 0) start = i;
    if (!gap && start >= 0) {
      runs.push([start, i]);
      start = -1;
    }
  });
  if (start >= 0) runs.push([start, gaps.length]);
  return runs;
}

export const USABLE_MIN_JOINTS = 6;

export type FailureKind = "gap" | "unusable" | "inverted-drop" | "leg-drop";

export interface FailureRun {
  start: number;
  end: number;
  kind: FailureKind;
}

export interface ComparisonSummary {
  frameCount: number;
  baseUsableCount: number;
  refUsableCount: number;
  failures: (FailureKind | null)[];
  runs: FailureRun[];
  failureCount: number;
  invertedDropCount: number;
}

/** Number of keypoints strictly above the confidence floor (float32 match). */
export function visibleJointCount(pose: Pose, frame: number, floor = CONFIDENCE_FLOOR): number {
  if (pose.gaps[frame] !== false) return 0;
  const base = frame * TKP1_KEYPOINT_COUNT * 3;
  const fFloor = Math.fround(floor);
  let count = 0;
  for (let k = 0; k < TKP1_KEYPOINT_COUNT; k++) {
    if (pose.values[base + k * 3 + 2]! > fFloor) count++;
  }
  return count;
}

/** Whether a frame has a usable pose (>= 6 joints above floor). */
export function isUsablePose(pose: Pose, frame: number, floor = CONFIDENCE_FLOOR): boolean {
  return visibleJointCount(pose, frame, floor) >= USABLE_MIN_JOINTS;
}

/** Whether the torso is inverted (hips above shoulders; y increases downward). */
export function isInvertedPose(pose: Pose, frame: number, floor = CONFIDENCE_FLOOR): boolean {
  if (pose.gaps[frame] !== false) return false;
  const base = frame * TKP1_KEYPOINT_COUNT * 3;
  const fFloor = Math.fround(floor);
  const vis = (k: number) => pose.values[base + k * 3 + 2]! > fFloor;
  if (!vis(5) || !vis(6) || !vis(11) || !vis(12)) return false;
  const shY = 0.5 * (pose.values[base + 5 * 3 + 1]! + pose.values[base + 6 * 3 + 1]!);
  const hipY = 0.5 * (pose.values[base + 11 * 3 + 1]! + pose.values[base + 12 * 3 + 1]!);
  return hipY < shY + 0.01;
}

/**
 * Classifies how `basePose` (e.g. MoveNet) failed on `frame` compared to
 * `refPose` (e.g. RTMPose). Returns null if `basePose` did not fail relative to `refPose`.
 */
export function classifyFrameFailure(
  basePose: Pose,
  refPose: Pose,
  frame: number,
  floor = CONFIDENCE_FLOOR,
): FailureKind | null {
  if (!isUsablePose(refPose, frame, floor)) return null;
  const baseUsable = isUsablePose(basePose, frame, floor);
  const refInverted = isInvertedPose(refPose, frame, floor);
  if (!baseUsable) {
    if (refInverted) return "inverted-drop";
    return basePose.gaps[frame] !== false ? "gap" : "unusable";
  }
  // Base is usable, but check if it dropped legs (knees/ankles 13-16) that ref saw.
  const fFloor = Math.fround(floor);
  const bBase = frame * TKP1_KEYPOINT_COUNT * 3;
  const rBase = frame * TKP1_KEYPOINT_COUNT * 3;
  let refLegs = 0;
  let baseLegs = 0;
  for (const k of [13, 14, 15, 16]) {
    if (refPose.values[rBase + k * 3 + 2]! > fFloor) refLegs++;
    if (basePose.values[bBase + k * 3 + 2]! > fFloor) baseLegs++;
  }
  if (refLegs >= 3 && baseLegs <= 1) {
    return refInverted ? "inverted-drop" : "leg-drop";
  }
  return null;
}

/** Computes frame-by-frame failure diagnostics and contiguous failure runs. */
export function analyzeComparison(
  basePose: Pose,
  refPose: Pose,
  floor = CONFIDENCE_FLOOR,
): ComparisonSummary {
  const frameCount = Math.min(basePose.frameCount, refPose.frameCount);
  const failures: (FailureKind | null)[] = new Array(frameCount);
  let baseUsableCount = 0;
  let refUsableCount = 0;
  let failureCount = 0;
  let invertedDropCount = 0;

  for (let i = 0; i < frameCount; i++) {
    if (isUsablePose(basePose, i, floor)) baseUsableCount++;
    if (isUsablePose(refPose, i, floor)) refUsableCount++;
    const kind = classifyFrameFailure(basePose, refPose, i, floor);
    failures[i] = kind;
    if (kind !== null) {
      failureCount++;
      if (kind === "inverted-drop") invertedDropCount++;
    }
  }

  const runs: FailureRun[] = [];
  let i = 0;
  while (i < frameCount) {
    if (failures[i] === null) {
      i++;
      continue;
    }
    const start = i;
    let bestKind: FailureKind = failures[i]!;
    while (i < frameCount && failures[i] !== null) {
      if (failures[i] === "inverted-drop") bestKind = "inverted-drop";
      else if (failures[i] === "gap" && bestKind !== "inverted-drop") bestKind = "gap";
      i++;
    }
    runs.push({ start, end: i, kind: bestKind });
  }

  return {
    frameCount,
    baseUsableCount,
    refUsableCount,
    failures,
    runs,
    failureCount,
    invertedDropCount,
  };
}

// ============================================================================
// Multi-person track segmentation, bystander flash suppression & follow camera
// ============================================================================

export interface PoseObservation {
  cx: number;
  cy: number;
  w: number;
  h: number;
}

export interface PoseTrack {
  id: number;
  firstFrame: number;
  lastFrame: number;
  frameCount: number;
  motion: number;
  avgCenter: { x: number; y: number };
  avgHeight: number;
}

export interface TrackAnalysis {
  tracks: PoseTrack[];
  /** Track ID per frame, or -1 if gap / too few visible joints to track. */
  frameTrack: Int32Array;
  /** Auto-selected active track per frame (stabilized against bystander flashes). */
  activeTrackPerFrame: Int32Array;
  /** Number of raw frame-to-frame person switches in the pose stream. */
  rawSwitchCount: number;
  /** Number of switches remaining after auto-stabilization. */
  stabilizedSwitchCount: number;
}

export interface CameraViewport {
  x: number;
  y: number;
  w: number;
  h: number;
}

export const FULL_VIEWPORT: CameraViewport = { x: 0, y: 0, w: 1, h: 1 };

export type NonGapSkeleton = Extract<Skeleton, { gap: false }>;

export type TrackedSkeletonResult =
  | { kind: "real"; skeleton: NonGapSkeleton; trackId: number }
  | { kind: "bridged"; skeleton: NonGapSkeleton; trackId: number }
  | { kind: "filtered-other"; trackId: number }
  | { kind: "gap" };

const TORSO_JOINTS = [5, 6, 11, 12] as const;
const LIMB_TIP_JOINTS = [9, 10, 15, 16] as const;

/** Computes torso-weighted center and bounding box of visible joints on one frame. */
export function poseObservationAt(pose: Pose, frame: number, floor = CONFIDENCE_FLOOR): PoseObservation | null {
  if (frame < 0 || frame >= pose.frameCount || pose.gaps[frame] !== false) return null;
  const base = frame * TKP1_KEYPOINT_COUNT * 3;
  const fFloor = Math.fround(floor);

  let visCount = 0;
  let allSumX = 0;
  let allSumY = 0;
  let minX = Infinity;
  let maxX = -Infinity;
  let minY = Infinity;
  let maxY = -Infinity;

  for (let k = 0; k < TKP1_KEYPOINT_COUNT; k++) {
    const c = pose.values[base + k * 3 + 2]!;
    if (c <= fFloor) continue;
    const x = pose.values[base + k * 3]!;
    const y = pose.values[base + k * 3 + 1]!;
    visCount++;
    allSumX += x;
    allSumY += y;
    if (x < minX) minX = x;
    if (x > maxX) maxX = x;
    if (y < minY) minY = y;
    if (y > maxY) maxY = y;
  }

  if (visCount < 4) return null;

  let torsoCount = 0;
  let torsoX = 0;
  let torsoY = 0;
  for (const k of TORSO_JOINTS) {
    if (pose.values[base + k * 3 + 2]! > fFloor) {
      torsoX += pose.values[base + k * 3]!;
      torsoY += pose.values[base + k * 3 + 1]!;
      torsoCount++;
    }
  }

  const cx = torsoCount >= 2 ? torsoX / torsoCount : allSumX / visCount;
  const cy = torsoCount >= 2 ? torsoY / torsoCount : allSumY / visCount;
  return { cx, cy, w: maxX - minX, h: maxY - minY };
}

function limbStepBetween(pose: Pose, prevFrame: number, frame: number, floor: number): number {
  const fFloor = Math.fround(floor);
  const b0 = prevFrame * TKP1_KEYPOINT_COUNT * 3;
  const b1 = frame * TKP1_KEYPOINT_COUNT * 3;
  let sum = 0;
  let n = 0;
  for (const k of LIMB_TIP_JOINTS) {
    if (pose.values[b0 + k * 3 + 2]! > fFloor && pose.values[b1 + k * 3 + 2]! > fFloor) {
      const dx = pose.values[b1 + k * 3]! - pose.values[b0 + k * 3]!;
      const dy = pose.values[b1 + k * 3 + 1]! - pose.values[b0 + k * 3 + 1]!;
      sum += Math.hypot(dx, dy);
      n++;
    }
  }
  return n > 0 ? sum / n : 0;
}

/**
 * Segments a single-skeleton-per-frame pose stream into spatially consistent
 * person tracklets and computes a stabilized active track per frame to suppress
 * rapid bystander flashing.
 */
export function segmentPoseTracks(pose: Pose, floor = CONFIDENCE_FLOOR, maxGapFrames = 40): TrackAnalysis {
  const n = pose.frameCount;
  const frameTrack = new Int32Array(n).fill(-1);
  const activeTrackPerFrame = new Int32Array(n).fill(-1);
  const frameCx = new Float32Array(n);
  const frameCy = new Float32Array(n);
  const frameInv = new Uint8Array(n);

  interface MutableTrack {
    id: number;
    firstFrame: number;
    lastFrame: number;
    frameCount: number;
    motion: number;
    x: number;
    y: number;
    vx: number;
    vy: number;
    h: number;
    sumX: number;
    sumY: number;
    sumH: number;
  }

  const tracks: MutableTrack[] = [];

  for (let f = 0; f < n; f++) {
    const obs = poseObservationAt(pose, f, floor);
    if (!obs) continue;

    frameCx[f] = obs.cx;
    frameCy[f] = obs.cy;
    frameInv[f] = isInvertedPose(pose, f, floor) ? 1 : 0;

    let best: MutableTrack | null = null;
    let bestDist = Infinity;

    for (const tr of tracks) {
      const dt = f - tr.lastFrame;
      if (dt <= 0 || dt > maxGapFrames) continue;
      const predSteps = Math.min(dt, 5);
      const px = tr.x + tr.vx * predSteps;
      const py = tr.y + tr.vy * predSteps;
      const dPred = Math.hypot(obs.cx - px, obs.cy - py);
      const dRaw = Math.hypot(obs.cx - tr.x, obs.cy - tr.y);
      const d = Math.min(dPred, dRaw);
      const scale = Math.max(obs.h, tr.h, 0.08);
      const thresh = Math.min(0.30, Math.max(0.10, scale * 1.1) + 0.015 * (dt - 1));
      if (d <= thresh && d < bestDist) {
        bestDist = d;
        best = tr;
      }
    }

    if (!best) {
      const tr: MutableTrack = {
        id: tracks.length,
        firstFrame: f,
        lastFrame: f,
        frameCount: 1,
        motion: 0,
        x: obs.cx,
        y: obs.cy,
        vx: 0,
        vy: 0,
        h: obs.h,
        sumX: obs.cx,
        sumY: obs.cy,
        sumH: obs.h,
      };
      tracks.push(tr);
      frameTrack[f] = tr.id;
    } else {
      const dt = f - best.lastFrame;
      const torsoStep = Math.hypot(obs.cx - best.x, obs.cy - best.y);
      const limbStep = dt <= 3 ? limbStepBetween(pose, best.lastFrame, f, floor) : 0;
      if (dt <= 5) {
        best.vx = 0.5 * best.vx + 0.5 * ((obs.cx - best.x) / dt);
        best.vy = 0.5 * best.vy + 0.5 * ((obs.cy - best.y) / dt);
      } else {
        best.vx *= 0.2;
        best.vy *= 0.2;
      }
      best.x = obs.cx;
      best.y = obs.cy;
      best.h = 0.7 * best.h + 0.3 * obs.h;
      best.lastFrame = f;
      best.frameCount++;
      best.motion += torsoStep + limbStep * 0.5;
      best.sumX += obs.cx;
      best.sumY += obs.cy;
      best.sumH += obs.h;
      frameTrack[f] = best.id;
    }
  }

  // Stabilized active track selection per frame using a +/- 35f sliding window.
  // Scoring uses true spatial displacement span (max-min torso travel) +
  // inversion frames so moving/tricking athletes beat jittery stationary bystanders.
  const WINDOW = 35;
  const HYST_RADIUS = 10;
  let curr = -1;
  interface WindowStat {
    count: number;
    minX: number;
    maxX: number;
    minY: number;
    maxY: number;
    inv: number;
  }
  const stats = new Map<number, WindowStat>();

  for (let f = 0; f < n; f++) {
    stats.clear();
    const lo = Math.max(0, f - WINDOW);
    const hi = Math.min(n - 1, f + WINDOW);
    for (let j = lo; j <= hi; j++) {
      const tid = frameTrack[j]!;
      if (tid < 0) continue;
      const cx = frameCx[j]!;
      const cy = frameCy[j]!;
      const inv = frameInv[j]!;
      let st = stats.get(tid);
      if (!st) {
        st = { count: 1, minX: cx, maxX: cx, minY: cy, maxY: cy, inv };
        stats.set(tid, st);
      } else {
        st.count++;
        if (cx < st.minX) st.minX = cx;
        if (cx > st.maxX) st.maxX = cx;
        if (cy < st.minY) st.minY = cy;
        if (cy > st.maxY) st.maxY = cy;
        st.inv += inv;
      }
    }
    if (stats.size === 0) {
      curr = -1;
      activeTrackPerFrame[f] = -1;
      continue;
    }

    let currSeenNear = false;
    if (curr >= 0 && stats.has(curr)) {
      const nLo = Math.max(0, f - HYST_RADIUS);
      const nHi = Math.min(n - 1, f + HYST_RADIUS);
      for (let j = nLo; j <= nHi; j++) {
        if (frameTrack[j] === curr) {
          currSeenNear = true;
          break;
        }
      }
    }

    let bestTid = -1;
    let bestScore = -1;
    for (const [tid, st] of stats) {
      const netSpan = Math.hypot(st.maxX - st.minX, st.maxY - st.minY);
      let score = netSpan * 4.0 + st.inv * 0.15 + Math.sqrt(st.count) * 0.04;
      if (tid === curr && currSeenNear) score *= 1.2;
      if (score > bestScore) {
        bestScore = score;
        bestTid = tid;
      }
    }
    curr = bestTid;
    activeTrackPerFrame[f] = bestTid;
  }

  let rawSwitchCount = 0;
  let prevRaw = -1;
  let stabilizedSwitchCount = 0;
  let prevStab = -1;
  for (let f = 0; f < n; f++) {
    const r = frameTrack[f]!;
    if (r >= 0) {
      if (prevRaw >= 0 && r !== prevRaw) rawSwitchCount++;
      prevRaw = r;
    }
    const s = activeTrackPerFrame[f]!;
    if (s >= 0) {
      if (prevStab >= 0 && s !== prevStab) stabilizedSwitchCount++;
      prevStab = s;
    }
  }

  const outTracks: PoseTrack[] = tracks.map((t) => ({
    id: t.id,
    firstFrame: t.firstFrame,
    lastFrame: t.lastFrame,
    frameCount: t.frameCount,
    motion: t.motion,
    avgCenter: { x: t.sumX / t.frameCount, y: t.sumY / t.frameCount },
    avgHeight: t.sumH / t.frameCount,
  }));

  return {
    tracks: outTracks,
    frameTrack,
    activeTrackPerFrame,
    rawSwitchCount,
    stabilizedSwitchCount,
  };
}

/** Tracks present near `frame`, sorted by local activity descending. */
export function nearbyTracksAt(analysis: TrackAnalysis, frame: number, radius = 40): PoseTrack[] {
  const n = analysis.frameTrack.length;
  if (n === 0) return [];
  const lo = Math.max(0, frame - radius);
  const hi = Math.min(n - 1, frame + radius);
  const counts = new Map<number, number>();
  for (let j = lo; j <= hi; j++) {
    const tid = analysis.frameTrack[j]!;
    if (tid >= 0) counts.set(tid, (counts.get(tid) ?? 0) + 1);
  }
  const result: PoseTrack[] = [];
  for (const [tid, cnt] of counts) {
    if (cnt < 2 && counts.size > 1) continue;
    const tr = analysis.tracks[tid];
    if (tr) result.push(tr);
  }
  result.sort((a, b) => (counts.get(b.id) ?? 0) * (1 + b.motion) - (counts.get(a.id) ?? 0) * (1 + a.motion));
  return result;
}

function interpolateSkeletons(a: NonGapSkeleton, b: NonGapSkeleton, t: number): NonGapSkeleton {
  const points: ({ x: number; y: number } | null)[] = [];
  for (let k = 0; k < TKP1_KEYPOINT_COUNT; k++) {
    const pa = a.points[k];
    const pb = b.points[k];
    if (pa && pb) {
      points.push({ x: pa.x + (pb.x - pa.x) * t, y: pa.y + (pb.y - pa.y) * t });
    } else if (pa && t <= 0.5) {
      points.push(pa);
    } else if (pb && t > 0.5) {
      points.push(pb);
    } else {
      points.push(null);
    }
  }
  const edges = SKELETON_EDGES.filter(([u, v]) => points[u] !== null && points[v] !== null);
  return { gap: false, points, edges };
}

/**
 * Resolves the skeleton to display for `targetTrackId` at `frame`.
 * Genuine gaps and unusable frames are preserved honestly; only flashes to a
 * DIFFERENT person track are suppressed or smoothly bridged.
 */
export function resolveTrackedSkeleton(
  pose: Pose,
  analysis: TrackAnalysis,
  frame: number,
  targetTrackId: number,
  floor = CONFIDENCE_FLOOR,
  maxBridgeGap = 12,
): TrackedSkeletonResult {
  const raw = skeletonAt(pose, frame, floor);
  if (raw.gap) return { kind: "gap" };
  const curTrack = analysis.frameTrack[frame] ?? -1;
  if (targetTrackId < 0 || curTrack < 0 || curTrack === targetTrackId) {
    return { kind: "real", skeleton: raw, trackId: curTrack };
  }

  // Frame belongs to a different person (bystander flash): search nearby frames
  // on targetTrackId to smoothly bridge across the flash.
  let prevF = -1;
  for (let j = frame - 1; j >= Math.max(0, frame - maxBridgeGap); j--) {
    if (analysis.frameTrack[j] === targetTrackId) {
      prevF = j;
      break;
    }
  }
  let nextF = -1;
  for (let j = frame + 1; j <= Math.min(pose.frameCount - 1, frame + maxBridgeGap); j++) {
    if (analysis.frameTrack[j] === targetTrackId) {
      nextF = j;
      break;
    }
  }

  if (prevF >= 0 && nextF >= 0 && nextF - prevF <= maxBridgeGap) {
    const sa = skeletonAt(pose, prevF, floor);
    const sb = skeletonAt(pose, nextF, floor);
    if (!sa.gap && !sb.gap) {
      const t = (frame - prevF) / (nextF - prevF);
      return { kind: "bridged", skeleton: interpolateSkeletons(sa, sb, t), trackId: targetTrackId };
    }
  }
  if (prevF >= 0 && frame - prevF <= 5) {
    const sa = skeletonAt(pose, prevF, floor);
    if (!sa.gap) return { kind: "bridged", skeleton: sa, trackId: targetTrackId };
  }
  if (nextF >= 0 && nextF - frame <= 3) {
    const sb = skeletonAt(pose, nextF, floor);
    if (!sb.gap) return { kind: "bridged", skeleton: sb, trackId: targetTrackId };
  }
  return { kind: "filtered-other", trackId: curTrack };
}

/**
 * Matches a secondary engine's pose at `frame` against the focused person's
 * spatial anchor so side-by-side / overlay comparisons stay on the same athlete
 * without hiding genuine dropouts.
 */
export function resolveMatchedSkeleton(
  pose: Pose,
  analysis: TrackAnalysis,
  frame: number,
  anchor: PoseObservation | null,
  floor = CONFIDENCE_FLOOR,
): TrackedSkeletonResult {
  const raw = skeletonAt(pose, frame, floor);
  if (raw.gap) return { kind: "gap" };
  const curTrack = analysis.frameTrack[frame] ?? -1;
  if (!anchor) return { kind: "real", skeleton: raw, trackId: curTrack };
  const obs = poseObservationAt(pose, frame, floor);
  if (!obs) return { kind: "real", skeleton: raw, trackId: curTrack };
  const dist = Math.hypot(obs.cx - anchor.cx, obs.cy - anchor.cy);
  const maxDist = Math.max(0.22, Math.max(anchor.h, obs.h) * 1.8);
  if (dist <= maxDist) {
    return { kind: "real", skeleton: raw, trackId: curTrack };
  }
  return { kind: "filtered-other", trackId: curTrack };
}

/**
 * Computes a smooth, aspect-preserving normalized crop viewport centered on
 * `targetTrackId` around `frame`, ignoring bystander frames.
 */
export function computeFollowCamera(
  pose: Pose,
  analysis: TrackAnalysis,
  frame: number,
  targetTrackId: number,
  floor = CONFIDENCE_FLOOR,
): CameraViewport {
  const n = pose.frameCount;
  if (n === 0) return FULL_VIEWPORT;

  const RADIUS = 8;
  let wSum = 0;
  let cxSum = 0;
  let cySum = 0;
  let spanMax = 0;

  const accumulate = (j: number, weight: number) => {
    const obs = poseObservationAt(pose, j, floor);
    if (!obs) return;
    wSum += weight;
    cxSum += obs.cx * weight;
    cySum += obs.cy * weight;
    const span = Math.max(obs.w, obs.h);
    if (span > spanMax) spanMax = span;
  };

  const lo = Math.max(0, frame - RADIUS);
  const hi = Math.min(n - 1, frame + RADIUS);
  for (let j = lo; j <= hi; j++) {
    if (targetTrackId >= 0 && analysis.frameTrack[j] !== targetTrackId) continue;
    const weight = 1 / (1 + Math.abs(j - frame) * 0.35);
    accumulate(j, weight);
  }

  // If the target track had no frames inside +/- RADIUS, fall back to its nearest frame or average.
  if (wSum === 0 && targetTrackId >= 0) {
    const tr = analysis.tracks[targetTrackId];
    if (tr) {
      cxSum = tr.avgCenter.x;
      cySum = tr.avgCenter.y;
      spanMax = tr.avgHeight;
      wSum = 1;
    }
  }
  if (wSum === 0) return FULL_VIEWPORT;

  const cx = cxSum / wSum;
  const cy = cySum / wSum;
  const crop = Math.min(1, Math.max(0.26, spanMax * 2.8));
  if (crop >= 0.96) return FULL_VIEWPORT;

  const x = Math.max(0, Math.min(1 - crop, cx - crop / 2));
  const y = Math.max(0, Math.min(1 - crop, cy - crop / 2));
  return { x, y, w: crop, h: crop };
}

// ============================================================================
// True multi-person (.people.jsonl.gz) decoding, 1-to-1 tracking & colors
// ============================================================================

export interface PersonColor {
  bone: string;
  joint: string;
  chipBg: string;
  chipText: string;
}

export const PERSON_PALETTE: readonly PersonColor[] = [
  { bone: "#38bdf8", joint: "#e0f2fe", chipBg: "rgba(56, 189, 248, 0.22)", chipText: "#bae6fd" }, // cyan
  { bone: "#f97316", joint: "#ffedd5", chipBg: "rgba(249, 115, 22, 0.22)", chipText: "#fed7aa" }, // orange
  { bone: "#22c55e", joint: "#dcfce7", chipBg: "rgba(34, 197, 94, 0.22)", chipText: "#bbf7d0" }, // green
  { bone: "#a855f7", joint: "#f3e8ff", chipBg: "rgba(168, 85, 247, 0.24)", chipText: "#e9d5ff" }, // purple
  { bone: "#f43f5e", joint: "#ffe4e6", chipBg: "rgba(244, 63, 94, 0.22)", chipText: "#fecdd3" }, // rose
  { bone: "#eab308", joint: "#fef9c3", chipBg: "rgba(234, 179, 8, 0.22)", chipText: "#fef08a" }, // gold
  { bone: "#14b8a6", joint: "#ccfbf1", chipBg: "rgba(20, 184, 166, 0.22)", chipText: "#99f6e4" }, // teal
  { bone: "#ec4899", joint: "#fce7f3", chipBg: "rgba(236, 72, 153, 0.22)", chipText: "#fbcfe8" }, // pink
];

export function personColor(trackId: number): PersonColor {
  const idx = ((trackId % PERSON_PALETTE.length) + PERSON_PALETTE.length) % PERSON_PALETTE.length;
  return PERSON_PALETTE[idx]!;
}

export interface MultiPersonTrack {
  id: number;
  firstFrame: number;
  lastFrame: number;
  frameCount: number;
  avgCenter: { x: number; y: number };
  avgHeight: number;
  motion: number;
  invertedCount: number;
  /** Merged contiguous [start, end) frame spans for timeline swimlanes. */
  runs: [number, number][];
}

export interface TrackedPersonDetection {
  trackId: number;
  skeleton: NonGapSkeleton;
  obs: PoseObservation;
  box: [number, number, number, number] | null;
  visibleJoints: number;
  usable: boolean;
  inverted: boolean;
}

export interface MultiPersonPose {
  width: number;
  height: number;
  frameCount: number;
  frames: TrackedPersonDetection[][];
  tracks: MultiPersonTrack[];
}

interface RawPeoplePerson {
  box?: number[];
  detectorScore?: number;
  keypoints?: number[][];
}

interface RawPeopleLine {
  width?: number;
  height?: number;
  frameIndex?: number;
  timestamp?: number;
  people?: RawPeoplePerson[];
}

function boxIoU(a: [number, number, number, number] | null, b: [number, number, number, number] | null): number {
  if (!a || !b) return 0;
  const ix1 = Math.max(a[0], b[0]);
  const iy1 = Math.max(a[1], b[1]);
  const ix2 = Math.min(a[2], b[2]);
  const iy2 = Math.min(a[3], b[3]);
  const iw = Math.max(0, ix2 - ix1);
  const ih = Math.max(0, iy2 - iy1);
  const inter = iw * ih;
  if (inter <= 0) return 0;
  const areaA = Math.max(0, a[2] - a[0]) * Math.max(0, a[3] - a[1]);
  const areaB = Math.max(0, b[2] - b[0]) * Math.max(0, b[3] - b[1]);
  const union = areaA + areaB - inter;
  return union > 0 ? inter / union : 0;
}

function parseDetection(raw: RawPeoplePerson, fFloor: number): Omit<TrackedPersonDetection, "trackId"> | null {
  const kps = raw.keypoints;
  if (!Array.isArray(kps) || kps.length < TKP1_KEYPOINT_COUNT) return null;

  const points: ({ x: number; y: number } | null)[] = [];
  let visCount = 0;
  let allSumX = 0;
  let allSumY = 0;
  let minX = Infinity;
  let maxX = -Infinity;
  let minY = Infinity;
  let maxY = -Infinity;

  for (let k = 0; k < TKP1_KEYPOINT_COUNT; k++) {
    const entry = kps[k];
    const x = entry?.[0] ?? 0;
    const y = entry?.[1] ?? 0;
    const c = Math.fround(entry?.[2] ?? 0);
    if (c > fFloor) {
      points.push({ x, y });
      visCount++;
      allSumX += x;
      allSumY += y;
      if (x < minX) minX = x;
      if (x > maxX) maxX = x;
      if (y < minY) minY = y;
      if (y > maxY) maxY = y;
    } else {
      points.push(null);
    }
  }

  if (visCount === 0) return null;

  const edges = SKELETON_EDGES.filter(([a, b]) => points[a] !== null && points[b] !== null);
  let torsoCount = 0;
  let torsoX = 0;
  let torsoY = 0;
  for (const k of TORSO_JOINTS) {
    const pt = points[k];
    if (pt) {
      torsoX += pt.x;
      torsoY += pt.y;
      torsoCount++;
    }
  }

  const box: [number, number, number, number] | null =
    Array.isArray(raw.box) && raw.box.length === 4
      ? [raw.box[0]!, raw.box[1]!, raw.box[2]!, raw.box[3]!]
      : null;

  const cx = torsoCount >= 2 ? torsoX / torsoCount : allSumX / visCount;
  const cy = torsoCount >= 2 ? torsoY / torsoCount : allSumY / visCount;
  const w = box ? Math.max(0.01, box[2] - box[0]) : Math.max(0.01, maxX - minX);
  const h = box ? Math.max(0.02, box[3] - box[1]) : Math.max(0.02, maxY - minY);

  let inverted = false;
  if (points[5] && points[6] && points[11] && points[12]) {
    const shY = 0.5 * (points[5]!.y + points[6]!.y);
    const hipY = 0.5 * (points[11]!.y + points[12]!.y);
    inverted = hipY < shY + 0.01;
  }

  return {
    skeleton: { gap: false, points, edges },
    obs: { cx, cy, w, h },
    box,
    visibleJoints: visCount,
    usable: visCount >= USABLE_MIN_JOINTS,
    inverted,
  };
}

function buildTrackRuns(frameIndices: number[], bridgeGap = 3): [number, number][] {
  if (frameIndices.length === 0) return [];
  const runs: [number, number][] = [];
  let start = frameIndices[0]!;
  let prev = start;
  for (let i = 1; i < frameIndices.length; i++) {
    const f = frameIndices[i]!;
    if (f - prev > bridgeGap) {
      runs.push([start, prev + 1]);
      start = f;
    }
    prev = f;
  }
  runs.push([start, prev + 1]);
  return runs;
}

/**
 * Decodes a gzipped `.people.jsonl.gz` multi-person sidecar and assigns stable
 * persistent track IDs across frames via 1-to-1 greedy IoU + torso tracking.
 */
export async function decodePeoplePose(
  gzipped: Uint8Array<ArrayBuffer>,
  floor = CONFIDENCE_FLOOR,
  maxGapFrames = 25,
): Promise<MultiPersonPose> {
  const bytes = await gunzipCapped(gzipped);
  const text = new TextDecoder().decode(bytes);
  const rawLines = text.split("\n");

  let width = 0;
  let height = 0;
  const fFloor = Math.fround(floor);
  const perFrameRaw: Omit<TrackedPersonDetection, "trackId">[][] = [];

  for (let i = 0; i < rawLines.length; i++) {
    const line = rawLines[i]!.trim();
    if (!line) continue;
    let parsed: RawPeopleLine;
    try {
      parsed = JSON.parse(line) as RawPeopleLine;
    } catch {
      throw new PoseError("invalid JSON in multi-person pose file");
    }
    if (perFrameRaw.length === 0 && parsed.people === undefined && typeof parsed.width === "number") {
      width = parsed.width;
      height = parsed.height ?? 0;
      continue;
    }
    const dets: Omit<TrackedPersonDetection, "trackId">[] = [];
    for (const p of parsed.people ?? []) {
      const det = parseDetection(p, fFloor);
      if (det) dets.push(det);
    }
    perFrameRaw.push(dets);
  }

  interface MutableMPTrack {
    id: number;
    firstFrame: number;
    lastFrame: number;
    frameCount: number;
    x: number;
    y: number;
    vx: number;
    vy: number;
    h: number;
    box: [number, number, number, number] | null;
    sumX: number;
    sumY: number;
    sumH: number;
    minX: number;
    maxX: number;
    minY: number;
    maxY: number;
    invertedCount: number;
    framesSeen: number[];
  }

  const tracks: MutableMPTrack[] = [];
  const frames: TrackedPersonDetection[][] = new Array(perFrameRaw.length);

  for (let f = 0; f < perFrameRaw.length; f++) {
    const dets = perFrameRaw[f]!;
    if (dets.length === 0) {
      frames[f] = [];
      continue;
    }

    // Build all valid (detIdx, trackIdx, cost) edges and match greedily 1-to-1.
    const candidates: { di: number; ti: number; cost: number }[] = [];
    for (let ti = 0; ti < tracks.length; ti++) {
      const tr = tracks[ti]!;
      const dt = f - tr.lastFrame;
      if (dt <= 0 || dt > maxGapFrames) continue;
      const predSteps = Math.min(dt, 4);
      const px = tr.x + tr.vx * predSteps;
      const py = tr.y + tr.vy * predSteps;

      for (let di = 0; di < dets.length; di++) {
        const det = dets[di]!;
        const dPred = Math.hypot(det.obs.cx - px, det.obs.cy - py);
        const dRaw = Math.hypot(det.obs.cx - tr.x, det.obs.cy - tr.y);
        const dist = Math.min(dPred, dRaw);
        const iou = dt <= 3 ? boxIoU(det.box, tr.box) : 0;
        const scale = Math.max(det.obs.h, tr.h, 0.08);
        const thresh = Math.min(0.28, Math.max(0.09, scale * 1.05) + 0.012 * (dt - 1));
        if (dist <= thresh || iou >= 0.25) {
          const cost = dist - iou * 0.12;
          candidates.push({ di, ti, cost });
        }
      }
    }

    candidates.sort((a, b) => a.cost - b.cost);
    const matchedDet = new Int32Array(dets.length).fill(-1);
    const matchedTrack = new Set<number>();

    for (const c of candidates) {
      if (matchedDet[c.di] !== -1 || matchedTrack.has(c.ti)) continue;
      matchedDet[c.di] = c.ti;
      matchedTrack.add(c.ti);
    }

    const frameDets: TrackedPersonDetection[] = [];
    for (let di = 0; di < dets.length; di++) {
      const det = dets[di]!;
      let ti = matchedDet[di]!;
      if (ti === -1) {
        ti = tracks.length;
        tracks.push({
          id: ti,
          firstFrame: f,
          lastFrame: f,
          frameCount: 1,
          x: det.obs.cx,
          y: det.obs.cy,
          vx: 0,
          vy: 0,
          h: det.obs.h,
          box: det.box,
          sumX: det.obs.cx,
          sumY: det.obs.cy,
          sumH: det.obs.h,
          minX: det.obs.cx,
          maxX: det.obs.cx,
          minY: det.obs.cy,
          maxY: det.obs.cy,
          invertedCount: det.inverted ? 1 : 0,
          framesSeen: [f],
        });
      } else {
        const tr = tracks[ti]!;
        const dt = f - tr.lastFrame;
        if (dt <= 5) {
          tr.vx = 0.5 * tr.vx + 0.5 * ((det.obs.cx - tr.x) / dt);
          tr.vy = 0.5 * tr.vy + 0.5 * ((det.obs.cy - tr.y) / dt);
        } else {
          tr.vx *= 0.2;
          tr.vy *= 0.2;
        }
        tr.x = det.obs.cx;
        tr.y = det.obs.cy;
        tr.h = 0.7 * tr.h + 0.3 * det.obs.h;
        tr.box = det.box;
        tr.lastFrame = f;
        tr.frameCount++;
        tr.sumX += det.obs.cx;
        tr.sumY += det.obs.cy;
        tr.sumH += det.obs.h;
        if (det.obs.cx < tr.minX) tr.minX = det.obs.cx;
        if (det.obs.cx > tr.maxX) tr.maxX = det.obs.cx;
        if (det.obs.cy < tr.minY) tr.minY = det.obs.cy;
        if (det.obs.cy > tr.maxY) tr.maxY = det.obs.cy;
        if (det.inverted) tr.invertedCount++;
        tr.framesSeen.push(f);
      }
      frameDets.push({ ...det, trackId: ti });
    }
    frames[f] = frameDets;
  }

  const outTracks: MultiPersonTrack[] = tracks.map((t) => ({
    id: t.id,
    firstFrame: t.firstFrame,
    lastFrame: t.lastFrame,
    frameCount: t.frameCount,
    avgCenter: { x: t.sumX / t.frameCount, y: t.sumY / t.frameCount },
    avgHeight: t.sumH / t.frameCount,
    motion: Math.hypot(t.maxX - t.minX, t.maxY - t.minY) + t.invertedCount * 0.08,
    invertedCount: t.invertedCount,
    runs: buildTrackRuns(t.framesSeen),
  }));

  return { width, height, frameCount: frames.length, frames, tracks: outTracks };
}

/** Tracks present near `frame` in a MultiPersonPose, sorted by activity descending. */
export function nearbyMultiTracksAt(mp: MultiPersonPose, frame: number, radius = 45): MultiPersonTrack[] {
  const n = mp.frameCount;
  if (n === 0) return [];
  const lo = Math.max(0, frame - radius);
  const hi = Math.min(n - 1, frame + radius);
  const localSpan = new Map<number, { count: number; minX: number; maxX: number; minY: number; maxY: number; inv: number }>();

  for (let j = lo; j <= hi; j++) {
    for (const det of mp.frames[j] ?? []) {
      const st = localSpan.get(det.trackId);
      if (!st) {
        localSpan.set(det.trackId, {
          count: 1,
          minX: det.obs.cx,
          maxX: det.obs.cx,
          minY: det.obs.cy,
          maxY: det.obs.cy,
          inv: det.inverted ? 1 : 0,
        });
      } else {
        st.count++;
        if (det.obs.cx < st.minX) st.minX = det.obs.cx;
        if (det.obs.cx > st.maxX) st.maxX = det.obs.cx;
        if (det.obs.cy < st.minY) st.minY = det.obs.cy;
        if (det.obs.cy > st.maxY) st.maxY = det.obs.cy;
        if (det.inverted) st.inv++;
      }
    }
  }

  const tracks: { track: MultiPersonTrack; score: number }[] = [];
  for (const [tid, st] of localSpan) {
    if (st.count < 2 && localSpan.size > 1) continue;
    const track = mp.tracks[tid];
    if (!track) continue;
    const score = Math.hypot(st.maxX - st.minX, st.maxY - st.minY) * 4 + st.inv * 0.15 + Math.sqrt(st.count) * 0.04;
    tracks.push({ track, score });
  }
  tracks.sort((a, b) => b.score - a.score);
  return tracks.map((x) => x.track);
}

/** Smooth aspect-preserving follow camera for one selected multi-person track. */
export function computeMultiFollowCamera(
  mp: MultiPersonPose,
  frame: number,
  trackId: number,
): CameraViewport {
  const RADIUS = 8;
  const lo = Math.max(0, frame - RADIUS);
  const hi = Math.min(mp.frameCount - 1, frame + RADIUS);
  let wSum = 0;
  let cxSum = 0;
  let cySum = 0;
  let spanMax = 0;

  for (let j = lo; j <= hi; j++) {
    const det = (mp.frames[j] ?? []).find((d) => d.trackId === trackId);
    if (!det) continue;
    const weight = 1 / (1 + Math.abs(j - frame) * 0.35);
    wSum += weight;
    cxSum += det.obs.cx * weight;
    cySum += det.obs.cy * weight;
    const span = Math.max(det.obs.w, det.obs.h);
    if (span > spanMax) spanMax = span;
  }

  if (wSum === 0) {
    const tr = mp.tracks[trackId];
    if (!tr) return FULL_VIEWPORT;
    cxSum = tr.avgCenter.x;
    cySum = tr.avgCenter.y;
    spanMax = tr.avgHeight;
    wSum = 1;
  }

  const cx = cxSum / wSum;
  const cy = cySum / wSum;
  const crop = Math.min(1, Math.max(0.26, spanMax * 2.8));
  if (crop >= 0.96) return FULL_VIEWPORT;

  const x = Math.max(0, Math.min(1 - crop, cx - crop / 2));
  const y = Math.max(0, Math.min(1 - crop, cy - crop / 2));
  return { x, y, w: crop, h: crop };
}

/**
 * Matches detections in a secondary engine at `frame` to reference detections
 * so the same physical person gets the same color on both side-by-side panes.
 */
export function alignSecondaryPeopleColors(
  secondaryDets: TrackedPersonDetection[],
  refDets: TrackedPersonDetection[],
): { det: TrackedPersonDetection; displayTrackId: number }[] {
  if (refDets.length === 0) {
    return secondaryDets.map((det) => ({ det, displayTrackId: det.trackId }));
  }
  const pairs: { si: number; ri: number; dist: number }[] = [];
  for (let si = 0; si < secondaryDets.length; si++) {
    const s = secondaryDets[si]!;
    for (let ri = 0; ri < refDets.length; ri++) {
      const r = refDets[ri]!;
      const dist = Math.hypot(s.obs.cx - r.obs.cx, s.obs.cy - r.obs.cy);
      const maxDist = Math.max(0.18, Math.max(s.obs.h, r.obs.h) * 1.5);
      if (dist <= maxDist) pairs.push({ si, ri, dist });
    }
  }
  pairs.sort((a, b) => a.dist - b.dist);
  const usedS = new Set<number>();
  const usedR = new Set<number>();
  const assigned = new Map<number, number>();
  for (const p of pairs) {
    if (usedS.has(p.si) || usedR.has(p.ri)) continue;
    usedS.add(p.si);
    usedR.add(p.ri);
    assigned.set(p.si, refDets[p.ri]!.trackId);
  }
  return secondaryDets.map((det, si) => ({
    det,
    displayTrackId: assigned.get(si) ?? det.trackId + 100,
  }));
}

