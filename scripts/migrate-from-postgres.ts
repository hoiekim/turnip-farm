// One-shot data migration from PostgreSQL (SOURCE_POSTGRES_URL) to
// hoie-database (TARGET_DATABASE_URL).
//
// Copies all 16 live application tables in topological foreign-key order,
// skipping the removed training_segment* tables and sources.segments_*
// columns. Un-double-encodes models JSON fields when stored as JSON strings,
// generates UUIDs for label_candidates and synonym_candidates, uses
// ON CONFLICT DO NOTHING so re-runs are idempotent, and verifies exact
// per-table row counts after copying.
//
//   SOURCE_POSTGRES_URL=postgres://... \
//   TARGET_DATABASE_URL=database://... \
//   bun run db:migrate-from-postgres

import {
  Client,
  type Db,
  type Float,
  Insert,
  type JsonValue,
  Query,
  Timestamp,
  Uuid,
  type Value,
  count,
  float,
  json,
} from "@hoie/database-client";
import { SQL } from "bun";
import type { Output } from "./lib/moderation";

/** All 16 live tables in topological foreign-key order (src/server/src/schema.rs). */
export const LIVE_TABLES = [
  "users",
  "sessions",
  "consents",
  "sources",
  "source_attribution",
  "clips",
  "labels",
  "label_taxonomy",
  "label_candidates",
  "synonym_candidates",
  "models",
  "model_training_sources",
  "model_training_source_pages",
  "data_quarantine",
  "reports",
  "admin_sessions",
] as const;

export type LiveTable = (typeof LIVE_TABLES)[number];

const BATCH_SIZE = 100;

/**
 * Unwraps model JSON fields (input_desc, output_desc, val_metrics,
 * name_metrics) that PostgreSQL stored as double-encoded JSON strings rather
 * than bare JSON objects. Plain objects/arrays/primitives pass through
 * unchanged; null/undefined return null.
 */
export function unwrapModelJson(value: unknown): JsonValue {
  if (value === null || value === undefined) return null;
  let current: unknown = value;
  for (let depth = 0; depth < 4 && typeof current === "string"; depth++) {
    try {
      current = JSON.parse(current);
    } catch {
      break;
    }
  }
  return current as JsonValue;
}

const ISO_TIMESTAMP_RE =
  /^(\d{4})-(\d{2})-(\d{2})[T ](\d{2}):(\d{2}):(\d{2})(?:\.(\d+))?(Z|[+-]\d{2}(?::?\d{2})?)?$/i;

/**
 * Converts a PostgreSQL timestamp (ISO/RFC-3339 string with microsecond
 * precision, Date, bigint microseconds, or Timestamp) into a database
 * Timestamp without losing sub-millisecond precision when given a string or
 * bigint.
 */
export function toTimestamp(value: unknown): Timestamp {
  if (value instanceof Timestamp) return value;
  if (value instanceof Date) return Timestamp.fromDate(value);
  if (typeof value === "bigint") return new Timestamp(value);
  if (typeof value === "number") {
    if (!Number.isFinite(value)) throw new RangeError(`invalid timestamp number: ${value}`);
    return Timestamp.fromMillis(value);
  }
  if (typeof value === "string") {
    const trimmed = value.trim();
    const match = ISO_TIMESTAMP_RE.exec(trimmed);
    if (match) {
      const year = Number(match[1]);
      const month = Number(match[2]);
      const day = Number(match[3]);
      const hour = Number(match[4]);
      const minute = Number(match[5]);
      const second = Number(match[6]);
      const fracRaw = match[7] ?? "";
      const tz = match[8] ?? "Z";
      const baseMs = Date.UTC(year, month - 1, day, hour, minute, second);
      if (Number.isNaN(baseMs)) throw new RangeError(`invalid timestamp: ${JSON.stringify(value)}`);
      let offsetMinutes = 0;
      if (tz !== "Z" && tz !== "z") {
        const sign = tz[0] === "-" ? -1 : 1;
        const digits = tz.slice(1).replace(":", "");
        const tzHours = Number(digits.slice(0, 2));
        const tzMins = digits.length >= 4 ? Number(digits.slice(2, 4)) : 0;
        offsetMinutes = sign * (tzHours * 60 + tzMins);
      }
      const utcMs = BigInt(baseMs) - BigInt(offsetMinutes) * 60_000n;
      const fracMicros = BigInt(fracRaw.slice(0, 6).padEnd(6, "0"));
      return new Timestamp(utcMs * 1000n + fracMicros);
    }
    const parsed = new Date(trimmed);
    if (Number.isNaN(parsed.getTime())) throw new RangeError(`invalid timestamp: ${JSON.stringify(value)}`);
    return Timestamp.fromDate(parsed);
  }
  throw new TypeError(`unsupported timestamp value: ${typeof value}`);
}

export function toOptionalTimestamp(value: unknown): Timestamp | null {
  return value === null || value === undefined ? null : toTimestamp(value);
}

/**
 * Converts a PostgreSQL BYTEA column (Uint8Array, Buffer, or hex-escaped
 * "\\x..." string) into a Uint8Array, or null when absent.
 */
export function toBytes(value: unknown): Uint8Array | null {
  if (value === null || value === undefined) return null;
  if (value instanceof Uint8Array) return Uint8Array.from(value);
  if (typeof value === "string") {
    const hex = value.startsWith("\\x") || value.startsWith("\\X") ? value.slice(2) : null;
    if (hex === null || hex.length % 2 !== 0 || (hex.length > 0 && !/^[0-9a-f]+$/i.test(hex))) {
      throw new SyntaxError(`invalid bytea hex string: ${JSON.stringify(value)}`);
    }
    const out = new Uint8Array(hex.length / 2);
    for (let i = 0; i < out.length; i++) {
      out[i] = parseInt(hex.slice(i * 2, i * 2 + 2), 16);
    }
    return out;
  }
  throw new TypeError(`unsupported bytea value: ${typeof value}`);
}

/**
 * Converts a PostgreSQL TEXT[] column (already-decoded string[] or Postgres
 * array literal string like `{"a","b c"}`) into a string[].
 */
export function toTextArray(value: unknown): string[] {
  if (value === null || value === undefined) return [];
  if (Array.isArray(value)) return value.map((item) => String(item));
  if (typeof value === "string") {
    const trimmed = value.trim();
    if (!trimmed.startsWith("{") || !trimmed.endsWith("}")) {
      throw new SyntaxError(`invalid Postgres text array literal: ${JSON.stringify(value)}`);
    }
    const inner = trimmed.slice(1, -1);
    if (inner === "") return [];
    const items: string[] = [];
    let i = 0;
    while (i < inner.length) {
      if (inner[i] === '"') {
        i++;
        let item = "";
        let closed = false;
        while (i < inner.length) {
          const ch = inner[i]!;
          if (ch === "\\") {
            i++;
            if (i >= inner.length) throw new SyntaxError(`unterminated escape in text array: ${JSON.stringify(value)}`);
            item += inner[i]!;
            i++;
          } else if (ch === '"') {
            i++;
            closed = true;
            break;
          } else {
            item += ch;
            i++;
          }
        }
        if (!closed) throw new SyntaxError(`unterminated quoted item in text array: ${JSON.stringify(value)}`);
        items.push(item);
        if (i < inner.length) {
          if (inner[i] !== ",") throw new SyntaxError(`expected comma in text array: ${JSON.stringify(value)}`);
          i++;
        }
      } else {
        const comma = inner.indexOf(",", i);
        const end = comma === -1 ? inner.length : comma;
        items.push(inner.slice(i, end));
        i = comma === -1 ? inner.length : comma + 1;
      }
    }
    return items;
  }
  throw new TypeError(`unsupported text array value: ${typeof value}`);
}

export function toUuid(value: unknown): Uuid {
  if (value instanceof Uuid) return value;
  if (typeof value === "string") return Uuid.parse(value);
  if (value instanceof Uint8Array && value.length === 16) return new Uuid(value);
  throw new TypeError(`unsupported uuid value: ${typeof value}`);
}

export function toInt(value: unknown): bigint {
  if (typeof value === "bigint") return value;
  if (typeof value === "number") {
    if (!Number.isInteger(value)) throw new RangeError(`expected integer, got ${value}`);
    return BigInt(value);
  }
  if (typeof value === "string") {
    const trimmed = value.trim();
    if (!/^-?\d+$/.test(trimmed)) throw new SyntaxError(`invalid integer string: ${JSON.stringify(value)}`);
    return BigInt(trimmed);
  }
  throw new TypeError(`unsupported integer value: ${typeof value}`);
}

export function toOptionalInt(value: unknown): bigint | null {
  return value === null || value === undefined ? null : toInt(value);
}

export function toFloat(value: unknown): Float {
  const n = typeof value === "number" ? value : typeof value === "string" ? Number(value) : NaN;
  if (!Number.isFinite(n)) throw new RangeError(`invalid float value: ${String(value)}`);
  return float(n);
}

export function toBool(value: unknown): boolean {
  if (typeof value === "boolean") return value;
  if (value === "t" || value === "true" || value === 1) return true;
  if (value === "f" || value === "false" || value === 0) return false;
  throw new TypeError(`unsupported boolean value: ${String(value)}`);
}

export function toHex64(value: unknown): string {
  if (typeof value !== "string") throw new TypeError(`expected string for hex64, got ${typeof value}`);
  return value.trim();
}

export function toOptionalHex64(value: unknown): string | null {
  return value === null || value === undefined ? null : toHex64(value);
}

export function toOptionalString(value: unknown): string | null {
  return value === null || value === undefined ? null : String(value);
}

export interface RowCountCheck {
  table: string;
  source: number;
  target: number;
  match: boolean;
}

export interface RowCountVerification {
  ok: boolean;
  results: RowCountCheck[];
  mismatches: RowCountCheck[];
}

/**
 * Compares per-table source and target row counts across every expected table.
 * Any missing count or inequality marks the verification as failed.
 */
export function verifyRowCounts(
  sourceCounts: Readonly<Record<string, number>>,
  targetCounts: Readonly<Record<string, number>>,
  tables: readonly string[] = LIVE_TABLES,
): RowCountVerification {
  const results: RowCountCheck[] = [];
  const mismatches: RowCountCheck[] = [];
  for (const table of tables) {
    const source = sourceCounts[table];
    const target = targetCounts[table];
    if (source === undefined || target === undefined) {
      const check: RowCountCheck = {
        table,
        source: source ?? -1,
        target: target ?? -1,
        match: false,
      };
      results.push(check);
      mismatches.push(check);
      continue;
    }
    const match = source === target;
    const check: RowCountCheck = { table, source, target, match };
    results.push(check);
    if (!match) mismatches.push(check);
  }
  return { ok: mismatches.length === 0, results, mismatches };
}

type PgRow = Record<string, unknown>;

interface TableSpec {
  name: LiveTable;
  columns: readonly string[];
  selectSql: string;
  mapRow: (row: PgRow) => Value[];
}

function tsExpr(colName: string): string {
  return `to_char(${colName} AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS ${colName}`;
}

const TABLE_SPECS: readonly TableSpec[] = [
  {
    name: "users",
    columns: ["id", "reputation", "is_blocked", "created_at", "updated_at", "apple_refresh_token", "last_active_at"],
    selectSql: `SELECT id, reputation, is_blocked, ${tsExpr("created_at")}, ${tsExpr("updated_at")}, apple_refresh_token, ${tsExpr("last_active_at")} FROM users`,
    mapRow: (r) => [
      String(r.id),
      toFloat(r.reputation),
      toBool(r.is_blocked),
      toTimestamp(r.created_at),
      toTimestamp(r.updated_at),
      toBytes(r.apple_refresh_token),
      toTimestamp(r.last_active_at),
    ],
  },
  {
    name: "sessions",
    columns: ["id", "user_id", "token_hash", "created_at", "last_used_at", "expires_at"],
    selectSql: `SELECT id::text AS id, user_id, token_hash, ${tsExpr("created_at")}, ${tsExpr("last_used_at")}, ${tsExpr("expires_at")} FROM sessions`,
    mapRow: (r) => [
      toUuid(r.id),
      String(r.user_id),
      toHex64(r.token_hash),
      toTimestamp(r.created_at),
      toTimestamp(r.last_used_at),
      toTimestamp(r.expires_at),
    ],
  },
  {
    name: "consents",
    columns: ["user_id", "disclosure_version", "agreed_at"],
    selectSql: `SELECT user_id, disclosure_version, ${tsExpr("agreed_at")} FROM consents`,
    mapRow: (r) => [String(r.user_id), toInt(r.disclosure_version), toTimestamp(r.agreed_at)],
  },
  {
    name: "sources",
    // Explicitly omits the removed segments_dirty_at and segments_cut_at columns.
    columns: [
      "id",
      "frame_count",
      "sample_rate",
      "keypoint_format",
      "r2_key",
      "sha256",
      "created_at",
      "updated_at",
      "source_key_hash",
      "holdout",
      "ingested_at",
    ],
    selectSql: `SELECT id, frame_count, sample_rate, keypoint_format, r2_key, sha256, ${tsExpr("created_at")}, ${tsExpr("updated_at")}, source_key_hash, holdout, ${tsExpr("ingested_at")} FROM sources`,
    mapRow: (r) => [
      toHex64(r.id),
      toInt(r.frame_count),
      toFloat(r.sample_rate),
      String(r.keypoint_format),
      String(r.r2_key),
      toOptionalHex64(r.sha256),
      toTimestamp(r.created_at),
      toTimestamp(r.updated_at),
      toHex64(r.source_key_hash),
      toBool(r.holdout),
      toOptionalTimestamp(r.ingested_at),
    ],
  },
  {
    name: "source_attribution",
    columns: ["source_id", "user_id", "attributed_at"],
    selectSql: `SELECT source_id, user_id, ${tsExpr("attributed_at")} FROM source_attribution`,
    mapRow: (r) => [toHex64(r.source_id), String(r.user_id), toTimestamp(r.attributed_at)],
  },
  {
    name: "clips",
    columns: [
      "id",
      "source_id",
      "start_frame",
      "end_frame",
      "auto_detected",
      "created_at",
      "updated_at",
      "proposal_model_version",
      "suggested_names",
      "suggestions_withheld",
    ],
    selectSql: `SELECT id::text AS id, source_id, start_frame, end_frame, auto_detected, ${tsExpr("created_at")}, ${tsExpr("updated_at")}, proposal_model_version, suggested_names, suggestions_withheld FROM clips`,
    mapRow: (r) => [
      toUuid(r.id),
      toHex64(r.source_id),
      toInt(r.start_frame),
      toInt(r.end_frame),
      toBool(r.auto_detected),
      toTimestamp(r.created_at),
      toTimestamp(r.updated_at),
      toOptionalString(r.proposal_model_version),
      toTextArray(r.suggested_names),
      toBool(r.suggestions_withheld),
    ],
  },
  {
    name: "labels",
    columns: ["id", "clip_id", "trick_name", "taxonomy_version", "created_at", "updated_at", "origin"],
    selectSql: `SELECT id::text AS id, clip_id::text AS clip_id, trick_name, taxonomy_version, ${tsExpr("created_at")}, ${tsExpr("updated_at")}, origin FROM labels`,
    mapRow: (r) => [
      toUuid(r.id),
      toUuid(r.clip_id),
      String(r.trick_name),
      toInt(r.taxonomy_version),
      toTimestamp(r.created_at),
      toTimestamp(r.updated_at),
      String(r.origin),
    ],
  },
  {
    name: "label_taxonomy",
    columns: ["id", "raw", "canonical", "taxonomy_version", "first_seen"],
    selectSql: `SELECT id::text AS id, raw, canonical, taxonomy_version, ${tsExpr("first_seen")} FROM label_taxonomy`,
    mapRow: (r) => [
      toUuid(r.id),
      String(r.raw),
      String(r.canonical),
      toInt(r.taxonomy_version),
      toTimestamp(r.first_seen),
    ],
  },
  {
    name: "label_candidates",
    // PostgreSQL had no primary-key id column; generate a fresh UUID per row.
    // Re-runs stay idempotent via label_candidates_name_account_uniq.
    columns: ["id", "name", "account_hash", "submitted_at"],
    selectSql: `SELECT name, account_hash, ${tsExpr("submitted_at")} FROM label_candidates`,
    mapRow: (r) => [
      Uuid.parse(crypto.randomUUID()),
      String(r.name),
      toHex64(r.account_hash),
      toTimestamp(r.submitted_at),
    ],
  },
  {
    name: "synonym_candidates",
    // PostgreSQL had no primary-key id column; generate a fresh UUID per row.
    // Re-runs stay idempotent via synonym_candidates_pair_account_uniq.
    columns: ["id", "name", "same_as", "account_hash", "submitted_at"],
    selectSql: `SELECT name, same_as, account_hash, ${tsExpr("submitted_at")} FROM synonym_candidates`,
    mapRow: (r) => [
      Uuid.parse(crypto.randomUUID()),
      String(r.name),
      String(r.same_as),
      toHex64(r.account_hash),
      toTimestamp(r.submitted_at),
    ],
  },
  {
    name: "models",
    columns: [
      "id",
      "version",
      "model_type",
      "taxonomy_version",
      "r2_key",
      "sha256",
      "byte_size",
      "min_client_version",
      "input_desc",
      "output_desc",
      "holdout_report_r2_key",
      "training_run_id",
      "val_metrics",
      "promoted_at",
      "created_at",
      "name_metrics",
    ],
    selectSql: `SELECT id::text AS id, version, model_type, taxonomy_version, r2_key, sha256, byte_size, min_client_version, input_desc, output_desc, holdout_report_r2_key, training_run_id, val_metrics, ${tsExpr("promoted_at")}, ${tsExpr("created_at")}, name_metrics FROM models`,
    mapRow: (r) => {
      const inputDesc = unwrapModelJson(r.input_desc);
      const outputDesc = unwrapModelJson(r.output_desc);
      const valMetrics = unwrapModelJson(r.val_metrics);
      const nameMetrics = unwrapModelJson(r.name_metrics);
      return [
        toUuid(r.id),
        String(r.version),
        String(r.model_type),
        toInt(r.taxonomy_version),
        String(r.r2_key),
        toHex64(r.sha256),
        toOptionalInt(r.byte_size),
        toOptionalString(r.min_client_version),
        inputDesc === null ? null : json(inputDesc),
        outputDesc === null ? null : json(outputDesc),
        toOptionalString(r.holdout_report_r2_key),
        toOptionalString(r.training_run_id),
        json(valMetrics ?? {}),
        toOptionalTimestamp(r.promoted_at),
        toTimestamp(r.created_at),
        json(nameMetrics ?? {}),
      ];
    },
  },
  {
    name: "model_training_sources",
    columns: ["model_version", "source_id"],
    selectSql: "SELECT model_version, source_id FROM model_training_sources",
    mapRow: (r) => [String(r.model_version), toHex64(r.source_id)],
  },
  {
    name: "model_training_source_pages",
    columns: ["model_version", "model_sha256", "source_id", "staged_at"],
    selectSql: `SELECT model_version, model_sha256, source_id, ${tsExpr("staged_at")} FROM model_training_source_pages`,
    mapRow: (r) => [
      String(r.model_version),
      toHex64(r.model_sha256),
      toHex64(r.source_id),
      toTimestamp(r.staged_at),
    ],
  },
  {
    name: "data_quarantine",
    columns: ["id", "source_id", "reason", "metrics", "quarantined_at", "resolved_at", "resolution"],
    selectSql: `SELECT id::text AS id, source_id, reason, metrics, ${tsExpr("quarantined_at")}, ${tsExpr("resolved_at")}, resolution FROM data_quarantine`,
    mapRow: (r) => {
      const metrics = unwrapModelJson(r.metrics);
      return [
        toUuid(r.id),
        toHex64(r.source_id),
        String(r.reason),
        metrics === null ? null : json(metrics),
        toTimestamp(r.quarantined_at),
        toOptionalTimestamp(r.resolved_at),
        toOptionalString(r.resolution),
      ];
    },
  },
  {
    name: "reports",
    columns: ["id", "reporter_user_id", "target_type", "target_id", "reason", "status", "created_at"],
    selectSql: `SELECT id::text AS id, reporter_user_id, target_type, target_id, reason, status, ${tsExpr("created_at")} FROM reports`,
    mapRow: (r) => [
      toUuid(r.id),
      String(r.reporter_user_id),
      String(r.target_type),
      String(r.target_id),
      String(r.reason),
      String(r.status),
      toTimestamp(r.created_at),
    ],
  },
  {
    name: "admin_sessions",
    columns: [
      "id",
      "token_hash",
      "auth_sub",
      "auth_sid",
      "username",
      "role",
      "refresh_token",
      "recheck_at",
      "verified_at",
      "created_at",
      "expires_at",
    ],
    selectSql: `SELECT id::text AS id, token_hash, auth_sub, auth_sid, username, role, refresh_token, ${tsExpr("recheck_at")}, ${tsExpr("verified_at")}, ${tsExpr("created_at")}, ${tsExpr("expires_at")} FROM admin_sessions`,
    mapRow: (r) => [
      toUuid(r.id),
      toHex64(r.token_hash),
      String(r.auth_sub),
      String(r.auth_sid),
      String(r.username),
      String(r.role),
      toOptionalString(r.refresh_token),
      toTimestamp(r.recheck_at),
      toTimestamp(r.verified_at),
      toTimestamp(r.created_at),
      toTimestamp(r.expires_at),
    ],
  },
];

export interface PgQuerySource {
  unsafe(query: string): Promise<unknown>;
}

async function copyTable(pg: PgQuerySource, target: Db, spec: TableSpec): Promise<{ read: number; inserted: number }> {
  const rows = (await pg.unsafe(spec.selectSql)) as PgRow[];
  let inserted = 0;
  for (let start = 0; start < rows.length; start += BATCH_SIZE) {
    const slice = rows.slice(start, start + BATCH_SIZE);
    let stmt = Insert.into(spec.name).columns(spec.columns).onConflictDoNothing();
    for (const row of slice) {
      stmt = stmt.values(spec.mapRow(row));
    }
    const res = await target.insert(stmt);
    inserted += res.affected;
  }
  return { read: rows.length, inserted };
}

export async function migrateFromPostgres(
  pg: PgQuerySource,
  target: Db,
  io: Output = { out: (l) => console.log(l), err: (l) => console.error(l) },
): Promise<RowCountVerification> {
  for (const spec of TABLE_SPECS) {
    const { read, inserted } = await copyTable(pg, target, spec);
    io.out(`copied ${spec.name}: read=${read} inserted=${inserted}`);
  }

  const sourceCounts: Record<string, number> = {};
  const targetCounts: Record<string, number> = {};
  for (const table of LIVE_TABLES) {
    const pgCountRows = (await pg.unsafe(`SELECT count(*)::bigint AS n FROM ${table}`)) as { n: string | number | bigint }[];
    const pgRow = pgCountRows[0];
    sourceCounts[table] = Number(pgRow ? toInt(pgRow.n) : 0n);

    const targetRow = await target.queryOne(Query.table(table).whole().select("n", count()));
    targetCounts[table] = targetRow.int("n");
  }

  const verification = verifyRowCounts(sourceCounts, targetCounts);
  for (const check of verification.results) {
    const status = check.match ? "OK" : "MISMATCH";
    const line = `verify ${check.table}: source=${check.source} target=${check.target} [${status}]`;
    if (check.match) io.out(line);
    else io.err(line);
  }
  return verification;
}

async function main(): Promise<void> {
  const sourceUrl = process.env.SOURCE_POSTGRES_URL;
  const targetUrl = process.env.TARGET_DATABASE_URL;
  if (!sourceUrl || !targetUrl) {
    console.error("SOURCE_POSTGRES_URL and TARGET_DATABASE_URL must both be set.");
    process.exit(2);
  }
  const pg = new SQL(sourceUrl);
  const target = await Client.connect(targetUrl);
  let verification: RowCountVerification;
  try {
    verification = await migrateFromPostgres(pg, target);
  } finally {
    await pg.end();
    target.close();
  }
  if (!verification.ok) {
    console.error(`Migration row-count verification failed for ${verification.mismatches.length} table(s).`);
    process.exit(1);
  }
  console.log(`Migration complete: all ${LIVE_TABLES.length} tables verified.`);
}

if (import.meta.main) {
  await main();
}
