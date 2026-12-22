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
  type ComparisonSummary,
  type FailureKind,
  type Pose,
  advance,
  analyzeComparison,
  decodePose,
  formatSeconds,
  gapRuns,
  isInvertedPose,
  isUsablePose,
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

function drawSkeletonLayer(
  ctx: CanvasRenderingContext2D,
  pose: Pose,
  frame: number,
  ox: number,
  oy: number,
  w: number,
  h: number,
  opts: { boneColor: string; jointColor: string; dashed?: boolean; alpha?: number; lineWidth?: number },
) {
  const skeleton = skeletonAt(pose, frame);
  if (skeleton.gap) return false;
  const at = (p: { x: number; y: number }) => [ox + p.x * w, oy + p.y * h] as const;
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
  ctx.fillStyle = opts.jointColor;
  for (const point of skeleton.points) {
    if (!point) continue;
    const [x, y] = at(point);
    ctx.beginPath();
    ctx.arc(x, y, 3.8, 0, Math.PI * 2);
    ctx.fill();
  }
  ctx.restore();
  return true;
}

function drawFrameCanvas(
  canvas: HTMLCanvasElement,
  primary: Pose,
  frame: number,
  opts: {
    boneColor: string;
    jointColor: string;
    overlay?: { pose: Pose; boneColor: string; jointColor: string };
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

  const drewPrimary = drawSkeletonLayer(ctx, primary, frame, ox, oy, w, h, {
    boneColor: opts.boneColor,
    jointColor: opts.jointColor,
    dashed: Boolean(opts.overlay),
    alpha: opts.overlay ? 0.8 : 1,
    lineWidth: opts.overlay ? 3 : 3.8,
  });

  let drewOverlay = false;
  if (opts.overlay) {
    drewOverlay = drawSkeletonLayer(ctx, opts.overlay.pose, frame, ox, oy, w, h, {
      boneColor: opts.overlay.boneColor,
      jointColor: opts.overlay.jointColor,
      lineWidth: 3.8,
    });
  }

  if (!drewPrimary && !drewOverlay) {
    ctx.fillStyle = "#8a8a96";
    ctx.font = "13px -apple-system, BlinkMacSystemFont, sans-serif";
    ctx.textAlign = "center";
    ctx.fillText("Gap: no pose detected", width / 2, height / 2);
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

  // Draw canvases whenever frame, mode, aspect, or poses change.
  const currentFailure = comparison?.failures[frame] ?? null;

  useEffect(() => {
    if (!poseA || !canvasARef.current) return;
    if (viewMode === "overlay" && poseB) {
      drawFrameCanvas(canvasARef.current, poseA, frame, {
        boneColor: "#f97316",
        jointColor: "#fdba74",
        overlay: { pose: poseB, boneColor: "#38bdf8", jointColor: "#e0f2fe" },
        failure: currentFailure,
      });
    } else {
      drawFrameCanvas(canvasARef.current, poseA, frame, {
        boneColor: currentFailure ? "#ef4444" : "#f97316",
        jointColor: "#fdba74",
        failure: currentFailure,
      });
    }
  }, [poseA, poseB, frame, aspect, viewMode, currentFailure]);

  useEffect(() => {
    if (viewMode !== "side-by-side" || !poseB || !canvasBRef.current) return;
    drawFrameCanvas(canvasBRef.current, poseB, frame, {
      boneColor: "#38bdf8",
      jointColor: "#e0f2fe",
    });
  }, [poseB, frame, aspect, viewMode]);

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
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [togglePlay, frame, frameCount, seek, jumpToFailure]);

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
            <span className={`pane-badge${!usableA ? " is-bad" : ""}`}>
              {poseA ? `${jointsA}/17 ${usableA ? "usable" : "unusable"}` : loadA.kind === "error" ? "error" : "loading…"}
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
              <span className={`pane-badge${usableB ? " is-good" : " is-bad"}`}>
                {poseB
                  ? `${jointsB}/17 ${usableB ? "usable" : "unusable"}${invertedB ? " · inverted" : ""}`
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
