import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  AdminError,
  type LabelCandidate,
  type LabelCandidateList,
  type PromoteOutcome,
  type Vocabulary,
  getVocabulary,
  listLabelCandidates,
  promoteLabel,
} from "./api";

// The maintainer's label-candidates page, at /admin/labels (BACKEND_DESIGN.md
// §1.2.25, §7.3): trick names app users typed that aren't in the shared
// vocabulary yet, and the promotion that adds a name (as its own trick or as
// an alias of an existing trick) at a new taxonomy version. The same list and
// promotion as `bun run labels:candidates` and `bun run labels:promote`.

const PROMOTE_NOTE =
  "From the next taxonomy version, apps accept this name as a contributed label and resolve it to the canonical trick.";

type Load<T> = { state: "loading" } | { state: "error"; message: string } | { state: "ready"; data: T };

function outcomeText(outcome: PromoteOutcome): string {
  if (!outcome.promoted) {
    return `“${outcome.name}” is already in the vocabulary (resolves to “${outcome.canonical}”). Nothing changed.`;
  }
  const target =
    outcome.name.toLowerCase() === outcome.canonical.toLowerCase()
      ? `“${outcome.canonical}”`
      : `“${outcome.name}” → “${outcome.canonical}”`;
  return (
    `Promoted ${target} at taxonomy version ${outcome.taxonomy_version}: ` +
    `${outcome.candidates_dropped} candidate and ${outcome.synonyms_dropped} synonym rows dropped.`
  );
}

function PromoteConfirm({
  name,
  canonical,
  onPromote,
  onCancel,
}: {
  name: string;
  canonical: string;
  onPromote: () => Promise<void>;
  onCancel: () => void;
}) {
  const [busy, setBusy] = useState(false);
  const run = async () => {
    setBusy(true);
    try {
      await onPromote();
    } finally {
      setBusy(false);
    }
  };
  const same = name.trim().toLowerCase() === canonical.trim().toLowerCase();
  return (
    <div className="confirm">
      <p>
        {same
          ? `Add “${name.trim()}” as a new trick in the vocabulary? `
          : `Add “${name.trim()}” as an alias of “${canonical.trim()}”? `}
        {PROMOTE_NOTE}
      </p>
      <div className="source-actions">
        <button className="btn btn-primary" type="button" disabled={busy} onClick={() => void run()}>
          Yes, promote
        </button>
        <button className="btn btn-ghost" type="button" disabled={busy} onClick={onCancel}>
          Cancel
        </button>
      </div>
    </div>
  );
}

function CandidateRow({
  candidate,
  onPromote,
}: {
  candidate: LabelCandidate;
  onPromote: (name: string, canonical?: string) => Promise<void>;
}) {
  const [mode, setMode] = useState<"idle" | "standalone" | "alias">("idle");
  const [aliasTarget, setAliasTarget] = useState("");
  const aliasReady = aliasTarget.trim() !== "";

  return (
    <li className="source-row">
      <div className="source-main">
        <span className="synonym-name">
          <strong>{candidate.name}</strong>
          <span className="tag">candidate</span>
        </span>
      </div>
      <div className="source-meta">
        <span>
          {candidate.accounts} {candidate.accounts === 1 ? "account" : "accounts"}
        </span>
        <span>First sent {new Date(candidate.first_submitted_at).toLocaleString()}</span>
      </div>
      {mode === "standalone" ? (
        <PromoteConfirm
          name={candidate.name}
          canonical={candidate.name}
          onPromote={async () => {
            await onPromote(candidate.name);
            setMode("idle");
          }}
          onCancel={() => setMode("idle")}
        />
      ) : mode === "alias" ? (
        <div className="confirm">
          <div className="merge-form">
            <label>
              <span className="dim">Canonical trick for “{candidate.name}”</span>
              <input
                type="text"
                list="label-canonical-names"
                value={aliasTarget}
                maxLength={64}
                onChange={(e) => setAliasTarget(e.target.value)}
                placeholder="e.g. cork, gainer, backflip…"
              />
            </label>
          </div>
          {aliasReady ? (
            <PromoteConfirm
              name={candidate.name}
              canonical={aliasTarget}
              onPromote={async () => {
                await onPromote(candidate.name, aliasTarget);
                setMode("idle");
                setAliasTarget("");
              }}
              onCancel={() => {
                setMode("idle");
                setAliasTarget("");
              }}
            />
          ) : (
            <div className="source-actions">
              <button
                className="btn btn-ghost"
                type="button"
                onClick={() => {
                  setMode("idle");
                  setAliasTarget("");
                }}
              >
                Cancel
              </button>
            </div>
          )}
        </div>
      ) : (
        <div className="source-actions">
          <button className="btn btn-primary" type="button" onClick={() => setMode("standalone")}>
            Promote “{candidate.name}”
          </button>
          <button className="btn btn-ghost" type="button" onClick={() => setMode("alias")}>
            Add as alias…
          </button>
        </div>
      )}
    </li>
  );
}

/** Add any trick name directly to the vocabulary, even with no candidate waiting. */
function PromoteForm({ onPromote }: { onPromote: (name: string, canonical?: string) => Promise<void> }) {
  const [name, setName] = useState("");
  const [canonical, setCanonical] = useState("");
  const [confirming, setConfirming] = useState(false);
  const ready = name.trim() !== "";
  const resolvedCanonical = canonical.trim() !== "" ? canonical.trim() : name.trim();

  return (
    <div className="merge-form">
      <label>
        <span className="dim">Trick name</span>
        <input
          type="text"
          value={name}
          maxLength={64}
          onChange={(e) => {
            setName(e.target.value);
            setConfirming(false);
          }}
          placeholder="backflip"
        />
      </label>
      <label>
        <span className="dim">Canonical trick (optional — leave blank to make it its own trick)</span>
        <input
          type="text"
          list="label-canonical-names"
          value={canonical}
          maxLength={64}
          onChange={(e) => {
            setCanonical(e.target.value);
            setConfirming(false);
          }}
          placeholder="same as trick name"
        />
      </label>
      {confirming ? (
        <PromoteConfirm
          name={name}
          canonical={resolvedCanonical}
          onPromote={async () => {
            await onPromote(name, canonical.trim() || undefined);
            setConfirming(false);
            setName("");
            setCanonical("");
          }}
          onCancel={() => setConfirming(false)}
        />
      ) : (
        <p>
          <button className="btn btn-primary" type="button" disabled={!ready} onClick={() => setConfirming(true)}>
            Promote
          </button>
        </p>
      )}
    </div>
  );
}

function VocabularyList({ vocabulary }: { vocabulary: Vocabulary }) {
  const [query, setQuery] = useState("");
  const q = query.trim().toLowerCase();
  const entries = vocabulary.vocabulary.filter(
    (e) => q === "" || [e.canonical, ...e.aliases].some((s) => s.toLowerCase().includes(q)),
  );
  return (
    <>
      <p className="dim">
        Taxonomy version {vocabulary.taxonomy_version}: {vocabulary.vocabulary.length}{" "}
        {vocabulary.vocabulary.length === 1 ? "trick" : "tricks"}.
      </p>
      <div className="filter-row">
        <input
          type="search"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          placeholder="Filter"
          aria-label="Filter the vocabulary"
        />
      </div>
      <ul className="vocabulary-list">
        {entries.map((e) => (
          <li key={e.canonical}>
            <strong>{e.canonical}</strong>
            {e.aliases.filter((a) => a !== e.canonical).length > 0 && (
              <span className="dim"> · {e.aliases.filter((a) => a !== e.canonical).join(" · ")}</span>
            )}
          </li>
        ))}
      </ul>
      {entries.length === 0 && <p className="dim">No trick matches.</p>}
    </>
  );
}

export function LabelsConsole({ onSignedOut }: { onSignedOut: () => void }) {
  const [min, setMin] = useState(1);
  const [candidates, setCandidates] = useState<Load<LabelCandidateList>>({ state: "loading" });
  const [vocabulary, setVocabulary] = useState<Load<Vocabulary>>({ state: "loading" });
  const [notice, setNotice] = useState<{ kind: "ok" | "error"; text: string } | null>(null);

  const failed = useCallback(
    (err: unknown): string => {
      if (err instanceof AdminError && err.status === 401) onSignedOut();
      return err instanceof Error ? err.message : "Request failed.";
    },
    [onSignedOut],
  );

  const candidatesRequest = useRef(0);
  const loadCandidates = useCallback(async () => {
    const request = ++candidatesRequest.current;
    setCandidates({ state: "loading" });
    try {
      const data = await listLabelCandidates(min);
      if (candidatesRequest.current === request) setCandidates({ state: "ready", data });
    } catch (err) {
      if (candidatesRequest.current === request) setCandidates({ state: "error", message: failed(err) });
    }
  }, [min, failed]);

  const loadVocabulary = useCallback(async () => {
    try {
      setVocabulary({ state: "ready", data: await getVocabulary() });
    } catch (err) {
      setVocabulary({ state: "error", message: failed(err) });
    }
  }, [failed]);

  useEffect(() => {
    void loadCandidates();
  }, [loadCandidates]);
  useEffect(() => {
    void loadVocabulary();
  }, [loadVocabulary]);

  const canonicalNames = useMemo(
    () => (vocabulary.state === "ready" ? vocabulary.data.vocabulary.map((e) => e.canonical).sort() : []),
    [vocabulary],
  );

  const onPromote = async (name: string, canonical?: string) => {
    setNotice(null);
    try {
      const outcome = await promoteLabel(name, canonical);
      setNotice({ kind: "ok", text: outcomeText(outcome) });
    } catch (err) {
      setNotice({ kind: "error", text: failed(err) });
      return;
    }
    await Promise.all([loadCandidates(), loadVocabulary()]);
  };

  return (
    <>
      <datalist id="label-canonical-names">
        {canonicalNames.map((c) => (
          <option key={c} value={c} />
        ))}
      </datalist>

      {notice && <p className={notice.kind === "error" ? "admin-error" : "admin-notice"}>{notice.text}</p>}

      <section>
        <h2>Pending label candidates</h2>
        <p className="dim">
          Trick names app users typed that aren&apos;t in the shared vocabulary yet, most accounts first. Clips with
          only non-vocabulary names aren&apos;t uploaded until a name is promoted; candidates expire 30 days after
          submission.
        </p>
        <div className="filter-row">
          <label>
            <span className="dim">At least </span>
            <input
              type="number"
              min={1}
              value={min}
              onChange={(e) => setMin(Math.max(1, Math.floor(Number(e.target.value)) || 1))}
              aria-label="Minimum accounts"
            />
            <span className="dim"> {min === 1 ? "account" : "accounts"}</span>
          </label>
        </div>
        {candidates.state === "loading" && <p>Loading…</p>}
        {candidates.state === "error" && <p className="admin-error">{candidates.message}</p>}
        {candidates.state === "ready" && candidates.data.candidates.length === 0 && (
          <p className="dim">No pending candidates.</p>
        )}
        {candidates.state === "ready" && candidates.data.truncated && (
          <p className="dim">
            Showing the {candidates.data.candidates.length} names the most accounts sent. Raise the minimum to see
            names more accounts agree on.
          </p>
        )}
        {candidates.state === "ready" && candidates.data.candidates.length > 0 && (
          <ul className="source-list">
            {candidates.data.candidates.map((candidate) => (
              <CandidateRow key={candidate.name.toLowerCase()} candidate={candidate} onPromote={onPromote} />
            ))}
          </ul>
        )}
      </section>

      <section>
        <h2>Add trick to vocabulary</h2>
        <p className="dim">
          Promote any name directly—even if no app user has submitted it yet—as a new trick or as an alias of an
          existing trick.
        </p>
        <PromoteForm onPromote={onPromote} />
      </section>

      <section>
        <h2>Vocabulary</h2>
        {vocabulary.state === "loading" && <p>Loading…</p>}
        {vocabulary.state === "error" && <p className="admin-error">{vocabulary.message}</p>}
        {vocabulary.state === "ready" && <VocabularyList vocabulary={vocabulary.data} />}
      </section>
    </>
  );
}
