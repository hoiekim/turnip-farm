// Maintainer moderation (BACKEND_DESIGN.md §1.2.16, §1.2.17, §8; master
// plan §6). Run from the scripts in scripts/, against the database
// directly; nothing here is reachable over HTTP.
//
// During quarantine review the maintainer resolves a source to the account
// that last wrote it, then decides whether to block that account. Blocking
// stops future contributions (403 ACCOUNT_BLOCKED from the farm's API);
// sources already contributed are removed by a quarantine purge (§1.2.3).
// A blocked account keeps its sessions so it can still sign out and delete
// itself (§1.2.16).
//
// §8 forbids an account id from sitting next to anything that outlives the
// attribution, so the CLI prints the account id without the source id or
// anything else about the source.

import { type Db, Query, Update, col, now } from "@hoie/database-client";
import { isVideoId } from "./validate";

export interface AttributedAccount {
  userId: string;
  isBlocked: boolean;
}

// The account that last wrote the source, or null when the source is
// unknown or has no attribution (its account was deleted, or the 30-day
// purge removed it, §1.2.17).
export async function attributedAccount(db: Db, sourceId: string): Promise<AttributedAccount | null> {
  const row = await db.queryOpt(
    Query.table("source_attribution")
      .alias("a")
      .key([sourceId])
      .join(Query.table("users").alias("u").key([col("a.user_id")]))
      .columns(["a.user_id", "u.is_blocked"]),
  );
  return row ? { userId: row.get("user_id") as string, isBlocked: row.get("is_blocked") as boolean } : null;
}

// Sets or clears users.is_blocked. "unchanged" when the account was already
// in that state; "unknown" when there is no such account.
export async function setBlocked(
  db: Db,
  userId: string,
  blocked: boolean,
): Promise<"changed" | "unchanged" | "unknown"> {
  const updated = await db.update(
    Update.table("users")
      .key([userId])
      .filter(col("is_blocked").ne(blocked))
      .set("is_blocked", blocked)
      .set("updated_at", now())
      .returning(["id"]),
  );
  if (updated.length > 0) return "changed";
  const existing = await db.queryOpt(Query.table("users").key([userId]).columns(["id"]));
  return existing ? "unchanged" : "unknown";
}

export interface Output {
  out: (line: string) => void;
  err: (line: string) => void;
}

// scripts/source-account.ts <source_id>. Exit status: 0 found, 1 no
// attributed account, 2 usage.
export async function sourceAccountCli(args: string[], db: Db, io: Output): Promise<number> {
  const [sourceId] = args;
  if (args.length !== 1 || !isVideoId(sourceId)) {
    io.err("usage: bun run moderation:source-account <source_id>  (64-char lowercase hex)");
    return 2;
  }
  const account = await attributedAccount(db, sourceId);
  if (account === null) {
    io.err("No account: the source is unknown or no longer attributed to an account.");
    return 1;
  }
  // The account id alone, never next to the source id (§8).
  io.out(`account: ${account.userId}`);
  io.out(`blocked: ${account.isBlocked ? "yes" : "no"}`);
  return 0;
}

// scripts/block-account.ts [--clear] <account_id>. Exit status: 0 done
// (or already so), 1 no such account, 2 usage.
export async function blockAccountCli(args: string[], db: Db, io: Output): Promise<number> {
  const clear = args[0] === "--clear";
  const rest = clear ? args.slice(1) : args;
  const [userId] = rest;
  if (rest.length !== 1 || userId === undefined || userId === "" || userId.startsWith("-")) {
    io.err("usage: bun run moderation:block [--clear] <account_id>");
    return 2;
  }
  const result = await setBlocked(db, userId, !clear);
  if (result === "unknown") {
    io.err(`No account ${userId}.`);
    return 1;
  }
  const state = clear ? "unblocked" : "blocked";
  io.out(result === "changed" ? `Account ${userId} is now ${state}.` : `Account ${userId} was already ${state}.`);
  return 0;
}
