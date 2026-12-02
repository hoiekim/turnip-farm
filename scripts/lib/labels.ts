// The maintainer's vocabulary scripts (BACKEND_DESIGN.md §1.2.25, §1.2.29):
// label names the vocabulary lacks arrive as candidates
// (POST /api/labels/candidates), counted per account by an HMAC of the
// account id, and the maintainer promotes one into the taxonomy
// (scripts/promote-label.ts). Two names an app user marks as one trick
// arrive as synonym candidates (POST /api/labels/synonyms), kept the same
// way, and the maintainer merges them (scripts/merge-labels.ts). The admin
// endpoints list and merge the same way over HTTP
// (src/server/src/pipeline/admin.rs).

import type { SQL } from "bun";
import { transaction } from "./db";
import type { Output } from "./moderation";
import { ASCII_WHITESPACE_RUN, trimAsciiWhitespace } from "./validate";

/** Longest candidate name, in characters after trimming. */
export const MAX_CANDIDATE_LENGTH = 64;

/**
 * A label name's comparison form, shared with the app (turnip-ios #314):
 * trimmed, runs of whitespace collapsed to one space, lowercased, where
 * whitespace is ASCII only (space, \t \n \v \f \r). Two names
 * are the same vocabulary entry when their normalized forms are equal.
 * The export resolves stored names with the same rule in SQL.
 */
export function normalizeName(name: string): string {
  return trimAsciiWhitespace(name).replace(ASCII_WHITESPACE_RUN, " ").toLowerCase();
}

/**
 * The vocabulary, normalized: every raw string and every canonical name in
 * label_taxonomy, at any version. A canonical counts even with no raw row
 * of its own (`labels:promote raiz "raiz flip"`), since the app lists it.
 */
export async function vocabulary(sql: SQL): Promise<Set<string>> {
  const rows = (await sql`
    SELECT raw AS name FROM label_taxonomy
    UNION
    SELECT canonical FROM label_taxonomy`) as { name: string }[];
  return new Set(rows.map((r) => normalizeName(r.name)));
}

/** A raw name and the canonical it resolves to now, both as stored. */
interface Mapping {
  raw: string;
  canonical: string;
}

/**
 * The vocabulary as it stands, resolved as the export resolves a label
 * name (§6): each normalized raw through its greatest-version mapping
 * (§3 "renames resolve forward"), and each normalized canonical at any
 * version that no raw spells, mapped to itself, as the export's fallback
 * reaches it. One entry per normalized
 * name, so `resolver` matches `COALESCE(raw_map, canonical_map)`.
 */
async function currentMappings(sql: SQL): Promise<Mapping[]> {
  const rows = (await sql`
    SELECT raw, canonical FROM label_taxonomy ORDER BY taxonomy_version DESC, raw`) as Mapping[];
  const byRaw = new Map<string, Mapping>();
  const canonicals = new Map<string, string>();
  for (const row of rows) {
    const rawKey = normalizeName(row.raw);
    if (!byRaw.has(rawKey)) byRaw.set(rawKey, row);
    const canonicalKey = normalizeName(row.canonical);
    if (!canonicals.has(canonicalKey)) canonicals.set(canonicalKey, row.canonical);
  }
  const canonicalOnly = [...canonicals]
    .filter(([key]) => !byRaw.has(key))
    .map(([, canonical]) => ({ raw: canonical, canonical }));
  return [...byRaw.values(), ...canonicalOnly];
}

/** Normalized name → the normalized canonical it resolves to now. */
function resolver(mappings: readonly Mapping[]): Map<string, string> {
  return new Map(mappings.map((m) => [normalizeName(m.raw), normalizeName(m.canonical)]));
}

// scripts/label-candidates.ts [--min N]: the open candidates, most-submitted
// first, as "<accounts>  <name>". Exit status: 0, or 2 for usage.
export async function labelCandidatesCli(args: string[], sql: SQL, io: Output): Promise<number> {
  let min = 1;
  if (args.length === 2 && args[0] === "--min" && /^\d+$/.test(args[1]!)) min = Number(args[1]);
  else if (args.length !== 0) {
    io.err("usage: bun run labels:candidates [--min N]");
    return 2;
  }
  const rows = (await sql`
    SELECT min(name) AS name, count(DISTINCT account_hash)::int AS accounts
    FROM label_candidates
    GROUP BY lower(name)
    HAVING count(DISTINCT account_hash) >= ${min}
    ORDER BY accounts DESC, lower(name)`) as { name: string; accounts: number }[];
  for (const r of rows) io.out(`${String(r.accounts).padStart(5)}  ${r.name}`);
  if (rows.length === 0) io.err("No candidates.");
  return 0;
}

// scripts/promote-label.ts <name> [<canonical>]: adds the name to the
// taxonomy at a new version (canonical defaults to the name itself) and
// drops its candidates. Exit status: 0 promoted, 1 already in the
// vocabulary, 2 usage.
export async function promoteLabelCli(args: string[], sql: SQL, io: Output): Promise<number> {
  const [rawArg, canonicalArg] = args;
  const raw = normalizeName(rawArg ?? "");
  const canonical = normalizeName(canonicalArg ?? rawArg ?? "");
  if (args.length < 1 || args.length > 2 || raw === "" || canonical === "" || raw.length > MAX_CANDIDATE_LENGTH) {
    io.err("usage: bun run labels:promote <name> [<canonical>]");
    return 2;
  }
  return transaction(sql, async (tx) => {
    if ((await vocabulary(tx)).has(raw)) {
      io.err(`"${raw}" is already in the vocabulary.`);
      return 1;
    }
    // Serialize version bumps: two promotions must not both claim max + 1.
    await tx`LOCK TABLE label_taxonomy IN SHARE ROW EXCLUSIVE MODE`;
    const [{ version }] = await tx`SELECT max(taxonomy_version) + 1 AS version FROM label_taxonomy`;
    await tx`INSERT INTO label_taxonomy (raw, canonical, taxonomy_version) VALUES (${raw}, ${canonical}, ${version})`;
    const dropped = await tx`DELETE FROM label_candidates WHERE lower(name) = ${raw} RETURNING 1`;
    io.out(`Promoted "${raw}" → "${canonical}" at taxonomy version ${version}; ${dropped.length} candidate rows dropped.`);
    return 0;
  });
}

/** One open synonym candidate pair, as labels:synonyms lists it. */
export interface SynonymCandidate {
  name: string;
  same_as: string;
  accounts: number;
  /** The canonical each name resolves to now, or null for a name the vocabulary lacks. */
  name_canonical: string | null;
  same_as_canonical: string | null;
  first_submitted_at: string;
}

/**
 * The open synonym candidates (§1.2.29): one per ordered pair,
 * case-insensitively, that at least `min` distinct accounts sent, the
 * pairs most accounts sent first, ties in name order. Counts only, never
 * an account hash.
 */
export async function listSynonymCandidates(sql: SQL, min = 1): Promise<SynonymCandidate[]> {
  const rows = (await sql`
    SELECT min(name) AS name, min(same_as) AS same_as, count(DISTINCT account_hash)::int AS accounts,
           to_char(min(submitted_at) AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS first_submitted_at
    FROM synonym_candidates
    GROUP BY lower(name), lower(same_as)
    HAVING count(DISTINCT account_hash) >= ${min}
    ORDER BY accounts DESC, lower(name), lower(same_as)`) as Omit<SynonymCandidate, "name_canonical" | "same_as_canonical">[];
  const mappings = await currentMappings(sql);
  const resolve = resolver(mappings);
  const spelled = new Map(mappings.map((m) => [normalizeName(m.canonical), m.canonical]));
  const canonical = (name: string) => {
    const key = resolve.get(normalizeName(name));
    return key === undefined ? null : (spelled.get(key) ?? key);
  };
  return rows.map((r) => ({
    name: r.name,
    same_as: r.same_as,
    accounts: r.accounts,
    name_canonical: canonical(r.name),
    same_as_canonical: canonical(r.same_as),
    first_submitted_at: r.first_submitted_at,
  }));
}

// scripts/label-synonyms.ts [--min N]: the open synonym candidates, the
// pairs most accounts sent first, as "<accounts>  <name> → <same_as>".
// Each direction is its own line: which name to keep is part of what was
// sent. Exit status: 0, or 2 for usage.
export async function labelSynonymsCli(args: string[], sql: SQL, io: Output): Promise<number> {
  let min = 1;
  if (args.length === 2 && args[0] === "--min" && /^\d+$/.test(args[1]!)) min = Number(args[1]);
  else if (args.length !== 0) {
    io.err("usage: bun run labels:synonyms [--min N]");
    return 2;
  }
  const rows = await listSynonymCandidates(sql, min);
  for (const r of rows) io.out(`${String(r.accounts).padStart(5)}  ${r.name} → ${r.same_as}`);
  if (rows.length === 0) io.err("No synonym candidates.");
  return 0;
}

/** What a merge did: nothing when the two names were already one trick. */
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

/**
 * The two names a merge takes, normalized (§1.2.25), or null when either
 * is blank or over MAX_CANDIDATE_LENGTH, or the two are the same name.
 */
export function readMergeNames(name: unknown, sameAs: unknown): { name: string; into: string } | null {
  if (typeof name !== "string" || typeof sameAs !== "string") return null;
  const n = normalizeName(name);
  const into = normalizeName(sameAs);
  if (n === "" || into === "" || n === into || n.length > MAX_CANDIDATE_LENGTH || into.length > MAX_CANDIDATE_LENGTH) {
    return null;
  }
  return { name: n, into };
}

/**
 * Makes the trick `name` names part of the trick `into` names, at a new
 * taxonomy version (§1.2.29). Every raw that resolves to `name`'s canonical
 * (the canonical itself included) is remapped to `into`'s canonical, as a
 * rename is (§3 "renames resolve forward"); a name the vocabulary lacks is
 * added under it, and an `into` it lacks becomes a canonical of its own.
 * Then the candidates the merge settles are dropped: names now in the
 * vocabulary, and pairs now one trick. Both names come normalized
 * (readMergeNames). One transaction, serialized with every other version
 * bump by the table lock labels:promote also takes.
 */
export async function mergeLabels(sql: SQL, name: string, into: string): Promise<MergeOutcome> {
  return transaction(sql, async (tx) => {
    await tx`LOCK TABLE label_taxonomy IN SHARE ROW EXCLUSIVE MODE`;
    const mappings = await currentMappings(tx);
    const resolve = resolver(mappings);
    const target = resolve.get(into);
    const targetCanonical = target === undefined
      ? into
      : mappings.find((m) => normalizeName(m.canonical) === target)!.canonical;
    const source = resolve.get(name);
    if (source !== undefined && source === target) return { merged: false, name, canonical: targetCanonical };
    const moved = source === undefined
      ? [name]
      : mappings.filter((m) => normalizeName(m.canonical) === source).map((m) => m.raw);
    const added = target === undefined ? [into] : [];
    const [{ version }] = await tx`SELECT max(taxonomy_version) + 1 AS version FROM label_taxonomy`;
    for (const raw of moved) {
      await tx`INSERT INTO label_taxonomy (raw, canonical, taxonomy_version) VALUES (${raw}, ${targetCanonical}, ${version})`;
    }
    for (const raw of added) {
      await tx`INSERT INTO label_taxonomy (raw, canonical, taxonomy_version) VALUES (${raw}, ${raw}, ${version})`;
    }

    let candidates = 0;
    for (const raw of [...moved, ...added]) {
      candidates += (await tx`DELETE FROM label_candidates WHERE lower(name) = ${normalizeName(raw)} RETURNING 1`).length;
    }
    const after = resolver(await currentMappings(tx));
    const pairs = (await tx`
      SELECT DISTINCT lower(name) AS name, lower(same_as) AS same_as FROM synonym_candidates`) as { name: string; same_as: string }[];
    let synonyms = 0;
    for (const pair of pairs) {
      const trick = after.get(normalizeName(pair.name));
      if (trick === undefined || trick !== after.get(normalizeName(pair.same_as))) continue;
      synonyms += (await tx`
        DELETE FROM synonym_candidates
        WHERE lower(name) = ${pair.name} AND lower(same_as) = ${pair.same_as}
        RETURNING 1`).length;
    }
    return {
      merged: true,
      name,
      canonical: targetCanonical,
      taxonomy_version: version as number,
      remapped: moved.length,
      synonyms_dropped: synonyms,
      candidates_dropped: candidates,
    };
  });
}

// scripts/merge-labels.ts <name> <same_as>: mergeLabels from the command
// line. Exit status: 0 merged, 1 already one trick, 2 usage.
export async function mergeLabelsCli(args: string[], sql: SQL, io: Output): Promise<number> {
  const names = args.length === 2 ? readMergeNames(args[0], args[1]) : null;
  if (names === null) {
    io.err("usage: bun run labels:merge <name> <same_as>");
    return 2;
  }
  const outcome = await mergeLabels(sql, names.name, names.into);
  if (!outcome.merged) {
    io.err(`"${names.name}" and "${names.into}" are already one trick, "${outcome.canonical}".`);
    return 1;
  }
  io.out(
    `Merged "${outcome.name}" into "${outcome.canonical}" at taxonomy version ${outcome.taxonomy_version}: ` +
      `${outcome.remapped} names remapped; ${outcome.synonyms_dropped} synonym and ` +
      `${outcome.candidates_dropped} candidate rows dropped.`,
  );
  return 0;
}
