// Helpers for tests that need a migrated database. Those tests run only when
// TEST_DATABASE_URL names one — never DATABASE_URL, which Bun loads from a
// developer's .env — and every test runs in a transaction that is rolled
// back, so the database is left as it was found.

import type { Client, Transaction } from "@hoie/database-client";

export const TEST_DATABASE_URL = process.env.TEST_DATABASE_URL;
if (!TEST_DATABASE_URL && process.env.CI) {
  throw new Error("TEST_DATABASE_URL must be set in CI; the database tests would silently skip");
}

export async function inRollback(client: Client, fn: (tx: Transaction) => Promise<void>): Promise<void> {
  const tx = await client.begin();
  try {
    await fn(tx);
  } finally {
    if (!tx.ended) {
      await tx.rollback();
    }
  }
}
