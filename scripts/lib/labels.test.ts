// The vocabulary scripts: candidates, promotion, synonyms and merges
// (BACKEND_DESIGN.md §1.2.25, §1.2.29). The DB-backed cases run inside a
// rolled-back transaction per db/testing.ts, only when TEST_DATABASE_URL
// names a database.

import { Client, type Db, Insert, KeyRange, Query, type Transaction, col, max } from "@hoie/database-client";
import { afterAll, describe, expect, test } from "bun:test";
import { TEST_DATABASE_URL, inRollback } from "../../db/testing";
import {
  labelCandidatesCli,
  labelSynonymsCli,
  listSynonymCandidates,
  mergeLabelsCli,
  normalizeName,
  promoteLabelCli,
} from "./labels";

const describeDb = TEST_DATABASE_URL ? describe : describe.skip;
const sharedDb = TEST_DATABASE_URL ? Client.lazy(TEST_DATABASE_URL) : (null as unknown as Client);
afterAll(() => {
  sharedDb?.close();
});

// Two accounts' candidate hashes (the HMAC of the account id the API stores).
const U1 = "1".repeat(64);
const U2 = "2".repeat(64);

// Candidates as POST /api/labels/candidates stores them: trimmed, inner
// whitespace collapsed, names the vocabulary lacks only.
async function seedCandidate(tx: Transaction, name: string, accountHash: string) {
  await tx.insert(Insert.into("label_candidates").set("name", name).set("account_hash", accountHash));
}

// Synonym pairs as POST /api/labels/synonyms stores them: pairs the
// vocabulary does not already resolve to one trick only.
async function seedSynonym(tx: Transaction, name: string, sameAs: string, accountHash: string) {
  await tx.insert(
    Insert.into("synonym_candidates").set("name", name).set("same_as", sameAs).set("account_hash", accountHash),
  );
}

async function maxTaxonomyVersion(tx: Db): Promise<number> {
  const row = await tx.queryOne(Query.table("label_taxonomy").whole().select("v", max(col("taxonomy_version"))));
  return row.int("v");
}

// The vocabulary as GET /api/taxonomy/current serves it (BACKEND_DESIGN.md
// §7.3): each raw through its greatest-version mapping, grouped by
// canonical, entries and aliases sorted.
async function vocabularyOf(tx: Db) {
  const rows = await tx.query(
    Query.table("label_taxonomy")
      .whole()
      .columns(["raw", "canonical", "taxonomy_version"])
      .orderBy(col("raw").asc())
      .orderBy(col("taxonomy_version").desc()),
  );
  const latest = new Map<string, { raw: string; canonical: string; taxonomy_version: number }>();
  for (const row of rows) {
    const raw = row.get("raw") as string;
    if (!latest.has(raw)) {
      latest.set(raw, {
        raw,
        canonical: row.get("canonical") as string,
        taxonomy_version: row.int("taxonomy_version"),
      });
    }
  }
  const latestRows = [...latest.values()];
  const byCanonical = new Map<string, string[]>();
  for (const { raw, canonical } of latestRows) byCanonical.set(canonical, [...(byCanonical.get(canonical) ?? []), raw]);
  return {
    taxonomy_version: Math.max(...latestRows.map((r) => r.taxonomy_version)),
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
    inRollback(sharedDb, async (tx) => {
      await tx.insert(
        Insert.into("label_taxonomy").set("raw", "raiz").set("canonical", "raiz flip").set("taxonomy_version", 2),
      );
      expect(await promoteLabelCli(["Raiz  Flip"], tx, capture().io)).toBe(1);
      expect(await promoteLabelCli(["Back   Flip", "Back  Flip"], tx, capture().io)).toBe(0);
      const row = await tx.queryOne(
        Query.table("label_taxonomy").whole().filter(col("raw").like("back%")).columns(["raw", "canonical"]),
      );
      expect(row.toObject()).toEqual({ raw: "back flip", canonical: "back flip" });
    }));
});

describeDb("candidate maintainer scripts", () => {
  test("labels:candidates lists names by distinct accounts; labels:promote adds one at a new version", async () =>
    inRollback(sharedDb, async (tx) => {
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

      const before = await maxTaxonomyVersion(tx);
      const promoted = capture();
      expect(await promoteLabelCli(["Raiz"], tx, promoted.io)).toBe(0);
      const row = await tx.queryOne(
        Query.table("label_taxonomy")
          .index("label_taxonomy_lookup_idx", KeyRange.eq(["raiz"]))
          .columns(["canonical", "taxonomy_version"]),
      );
      expect(row.toObject()).toEqual({ canonical: "raiz", taxonomy_version: before + 1 });
      expect(
        await tx.query(
          Query.table("label_candidates").index("label_candidates_name_account_uniq", KeyRange.eq(["raiz"])),
        ),
      ).toHaveLength(0);
      expect(promoted.out).toEqual([`Promoted "raiz" → "raiz" at taxonomy version ${before + 1}; 2 candidate rows dropped.`]);

      // An alias for an existing canonical, and a refusal for a known name.
      expect(await promoteLabelCli(["Aerial", "aerial cartwheel"], tx, capture().io)).toBe(0);
      const alias = await tx.queryOne(
        Query.table("label_taxonomy")
          .index("label_taxonomy_lookup_idx", KeyRange.eq(["aerial"]))
          .columns(["canonical", "taxonomy_version"]),
      );
      expect(alias.toObject()).toEqual({ canonical: "aerial cartwheel", taxonomy_version: before + 2 });
      expect(await promoteLabelCli(["cork"], tx, capture().io)).toBe(1);
      expect(await promoteLabelCli([], tx, capture().io)).toBe(2);
    }));
});

describeDb("synonym maintainer scripts", () => {
  test("labels:synonyms lists each direction by distinct accounts", async () =>
    inRollback(sharedDb, async (tx) => {
      await seedSynonym(tx, "Cartwheel Full Twist", "cartfull", U1);
      await seedSynonym(tx, "Cartwheel Full Twist", "cartfull", U2);
      await seedSynonym(tx, "cartfull", "cartwheel full twist", U1);

      const structured = await listSynonymCandidates(tx, 1);
      expect(structured).toHaveLength(2);
      expect(structured[0]?.name).toBe("Cartwheel Full Twist");
      expect(structured[0]?.same_as).toBe("cartfull");
      expect(structured[0]?.accounts).toBe(2);
      expect(structured[0]?.name_canonical).toBeNull();
      expect(structured[0]?.same_as_canonical).toBe("cartfull");
      expect(structured[0]?.first_submitted_at).toMatch(/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{6}Z$/);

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
    inRollback(sharedDb, async (tx) => {
      await seedCandidate(tx, "cartwheel full twist", U1);
      await seedSynonym(tx, "cartwheel full twist", "cartfull", U1);
      await seedSynonym(tx, "cartfull", "Cartwheel Full Twist", U1);
      const before = await maxTaxonomyVersion(tx);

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
      expect(
        await tx.query(Query.table("synonym_candidates").index("synonym_candidates_pair_account_uniq", KeyRange.all())),
      ).toHaveLength(0);
      expect(
        await tx.query(Query.table("label_candidates").index("label_candidates_name_account_uniq", KeyRange.all())),
      ).toHaveLength(0);

      // A second merge is refused.
      const again = capture();
      expect(await mergeLabelsCli(["cartfull", "cartwheel full twist"], tx, again.io)).toBe(1);
      expect(again.err).toEqual([`"cartfull" and "cartwheel full twist" are already one trick, "cartfull".`]);
    }));

  test("labels:merge moves every name of a trick forward, to a new canonical when the target is new", async () =>
    inRollback(sharedDb, async (tx) => {
      await seedSynonym(tx, "gainer", "hook", U1);
      await seedSynonym(tx, "corkscrew", "screw", U1);
      const before = await maxTaxonomyVersion(tx);

      expect(await mergeLabelsCli(["corkscrew", "screw"], tx, capture().io)).toBe(0);
      const vocab = await vocabularyOf(tx);
      // The whole cork trick moved, its canonical included, so nothing still lists "cork" as a canonical.
      expect(vocab.vocabulary.map((e) => e.canonical)).toEqual(["cartfull", "gainer", "hook", "scoot", "screw"]);
      expect(vocab.vocabulary.find((e) => e.canonical === "screw")!.aliases).toEqual(["cork", "corkscrew", "screw"]);
      const rows = await tx.query(
        Query.table("label_taxonomy")
          .whole()
          .filter(col("taxonomy_version").eq(before + 1))
          .columns(["raw", "canonical"])
          .orderBy(col("raw").asc()),
      );
      expect(rows.rows.map((r) => [r.get("raw"), r.get("canonical")])).toEqual([
        ["cork", "screw"],
        ["corkscrew", "screw"],
        ["screw", "screw"],
      ]);
      // Only the pair the merge settled is dropped.
      const left = await tx.query(
        Query.table("synonym_candidates")
          .index("synonym_candidates_pair_account_uniq", KeyRange.all())
          .columns(["name", "same_as"]),
      );
      expect(left.rows.map((r) => [r.get("name"), r.get("same_as")])).toEqual([["gainer", "hook"]]);
    }));

  test("labels:merge moves a canonical with no raw row of its own, two known tricks into one", async () =>
    inRollback(sharedDb, async (tx) => {
      await tx.insert(
        Insert.into("label_taxonomy").set("raw", "raiz").set("canonical", "raiz flip").set("taxonomy_version", 2),
      );
      expect(await mergeLabelsCli(["raiz flip", "gainer"], tx, capture().io)).toBe(0);
      const vocab = await vocabularyOf(tx);
      expect(vocab.taxonomy_version).toBe(3);
      expect(vocab.vocabulary.map((e) => e.canonical)).not.toContain("raiz flip");
      expect(vocab.vocabulary.find((e) => e.canonical === "gainer")!.aliases).toEqual(["gainer", "raiz", "raiz flip"]);
    }));

  test("labels:merge usage", async () =>
    inRollback(sharedDb, async (tx) => {
      for (const args of [[], ["cork"], ["cork", "cork "], ["cork", " "], ["cork", "gainer", "hook"], ["x".repeat(65), "cork"]]) {
        const out = capture();
        expect(await mergeLabelsCli(args, tx, out.io)).toBe(2);
        expect(out.err).toEqual(["usage: bun run labels:merge <name> <same_as>"]);
      }
      expect(
        await tx.query(Query.table("label_taxonomy").whole().filter(col("taxonomy_version").gt(1))),
      ).toHaveLength(0);
    }));
});
