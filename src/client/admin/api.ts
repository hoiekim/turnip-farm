// Calls to the admin endpoints (BACKEND_DESIGN.md §7.3). They carry the
// admin session cookie, which the farm sets after a sign-in through the
// auth service (§7.1 "Admin"); the page holds no credential of its own.

export interface AdminClip {
  id: string;
  start_frame: number;
  end_frame: number;
  names: string[];
}

export interface AdminEvalClip {
  id: string;
  start_frame: number;
  end_frame: number;
  names: string[];
  status: "draft" | "confirmed";
}

export interface AdminSource {
  id: string;
  created_at: string;
  ingested_at: string | null;
  frame_count: number;
  sample_rate: number;
  ingested: boolean;
  holdout: boolean;
  quarantined: boolean;
  clips: AdminClip[];
  label_name: string | null;
  eval_group: string | null;
  engines: string[];
  eval_clips: AdminEvalClip[];
}

export interface SourcePage {
  sources: AdminSource[];
  next_cursor: string | null;
}

export type HoldoutFilter = "all" | "true" | "false";

/** A refused or failed admin call. `status` is the HTTP status, 0 for a network failure. */
export class AdminError extends Error {
  constructor(
    readonly status: number,
    readonly code: string | null,
    message: string,
  ) {
    super(message);
    this.name = "AdminError";
  }
}

export interface AdminSessionInfo {
  username: string;
  role: string;
}

async function call(method: string, path: string, body?: unknown): Promise<Response> {
  let res: Response;
  try {
    // Same-origin requests carry the session cookie; the browser adds the
    // Origin header the farm checks on writes.
    res = await fetch(path, {
      method,
      headers:
        body === undefined
          ? { Accept: "application/json" }
          : { Accept: "application/json", "Content-Type": "application/json" },
      body: body === undefined ? undefined : JSON.stringify(body),
      cache: "no-store",
      credentials: "same-origin",
    });
  } catch {
    throw new AdminError(0, null, "The farm could not be reached.");
  }
  if (res.ok) return res;
  let code: string | null = null;
  let message = `Request failed (HTTP ${res.status}).`;
  try {
    const body = (await res.json()) as { error?: { code?: unknown; message?: unknown } };
    if (typeof body.error?.code === "string") code = body.error.code;
    if (typeof body.error?.message === "string") message = body.error.message;
  } catch {
    // A non-JSON body (a proxy error page) keeps the generic message.
  }
  throw new AdminError(res.status, code, message);
}

export async function getSession(): Promise<AdminSessionInfo> {
  const res = await call("GET", "/api/admin/session");
  return (await res.json()) as AdminSessionInfo;
}

export async function listSources(filter: HoldoutFilter, cursor: string | null): Promise<SourcePage> {
  const params = new URLSearchParams({ holdout: filter });
  if (cursor !== null) params.set("cursor", cursor);
  const res = await call("GET", `/api/admin/sources?${params}`);
  return (await res.json()) as SourcePage;
}

export async function setHoldout(sourceId: string, holdout: boolean): Promise<void> {
  await call(holdout ? "PUT" : "DELETE", `/api/admin/sources/${sourceId}/holdout`);
}

export async function fetchPoseBlob(sourceId: string, engine?: string): Promise<Uint8Array<ArrayBuffer>> {
  const qs = engine ? `?${new URLSearchParams({ engine })}` : "";
  const res = await call("GET", `/api/admin/sources/${sourceId}/pose${qs}`);
  return new Uint8Array(await res.arrayBuffer());
}

/**
 * Fetches the optional multi-person `.people.jsonl.gz` sidecar for an engine.
 * Returns null if the source has no multi-person data (HTTP 404).
 */
export async function fetchPeopleBlob(
  sourceId: string,
  engine?: string,
): Promise<Uint8Array<ArrayBuffer> | null> {
  const params = new URLSearchParams({ format: "people" });
  if (engine) params.set("engine", engine);
  try {
    const res = await call("GET", `/api/admin/sources/${sourceId}/pose?${params}`);
    return new Uint8Array(await res.arrayBuffer());
  } catch (err) {
    if (err instanceof AdminError && err.status === 404) return null;
    throw err;
  }
}

export async function saveEvalClips(
  sourceId: string,
  evalClips: Omit<AdminEvalClip, "id">[],
  meta?: { label_name?: string; eval_group?: string },
): Promise<{ source_id: string; eval_clips: AdminEvalClip[] }> {
  const res = await call("PUT", `/api/admin/sources/${sourceId}/eval-clips`, {
    eval_clips: evalClips,
    ...(meta?.label_name ? { label_name: meta.label_name } : {}),
    ...(meta?.eval_group ? { eval_group: meta.eval_group } : {}),
  });
  return (await res.json()) as { source_id: string; eval_clips: AdminEvalClip[] };
}

export async function exportLabelsJson(includeDrafts = false): Promise<unknown> {
  const qs = includeDrafts ? "?include_drafts=true" : "";
  const res = await call("GET", `/api/admin/labels-export${qs}`);
  return (await res.json()) as unknown;
}

/** The first 12 hex characters of a video id. */
export function shortId(id: string): string {
  return id.slice(0, 12);
}

/** Two names an app user marked as one trick, as GET /api/admin/synonyms lists them (§1.2.29). */
export interface SynonymCandidate {
  name: string;
  same_as: string;
  accounts: number;
  /** The canonical each name resolves to now; null for a name the vocabulary lacks. */
  name_canonical: string | null;
  same_as_canonical: string | null;
  first_submitted_at: string;
}

/** What POST /api/admin/merges did. */
export type MergeOutcome =
  | { merged: false; name: string; canonical: string }
  | {
      merged: true;
      name: string;
      canonical: string;
      taxonomy_version: number;
      remapped: number;
      synonyms_dropped: number;
      candidates_dropped: number;
    };

export interface VocabularyEntry {
  canonical: string;
  aliases: string[];
}

export interface Vocabulary {
  taxonomy_version: number;
  vocabulary: VocabularyEntry[];
}

export interface SynonymList {
  synonyms: SynonymCandidate[];
  /** More pairs meet `min` than the list holds: the ones most accounts sent are listed. */
  truncated: boolean;
}

export async function listSynonyms(min: number): Promise<SynonymList> {
  const res = await call("GET", `/api/admin/synonyms?${new URLSearchParams({ min: String(min) })}`);
  return (await res.json()) as SynonymList;
}

/** Folds the trick `name` names into the trick `sameAs` names, keeping `sameAs`'s canonical. */
export async function mergeTricks(name: string, sameAs: string): Promise<MergeOutcome> {
  const res = await call("POST", "/api/admin/merges", { name, same_as: sameAs });
  return (await res.json()) as MergeOutcome;
}

/** The farm's current vocabulary: the public GET /api/taxonomy/current, read fresh. */
export async function getVocabulary(): Promise<Vocabulary> {
  const res = await call("GET", "/api/taxonomy/current");
  return (await res.json()) as Vocabulary;
}

/** A trick name outside the vocabulary that app users sent (§1.2.25). */
export interface LabelCandidate {
  name: string;
  accounts: number;
  first_submitted_at: string;
}

export interface LabelCandidateList {
  candidates: LabelCandidate[];
  truncated: boolean;
}

/** What POST /api/admin/label-candidates/promote did. */
export type PromoteOutcome =
  | { promoted: false; name: string; canonical: string }
  | {
      promoted: true;
      name: string;
      canonical: string;
      taxonomy_version: number;
      candidates_dropped: number;
      synonyms_dropped: number;
    };

export async function listLabelCandidates(min: number): Promise<LabelCandidateList> {
  const res = await call("GET", `/api/admin/label-candidates?${new URLSearchParams({ min: String(min) })}`);
  return (await res.json()) as LabelCandidateList;
}

/** Promotes `name` into the shared vocabulary (as its own canonical, or under `canonical`). */
export async function promoteLabel(name: string, canonical?: string): Promise<PromoteOutcome> {
  const body = canonical && canonical.trim() !== "" ? { name, canonical } : { name };
  const res = await call("POST", "/api/admin/label-candidates/promote", body);
  return (await res.json()) as PromoteOutcome;
}
