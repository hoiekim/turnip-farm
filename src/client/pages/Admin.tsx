import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { PosePlayer } from "../admin/PosePlayer";
import {
  AdminError,
  type AdminSessionInfo,
  type AdminSource,
  type HoldoutFilter,
  exportLabelsJson,
  getSession,
  getVocabulary,
  listSources,
  setHoldout,
  shortId,
} from "../admin/api";
import { CANONICAL_HZ, formatSeconds } from "../admin/pose";
import { LabelsConsole } from "../admin/Labels";
import { SynonymsConsole } from "../admin/Synonyms";

export type AdminView = "holdouts" | "labels" | "synonyms";

const VIEWS: { view: AdminView; path: string; label: string; title: string; lead: string }[] = [
  {
    view: "holdouts",
    path: "/admin",
    label: "Pose Studio",
    title: "Turnip — Pose Studio",
    lead: "Browse sources, compare pose engines, inspect detection failures, label trick windows, and manage holdouts.",
  },
  {
    view: "labels",
    path: "/admin/labels",
    label: "Labels",
    title: "Turnip — Label Candidates",
    lead: "Review trick names outside the shared vocabulary and promote them as new tricks or aliases.",
  },
  {
    view: "synonyms",
    path: "/admin/synonyms",
    label: "Synonyms",
    title: "Turnip — Synonyms",
    lead: "Trick names that are the same trick: what app users sent, and the merges that make them one for everyone.",
  },
];

type QuickFilter = "all" | "contributed" | "holdout" | "multi-engine" | "has-drafts";

interface Listing {
  sources: AdminSource[];
  cursor: string | null;
  state: "ready" | "loading" | "error";
  message?: string;
}

function useListing(filter: HoldoutFilter, onSignedOut: () => void) {
  const [listing, setListing] = useState<Listing>({ sources: [], cursor: null, state: "loading" });
  const requestRef = useRef(0);

  const load = useCallback(
    async (cursor: string | null) => {
      const requestId = ++requestRef.current;
      setListing((l) => ({ ...l, state: "loading" }));
      try {
        const page = await listSources(filter, cursor);
        if (requestRef.current !== requestId) return;
        setListing((l) => ({
          sources: cursor === null ? page.sources : [...l.sources, ...page.sources],
          cursor: page.next_cursor,
          state: "ready",
        }));
      } catch (err) {
        if (requestRef.current !== requestId) return;
        if (err instanceof AdminError && err.status === 401) onSignedOut();
        setListing((l) => ({ ...l, state: "error", message: err instanceof Error ? err.message : "Request failed." }));
      }
    },
    [filter, onSignedOut],
  );

  useEffect(() => {
    void load(null);
  }, [load]);

  const replace = useCallback(
    (updated: AdminSource) =>
      setListing((l) => ({
        ...l,
        sources: l.sources
          .map((s) => (s.id === updated.id ? updated : s))
          .filter((s) => filter === "all" || s.holdout === (filter === "true")),
      })),
    [filter],
  );

  return { listing, reload: () => load(null), more: () => load(listing.cursor), replace };
}

function SessionBar({ session }: { session: AdminSessionInfo }) {
  return (
    <form className="admin-session" method="post" action="/auth/logout">
      <span className="dim">Signed in as {session.username}</span>
      <button className="btn-sm" type="submit">
        Sign out
      </button>
    </form>
  );
}

function downloadJson(filename: string, data: unknown) {
  const blob = new Blob([JSON.stringify(data, null, 2) + "\n"], { type: "application/json" });
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = filename;
  a.click();
  URL.revokeObjectURL(url);
}

function Console({ session, onSignedOut }: { session: AdminSessionInfo; onSignedOut: () => void }) {
  const [quickFilter, setQuickFilter] = useState<QuickFilter>("all");
  const [search, setSearch] = useState("");
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [sidebarOpen, setSidebarOpen] = useState(true);
  const [vocabulary, setVocabulary] = useState<string[]>([]);
  const [actionError, setActionError] = useState<string | null>(null);
  const [busyHoldout, setBusyHoldout] = useState(false);
  const [exporting, setExporting] = useState(false);

  const serverFilter: HoldoutFilter = quickFilter === "holdout" ? "true" : "all";
  const browse = useListing(serverFilter, onSignedOut);

  useEffect(() => {
    getVocabulary()
      .then((v) => setVocabulary(v.vocabulary.map((e) => e.canonical)))
      .catch(() => {});
  }, []);

  const filteredSources = useMemo(() => {
    const q = search.trim().toLowerCase();
    return browse.listing.sources.filter((s) => {
      if (quickFilter === "contributed" && s.clips.length === 0) return false;
      if (quickFilter === "multi-engine" && s.engines.length < 2) return false;
      if (quickFilter === "has-drafts" && !s.eval_clips.some((c) => c.status === "draft")) return false;
      if (!q) return true;
      const haystack = [
        s.label_name ?? "",
        s.eval_group ?? "",
        s.id,
        ...s.engines,
        ...s.clips.flatMap((c) => c.names),
        ...s.eval_clips.flatMap((c) => c.names),
      ]
        .join(" ")
        .toLowerCase();
      return haystack.includes(q);
    });
  }, [browse.listing.sources, quickFilter, search]);

  // Auto-select first ingested source so the stage is immediately usable.
  useEffect(() => {
    if (selectedId && filteredSources.some((s) => s.id === selectedId)) return;
    const first = filteredSources.find((s) => s.ingested) ?? filteredSources[0] ?? null;
    setSelectedId(first?.id ?? null);
  }, [filteredSources, selectedId]);

  const selected = filteredSources.find((s) => s.id === selectedId) ?? null;

  const toggleHoldout = async (source: AdminSource) => {
    setActionError(null);
    setBusyHoldout(true);
    const nextHoldout = !source.holdout;
    try {
      await setHoldout(source.id, nextHoldout);
      browse.replace({ ...source, holdout: nextHoldout });
    } catch (err) {
      if (err instanceof AdminError && err.status === 401) onSignedOut();
      setActionError(err instanceof Error ? err.message : "The change failed.");
    } finally {
      setBusyHoldout(false);
    }
  };

  const handleExport = async (includeDrafts: boolean) => {
    setActionError(null);
    setExporting(true);
    try {
      const payload = await exportLabelsJson(includeDrafts);
      downloadJson(includeDrafts ? "labels-with-drafts.json" : "labels.json", payload);
    } catch (err) {
      if (err instanceof AdminError && err.status === 401) onSignedOut();
      setActionError(err instanceof Error ? err.message : "Export failed.");
    } finally {
      setExporting(false);
    }
  };

  return (
    <div className="studio-shell">
      <div className="studio-topbar">
        <SessionBar session={session} />
        <div className="studio-topbar-actions">
          <button
            type="button"
            className="btn-sm btn-sm-primary"
            disabled={exporting}
            onClick={() => void handleExport(false)}
          >
            Export labels.json
          </button>
          <button
            type="button"
            className="btn-sm"
            disabled={exporting}
            onClick={() => void handleExport(true)}
            title="Include unconfirmed draft windows"
          >
            Export w/ drafts
          </button>
        </div>
      </div>

      {actionError && <p className="admin-error">{actionError}</p>}

      <div className="studio-layout">
        {/* Left sidebar: fast searchable source browser */}
        <aside className={`studio-sidebar${sidebarOpen ? "" : " is-collapsed"}`} aria-label="Sources">
          <div className="sidebar-mobile-bar">
            <span className="sidebar-mobile-title">
              Sources ({filteredSources.length})
            </span>
            <button
              type="button"
              className="btn-sm sidebar-toggle-btn"
              aria-expanded={sidebarOpen}
              onClick={() => setSidebarOpen((o) => !o)}
            >
              {sidebarOpen ? "Hide list" : "Show list"}
            </button>
          </div>
          <div className="sidebar-body">
          <div className="sidebar-controls">
            <input
              type="search"
              className="sidebar-search"
              placeholder="Filter by name, id, trick, engine…"
              value={search}
              onChange={(e) => setSearch(e.target.value)}
            />
            <div className="sidebar-filters">
              {(
                [
                  ["all", "All"],
                  ["contributed", "Contributed"],
                  ["holdout", "Holdout"],
                  ["multi-engine", "Compare"],
                  ["has-drafts", "Drafts"],
                ] as const
              ).map(([val, label]) => (
                <button
                  key={val}
                  type="button"
                  className={`filter-pill${quickFilter === val ? " is-active" : ""}`}
                  onClick={() => setQuickFilter(val)}
                >
                  {label}
                </button>
              ))}
            </div>
          </div>

          {browse.listing.state === "error" && <p className="admin-error">{browse.listing.message}</p>}
          {filteredSources.length === 0 && browse.listing.state === "ready" && (
            <p className="dim sidebar-empty">No sources match.</p>
          )}

          <ul className="studio-source-list">
            {filteredSources.map((source) => {
              const title = source.label_name ?? shortId(source.id);
              const draftCount = source.eval_clips.filter((c) => c.status === "draft").length;
              const confirmedCount = source.eval_clips.filter((c) => c.status === "confirmed").length;
              return (
                <li key={source.id}>
                  <button
                    type="button"
                    className={`studio-source-item${source.id === selectedId ? " is-selected" : ""}`}
                    onClick={() => setSelectedId(source.id)}
                  >
                    <div className="ssi-top">
                      <span className="ssi-title" title={source.label_name ?? source.id}>
                        {title}
                      </span>
                      <span className="ssi-dur">{formatSeconds(source.frame_count / CANONICAL_HZ)}</span>
                    </div>
                    <div className="ssi-tags">
                      {source.holdout && <span className="mini-tag tag-holdout">holdout</span>}
                      {source.engines.length > 1 && (
                        <span className="mini-tag tag-engines">{source.engines.length} engines</span>
                      )}
                      {confirmedCount > 0 && (
                        <span className="mini-tag tag-confirmed">{confirmedCount} ✓</span>
                      )}
                      {draftCount > 0 && <span className="mini-tag tag-draft">{draftCount} draft</span>}
                      {source.clips.length > 0 && (
                        <span className="mini-tag tag-contrib">
                          {source.clips.length} {source.clips.length === 1 ? "clip" : "clips"}
                        </span>
                      )}
                      {!source.ingested && <span className="mini-tag">pending</span>}
                    </div>
                  </button>
                </li>
              );
            })}
          </ul>

          {browse.listing.state === "loading" && <p className="dim sidebar-empty">Loading…</p>}
          {browse.listing.cursor !== null && browse.listing.state !== "loading" && (
            <div className="sidebar-more">
              <button className="btn-sm" type="button" onClick={() => void browse.more()}>
                Load more sources ({browse.listing.sources.length} loaded)
              </button>
            </div>
          )}
          </div>
        </aside>

        {/* Right main stage: Pose Studio */}
        <section className="studio-main">
          {!selected ? (
            <div className="studio-empty">Select a source from the list to inspect its poses.</div>
          ) : (
            <>
              <div className="studio-source-header">
                <div className="studio-source-info">
                  <h2 className="studio-source-title">
                    {selected.label_name ?? <code>{shortId(selected.id)}</code>}
                  </h2>
                  <div className="studio-source-meta">
                    <code title={selected.id}>{shortId(selected.id)}</code>
                    {selected.eval_group && <span>· {selected.eval_group}</span>}
                    <span>
                      · {selected.frame_count} frames ({formatSeconds(selected.frame_count / CANONICAL_HZ)})
                    </span>
                    {selected.quarantined && <span className="mini-tag tag-quarantine">quarantined</span>}
                  </div>
                </div>
                <div className="studio-source-actions">
                  <button
                    type="button"
                    className={`btn-sm${selected.holdout ? " btn-sm-confirm" : ""}`}
                    disabled={busyHoldout}
                    onClick={() => void toggleHoldout(selected)}
                  >
                    {selected.holdout ? "✓ Holdout" : "Mark holdout"}
                  </button>
                </div>
              </div>

              {selected.ingested ? (
                <PosePlayer
                  source={selected}
                  vocabulary={vocabulary}
                  onSignedOut={onSignedOut}
                  onSourceUpdated={browse.replace}
                />
              ) : (
                <div className="studio-empty">This source has not been ingested yet.</div>
              )}
            </>
          )}
        </section>
      </div>
    </div>
  );
}

const SIGN_IN_FAILURES: Record<string, string> = {
  failed: "The sign-in didn't complete. Try again.",
  unavailable: "The sign-in service is unreachable. Try again shortly.",
  forbidden: "This account doesn't have the admin role on the farm.",
  mfa_required: "Admin access needs a sign-in with a second factor. Set one up on your account, then sign in again.",
};

type PageState =
  | { kind: "checking" }
  | { kind: "off" }
  | { kind: "signed-out"; notice: string | null }
  | { kind: "error"; message: string }
  | { kind: "signed-in"; session: AdminSessionInfo };

export function AdminPage({ view = "holdouts" }: { view?: AdminView }) {
  const [state, setState] = useState<PageState>({ kind: "checking" });
  const page = VIEWS.find((v) => v.view === view)!;

  useEffect(() => {
    const previous = document.title;
    document.title = page.title;
    return () => {
      document.title = previous;
    };
  }, [page.title]);

  useEffect(() => {
    const reason = new URLSearchParams(window.location.search).get("signin");
    const notice = reason === null ? null : (SIGN_IN_FAILURES[reason] ?? SIGN_IN_FAILURES.failed!);
    if (reason !== null) window.history.replaceState(null, "", page.path);
    getSession()
      .then((session) => setState({ kind: "signed-in", session }))
      .catch((err: unknown) => {
        if (err instanceof AdminError && err.status === 404) setState({ kind: "off" });
        else if (err instanceof AdminError && err.status === 401) setState({ kind: "signed-out", notice });
        else setState({ kind: "error", message: err instanceof Error ? err.message : "The farm could not be reached." });
      });
  }, [page.path]);

  const onSignedOut = useCallback(() => {
    setState({ kind: "signed-out", notice: "Your admin session ended. Sign in again." });
  }, []);

  return (
    <main className={`page admin${view === "holdouts" ? " admin-studio" : ""}`}>
      <div className={view === "holdouts" ? "wrap wrap-wide" : "wrap"}>
        <div className="admin-header-row">
          <div className="admin-header-main">
            <div className="admin-title-bar">
              <h1>{page.label}</h1>
              <nav className="admin-nav" aria-label="Admin pages">
                {VIEWS.map((v) => (
                  <a
                    key={v.view}
                    href={v.path}
                    className={`btn-sm ${v.view === view ? "btn-sm-primary" : ""}`}
                    aria-current={v.view === view ? "page" : undefined}
                  >
                    {v.label}
                  </a>
                ))}
              </nav>
            </div>
            <p className="lead">{page.lead}</p>
          </div>
        </div>
        {state.kind === "checking" && <p>Checking your session…</p>}
        {state.kind === "off" && <p>Admin sign-in isn't configured on this farm (the AUTH_* settings are unset).</p>}
        {state.kind === "error" && <p className="admin-error">{state.message}</p>}
        {state.kind === "signed-out" && (
          <>
            {state.notice && <p className="admin-error">{state.notice}</p>}
            <p>
              <a className="btn btn-primary" href="/auth/login">
                Sign in
              </a>
            </p>
          </>
        )}
        {state.kind === "signed-in" && view === "holdouts" && (
          <Console session={state.session} onSignedOut={onSignedOut} />
        )}
        {state.kind === "signed-in" && view === "labels" && (
          <>
            <SessionBar session={state.session} />
            <LabelsConsole onSignedOut={onSignedOut} />
          </>
        )}
        {state.kind === "signed-in" && view === "synonyms" && (
          <>
            <SessionBar session={state.session} />
            <SynonymsConsole onSignedOut={onSignedOut} />
          </>
        )}
      </div>
    </main>
  );
}
