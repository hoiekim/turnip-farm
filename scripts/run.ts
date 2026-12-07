// Runs a maintainer CLI against DATABASE_URL (Bun loads .env) and exits
// with its status. Only the database is needed, so unlike the server it
// does not require every R2 and Apple variable.

import { Client, type Db } from "@hoie/database-client";
import type { Output } from "./lib/moderation";

export async function runCli(cli: (args: string[], db: Db, io: Output) => Promise<number>): Promise<never> {
  const url = process.env.DATABASE_URL;
  if (!url) {
    console.error("DATABASE_URL is not set");
    process.exit(2);
  }
  const db = await Client.connect(url);
  let status: number;
  try {
    status = await cli(process.argv.slice(2), db, {
      out: (line) => console.log(line),
      err: (line) => console.error(line),
    });
  } finally {
    db.close();
  }
  process.exit(status);
}
