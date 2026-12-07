// The curated-holdout flag and its maintainer CLI (BACKEND_DESIGN.md
// §1.2.28). DB tests run only when TEST_DATABASE_URL names a database.

import { Client, type Db, Insert, Query, Timestamp, type Transaction, col, float } from "@hoie/database-client";
import { afterAll, describe, expect, test } from "bun:test";
import { TEST_DATABASE_URL, inRollback } from "../../db/testing";
import { setHoldout, sourceHoldoutCli } from "./holdout";

const describeDb = TEST_DATABASE_URL ? describe : describe.skip;
const sharedDb = TEST_DATABASE_URL ? Client.lazy(TEST_DATABASE_URL) : (null as unknown as Client);
afterAll(() => {
  sharedDb?.close();
});

const SOURCE_ID = "a".repeat(64);
const OTHER_SOURCE = "b".repeat(64);
const PAST = Timestamp.fromDate(new Date("2026-10-01T00:00:00.000Z"));

function capture() {
  const out: string[] = [];
  const err: string[] = [];
  return { out, err, io: { out: (l: string) => out.push(l), err: (l: string) => err.push(l) } };
}

async function seedSource(tx: Transaction, id: string) {
  await tx.insert(
    Insert.into("sources")
      .set("id", id)
      .set("source_key_hash", "f".repeat(64))
      .set("frame_count", 100)
      .set("sample_rate", float(10.0))
      .set("r2_key", `poses/${id}.tkp1.gz`)
      .set("updated_at", PAST),
  );
}

async function stateOf(tx: Transaction, id: string) {
  const row = await tx.queryOne(
    Query.table("sources").key([id]).columns(["holdout"]).select("touched", col("updated_at").gt(PAST)),
  );
  return { holdout: row.get("holdout") as boolean, touched: row.get("touched") as boolean };
}

describe("sources:holdout usage", () => {
  const noDatabase = new Proxy({} as Db, {
    get() {
      throw new Error("the database was queried");
    },
  });
  for (const args of [[], ["--clear"], ["nope"], ["A".repeat(64)], [SOURCE_ID, OTHER_SOURCE], [SOURCE_ID, "--clear", "--clear"]]) {
    test(`usage error for ${JSON.stringify(args)}, before touching the database`, async () => {
      const c = capture();
      expect(await sourceHoldoutCli(args, noDatabase, c.io)).toBe(2);
      expect(c.err[0]).toStartWith("usage:");
    });
  }
});

describeDb("setHoldout", () => {
  test("defaults to false, sets and clears the flag, and moves updated_at only on a change", async () =>
    inRollback(sharedDb, async (tx) => {
      await seedSource(tx, SOURCE_ID);
      await seedSource(tx, OTHER_SOURCE);
      expect(await stateOf(tx, SOURCE_ID)).toEqual({ holdout: false, touched: false });

      expect(await setHoldout(tx, SOURCE_ID, false)).toBe("unchanged");
      expect(await stateOf(tx, SOURCE_ID)).toEqual({ holdout: false, touched: false });

      expect(await setHoldout(tx, SOURCE_ID, true)).toBe("changed");
      expect(await stateOf(tx, SOURCE_ID)).toEqual({ holdout: true, touched: true });
      expect(await stateOf(tx, OTHER_SOURCE)).toEqual({ holdout: false, touched: false });
      expect(await setHoldout(tx, SOURCE_ID, true)).toBe("unchanged");

      expect(await setHoldout(tx, SOURCE_ID, false)).toBe("changed");
      expect((await stateOf(tx, SOURCE_ID)).holdout).toBe(false);
    }));

  test("unknown source", async () =>
    inRollback(sharedDb, async (tx) => {
      expect(await setHoldout(tx, SOURCE_ID, true)).toBe("unknown");
    }));
});

describeDb("sources:holdout CLI", () => {
  test("flags, reports already-flagged, clears with --clear before or after the id", async () =>
    inRollback(sharedDb, async (tx) => {
      await seedSource(tx, SOURCE_ID);
      let c = capture();
      expect(await sourceHoldoutCli([SOURCE_ID], tx, c.io)).toBe(0);
      expect(c.out).toEqual([`Source ${SOURCE_ID} is now holdout.`]);
      expect((await stateOf(tx, SOURCE_ID)).holdout).toBe(true);

      c = capture();
      expect(await sourceHoldoutCli([SOURCE_ID], tx, c.io)).toBe(0);
      expect(c.out).toEqual([`Source ${SOURCE_ID} was already holdout.`]);

      c = capture();
      expect(await sourceHoldoutCli([SOURCE_ID, "--clear"], tx, c.io)).toBe(0);
      expect(c.out).toEqual([`Source ${SOURCE_ID} is now not holdout.`]);
      expect((await stateOf(tx, SOURCE_ID)).holdout).toBe(false);

      c = capture();
      expect(await sourceHoldoutCli(["--clear", SOURCE_ID], tx, c.io)).toBe(0);
      expect(c.out).toEqual([`Source ${SOURCE_ID} was already not holdout.`]);
    }));

  test("exit 1 for an unknown source", async () =>
    inRollback(sharedDb, async (tx) => {
      const c = capture();
      expect(await sourceHoldoutCli([SOURCE_ID], tx, c.io)).toBe(1);
      expect(c.err).toEqual([`No source ${SOURCE_ID}.`]);
    }));
});
