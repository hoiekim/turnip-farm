import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  AdminError,
  type AdminEvalClip,
  type AdminSource,
  fetchPoseBlob,
  saveEvalClips,
} from "./api";
import {
  CANONICAL_HZ,
  CONFIDENCE_FLOOR,
  type CameraViewport,
  type ComparisonSummary,
  FULL_VIEWPORT,
  type FailureKind,
  type NonGapSkeleton,
  type Pose,
  type PoseObservation,
  type PoseTrack,
  type TrackAnalysis,
  type TrackedSkeletonResult,
  advance,
  analyzeComparison,
  computeFollowCamera,
  decodePose,
  formatSeconds,
  gapRuns,
  isInvertedPose,
  isUsablePose,
  nearbyTracksAt,
  poseObservationAt,
  resolveMatchedSkeleton,
  resolveTrackedSkeleton,
  segmentPoseTracks,
  skeletonAt,
  visibleJointCount,
} from "./pose";

const SPEEDS = [0.25, 0.5, 1, 2, 4] as const;

const ASPECTS = {
  portrait: { label: "9:16", width: 320, height: 568 },
  landscape: { label: "16:9", width: 568, height: 320 },
  square: { label: "1:1", width: 420, height: 420 },
} as const;
type Aspect = keyof typeof ASPECTS;
type ViewMode = "side-by-side" | "overlay" | "single";
type TrackMode = "stabilize" | "lock" | "raw";

const INSET = 0.08;

const FAILURE_LABELS: Record<FailureKind, string> = {
  "inverted-drop": "Inverted drop",
  gap: "Missing pose",
  unusable: "Low confidence (<6 joints)",
  "leg-drop": "Dropped legs",
};

const DEFAULT_TRICK_SUGGESTIONS = ["cork", "gainer", "cartfull", "hook", "scoot", "b-twist", "tdr", "aerial", "backflip", "webster"];

type EngineLoad =
  | { kind: "idle" }
  | { kind: "loading" }
  | { kind: "error"; message: string }
  | { kind: "ready"; pose: Pose };

function trackZoneLabel(x: number): string {
  if (x < 0.35) return "left";
  if (x > 0.65) return "right";
  return "center";
}

function drawSkeleton(
  ctx: CanvasRenderingContext2D,
  skeleton: NonGapSkeleton,
  cam: CameraViewport,
  ox: number,
  oy: number,
  w: number,
  h: number,
  opts: { boneColor: string; jointColor: string; dashed?: boolean; alpha?: number; lineWidth?: number; jointRadius?: number },
) {
  const at = (p: { x: number; y: number }) =>
    [ox + ((p.x - cam.x) / cam.w) * w, oy + ((p.y - cam.y) / cam.h) * h] as const;
  ctx.save();
  ctx.globalAlpha = opts.alpha ?? 1;
  ctx.strokeStyle = opts.boneColor;
  ctx.lineWidth = opts.lineWidth ?? 3.5;
  ctx.lineCap = "round";
  if (opts.dashed) ctx.setLineDash([7, 5]);
  for (const [a, b] of skeleton.edges) {
    const [x1, y1] = at(skeleton.points[a]!);
    const [x2, y2] = at(skeleton.points[b]!);
    ctx.beginPath();
    ctx.moveTo(x1, y1);
    ctx.lineTo(x2, y2);
    ctx.stroke();
  }
  ctx.setLineDash([]);
  const r = opts.jointRadius ?? 3.8;
  if (r > 0) {
    ctx.fillStyle = opts.jointColor;
    for (const point of skeleton.points) {
      if (!point) continue;
      const [x, y] = at(point);
      ctx.beginPath();
      ctx.arc(x, y, r, 0, Math.PI * 2);
      ctx.fill();
    }
  }
  ctx.restore();
}

function drawMotionTrail(
  ctx: CanvasRenderingContext2D,
  trailFrames: NonGapSkeleton[],
  cam: CameraViewport,
  ox: number,
  oy: number,
  w: number,
  h: number,
  boneColor: string,
  jointColor: string,
) {
  if (trailFrames.length === 0) return;
  const at = (p: { x: number; y: number }) =>
    [ox + ((p.x - cam.x) / cam.w) * w, oy + ((p.y - cam.y) / cam.h) * h] as const;

  // Draw up to 3 faint ghost skeletons immediately preceding the current frame.
  const ghostCount = Math.min(3, trailFrames.length);
  const startGhost = trailFrames.length - ghostCount;
  for (let i = startGhost; i < trailFrames.length; i++) {
    const step = i - startGhost + 1; // 1..ghostCount
    const alpha = (step / (ghostCount + 1)) * 0.24;
    drawSkeleton(ctx, trailFrames[i]!, cam, ox, oy, w, h, {
      boneColor,
      jointColor,
      alpha,
      lineWidth: 1.8,
      jointRadius: 0,
    });
  }

  // Draw smooth fading trajectory curves for ankles (15, 16) and wrists (9, 10).
  const tracedJoints = [15, 16, 9, 10] as const;
  ctx.save();
  ctx.lineCap = "round";
  ctx.lineJoin = "round";
  for (const k of tracedJoints) {
    let prev: readonly [number, number] | null = null;
    for (let i = 0; i < trailFrames.length; i++) {
      const pt = trailFrames[i]!.points[k];
      if (!pt) {
        prev = null;
        continue;
      }
      const cur = at(pt);
      if (prev) {
        ctx.strokeStyle = k >= 15 ? jointColor : boneColor;
        ctx.globalAlpha = ((i + 1) / (trailFrames.length + 1)) * 0.45;
        ctx.lineWidth = k >= 15 ? 2.2 : 1.5;
        ctx.beginPath();
        ctx.moveTo(prev[0], prev[1]);
        ctx.lineTo(cur[0], cur[1]);
        ctx.stroke();
      }
      prev = cur;
    }
  }
  ctx.restore();
}

function drawMinimap(
  ctx: CanvasRenderingContext2D,
  width: number,
  height: number,
  cam: CameraViewport,
  anchor: PoseObservation | null,
  accentColor: string,
) {
  const mw = Math.round(Math.min(54, width * 0.16));
  const mh = Math.round((mw * height) / width);
  const mx = width - mw - 10;
  const my = height - mh - 10;

  ctx.save();
  ctx.fillStyle = "rgba(11, 11, 16, 0.82)";
  ctx.strokeStyle = "#353542";
  ctx.lineWidth = 1;
  ctx.fillRect(mx, my, mw, mh);
  ctx.strokeRect(mx, my, mw, mh);

  // Zoomed viewport rectangle inside full frame
  ctx.strokeStyle = accentColor;
  ctx.fillStyle = "rgba(255, 255, 255, 0.08)";
  ctx.lineWidth = 1.25;
  ctx.fillRect(mx + cam.x * mw, my + cam.y * mh, cam.w * mw, cam.h * mh);
  ctx.strokeRect(mx + cam.x * mw, my + cam.y * mh, cam.w * mw, cam.h * mh);

  if (anchor) {
    ctx.fillStyle = accentColor;
    ctx.beginPath();
    ctx.arc(mx + anchor.cx * mw, my + anchor.cy * mh, 2.5, 0, Math.PI * 2);
    ctx.fill();
  }

  // Subtle zoom factor tag on bottom-left
  const zoom = 1 / cam.w;
  ctx.fillStyle = "rgba(154, 154, 162, 0.85)";
  ctx.font = "11px ui-monospace, SFMono-Regular, Menlo, monospace";
  ctx.textAlign = "left";
  ctx.fillText(`${zoom.toFixed(1)}×`, 10, height - 10);
  ctx.restore();
}

function collectSameTrackTrail(
  pose: Pose,
  analysis: TrackAnalysis,
  frame: number,
  targetTrackId: number,
  trackMode: TrackMode,
  lookback = 6,
): NonGapSkeleton[] {
  const out: NonGapSkeleton[] = [];
  const lo = Math.max(0, frame - lookback);
  const curFrameTrack = analysis.frameTrack[frame] ?? -1;
  for (let j = lo; j < frame; j++) {
    if (trackMode !== "raw") {
      if (targetTrackId < 0 || analysis.frameTrack[j] !== targetTrackId) continue;
    } else if (curFrameTrack >= 0 && analysis.frameTrack[j] !== curFrameTrack) {
      continue;
    }
    const sk = skeletonAt(pose, j);
    if (!sk.gap) out.push(sk);
  }
  return out;
}

function drawFrameCanvas(
  canvas: HTMLCanvasElement,
  primary: TrackedSkeletonResult,
  opts: {
    boneColor: string;
    jointColor: string;
    cam: CameraViewport;
    anchor?: PoseObservation | null;
    trail?: NonGapSkeleton[];
    overlay?: {
      result: TrackedSkeletonResult;
      boneColor: string;
      jointColor: string;
      trail?: NonGapSkeleton[];
    };
    failure?: FailureKind | null;
  },
) {
  const ctx = canvas.getContext("2d");
  if (!ctx) return;
  const { width, height } = canvas;
  ctx.clearRect(0, 0, width, height);
  ctx.fillStyle = "#0b0b0e";
  ctx.fillRect(0, 0, width, height);

  const ox = width * INSET;
  const oy = height * INSET;
  const w = width * (1 - 2 * INSET);
  const h = height * (1 - 2 * INSET);

  ctx.strokeStyle = opts.failure ? "rgba(239, 68, 68, 0.55)" : "#23232a";
  ctx.setLineDash([5, 5]);
  ctx.lineWidth = opts.failure ? 1.5 : 1;
  ctx.strokeRect(ox, oy, w, h);
  ctx.setLineDash([]);

  // Clip drawing to the inner frame box so zoomed trails stay clean
  ctx.save();
  ctx.beginPath();
  ctx.rect(2, 2, width - 4, height - 4);
  ctx.clip();

  if (opts.trail && opts.trail.length > 0 && (primary.kind === "real" || primary.kind === "bridged")) {
    drawMotionTrail(ctx, opts.trail, opts.cam, ox, oy, w, h, opts.boneColor, opts.jointColor);
  }
  if (
    opts.overlay?.trail &&
    opts.overlay.trail.length > 0 &&
    (opts.overlay.result.kind === "real" || opts.overlay.result.kind === "bridged")
  ) {
    drawMotionTrail(ctx, opts.overlay.trail, opts.cam, ox, oy, w, h, opts.overlay.boneColor, opts.overlay.jointColor);
  }

  let drewPrimary = false;
  if (primary.kind === "real" || primary.kind === "bridged") {
    const isBridged = primary.kind === "bridged";
    drawSkeleton(ctx, primary.skeleton, opts.cam, ox, oy, w, h, {
      boneColor: opts.boneColor,
      jointColor: opts.jointColor,
      dashed: Boolean(opts.overlay) || isBridged,
      alpha: isBridged ? 0.72 : opts.overlay ? 0.8 : 1,
      lineWidth: opts.overlay ? 3 : 3.8,
    });
    drewPrimary = true;
  }

  let drewOverlay = false;
  if (opts.overlay && (opts.overlay.result.kind === "real" || opts.overlay.result.kind === "bridged")) {
    const isBridged = opts.overlay.result.kind === "bridged";
    drawSkeleton(ctx, opts.overlay.result.skeleton, opts.cam, ox, oy, w, h, {
      boneColor: opts.overlay.boneColor,
      jointColor: opts.overlay.jointColor,
      dashed: isBridged,
      alpha: isBridged ? 0.72 : 1,
      lineWidth: 3.8,
    });
    drewOverlay = true;
  }

  ctx.restore();

  if (!drewPrimary && !drewOverlay) {
    ctx.fillStyle = "#8a8a96";
    ctx.font = "13px -apple-system, BlinkMacSystemFont, sans-serif";
    ctx.textAlign = "center";
    const msg =
      primary.kind === "filtered-other"
        ? "Other person (filtered out)"
        : "Gap: no pose detected";
    ctx.fillText(msg, width / 2, height / 2);
  }

  if (opts.cam.w < 0.98) {
    drawMinimap(ctx, width, height, opts.cam, opts.anchor ?? null, opts.overlay ? opts.overlay.boneColor : opts.boneColor);
  }
}

function defaultEnginePair(engines: string[]): [string, string] {
  if (engines.length === 0) return ["canonical", ""];
  const base = engines.includes("movenet") ? "movenet" : engines[0]!;
  const preferred = ["rtmpose-s+cal", "rtmpose-m+cal", "rtmpose-t+cal", "rtmo-s+cal", "rtmpose-s"];
  const cmp = preferred.find((e) => engines.includes(e) && e !== base) ?? engines.find((e) => e !== base) ?? "";
  return [base, cmp];
}

export function PosePlayer({
  source,
  vocabulary,
  onSignedOut,
  onSourceUpdated,
}: {
  source: AdminSource;
  vocabulary: string[];
  onSignedOut: () => void;
  onSourceUpdated: (updated: AdminSource) => void;
}) {
  const availableEngines = useMemo(
    () => (source.engines.length > 0 ? source.engines : ["canonical"]),
    [source.engines],
  );
  const [defaultA, defaultB] = useMemo(() => defaultEnginePair(source.engines), [source.engines]);

  const [engineA, setEngineA] = useState<string>(defaultA);
  const [engineB, setEngineB] = useState<string>(defaultB);
  const [viewMode, setViewMode] = useState<ViewMode>(defaultB ? "side-by-side" : "single");

  const [poseCache, setPoseCache] = useState<Record<string, EngineLoad>>({});
  const [position, setPosition] = useState(0);
  const [playing, setPlaying] = useState(false);
  const [speed, setSpeed] = useState<number>(1);
  const [aspect, setAspect] = useState<Aspect>("portrait");
  const [trackMode, setTrackMode] = useState<TrackMode>("stabilize");
  const [lockedTrackId, setLockedTrackId] = useState<number | null>(null);
  const [followZoom, setFollowZoom] = useState<boolean>(true);
  const [showTrail, setShowTrail] = useState<boolean>(true);

  // Range labeling state
  const [evalClips, setEvalClips] = useState<AdminEvalClip[]>(source.eval_clips);
  const [selectedClipId, setSelectedClipId] = useState<string | null>(source.eval_clips[0]?.id ?? null);
  const [markIn, setMarkIn] = useState<number | null>(null);
  const [markOut, setMarkOut] = useState<number | null>(null);
  const [newNameInput, setNewNameInput] = useState("");
  const [saveState, setSaveState] = useState<"idle" | "saving" | "saved" | "error">("idle");
  const [saveError, setSaveError] = useState<string | null>(null);

  const positionRef = useRef(0);
  const canvasARef = useRef<HTMLCanvasElement>(null);
  const canvasBRef = useRef<HTMLCanvasElement>(null);

  const seek = useCallback((frame: number) => {
    const clamped = Math.max(0, frame);
    positionRef.current = clamped;
    setPosition(clamped);
  }, []);

  // Reset only when switching to a different source — saving eval clips on
  // the current source updates source.eval_clips in the parent list and must
  // not wipe poseCache or jump playback back to frame 0.
  const latestSourceRef = useRef(source);
  latestSourceRef.current = source;
  useEffect(() => {
    const s = latestSourceRef.current;
    const [a, b] = defaultEnginePair(s.engines);
    setEngineA(a);
    setEngineB(b);
    setViewMode(b ? "side-by-side" : "single");
    setPoseCache({});
    setPlaying(false);
    seek(0);
    setTrackMode("stabilize");
    setLockedTrackId(null);
    setEvalClips(s.eval_clips);
    setSelectedClipId(s.eval_clips[0]?.id ?? null);
    setMarkIn(null);
    setMarkOut(null);
    setSaveState("idle");
    setSaveError(null);
  }, [source.id, seek]);

  // Fetch an engine's pose blob on demand and cache it per source.
  const ensureEngineLoaded = useCallback(
    (engine: string) => {
      if (!engine) return;
      setPoseCache((prev) => {
        if (prev[engine] && prev[engine].kind !== "idle") return prev;
        return { ...prev, [engine]: { kind: "loading" } };
      });
      const queryEngine = engine === "canonical" ? undefined : engine;
      fetchPoseBlob(source.id, queryEngine)
        .then(decodePose)
        .then((pose) => {
          setPoseCache((prev) => ({ ...prev, [engine]: { kind: "ready", pose } }));
        })
        .catch((err: unknown) => {
          if (err instanceof AdminError && err.status === 401) onSignedOut();
          setPoseCache((prev) => ({
            ...prev,
            [engine]: { kind: "error", message: err instanceof Error ? err.message : "Failed to load pose." },
          }));
        });
    },
    [source.id, onSignedOut],
  );

  useEffect(() => {
    ensureEngineLoaded(engineA);
  }, [engineA, ensureEngineLoaded]);

  useEffect(() => {
    if (viewMode !== "single" && engineB) ensureEngineLoaded(engineB);
  }, [engineB, viewMode, ensureEngineLoaded]);

  const loadA = poseCache[engineA] ?? { kind: "loading" as const };
  const loadB = engineB ? (poseCache[engineB] ?? { kind: "idle" as const }) : { kind: "idle" as const };
  const poseA = loadA.kind === "ready" ? loadA.pose : null;
  const poseB = loadB.kind === "ready" ? loadB.pose : null;

  const frameCount = poseA?.frameCount ?? poseB?.frameCount ?? source.frame_count;
  const frame = Math.min(Math.floor(position), Math.max(0, frameCount - 1));

  const comparison: ComparisonSummary | null = useMemo(() => {
    if (!poseA || !poseB || viewMode === "single") return null;
    return analyzeComparison(poseA, poseB);
  }, [poseA, poseB, viewMode]);

  const tracksA: TrackAnalysis | null = useMemo(() => (poseA ? segmentPoseTracks(poseA) : null), [poseA]);
  const tracksB: TrackAnalysis | null = useMemo(() => (poseB ? segmentPoseTracks(poseB) : null), [poseB]);

  // Prefer Engine B as the spatial focus driver when comparing (fewer dropouts),
  // falling back to Engine A in single mode or while B is loading.
  const driverIsB = viewMode !== "single" && Boolean(poseB && tracksB);
  const driverPose = driverIsB ? poseB : poseA;
  const driverTracks = driverIsB ? tracksB : tracksA;

  const autoTrackId = driverTracks ? (driverTracks.activeTrackPerFrame[frame] ?? -1) : -1;
  const activeTrackId =
    trackMode === "raw"
      ? -1
      : trackMode === "lock" && lockedTrackId !== null && driverTracks?.tracks[lockedTrackId]
        ? lockedTrackId
        : autoTrackId;

  const nearbyTracks: PoseTrack[] = useMemo(
    () => (driverTracks ? nearbyTracksAt(driverTracks, frame) : []),
    [driverTracks, frame],
  );

  // Resolve primary/secondary skeletons under the active tracking mode.
  const resolvedDriver: TrackedSkeletonResult | null = useMemo(() => {
    if (!driverPose || !driverTracks) return null;
    if (trackMode === "raw") {
      const sk = skeletonAt(driverPose, frame);
      return sk.gap ? { kind: "gap" } : { kind: "real", skeleton: sk, trackId: driverTracks.frameTrack[frame] ?? -1 };
    }
    return resolveTrackedSkeleton(driverPose, driverTracks, frame, activeTrackId);
  }, [driverPose, driverTracks, frame, trackMode, activeTrackId]);

  const focusAnchor: PoseObservation | null = useMemo(() => {
    if (!driverPose || !driverTracks || trackMode === "raw") return null;
    if (activeTrackId >= 0 && driverTracks.frameTrack[frame] === activeTrackId) {
      return poseObservationAt(driverPose, frame);
    }
    if (resolvedDriver && (resolvedDriver.kind === "real" || resolvedDriver.kind === "bridged")) {
      // Compute center directly from the resolved (possibly bridged) skeleton
      const pts = resolvedDriver.skeleton.points.filter((p): p is { x: number; y: number } => p !== null);
      if (pts.length >= 4) {
        let minX = Infinity;
        let maxX = -Infinity;
        let minY = Infinity;
        let maxY = -Infinity;
        let sx = 0;
        let sy = 0;
        for (const p of pts) {
          sx += p.x;
          sy += p.y;
          if (p.x < minX) minX = p.x;
          if (p.x > maxX) maxX = p.x;
          if (p.y < minY) minY = p.y;
          if (p.y > maxY) maxY = p.y;
        }
        return { cx: sx / pts.length, cy: sy / pts.length, w: maxX - minX, h: maxY - minY };
      }
    }
    return activeTrackId >= 0 && driverTracks.tracks[activeTrackId]
      ? {
          cx: driverTracks.tracks[activeTrackId]!.avgCenter.x,
          cy: driverTracks.tracks[activeTrackId]!.avgCenter.y,
          w: driverTracks.tracks[activeTrackId]!.avgHeight * 0.6,
          h: driverTracks.tracks[activeTrackId]!.avgHeight,
        }
      : null;
  }, [driverPose, driverTracks, frame, trackMode, activeTrackId, resolvedDriver]);

  const resolvedB: TrackedSkeletonResult | null = useMemo(() => {
    if (!poseB || !tracksB) return null;
    if (driverIsB) return resolvedDriver;
    if (trackMode === "raw") {
      const sk = skeletonAt(poseB, frame);
      return sk.gap ? { kind: "gap" } : { kind: "real", skeleton: sk, trackId: tracksB.frameTrack[frame] ?? -1 };
    }
    return resolveMatchedSkeleton(poseB, tracksB, frame, focusAnchor);
  }, [poseB, tracksB, driverIsB, resolvedDriver, trackMode, frame, focusAnchor]);

  const resolvedA: TrackedSkeletonResult | null = useMemo(() => {
    if (!poseA || !tracksA) return null;
    if (!driverIsB) return resolvedDriver;
    if (trackMode === "raw") {
      const sk = skeletonAt(poseA, frame);
      return sk.gap ? { kind: "gap" } : { kind: "real", skeleton: sk, trackId: tracksA.frameTrack[frame] ?? -1 };
    }
    return resolveMatchedSkeleton(poseA, tracksA, frame, focusAnchor);
  }, [poseA, tracksA, driverIsB, resolvedDriver, trackMode, frame, focusAnchor]);

  const camera: CameraViewport = useMemo(() => {
    if (!followZoom || !driverPose || !driverTracks) return FULL_VIEWPORT;
    const camTrack = trackMode === "raw" ? (driverTracks.frameTrack[frame] ?? -1) : activeTrackId;
    return computeFollowCamera(driverPose, driverTracks, frame, camTrack);
  }, [followZoom, driverPose, driverTracks, frame, trackMode, activeTrackId]);

  const cycleNearbyPerson = useCallback(() => {
    if (nearbyTracks.length < 2) return;
    const idx = nearbyTracks.findIndex((t) => t.id === activeTrackId);
    const next = nearbyTracks[(idx + 1) % nearbyTracks.length]!;
    setTrackMode("lock");
    setLockedTrackId(next.id);
  }, [nearbyTracks, activeTrackId]);

  // Playback loop.
  useEffect(() => {
    if (!playing || frameCount <= 1) return;
    let last = performance.now();
    let raf = 0;
    const tick = (now: number) => {
      const next = advance(positionRef.current, now - last, speed, frameCount);
      last = now;
      positionRef.current = next.position;
      setPosition(next.position);
      if (next.ended) {
        setPlaying(false);
        return;
      }
      raf = requestAnimationFrame(tick);
    };
    raf = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(raf);
  }, [playing, speed, frameCount]);

  // Draw canvases whenever frame, mode, aspect, camera, or poses change.
  const currentFailure = comparison?.failures[frame] ?? null;

  useEffect(() => {
    if (!poseA || !tracksA || !resolvedA || !canvasARef.current) return;
    const trackForTrailA = driverIsB
      ? (resolvedA.kind === "real" ? resolvedA.trackId : -1)
      : activeTrackId;
    const trailA = showTrail ? collectSameTrackTrail(poseA, tracksA, frame, trackForTrailA, trackMode) : undefined;

    if (viewMode === "overlay" && poseB && tracksB && resolvedB) {
      const trailB = showTrail ? collectSameTrackTrail(poseB, tracksB, frame, activeTrackId, trackMode) : undefined;
      drawFrameCanvas(canvasARef.current, resolvedA, {
        boneColor: "#f97316",
        jointColor: "#fdba74",
        cam: camera,
        anchor: focusAnchor,
        trail: trailA,
        overlay: {
          result: resolvedB,
          boneColor: "#38bdf8",
          jointColor: "#e0f2fe",
          trail: trailB,
        },
        failure: currentFailure,
      });
    } else {
      drawFrameCanvas(canvasARef.current, resolvedA, {
        boneColor: currentFailure ? "#ef4444" : "#f97316",
        jointColor: "#fdba74",
        cam: camera,
        anchor: focusAnchor,
        trail: trailA,
        failure: currentFailure,
      });
    }
  }, [
    poseA,
    tracksA,
    resolvedA,
    poseB,
    tracksB,
    resolvedB,
    driverIsB,
    activeTrackId,
    trackMode,
    showTrail,
    camera,
    focusAnchor,
    frame,
    aspect,
    viewMode,
    currentFailure,
  ]);

  useEffect(() => {
    if (viewMode !== "side-by-side" || !poseB || !tracksB || !resolvedB || !canvasBRef.current) return;
    const trailB = showTrail ? collectSameTrackTrail(poseB, tracksB, frame, activeTrackId, trackMode) : undefined;
    drawFrameCanvas(canvasBRef.current, resolvedB, {
      boneColor: "#38bdf8",
      jointColor: "#e0f2fe",
      cam: camera,
      anchor: focusAnchor,
      trail: trailB,
    });
  }, [poseB, tracksB, resolvedB, activeTrackId, trackMode, showTrail, camera, focusAnchor, frame, aspect, viewMode]);

  const togglePlay = useCallback(() => {
    if (frameCount <= 1) return;
    if (!playing && positionRef.current >= frameCount - 1) seek(0);
    setPlaying((p) => !p);
  }, [frameCount, playing, seek]);

  const jumpToFailure = useCallback(
    (dir: -1 | 1) => {
      if (!comparison || comparison.runs.length === 0) return;
      if (dir === 1) {
        const next = comparison.runs.find((r) => r.start > frame) ?? comparison.runs[0]!;
        seek(next.start);
      } else {
        const prev = [...comparison.runs].reverse().find((r) => r.end <= frame) ?? comparison.runs[comparison.runs.length - 1]!;
        seek(prev.start);
      }
      setPlaying(false);
    },
    [comparison, frame, seek],
  );

  // Keyboard shortcuts (ignored while typing in an input/select).
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      const tag = (e.target as HTMLElement | null)?.tagName;
      if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return;
      if (e.code === "Space") {
        e.preventDefault();
        togglePlay();
      } else if (e.key === "ArrowRight") {
        e.preventDefault();
        setPlaying(false);
        seek(Math.min(frameCount - 1, frame + (e.shiftKey ? 10 : 1)));
      } else if (e.key === "ArrowLeft") {
        e.preventDefault();
        setPlaying(false);
        seek(Math.max(0, frame - (e.shiftKey ? 10 : 1)));
      } else if (e.key === "]") {
        e.preventDefault();
        jumpToFailure(1);
      } else if (e.key === "[") {
        e.preventDefault();
        jumpToFailure(-1);
      } else if (e.key === "i" || e.key === "I") {
        e.preventDefault();
        setMarkIn(frame);
      } else if (e.key === "o" || e.key === "O") {
        e.preventDefault();
        setMarkOut(frame);
      } else if (e.key === "z" || e.key === "Z") {
        e.preventDefault();
        setFollowZoom((z) => !z);
      } else if (e.key === "t" || e.key === "T") {
        e.preventDefault();
        setShowTrail((t) => !t);
      } else if (e.key === "p" || e.key === "P") {
        e.preventDefault();
        cycleNearbyPerson();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [togglePlay, frame, frameCount, seek, jumpToFailure, cycleNearbyPerson]);

  const persistClips = async (
    nextClips: AdminEvalClip[],
    selectMatch?: { start_frame: number; end_frame: number },
  ) => {
    setEvalClips(nextClips);
    setSaveState("saving");
    setSaveError(null);
    try {
      const res = await saveEvalClips(
        source.id,
        nextClips.map(({ start_frame, end_frame, names, status }) => ({
          start_frame,
          end_frame,
          names,
          status,
        })),
      );
      setEvalClips(res.eval_clips);
      if (selectMatch) {
        const matched = res.eval_clips.find(
          (c) => c.start_frame === selectMatch.start_frame && c.end_frame === selectMatch.end_frame,
        );
        if (matched) setSelectedClipId(matched.id);
      } else {
        setSelectedClipId((prev) =>
          prev && res.eval_clips.some((c) => c.id === prev) ? prev : (res.eval_clips[0]?.id ?? null),
        );
      }
      setSaveState("saved");
      onSourceUpdated({ ...source, eval_clips: res.eval_clips });
    } catch (err) {
      if (err instanceof AdminError && err.status === 401) onSignedOut();
      setSaveState("error");
      setSaveError(err instanceof Error ? err.message : "Failed to save clips.");
    }
  };

  const addClipFromRange = (start: number, end: number) => {
    const s = Math.max(0, Math.min(frameCount - 2, start));
    const e = Math.max(s + 1, Math.min(frameCount, end));
    const draft: AdminEvalClip = {
      id: `local-${Date.now()}`,
      start_frame: s,
      end_frame: e,
      names: [],
      status: "draft",
    };
    const next = [...evalClips, draft].sort((a, b) => a.start_frame - b.start_frame);
    setSelectedClipId(draft.id);
    setMarkIn(null);
    setMarkOut(null);
    void persistClips(next, { start_frame: s, end_frame: e });
  };

  const selectedClip = evalClips.find((c) => c.id === selectedClipId) ?? null;

  const updateSelectedClip = (patch: Partial<AdminEvalClip>) => {
    if (!selectedClip) return;
    const updated = { ...selectedClip, ...patch };
    const next = evalClips
      .map((c) => (c.id === selectedClip.id ? updated : c))
      .sort((a, b) => a.start_frame - b.start_frame);
    void persistClips(next, { start_frame: updated.start_frame, end_frame: updated.end_frame });
  };

  const deleteSelectedClip = () => {
    if (!selectedClip) return;
    const next = evalClips.filter((c) => c.id !== selectedClip.id);
    setSelectedClipId(next[0]?.id ?? null);
    void persistClips(next);
  };

  const addTrickName = (raw: string) => {
    const trimmed = raw.trim().toLowerCase();
    if (!trimmed || !selectedClip) return;
    if (selectedClip.names.includes(trimmed)) {
      setNewNameInput("");
      return;
    }
    updateSelectedClip({ names: [...selectedClip.names, trimmed] });
    setNewNameInput("");
  };

  const seekFromTrackEvent = (e: React.MouseEvent<HTMLDivElement>) => {
    if (e.target !== e.currentTarget || frameCount <= 1) return;
    const rect = e.currentTarget.getBoundingClientRect();
    if (rect.width <= 0) return;
    const ratio = Math.max(0, Math.min(1, (e.clientX - rect.left) / rect.width));
    setPlaying(false);
    seek(Math.round(ratio * (frameCount - 1)));
  };

  const size = ASPECTS[aspect];
  const pct = (f: number) => `${(f / Math.max(1, frameCount)) * 100}%`;
  const trickSuggestions = useMemo(
    () => [...new Set([...vocabulary, ...DEFAULT_TRICK_SUGGESTIONS])].sort(),
    [vocabulary],
  );

  const jointsA = poseA ? visibleJointCount(poseA, frame) : 0;
  const jointsB = poseB ? visibleJointCount(poseB, frame) : 0;
  const usableA = poseA ? isUsablePose(poseA, frame) : false;
  const usableB = poseB ? isUsablePose(poseB, frame) : false;
  const invertedB = poseB ? isInvertedPose(poseB, frame) : false;

  return (
    <div className="studio-player">
      {/* Top comparison & mode toolbar */}
      <div className="studio-toolbar">
        <div className="studio-seg" role="group" aria-label="View mode">
          <button
            type="button"
            className={`seg-btn${viewMode === "side-by-side" ? " is-active" : ""}`}
            disabled={availableEngines.length < 2}
            onClick={() => setViewMode("side-by-side")}
          >
            Side-by-side
          </button>
          <button
            type="button"
            className={`seg-btn${viewMode === "overlay" ? " is-active" : ""}`}
            disabled={availableEngines.length < 2}
            onClick={() => setViewMode("overlay")}
          >
            Overlay
          </button>
          <button
            type="button"
            className={`seg-btn${viewMode === "single" ? " is-active" : ""}`}
            onClick={() => setViewMode("single")}
          >
            Single
          </button>
        </div>

        <label className="studio-select">
          <span className="dot dot-a" />
          Engine A
          <select value={engineA} onChange={(e) => setEngineA(e.target.value)}>
            {availableEngines.map((eng) => (
              <option key={eng} value={eng}>
                {eng}
              </option>
            ))}
          </select>
        </label>

        {viewMode !== "single" && availableEngines.length >= 2 && (
          <label className="studio-select">
            <span className="dot dot-b" />
            Engine B
            <select value={engineB} onChange={(e) => setEngineB(e.target.value)}>
              {availableEngines.map((eng) => (
                <option key={eng} value={eng}>
                  {eng}
                </option>
              ))}
            </select>
          </label>
        )}

        <label className="studio-select">
          Aspect
          <select value={aspect} onChange={(e) => setAspect(e.target.value as Aspect)}>
            {(Object.keys(ASPECTS) as Aspect[]).map((a) => (
              <option key={a} value={a}>
                {ASPECTS[a].label}
              </option>
            ))}
          </select>
        </label>
      </div>

      {/* Person isolation, follow-zoom & motion-trail toolbar */}
      <div className="studio-focus-bar">
        <div className="focus-group">
          <div className="studio-seg" role="group" aria-label="Person tracking mode">
            <button
              type="button"
              className={`seg-btn${trackMode === "stabilize" ? " is-active" : ""}`}
              onClick={() => {
                setTrackMode("stabilize");
                setLockedTrackId(null);
              }}
              title="Auto-follow active person and smooth out bystander flashes"
            >
              Stabilize
            </button>
            <button
              type="button"
              className={`seg-btn${trackMode === "lock" ? " is-active" : ""}`}
              disabled={activeTrackId < 0 && nearbyTracks.length === 0}
              onClick={() => {
                const target = activeTrackId >= 0 ? activeTrackId : (nearbyTracks[0]?.id ?? null);
                setLockedTrackId(target);
                setTrackMode("lock");
              }}
              title="Lock onto one person and ignore everyone else"
            >
              Lock{trackMode === "lock" && lockedTrackId !== null ? ` #${lockedTrackId + 1}` : ""}
            </button>
            <button
              type="button"
              className={`seg-btn${trackMode === "raw" ? " is-active" : ""}`}
              onClick={() => setTrackMode("raw")}
              title="Show raw unfiltered pose stream"
            >
              Raw
            </button>
          </div>

          {trackMode !== "raw" && nearbyTracks.length > 1 && (
            <div className="focus-person-picker">
              <label className="studio-select">
                Person
                <select
                  value={activeTrackId >= 0 ? String(activeTrackId) : ""}
                  onChange={(e) => {
                    const tid = Number(e.target.value);
                    if (!Number.isNaN(tid)) {
                      setLockedTrackId(tid);
                      setTrackMode("lock");
                    }
                  }}
                >
                  {nearbyTracks.map((tr) => (
                    <option key={tr.id} value={String(tr.id)}>
                      #{tr.id + 1} · {trackZoneLabel(tr.avgCenter.x)}
                      {tr.id === autoTrackId ? " (active)" : ""}
                    </option>
                  ))}
                </select>
              </label>
              <button
                type="button"
                className="btn-sm"
                onClick={cycleNearbyPerson}
                title="Switch to another person in frame (P)"
              >
                ⇄ Switch ({nearbyTracks.length})
              </button>
            </div>
          )}
        </div>

        <div className="focus-toggles">
          <button
            type="button"
            className={`btn-sm${followZoom ? " btn-sm-active" : ""}`}
            aria-pressed={followZoom}
            onClick={() => setFollowZoom((z) => !z)}
            title="Auto-zoom and center on the focused person (Z)"
          >
            Zoom {followZoom ? "On" : "Off"}
          </button>
          <button
            type="button"
            className={`btn-sm${showTrail ? " btn-sm-active" : ""}`}
            aria-pressed={showTrail}
            onClick={() => setShowTrail((t) => !t)}
            title="Show fading motion trail for the focused person (T)"
          >
            Trail {showTrail ? "On" : "Off"}
          </button>
        </div>
      </div>

      {/* Comparison summary & failure-jump strip */}
      {comparison && (
        <div className="failure-bar">
          <div className="failure-stats">
            <span className="stat-pill">
              <strong>{engineA}</strong> {Math.round((100 * comparison.baseUsableCount) / Math.max(1, comparison.frameCount))}% usable
            </span>
            <span className="stat-pill stat-pill-b">
              <strong>{engineB}</strong> {Math.round((100 * comparison.refUsableCount) / Math.max(1, comparison.frameCount))}% usable
            </span>
            <span className={`stat-pill${comparison.failureCount > 0 ? " stat-pill-fail" : ""}`}>
              {comparison.failureCount} failure frames ({comparison.runs.length} segments)
            </span>
            {comparison.invertedDropCount > 0 && (
              <span className="stat-pill stat-pill-warn">
                {comparison.invertedDropCount} inverted drops
              </span>
            )}
            {driverTracks && driverTracks.rawSwitchCount > 0 && (
              <span className="stat-pill stat-pill-track">
                {trackMode === "raw"
                  ? `${driverTracks.rawSwitchCount} person switches`
                  : `${driverTracks.rawSwitchCount} switches stabilized`}
              </span>
            )}
          </div>
          <div className="failure-nav">
            <button
              type="button"
              className="btn-sm"
              disabled={comparison.runs.length === 0}
              onClick={() => jumpToFailure(-1)}
              title="Previous failure ([)"
            >
              ◀ Prev failure
            </button>
            <button
              type="button"
              className="btn-sm btn-sm-danger"
              disabled={comparison.runs.length === 0}
              onClick={() => jumpToFailure(1)}
              title="Next failure (])"
            >
              Next failure ▶
            </button>
          </div>
        </div>
      )}

      {/* Stage canvases */}
      <div className={`studio-stage mode-${viewMode}`}>
        <div className={`stage-pane${currentFailure ? " is-failing" : ""}`}>
          <div className="pane-hud">
            <span className="pane-title">
              <span className="dot dot-a" />
              {engineA}
              {viewMode === "overlay" && engineB ? ` vs ${engineB}` : ""}
            </span>
            <span className={`pane-badge${resolvedA?.kind === "bridged" ? " is-warn" : resolvedA?.kind === "filtered-other" ? "" : !usableA ? " is-bad" : ""}`}>
              {poseA
                ? resolvedA?.kind === "bridged"
                  ? "bridged · bystander skipped"
                  : resolvedA?.kind === "filtered-other"
                    ? "other person filtered"
                    : `${jointsA}/17 ${usableA ? "usable" : "unusable"}`
                : loadA.kind === "error"
                  ? "error"
                  : "loading…"}
            </span>
          </div>
          <div className="pane-canvas-wrap">
            {currentFailure && (
              <div className="pane-alert">
                {FAILURE_LABELS[currentFailure]}
              </div>
            )}
            <canvas
              ref={canvasARef}
              className="player-canvas"
              width={size.width}
              height={size.height}
              aria-label={`${engineA} pose skeleton, frame ${frame + 1} of ${frameCount}`}
            />
          </div>
        </div>

        {viewMode === "side-by-side" && engineB && (
          <div className="stage-pane">
            <div className="pane-hud">
              <span className="pane-title">
                <span className="dot dot-b" />
                {engineB}
              </span>
              <span className={`pane-badge${resolvedB?.kind === "bridged" ? " is-warn" : resolvedB?.kind === "filtered-other" ? "" : usableB ? " is-good" : " is-bad"}`}>
                {poseB
                  ? resolvedB?.kind === "bridged"
                    ? `bridged · #${resolvedB.trackId + 1}`
                    : resolvedB?.kind === "filtered-other"
                      ? "other person filtered"
                      : `${jointsB}/17 ${usableB ? "usable" : "unusable"}${invertedB ? " · inverted" : ""}`
                  : loadB.kind === "error"
                    ? "error"
                    : "loading…"}
              </span>
            </div>
            <div className="pane-canvas-wrap">
              <canvas
                ref={canvasBRef}
                className="player-canvas"
                width={size.width}
                height={size.height}
                aria-label={`${engineB} pose skeleton, frame ${frame + 1} of ${frameCount}`}
              />
            </div>
          </div>
        )}
      </div>

      {/* Transport bar */}
      <div className="transport-bar">
        <div className="transport-left">
          <button className="btn-sm btn-sm-primary" type="button" onClick={togglePlay} title="Play / Pause (Space)">
            {playing ? "❚❚ Pause" : "▶ Play"}
          </button>
          <button
            className="btn-sm"
            type="button"
            onClick={() => {
              setPlaying(false);
              seek(Math.max(0, frame - 1));
            }}
            title="Previous frame (←)"
          >
            −1f
          </button>
          <button
            className="btn-sm"
            type="button"
            onClick={() => {
              setPlaying(false);
              seek(Math.min(frameCount - 1, frame + 1));
            }}
            title="Next frame (→)"
          >
            +1f
          </button>
          <select className="speed-select" value={speed} onChange={(e) => setSpeed(Number(e.target.value))} aria-label="Speed">
            {SPEEDS.map((s) => (
              <option key={s} value={s}>
                {s}×
              </option>
            ))}
          </select>
        </div>
        <span className="transport-time">
          {formatSeconds(frame / CANONICAL_HZ)} / {formatSeconds(Math.max(0, frameCount - 1) / CANONICAL_HZ)}
          <span className="dim">
            {" "}
            · f{frame}/{frameCount} · floor {CONFIDENCE_FLOOR}
          </span>
        </span>
        <div className="transport-right">
          <button className="btn-sm" type="button" onClick={() => setMarkIn(frame)} title="Mark range start (I)">
            In {markIn !== null ? `(${formatSeconds(markIn / CANONICAL_HZ)})` : "[I]"}
          </button>
          <button className="btn-sm" type="button" onClick={() => setMarkOut(frame)} title="Mark range end (O)">
            Out {markOut !== null ? `(${formatSeconds(markOut / CANONICAL_HZ)})` : "[O]"}
          </button>
          {markIn !== null && markOut !== null && markOut > markIn ? (
            <button
              className="btn-sm btn-sm-primary"
              type="button"
              onClick={() => addClipFromRange(markIn, markOut)}
            >
              + Add range
            </button>
          ) : (
            <button
              className="btn-sm"
              type="button"
              onClick={() => addClipFromRange(Math.max(0, frame - 10), Math.min(frameCount, frame + 15))}
            >
              + Mark trick here
            </button>
          )}
        </div>
      </div>

      {/* Multi-track timeline scrubber */}
      <div className="studio-timeline">
        <div className="timeline-tracks">
          {/* Failure & gap strip */}
          <div
            className="timeline-strip timeline-failures"
            title="Red = Engine A failure vs Engine B; gray = gap"
            onClick={seekFromTrackEvent}
          >
            {poseA &&
              gapRuns(poseA.gaps).map(([start, end]) => (
                <span key={`gap-${start}`} className="tl-gap" style={{ left: pct(start), width: pct(end - start) }} />
              ))}
            {comparison?.runs.map((run) => (
              <button
                key={`fail-${run.start}`}
                type="button"
                className={`tl-fail tl-fail-${run.kind}`}
                style={{ left: pct(run.start), width: `max(3px, ${pct(run.end - run.start)})` }}
                title={`${FAILURE_LABELS[run.kind]} (${formatSeconds(run.start / CANONICAL_HZ)}–${formatSeconds(run.end / CANONICAL_HZ)})`}
                onClick={() => {
                  setPlaying(false);
                  seek(run.start);
                }}
              />
            ))}
          </div>

          {/* Eval trick windows track */}
          <div className="timeline-strip timeline-clips" onClick={seekFromTrackEvent}>
            {markIn !== null && markOut !== null && markOut > markIn && (
              <span
                className="tl-selection"
                style={{ left: pct(markIn), width: pct(markOut - markIn) }}
              />
            )}
            {evalClips.map((clip) => {
              const label = clip.names.join(", ") || "unlabeled";
              return (
                <button
                  key={clip.id}
                  type="button"
                  className={`tl-clip is-${clip.status}${clip.id === selectedClipId ? " is-selected" : ""}`}
                  style={{ left: pct(clip.start_frame), width: `max(8px, ${pct(clip.end_frame - clip.start_frame)})` }}
                  title={`${clip.status}: ${label} (${formatSeconds(clip.start_frame / CANONICAL_HZ)}–${formatSeconds(clip.end_frame / CANONICAL_HZ)})`}
                  onClick={() => {
                    setSelectedClipId(clip.id);
                    setPlaying(false);
                    seek(clip.start_frame);
                  }}
                >
                  {label}
                </button>
              );
            })}
          </div>

          <span
            className="tl-playhead"
            style={{ left: `${(frame / Math.max(1, frameCount - 1)) * 100}%` }}
            aria-hidden="true"
          />
        </div>

        <input
          className="timeline-range"
          type="range"
          min={0}
          max={Math.max(0, frameCount - 1)}
          step={1}
          value={frame}
          aria-label="Scrub frames"
          onChange={(e) => {
            setPlaying(false);
            seek(Number(e.target.value));
          }}
        />
      </div>

      {/* Failure segments quick-jump list */}
      {comparison && comparison.runs.length > 0 && (
        <details className="failure-drawer">
          <summary>
            Detection failure segments ({comparison.runs.length}) — click any to inspect
          </summary>
          <div className="failure-chips">
            {comparison.runs.slice(0, 40).map((run) => (
              <button
                key={`chip-${run.start}`}
                type="button"
                className={`fail-chip fail-chip-${run.kind}`}
                onClick={() => {
                  setPlaying(false);
                  seek(run.start);
                }}
              >
                {formatSeconds(run.start / CANONICAL_HZ)} · {FAILURE_LABELS[run.kind]} ({run.end - run.start}f)
              </button>
            ))}
          </div>
        </details>
      )}

      {/* Trick Range Labeler */}
      <div className="labeler-panel">
        <div className="labeler-head">
          <h3>
            Trick labels ({evalClips.filter((c) => c.status === "confirmed").length} confirmed /{" "}
            {evalClips.filter((c) => c.status === "draft").length} draft)
          </h3>
          <span className="save-status">
            {saveState === "saving" && "Saving…"}
            {saveState === "saved" && "Saved"}
            {saveState === "error" && <span className="admin-error">{saveError}</span>}
          </span>
        </div>

        <div className="labeler-body">
          <div className="labeler-list">
            {evalClips.length === 0 ? (
              <p className="dim">No trick windows yet. Press I / O or click "+ Mark trick here".</p>
            ) : (
              evalClips.map((clip) => (
                <button
                  key={clip.id}
                  type="button"
                  className={`label-row is-${clip.status}${clip.id === selectedClipId ? " is-selected" : ""}`}
                  onClick={() => {
                    setSelectedClipId(clip.id);
                    setPlaying(false);
                    seek(clip.start_frame);
                  }}
                >
                  <span className="label-row-time">
                    {formatSeconds(clip.start_frame / CANONICAL_HZ)}–{formatSeconds(clip.end_frame / CANONICAL_HZ)}
                  </span>
                  <span className="label-row-names">
                    {clip.names.length > 0 ? clip.names.join(", ") : <em>unnamed</em>}
                  </span>
                  <span className={`status-dot is-${clip.status}`}>{clip.status}</span>
                </button>
              ))
            )}
          </div>

          {selectedClip && (
            <div className="labeler-editor">
              <div className="editor-row">
                <div className="editor-bound">
                  <label>
                    Start (f)
                    <input
                      type="number"
                      min={0}
                      max={selectedClip.end_frame - 1}
                      value={selectedClip.start_frame}
                      onChange={(e) => {
                        const v = Math.max(0, Math.min(selectedClip.end_frame - 1, Number(e.target.value) || 0));
                        updateSelectedClip({ start_frame: v });
                      }}
                    />
                  </label>
                  <button
                    type="button"
                    className="btn-sm"
                    onClick={() =>
                      updateSelectedClip({ start_frame: Math.min(frame, selectedClip.end_frame - 1) })
                    }
                  >
                    Set = Now
                  </button>
                </div>
                <div className="editor-bound">
                  <label>
                    End (f)
                    <input
                      type="number"
                      min={selectedClip.start_frame + 1}
                      max={frameCount}
                      value={selectedClip.end_frame}
                      onChange={(e) => {
                        const v = Math.max(selectedClip.start_frame + 1, Math.min(frameCount, Number(e.target.value) || 1));
                        updateSelectedClip({ end_frame: v });
                      }}
                    />
                  </label>
                  <button
                    type="button"
                    className="btn-sm"
                    onClick={() =>
                      updateSelectedClip({ end_frame: Math.max(frame + 1, selectedClip.start_frame + 1) })
                    }
                  >
                    Set = Now
                  </button>
                </div>
              </div>

              <div className="editor-names">
                {selectedClip.names.map((nm) => (
                  <span key={nm} className="trick-chip">
                    {nm}
                    <button
                      type="button"
                      aria-label={`Remove ${nm}`}
                      onClick={() =>
                        updateSelectedClip({ names: selectedClip.names.filter((x) => x !== nm) })
                      }
                    >
                      ×
                    </button>
                  </span>
                ))}
                <form
                  className="trick-add-form"
                  onSubmit={(e) => {
                    e.preventDefault();
                    addTrickName(newNameInput);
                  }}
                >
                  <input
                    type="text"
                    list="turnip-trick-vocab"
                    placeholder="Add trick name (e.g. cork)…"
                    value={newNameInput}
                    onChange={(e) => setNewNameInput(e.target.value)}
                  />
                  <datalist id="turnip-trick-vocab">
                    {trickSuggestions.map((t) => (
                      <option key={t} value={t} />
                    ))}
                  </datalist>
                  <button type="submit" className="btn-sm">
                    Add
                  </button>
                </form>
              </div>

              <div className="editor-actions">
                <button
                  type="button"
                  className={`btn-sm ${selectedClip.status === "confirmed" ? "" : "btn-sm-confirm"}`}
                  onClick={() =>
                    updateSelectedClip({
                      status: selectedClip.status === "confirmed" ? "draft" : "confirmed",
                    })
                  }
                >
                  {selectedClip.status === "confirmed" ? "Revert to draft" : "✓ Confirm label"}
                </button>
                <button type="button" className="btn-sm btn-sm-danger" onClick={deleteSelectedClip}>
                  Delete range
                </button>
              </div>
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
