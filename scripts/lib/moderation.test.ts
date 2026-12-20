// Maintainer moderation: attribution lookup and blocking. The DB-backed cases
// run inside a rolled-back transaction per db/testing.ts, only when
// TEST_DATABASE_URL names a database.

import {
  Client,
  type Db,
  Delete,
  Insert,
  KeyRange,
  Query,
  type Transaction,
  col,
  days,
  float,
  hours,
  now,
} from "@hoie/database-client";
import { afterAll, describe, expect, test } from "bun:test";
import { TEST_DATABASE_URL, inRollback } from "../../db/testing";
import { attributedAccount, blockAccountCli, setBlocked, sourceAccountCli } from "./moderation";

const describeDb = TEST_DATABASE_URL ? describe : describe.skip;

const sharedDb = TEST_DATABASE_URL ? Client.lazy(TEST_DATABASE_URL) : (null as unknown as Client);
afterAll(() => {
  sharedDb?.close();
});

const USER_ID = "001234.0123456789abcdef0123456789abcdef.0123";
const OTHER_USER = "009999.0123456789abcdef0123456789abcdef.0999";
const SOURCE_ID = "a".repeat(64);
const OTHER_SOURCE = "b".repeat(64);

// A database handle that fails the test if anything queries it.
const noDatabase = new Proxy({} as Db, {
  get() {
    throw new Error("the database was queried");
  },
});

function capture() {
  const out: string[] = [];
  const err: string[] = [];
  return { out, err, io: { out: (l: string) => out.push(l), err: (l: string) => err.push(l) } };
}

async function seedUser(tx: Transaction, userId: string, blocked = false) {
  await tx.insert(Insert.into("users").set("id", userId).set("is_blocked", blocked));
}

async function seedAttributedSource(tx: Transaction, sourceId: string, userId: string, ageDays = 0) {
  await tx.insert(
    Insert.into("sources")
      .set("id", sourceId)
      .set("source_key_hash", "f".repeat(64))
      .set("frame_count", 100)
      .set("sample_rate", float(10.0))
      .set("r2_key", `poses/${sourceId}.tkp1.gz`),
  );
  await tx.insert(
    Insert.into("source_attribution")
      .set("source_id", sourceId)
      .set("user_id", userId)
      .set("attributed_at", now().sub(days(ageDays))),
  );
}

describe("moderation CLIs: usage errors, before any DB touch", () => {
  test.each([[[]], [["not-a-source-id"]], [[SOURCE_ID, OTHER_SOURCE]], [[SOURCE_ID.toUpperCase()]]])(
    "source-account %j exits 2",
    async (args) => {
      const c = capture();
      expect(await sourceAccountCli(args, noDatabase, c.io)).toBe(2);
      expect(c.err[0]).toStartWith("usage:");
      expect(c.out).toEqual([]);
    },
  );

  test.each([[[]], [["--clear"]], [["--force", USER_ID]], [[""]], [[USER_ID, OTHER_USER]]])(
    "block %j exits 2",
    async (args) => {
      const c = capture();
      expect(await blockAccountCli(args, noDatabase, c.io)).toBe(2);
      expect(c.err[0]).toStartWith("usage:");
    },
  );
});

describeDb("attributedAccount", () => {
  test("resolves a source to the account that last wrote it, inside the window", async () =>
    inRollback(sharedDb, async (tx) => {
      await seedUser(tx, USER_ID);
      await seedAttributedSource(tx, SOURCE_ID, USER_ID, 29);
      expect(await attributedAccount(tx, SOURCE_ID)).toEqual({ userId: USER_ID, isBlocked: false });
    }));

  test("still answers at day 31: attribution is kept until deletion (§1.2.17)", async () =>
    inRollback(sharedDb, async (tx) => {
      await seedUser(tx, USER_ID);
      await seedAttributedSource(tx, SOURCE_ID, USER_ID, 31);
      expect(await attributedAccount(tx, SOURCE_ID)).toEqual({ userId: USER_ID, isBlocked: false });
    }));

  test("returns null for an unknown source", async () =>
    inRollback(sharedDb, async (tx) => {
      expect(await attributedAccount(tx, SOURCE_ID)).toBeNull();
    }));
});

describeDb("source-account CLI", () => {
  test("prints the account and its block state, never the source id (§8)", async () =>
    inRollback(sharedDb, async (tx) => {
      await seedUser(tx, USER_ID, true);
      await seedAttributedSource(tx, SOURCE_ID, USER_ID);
      const c = capture();
      expect(await sourceAccountCli([SOURCE_ID], tx, c.io)).toBe(0);
      expect(c.out).toEqual([`account: ${USER_ID}`, "blocked: yes"]);
      expect(c.err).toEqual([]);
      expect([...c.out, ...c.err].join("\n")).not.toContain(SOURCE_ID);
    }));

  test("exits 1 without naming an account when the source has no attribution", async () =>
    inRollback(sharedDb, async (tx) => {
      await seedUser(tx, USER_ID);
      await seedAttributedSource(tx, SOURCE_ID, USER_ID);
      await tx.delete(Delete.from("source_attribution").key([SOURCE_ID]));
      const c = capture();
      expect(await sourceAccountCli([SOURCE_ID], tx, c.io)).toBe(1);
      expect(c.out).toEqual([]);
      expect(c.err.join("\n")).not.toContain(USER_ID);
    }));
});

describeDb("blocking", () => {
  test("block sets the flag and keeps the sessions; clear unsets it", async () =>
    inRollback(sharedDb, async (tx) => {
      await seedUser(tx, USER_ID);
      await tx.insert(
        Insert.into("sessions")
          .set("user_id", USER_ID)
          .set("token_hash", "e".repeat(64))
          .set("expires_at", now().add(hours(1))),
      );
      const isBlocked = async () =>
        (await tx.queryOne(Query.table("users").key([USER_ID]).columns(["is_blocked"]))).get("is_blocked") as boolean;

      const blocked = capture();
      expect(await blockAccountCli([USER_ID], tx, blocked.io)).toBe(0);
      expect(blocked.out).toEqual([`Account ${USER_ID} is now blocked.`]);
      expect(await isBlocked()).toBe(true);
      // Kept, so the account can still sign out and delete itself (§1.2.16).
      expect(
        await tx.query(Query.table("sessions").index("sessions_user_id_idx", KeyRange.eq([USER_ID])).columns(["id"])),
      ).toHaveLength(1);

      const cleared = capture();
      expect(await blockAccountCli(["--clear", USER_ID], tx, cleared.io)).toBe(0);
      expect(cleared.out).toEqual([`Account ${USER_ID} is now unblocked.`]);
      expect(await isBlocked()).toBe(false);
    }));

  test("only the named account is blocked", async () =>
    inRollback(sharedDb, async (tx) => {
      await seedUser(tx, USER_ID);
      await seedUser(tx, OTHER_USER);
      expect(await setBlocked(tx, USER_ID, true)).toBe("changed");
      const rows = await tx.query(
        Query.table("users").keys([[USER_ID], [OTHER_USER]]).columns(["id", "is_blocked"]).orderBy(col("id").asc()),
      );
      expect(rows.rows.map((r) => [r.get("id"), r.get("is_blocked")])).toEqual([
        [USER_ID, true],
        [OTHER_USER, false],
      ]);
    }));

  test("blocking twice, or clearing an unblocked account, reports no change", async () =>
    inRollback(sharedDb, async (tx) => {
      await seedUser(tx, USER_ID);
      expect(await setBlocked(tx, USER_ID, false)).toBe("unchanged");
      expect(await setBlocked(tx, USER_ID, true)).toBe("changed");
      const again = capture();
      expect(await blockAccountCli([USER_ID], tx, again.io)).toBe(0);
      expect(again.out).toEqual([`Account ${USER_ID} was already blocked.`]);
    }));

  test("an unknown account exits 1", async () =>
    inRollback(sharedDb, async (tx) => {
      const c = capture();
      expect(await blockAccountCli([USER_ID], tx, c.io)).toBe(1);
      expect(await setBlocked(tx, USER_ID, false)).toBe("unknown");
    }));
});
