import { Client, type Db, Transaction } from "@hoie/database-client";

let savepointSeq = 0;

// Runs fn atomically: in a new exclusive transaction on a Client, or under a
// savepoint when db is already a Transaction. Exclusive transactions serialize
// writers (e.g. taxonomy version bumps), and savepoints let tests run script
// functions inside a transaction that is rolled back.
export async function transaction<T>(db: Db, fn: (tx: Transaction) => Promise<T>): Promise<T> {
  if (db instanceof Client) {
    return db.exclusive(fn);
  }
  if (db instanceof Transaction) {
    const name = `sp_${++savepointSeq}`;
    await db.savepoint(name);
    try {
      const result = await fn(db);
      await db.release(name);
      return result;
    } catch (err) {
      await db.rollbackTo(name).catch(() => undefined);
      await db.release(name).catch(() => undefined);
      throw err;
    }
  }
  throw new TypeError("transaction() requires a Client or Transaction");
}
