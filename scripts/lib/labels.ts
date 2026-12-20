// The maintainer's vocabulary scripts (BACKEND_DESIGN.md §1.2.25, §1.2.29):
// label names the vocabulary lacks arrive as candidates
// (POST /api/labels/candidates), counted per account by an HMAC of the
// account id, and the maintainer promotes one into the taxonomy
// (scripts/promote-label.ts). Two names an app user marks as one trick
// arrive as synonym candidates (POST /api/labels/synonyms), kept the same
// way, and the maintainer merges them (scripts/merge-labels.ts). The admin
// endpoints list and merge the same way over HTTP
// (src/server/src/pipeline/admin.rs).

import {
  type Db,
  Delete,
  Insert,
  KeyRange,
  Query,
  type Timestamp,
  col,
  count,
  max,
  min as minAgg,
} from "@hoie/database-client";
import { transaction } from "./db";
import type { Output } from "./moderation";
import { ASCII_WHITESPACE_RUN, trimAsciiWhitespace } from "./validate";

/** Longest candidate name, in characters after trimming. */
export const MAX_CANDIDATE_LENGTH = 64;

/**
 * A label name's comparison form, shared with the app: trimmed, runs of
 * whitespace collapsed to one space, lowercased, where whitespace is ASCII
 * only (space, \t \n \v \f \r). Two names are the same vocabulary entry when
 * their normalized forms are equal. The export resolves stored names with the
 * same rule.
 */
export function normalizeName(name: string): string {
  return trimAsciiWhitespace(name).replace(ASCII_WHITESPACE_RUN, " ").toLowerCase();
}

/**
 * The vocabulary, normalized: every raw string and every canonical name in
 * label_taxonomy, at any version. A canonical counts even with no raw row
 * of its own (`labels:promote raiz "raiz flip"`), since the app lists it.
 */
export async function vocabulary(db: Db): Promise<Set<string>> {
  const rows = await db.query(Query.table("label_taxonomy").whole().columns(["raw", "canonical"]));
  const known = new Set<string>();
  for (const row of rows) {
    known.add(normalizeName(row.get("raw") as string));
    known.add(normalizeName(row.get("canonical") as string));
  }
  return known;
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
 * reaches it. One entry per normalized name.
 */
async function currentMappings(db: Db): Promise<Mapping[]> {
  const rows = await db.query(
    Query.table("label_taxonomy")
      .whole()
      .columns(["raw", "canonical"])
      .orderBy(col("taxonomy_version").desc())
      .orderBy(col("raw").asc()),
  );
  const byRaw = new Map<string, Mapping>();
  const canonicals = new Map<string, string>();
  for (const row of rows) {
    const raw = row.get("raw") as string;
    const canonical = row.get("canonical") as string;
    const rawKey = normalizeName(raw);
    if (!byRaw.has(rawKey)) byRaw.set(rawKey, { raw, canonical });
    const canonicalKey = normalizeName(canonical);
    if (!canonicals.has(canonicalKey)) canonicals.set(canonicalKey, canonical);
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

async function nextTaxonomyVersion(db: Db): Promise<number> {
  const row = await db.queryOne(
    Query.table("label_taxonomy").whole().select("max_version", max(col("taxonomy_version"))),
  );
  const current = row.get("max_version");
  return (current === null ? 0 : Number(current)) + 1;
}

// scripts/label-candidates.ts [--min N]: the open candidates, most-submitted
// first, as "<accounts>  <name>". Exit status: 0, or 2 for usage.
export async function labelCandidatesCli(args: string[], db: Db, io: Output): Promise<number> {
  let min = 1;
  if (args.length === 2 && args[0] === "--min" && /^\d+$/.test(args[1]!)) min = Number(args[1]);
  else if (args.length !== 0) {
    io.err("usage: bun run labels:candidates [--min N]");
    return 2;
  }
  // label_candidates_name_account_uniq guarantees distinct account_hash per
  // lower(name) group, so count() equals the distinct account count.
  const rows = await db.query(
    Query.table("label_candidates")
      .index("label_candidates_name_account_uniq", KeyRange.all())
      .groupBy([col("name").lower()])
      .having(count().ge(min))
      .orderBy(count().desc())
      .orderBy(col("name").lower().asc())
      .select("name", minAgg(col("name")))
      .select("accounts", count()),
  );
  for (const r of rows) {
    const accounts = r.int("accounts");
    const name = r.get("name") as string;
    io.out(`${String(accounts).padStart(5)}  ${name}`);
  }
  if (rows.length === 0) io.err("No candidates.");
  return 0;
}

// scripts/promote-label.ts <name> [<canonical>]: adds the name to the
// taxonomy at a new version (canonical defaults to the name itself) and
// drops its candidates. Exit status: 0 promoted, 1 already in the
// vocabulary, 2 usage.
export async function promoteLabelCli(args: string[], db: Db, io: Output): Promise<number> {
  const [rawArg, canonicalArg] = args;
  const raw = normalizeName(rawArg ?? "");
  const canonical = normalizeName(canonicalArg ?? rawArg ?? "");
  if (args.length < 1 || args.length > 2 || raw === "" || canonical === "" || raw.length > MAX_CANDIDATE_LENGTH) {
    io.err("usage: bun run labels:promote <name> [<canonical>]");
    return 2;
  }
  // Exclusive transaction serializes version bumps so two promotions cannot
  // both claim max + 1.
  return transaction(db, async (tx) => {
    if ((await vocabulary(tx)).has(raw)) {
      io.err(`"${raw}" is already in the vocabulary.`);
      return 1;
    }
    const version = await nextTaxonomyVersion(tx);
    await tx.insert(
      Insert.into("label_taxonomy")
        .set("raw", raw)
        .set("canonical", canonical)
        .set("taxonomy_version", version),
    );
    const dropped = await tx.delete(
      Delete.from("label_candidates").index("label_candidates_name_account_uniq", KeyRange.eq([raw])),
    );
    io.out(`Promoted "${raw}" → "${canonical}" at taxonomy version ${version}; ${dropped.affected} candidate rows dropped.`);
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
export async function listSynonymCandidates(db: Db, min = 1): Promise<SynonymCandidate[]> {
  // synonym_candidates_pair_account_uniq guarantees distinct account_hash per
  // (lower(name), lower(same_as)) group, so count() is exact.
  const rows = await db.query(
    Query.table("synonym_candidates")
      .index("synonym_candidates_pair_account_uniq", KeyRange.all())
      .groupBy([col("name").lower(), col("same_as").lower()])
      .having(count().ge(min))
      .orderBy(count().desc())
      .orderBy(col("name").lower().asc())
      .orderBy(col("same_as").lower().asc())
      .select("name", minAgg(col("name")))
      .select("same_as", minAgg(col("same_as")))
      .select("accounts", count())
      .select("first_submitted_at", minAgg(col("submitted_at"))),
  );
  const mappings = await currentMappings(db);
  const resolve = resolver(mappings);
  const spelled = new Map(mappings.map((m) => [normalizeName(m.canonical), m.canonical]));
  const canonical = (name: string) => {
    const key = resolve.get(normalizeName(name));
    return key === undefined ? null : (spelled.get(key) ?? key);
  };
  return rows.rows.map((r) => {
    const name = r.get("name") as string;
    const sameAs = r.get("same_as") as string;
    const firstSubmittedAt = r.get("first_submitted_at") as Timestamp;
    return {
      name,
      same_as: sameAs,
      accounts: r.int("accounts"),
      name_canonical: canonical(name),
      same_as_canonical: canonical(sameAs),
      first_submitted_at: firstSubmittedAt.toISOString(),
    };
  });
}

// scripts/label-synonyms.ts [--min N]: the open synonym candidates, the
// pairs most accounts sent first, as "<accounts>  <name> → <same_as>".
// Each direction is its own line: which name to keep is part of what was
// sent. Exit status: 0, or 2 for usage.
export async function labelSynonymsCli(args: string[], db: Db, io: Output): Promise<number> {
  let min = 1;
  if (args.length === 2 && args[0] === "--min" && /^\d+$/.test(args[1]!)) min = Number(args[1]);
  else if (args.length !== 0) {
    io.err("usage: bun run labels:synonyms [--min N]");
    return 2;
  }
  const rows = await listSynonymCandidates(db, min);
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
 * (readMergeNames). One exclusive transaction, serialized with every other
 * version bump.
 */
export async function mergeLabels(db: Db, name: string, into: string): Promise<MergeOutcome> {
  return transaction(db, async (tx) => {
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
    const version = await nextTaxonomyVersion(tx);
    for (const raw of moved) {
      await tx.insert(
        Insert.into("label_taxonomy")
          .set("raw", raw)
          .set("canonical", targetCanonical)
          .set("taxonomy_version", version),
      );
    }
    for (const raw of added) {
      await tx.insert(
        Insert.into("label_taxonomy")
          .set("raw", raw)
          .set("canonical", raw)
          .set("taxonomy_version", version),
      );
    }

    let candidates = 0;
    for (const raw of [...moved, ...added]) {
      const deleted = await tx.delete(
        Delete.from("label_candidates").index("label_candidates_name_account_uniq", KeyRange.eq([normalizeName(raw)])),
      );
      candidates += deleted.affected;
    }
    const after = resolver(await currentMappings(tx));
    const pairRows = await tx.query(
      Query.table("synonym_candidates")
        .index("synonym_candidates_pair_account_uniq", KeyRange.all())
        .select("name", col("name").lower())
        .select("same_as", col("same_as").lower())
        .distinct(),
    );
    let synonyms = 0;
    for (const row of pairRows) {
      const pairName = row.get("name") as string;
      const pairSameAs = row.get("same_as") as string;
      const trick = after.get(normalizeName(pairName));
      if (trick === undefined || trick !== after.get(normalizeName(pairSameAs))) continue;
      const deleted = await tx.delete(
        Delete.from("synonym_candidates").index(
          "synonym_candidates_pair_account_uniq",
          KeyRange.eq([pairName, pairSameAs]),
        ),
      );
      synonyms += deleted.affected;
    }
    return {
      merged: true,
      name,
      canonical: targetCanonical,
      taxonomy_version: version,
      remapped: moved.length,
      synonyms_dropped: synonyms,
      candidates_dropped: candidates,
    };
  });
}

// scripts/merge-labels.ts <name> <same_as>: mergeLabels from the command
// line. Exit status: 0 merged, 1 already one trick, 2 usage.
export async function mergeLabelsCli(args: string[], db: Db, io: Output): Promise<number> {
  const names = args.length === 2 ? readMergeNames(args[0], args[1]) : null;
  if (names === null) {
    io.err("usage: bun run labels:merge <name> <same_as>");
    return 2;
  }
  const outcome = await mergeLabels(db, names.name, names.into);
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
