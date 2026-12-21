// The admin player's decoding and playback math (pose.ts), against blobs
// built with the TKP1 encoder below (POSE_FORMAT.md).

import { describe, expect, test } from "bun:test";
import {
  CONFIDENCE_FLOOR,
  type Pose,
  PoseError,
  advance,
  analyzeComparison,
  decodePose,
  formatSeconds,
  gapRuns,
  gunzipCapped,
  skeletonAt,
} from "./pose";
import {
  CANONICAL_HZ,
  type DecodedTkp1,
  TKP1_FRAME_BYTES,
  TKP1_HEADER_BYTES,
  TKP1_KEYPOINT_COUNT,
  TKP1_VERSION,
  Tkp1Error,
} from "./tkp1-codec";

// The 24-byte header and the frames, as the farm writes a canonical blob.
function encodeTkp1(decoded: DecodedTkp1): Uint8Array<ArrayBuffer> {
  const out = new Uint8Array(TKP1_HEADER_BYTES + TKP1_FRAME_BYTES * decoded.frameCount);
  const view = new DataView(out.buffer);
  out[0] = 0x54; out[1] = 0x4b; out[2] = 0x50; out[3] = 0x31; // "TKP1"
  view.setUint16(4, TKP1_VERSION, true);
  view.setUint16(6, TKP1_KEYPOINT_COUNT, true);
  view.setUint32(8, decoded.frameCount, true);
  view.setFloat32(12, CANONICAL_HZ, true);
  view.setFloat32(16, decoded.sourceSampleRateHz, true);
  view.setUint32(20, 0, true);
  for (let i = 0; i < decoded.frameCount; i++) {
    out.set(decoded.frames[i]!, TKP1_HEADER_BYTES + i * TKP1_FRAME_BYTES);
  }
  return out;
}

// One frame with the given keypoints set to (x, y, confidence).
function frame(points: Record<number, [number, number, number]>): Uint8Array<ArrayBuffer> {
  const out = new Uint8Array(TKP1_FRAME_BYTES);
  const view = new DataView(out.buffer);
  for (const [k, [x, y, c]] of Object.entries(points)) {
    view.setFloat32(Number(k) * 12, x, true);
    view.setFloat32(Number(k) * 12 + 4, y, true);
    view.setFloat32(Number(k) * 12 + 8, c, true);
  }
  return out;
}

const GAP = new Uint8Array(TKP1_FRAME_BYTES);

function blob(frames: Uint8Array<ArrayBuffer>[]): Uint8Array<ArrayBuffer> {
  return Bun.gzipSync(encodeTkp1({ frameCount: frames.length, sourceSampleRateHz: 30, frames }));
}

describe("decodePose", () => {
  test("decodes values and gaps from a canonical blob", async () => {
    const pose = await decodePose(
      blob([frame({ 0: [0.5, 0.2, 0.95], 5: [0.45, 0.35, 0.9] }), GAP, frame({ 0: [0.51, 0.21, 0.94] })]),
    );
    expect(pose.frameCount).toBe(3);
    expect(pose.gaps).toEqual([false, true, false]);
    expect(pose.values).toHaveLength(3 * 51);
    expect(pose.values[0]).toBeCloseTo(0.5, 6);
    expect(pose.values[5 * 3 + 1]).toBeCloseTo(0.35, 6);
    expect(pose.values[2 * 51 + 2]).toBeCloseTo(0.94, 6);
  });

  test("rejects what the farm's decoder rejects", async () => {
    const bytes = encodeTkp1({ frameCount: 1, sourceSampleRateHz: 10, frames: [GAP] });
    bytes[0] = 0x58; // "XKP1"
    await expect(decodePose(Bun.gzipSync(bytes))).rejects.toBeInstanceOf(Tkp1Error);
    const truncated = encodeTkp1({ frameCount: 2, sourceSampleRateHz: 10, frames: [GAP, GAP] }).slice(0, 24 + 204);
    await expect(decodePose(Bun.gzipSync(truncated))).rejects.toBeInstanceOf(Tkp1Error);
  });

  test("refuses bytes that aren't gzip, and output over the cap", async () => {
    await expect(gunzipCapped(new Uint8Array([1, 2, 3, 4]))).rejects.toBeInstanceOf(PoseError);
    const big = Bun.gzipSync(new Uint8Array(4096));
    expect(await gunzipCapped(big, 4096)).toHaveLength(4096);
    await expect(gunzipCapped(big, 4095)).rejects.toThrow("decompresses past 4095 bytes");
  });
});

describe("skeletonAt", () => {
  test("draws only keypoints strictly above the confidence floor, and the bones between them", async () => {
    const pose = await decodePose(
      blob([
        frame({
          5: [0.4, 0.3, 0.9], // left shoulder
          6: [0.6, 0.3, 0.31], // right shoulder, just above: drawn
          7: [0.35, 0.45, CONFIDENCE_FLOOR], // left elbow, exactly at the floor: hidden, as in the app
          8: [0.65, 0.45, 0.29], // right elbow, under: hidden
          11: [0.42, 0.6, 0.8], // left hip
        }),
      ]),
    );
    const s = skeletonAt(pose, 0);
    if (s.gap) throw new Error("expected a pose");
    expect(s.points[5]).toEqual({ x: expect.closeTo(0.4, 6), y: expect.closeTo(0.3, 6) });
    expect(s.points[6]).not.toBeNull();
    expect(s.points[7]).toBeNull();
    expect(s.points[8]).toBeNull();
    expect(s.points.filter((p) => p !== null)).toHaveLength(3);
    expect(s.edges).toEqual([
      [5, 6],
      [5, 11],
    ]);
  });

  test("a gap frame draws nothing, and so does a frame out of range", async () => {
    const pose = await decodePose(blob([frame({ 0: [0.5, 0.5, 1] }), GAP]));
    expect(skeletonAt(pose, 0).gap).toBe(false);
    expect(skeletonAt(pose, 1)).toEqual({ gap: true });
    expect(skeletonAt(pose, 2)).toEqual({ gap: true });
  });
});

describe("playback", () => {
  test("advances at 10 Hz times the speed and stops on the last frame", () => {
    expect(advance(0, 100, 1, 50)).toEqual({ position: 1, ended: false });
    expect(advance(0, 1000, 0.5, 50)).toEqual({ position: 5, ended: false });
    expect(advance(10, 1000, 2, 50)).toEqual({ position: 30, ended: false });
    expect(advance(45, 1000, 1, 50)).toEqual({ position: 49, ended: true });
    expect(advance(0, 16, 1, 1)).toEqual({ position: 0, ended: true });
  });

  test("gap runs and time formatting", () => {
    expect(gapRuns([true, true, false, false, true, false, true])).toEqual([
      [0, 2],
      [4, 5],
      [6, 7],
    ]);
    expect(gapRuns([false, false])).toEqual([]);
    expect(formatSeconds(0)).toBe("0:00.0");
    expect(formatSeconds(65.25)).toBe("1:05.3");
    expect(formatSeconds(59.96)).toBe("1:00.0");
  });

  test("analyzeComparison classifies gap, unusable, inverted-drop, and leg-drop failures", () => {
    const makePose = (frames: [number, number, number][][]): Pose => {
      const values = new Float32Array(frames.length * 17 * 3);
      const gaps: boolean[] = [];
      frames.forEach((kps, fi) => {
        let allZero = true;
        for (let k = 0; k < 17; k++) {
          const [x, y, c] = kps[k] ?? [0, 0, 0];
          values[fi * 51 + k * 3] = x;
          values[fi * 51 + k * 3 + 1] = y;
          values[fi * 51 + k * 3 + 2] = c;
          if (c !== 0) allZero = false;
        }
        gaps.push(allZero);
      });
      return { frameCount: frames.length, values, gaps };
    };

    const upright = (): [number, number, number][] =>
      Array.from({ length: 17 }, (_, k) => [0.5, k < 11 ? 0.3 : 0.7, 0.9]);
    const inverted = (): [number, number, number][] =>
      Array.from({ length: 17 }, (_, k) => [0.5, k < 11 ? 0.7 : 0.3, 0.9]);
    const noLegs = (): [number, number, number][] =>
      Array.from({ length: 17 }, (_, k) => [0.5, k < 11 ? 0.3 : 0.7, k >= 13 ? 0.1 : 0.9]);
    const gap = (): [number, number, number][] => Array.from({ length: 17 }, () => [0, 0, 0]);

    const ref = makePose([upright(), upright(), inverted(), upright()]);
    const base = makePose([upright(), gap(), gap(), noLegs()]);

    const summary = analyzeComparison(base, ref);
    expect(summary.frameCount).toBe(4);
    expect(summary.refUsableCount).toBe(4);
    expect(summary.baseUsableCount).toBe(2);
    expect(summary.failures).toEqual([null, "gap", "inverted-drop", "leg-drop"]);
    expect(summary.failureCount).toBe(3);
    expect(summary.invertedDropCount).toBe(1);
    expect(summary.runs).toEqual([{ start: 1, end: 4, kind: "inverted-drop" }]);
  });
});

