import { describe, expect, test } from "bun:test";
import { Client, configFromUrl } from "@hoie/database-client";
import { inRollback, TEST_DATABASE_URL } from "../db/testing";
import { SEED_DISCLOSURE_VERSION, SEED_IDS, seedTurnipFarm } from "./seed";

describe("turnip-farm seed helpers", () => {
  test("SEED_IDS.sourceId is 64-char lowercase hex", () => {
    expect(SEED_IDS.sourceId).toMatch(/^[0-9a-f]{64}$/);
  });

  test("SEED_DISCLOSURE_VERSION matches current disclosure version", () => {
    expect(SEED_DISCLOSURE_VERSION).toBe(3);
  });

  test.if(Boolean(TEST_DATABASE_URL))("seedTurnipFarm inserts idempotently inside a transaction", async () => {
    const client = await Client.connect(configFromUrl(TEST_DATABASE_URL!));
    try {
      await inRollback(client, async (tx) => {
        const first = await seedTurnipFarm(tx);
        expect(first.clips).toBe(2);
        expect(first.labels).toBe(2);

        const second = await seedTurnipFarm(tx);
        expect(second.clips).toBe(0);
        expect(second.labels).toBe(0);
      });
    } finally {
      await client.close();
    }
  });
});
