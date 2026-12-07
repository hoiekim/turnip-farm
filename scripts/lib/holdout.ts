// The curated holdout (BACKEND_DESIGN.md §1.2.28): the maintainer flags
// their own footage as holdout, and the training export carries the flag
// on every row so turnip-ml evaluates on it and never trains on it.
// setHoldout is the write scripts/source-holdout.ts makes against the
// database directly; the admin endpoints make the same write over HTTP
// (`set_holdout` in src/server/src/pipeline/holdout.rs).

import { type Db, Query, Update, col, now } from "@hoie/database-client";
import type { Output } from "./moderation";
import { isVideoId } from "./validate";

// Sets or clears sources.holdout. updated_at moves with it, so the change
// reaches the export's row cursor (§6) like any other source write.
// "unchanged" when the source was already in that state; "unknown" when
// there is no such source.
export async function setHoldout(
  db: Db,
  sourceId: string,
  holdout: boolean,
): Promise<"changed" | "unchanged" | "unknown"> {
  const updated = await db.update(
    Update.table("sources")
      .key([sourceId])
      .filter(col("holdout").ne(holdout))
      .set("holdout", holdout)
      .set("updated_at", now())
      .returning(["id"]),
  );
  if (updated.length > 0) return "changed";
  const existing = await db.queryOpt(Query.table("sources").key([sourceId]).columns(["id"]));
  return existing ? "unchanged" : "unknown";
}

// scripts/source-holdout.ts <video_id> [--clear]. Exit status: 0 done (or
// already so), 1 no such source, 2 usage.
export async function sourceHoldoutCli(args: string[], db: Db, io: Output): Promise<number> {
  const clear = args.includes("--clear");
  const rest = args.filter((a) => a !== "--clear");
  const [sourceId] = rest;
  if (rest.length !== 1 || args.length - rest.length > 1 || !isVideoId(sourceId)) {
    io.err("usage: bun run sources:holdout <video_id> [--clear]  (64-char lowercase hex)");
    return 2;
  }
  const result = await setHoldout(db, sourceId, !clear);
  if (result === "unknown") {
    io.err(`No source ${sourceId}.`);
    return 1;
  }
  const state = clear ? "not holdout" : "holdout";
  io.out(result === "changed" ? `Source ${sourceId} is now ${state}.` : `Source ${sourceId} was already ${state}.`);
  return 0;
}
