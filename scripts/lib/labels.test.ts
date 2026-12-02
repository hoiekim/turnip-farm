// The vocabulary scripts: candidates, promotion, synonyms and merges
// (BACKEND_DESIGN.md §1.2.25, §1.2.29). The DB-backed cases run inside a
// rolled-back transaction per db/testing.ts, only when TEST_DATABASE_URL
// names a database.

import { SQL, type TransactionSQL } from "bun";
import { afterAll, describe, expect, test } from "bun:test";
import { TEST_DATABASE_URL, inRollback } from "../../db/testing";
import { labelCandidatesCli, labelSynonymsCli, mergeLabelsCli, normalizeName, promoteLabelCli } from "./labels";

const describeDb = TEST_DATABASE_URL ? describe : describe.skip;
const sharedSql = TEST_DATABASE_URL ? new SQL(TEST_DATABASE_URL) : (null as unknown as SQL);
afterAll(async () => {
  await sharedSql?.end();
});

// Two accounts' candidate hashes (the HMAC of the account id the API stores).
const U1 = "1".repeat(64);
const U2 = "2".repeat(64);

// Candidates as POST /api/labels/candidates stores them: trimmed, inner
// whitespace collapsed, names the vocabulary lacks only.
async function seedCandidate(tx: TransactionSQL, name: string, accountHash: string) {
  await tx`INSERT INTO label_candidates (name, account_hash) VALUES (${name}, ${accountHash})`;
}

// Synonym pairs as POST /api/labels/synonyms stores them: pairs the
// vocabulary does not already resolve to one trick only.
async function seedSynonym(tx: TransactionSQL, name: string, sameAs: string, accountHash: string) {
  await tx`INSERT INTO synonym_candidates (name, same_as, account_hash) VALUES (${name}, ${sameAs}, ${accountHash})`;
}

// The vocabulary as GET /api/taxonomy/current serves it (BACKEND_DESIGN.md
// §7.3): each raw through its greatest-version mapping, grouped by
// canonical, entries and aliases sorted.
async function vocabularyOf(tx: SQL) {
  const rows = (await tx`
    SELECT DISTINCT ON (raw) raw, canonical, taxonomy_version
    FROM label_taxonomy
    ORDER BY raw, taxonomy_version DESC`) as { raw: string; canonical: string; taxonomy_version: number }[];
  const byCanonical = new Map<string, string[]>();
  for (const { raw, canonical } of rows) byCanonical.set(canonical, [...(byCanonical.get(canonical) ?? []), raw]);
  return {
    taxonomy_version: Math.max(...rows.map((r) => r.taxonomy_version)),
    vocabulary: [...byCanonical]
      .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
      .map(([canonical, aliases]) => ({ canonical, aliases: aliases.sort() })),
  };
}

function capture() {
  const out: string[] = [];
  const err: string[] = [];
  return { out, err, io: { out: (l: string) => out.push(l), err: (l: string) => err.push(l) } };
}

describe("normalizeName", () => {
  test("whitespace is ASCII only: a no-break space is part of the name", () => {
    expect(normalizeName(" Raiz\t\v\f\r\n Flip ")).toBe("raiz flip");
    expect(normalizeName("raiz\u00a0flip")).toBe("raiz\u00a0flip");
    expect(normalizeName("\u00a0cork\u2003")).toBe("\u00a0cork\u2003");
  });
});

describeDb("known names: normalized raw or canonical, at any version", () => {
  test("labels:promote refuses a name that is already a canonical", async () =>
    inRollback(sharedSql, async (tx) => {
      await tx`INSERT INTO label_taxonomy (raw, canonical, taxonomy_version) VALUES ('raiz', 'raiz flip', 2)`;
      expect(await promoteLabelCli(["Raiz  Flip"], tx, capture().io)).toBe(1);
      expect(await promoteLabelCli(["Back   Flip", "Back  Flip"], tx, capture().io)).toBe(0);
      const [row] = await tx`SELECT raw, canonical FROM label_taxonomy WHERE raw LIKE 'back%'`;
      expect(row).toEqual({ raw: "back flip", canonical: "back flip" });
    }));
});

describeDb("candidate maintainer scripts", () => {
  test("labels:candidates lists names by distinct accounts; labels:promote adds one at a new version", async () =>
    inRollback(sharedSql, async (tx) => {
      await seedCandidate(tx, "Raiz", U1);
      await seedCandidate(tx, "Raiz", U2);
      await seedCandidate(tx, "aerial", U1);

      const list = capture();
      expect(await labelCandidatesCli([], tx, list.io)).toBe(0);
      expect(list.out).toEqual(["    2  Raiz", "    1  aerial"]);
      const min = capture();
      expect(await labelCandidatesCli(["--min", "2"], tx, min.io)).toBe(0);
      expect(min.out).toEqual(["    2  Raiz"]);
      expect(await labelCandidatesCli(["--bogus"], tx, capture().io)).toBe(2);

      const [{ before }] = await tx`SELECT max(taxonomy_version) AS before FROM label_taxonomy`;
      const promoted = capture();
      expect(await promoteLabelCli(["Raiz"], tx, promoted.io)).toBe(0);
      const [row] = await tx`SELECT canonical, taxonomy_version FROM label_taxonomy WHERE raw = 'raiz'`;
      expect(row).toEqual({ canonical: "raiz", taxonomy_version: before + 1 });
      expect(await tx`SELECT 1 FROM label_candidates WHERE lower(name) = 'raiz'`).toHaveLength(0);
      expect(promoted.out).toEqual([`Promoted "raiz" → "raiz" at taxonomy version ${before + 1}; 2 candidate rows dropped.`]);

      // An alias for an existing canonical, and a refusal for a known name.
      expect(await promoteLabelCli(["Aerial", "aerial cartwheel"], tx, capture().io)).toBe(0);
      const [alias] = await tx`SELECT canonical, taxonomy_version FROM label_taxonomy WHERE raw = 'aerial'`;
      expect(alias).toEqual({ canonical: "aerial cartwheel", taxonomy_version: before + 2 });
      expect(await promoteLabelCli(["cork"], tx, capture().io)).toBe(1);
      expect(await promoteLabelCli([], tx, capture().io)).toBe(2);
    }));
});

describeDb("synonym maintainer scripts", () => {
  test("labels:synonyms lists each direction by distinct accounts", async () =>
    inRollback(sharedSql, async (tx) => {
      await seedSynonym(tx, "Cartwheel Full Twist", "cartfull", U1);
      await seedSynonym(tx, "Cartwheel Full Twist", "cartfull", U2);
      await seedSynonym(tx, "cartfull", "cartwheel full twist", U1);

      const list = capture();
      expect(await labelSynonymsCli([], tx, list.io)).toBe(0);
      expect(list.out).toEqual(["    2  Cartwheel Full Twist → cartfull", "    1  cartfull → cartwheel full twist"]);
      const min = capture();
      expect(await labelSynonymsCli(["--min", "2"], tx, min.io)).toBe(0);
      expect(min.out).toEqual(["    2  Cartwheel Full Twist → cartfull"]);
      const none = capture();
      expect(await labelSynonymsCli(["--min", "3"], tx, none.io)).toBe(0);
      expect(none.err).toEqual(["No synonym candidates."]);
      expect(await labelSynonymsCli(["--bogus"], tx, capture().io)).toBe(2);
    }));

  test("labels:merge adds a name the vocabulary lacks under a trick, and settles its candidates", async () =>
    inRollback(sharedSql, async (tx) => {
      await seedCandidate(tx, "cartwheel full twist", U1);
      await seedSynonym(tx, "cartwheel full twist", "cartfull", U1);
      await seedSynonym(tx, "cartfull", "Cartwheel Full Twist", U1);
      const [{ before }] = await tx`SELECT max(taxonomy_version) AS before FROM label_taxonomy`;

      const merged = capture();
      expect(await mergeLabelsCli(["Cartwheel  Full Twist", "CARTFULL"], tx, merged.io)).toBe(0);
      expect(merged.out).toEqual([
        `Merged "cartwheel full twist" into "cartfull" at taxonomy version ${before + 1}: ` +
          "1 names remapped; 2 synonym and 1 candidate rows dropped.",
      ]);
      const vocab = await vocabularyOf(tx);
      expect(vocab.taxonomy_version).toBe(before + 1);
      expect(vocab.vocabulary.find((e) => e.canonical === "cartfull")).toEqual({
        canonical: "cartfull",
        aliases: ["cartfull", "cartwheel full twist"],
      });
      expect(await tx`SELECT 1 FROM synonym_candidates`).toHaveLength(0);
      expect(await tx`SELECT 1 FROM label_candidates`).toHaveLength(0);

      // A second merge is refused.
      const again = capture();
      expect(await mergeLabelsCli(["cartfull", "cartwheel full twist"], tx, again.io)).toBe(1);
      expect(again.err).toEqual([`"cartfull" and "cartwheel full twist" are already one trick, "cartfull".`]);
    }));

  test("labels:merge moves every name of a trick forward, to a new canonical when the target is new", async () =>
    inRollback(sharedSql, async (tx) => {
      await seedSynonym(tx, "gainer", "hook", U1);
      await seedSynonym(tx, "corkscrew", "screw", U1);
      const [{ before }] = await tx`SELECT max(taxonomy_version) AS before FROM label_taxonomy`;

      expect(await mergeLabelsCli(["corkscrew", "screw"], tx, capture().io)).toBe(0);
      const vocab = await vocabularyOf(tx);
      // The whole cork trick moved, its canonical included, so nothing still lists "cork" as a canonical.
      expect(vocab.vocabulary.map((e) => e.canonical)).toEqual(["cartfull", "gainer", "hook", "scoot", "screw"]);
      expect(vocab.vocabulary.find((e) => e.canonical === "screw")!.aliases).toEqual(["cork", "corkscrew", "screw"]);
      const rows = await tx`SELECT raw, canonical FROM label_taxonomy WHERE taxonomy_version = ${before + 1} ORDER BY raw`;
      expect(rows.map((r: { raw: string; canonical: string }) => [r.raw, r.canonical])).toEqual([
        ["cork", "screw"],
        ["corkscrew", "screw"],
        ["screw", "screw"],
      ]);
      // Only the pair the merge settled is dropped.
      const left = await tx`SELECT name, same_as FROM synonym_candidates`;
      expect(left.map((r: { name: string; same_as: string }) => [r.name, r.same_as])).toEqual([["gainer", "hook"]]);
    }));

  test("labels:merge moves a canonical with no raw row of its own, two known tricks into one", async () =>
    inRollback(sharedSql, async (tx) => {
      await tx`INSERT INTO label_taxonomy (raw, canonical, taxonomy_version) VALUES ('raiz', 'raiz flip', 2)`;
      expect(await mergeLabelsCli(["raiz flip", "gainer"], tx, capture().io)).toBe(0);
      const vocab = await vocabularyOf(tx);
      expect(vocab.taxonomy_version).toBe(3);
      expect(vocab.vocabulary.map((e) => e.canonical)).not.toContain("raiz flip");
      expect(vocab.vocabulary.find((e) => e.canonical === "gainer")!.aliases).toEqual(["gainer", "raiz", "raiz flip"]);
    }));

  test("labels:merge usage", async () =>
    inRollback(sharedSql, async (tx) => {
      for (const args of [[], ["cork"], ["cork", "cork "], ["cork", " "], ["cork", "gainer", "hook"], ["x".repeat(65), "cork"]]) {
        const out = capture();
        expect(await mergeLabelsCli(args, tx, out.io)).toBe(2);
        expect(out.err).toEqual(["usage: bun run labels:merge <name> <same_as>"]);
      }
      expect(await tx`SELECT 1 FROM label_taxonomy WHERE taxonomy_version > 1`).toHaveLength(0);
    }));
});
