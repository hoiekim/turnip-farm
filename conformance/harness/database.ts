/**
 * One empty hoie-database database per started server. Tests read and seed it
 * directly through `Database.client` (and the forwarding helpers below), so
 * they can assert on what a request stored and set up rows no endpoint creates.
 */
import { randomBytes } from "node:crypto";
import {
  Client,
  Delete,
  Expr,
  Insert,
  Query,
  Row,
  Rows,
  Timestamp,
  Update,
  type Arg,
  type ast,
  configFromUrl,
  count,
} from "@hoie/database-client";
import { DATABASE_ADMIN_URL } from "./config";

/** Builds a database connection URL on the configured server for `name` and `password`. */
export const databaseUrlFor = (name: string, password: string): string => {
  const admin = configFromUrl(DATABASE_ADMIN_URL);
  const params = new URLSearchParams();
  if (admin.tls) {
    if (admin.tls.ca) params.set("tls_ca", admin.tls.ca);
    if (admin.tls.name) params.set("tls_name", admin.tls.name);
    if (!admin.tls.ca && !admin.tls.name) params.set("tls", "on");
  }
  const query = params.toString();
  const host = admin.host.includes(":") && !admin.host.startsWith("[") ? `[${admin.host}]` : admin.host;
  return `database://${encodeURIComponent(name)}:${encodeURIComponent(password)}@${host}:${admin.port}${query ? `?${query}` : ""}`;
};

const connectAdmin = (): Promise<Client> =>
  Client.connect({ ...configFromUrl(DATABASE_ADMIN_URL), poolSize: 1 });

/**
 * Subtracts `months` calendar months from a UTC `Timestamp`, clamping the day
 * of month to the target month's length (matching server retention logic).
 */
export const subCalendarMonths = (ts: Timestamp, months: number): Timestamp => {
  const date = ts.toDate();
  const subMsMicros = ts.micros - ts.millis() * 1000n;
  const totalMonths = date.getUTCFullYear() * 12 + date.getUTCMonth() - months;
  const year = Math.floor(totalMonths / 12);
  const month = ((totalMonths % 12) + 12) % 12;
  const lastDay = new Date(Date.UTC(year, month + 1, 0)).getUTCDate();
  const day = Math.min(date.getUTCDate(), lastDay);
  const shiftedMs = Date.UTC(
    year,
    month,
    day,
    date.getUTCHours(),
    date.getUTCMinutes(),
    date.getUTCSeconds(),
    date.getUTCMilliseconds(),
  );
  return new Timestamp(BigInt(shiftedMs) * 1000n + subMsMicros);
};

/**
 * Parses an RFC 3339 UTC timestamp string (up to microsecond precision) into a
 * `Timestamp`.
 */
export const parseTimestamp = (iso: string): Timestamp => {
  const match = /^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})(?:\.(\d{1,6}))?Z$/.exec(iso);
  if (!match) return Timestamp.fromDate(new Date(iso));
  const [, base, frac = ""] = match;
  const ms = Date.parse(`${base}Z`);
  if (Number.isNaN(ms)) throw new RangeError(`invalid timestamp: ${iso}`);
  const micros = BigInt(frac.padEnd(6, "0"));
  return new Timestamp(BigInt(ms) * 1000n + micros);
};

export class Database {
  private constructor(
    readonly name: string,
    readonly password: string,
    readonly url: string,
    /** Pooled hoie-database client on this stack's isolated database. */
    readonly client: Client,
  ) {}

  static async create(label: string): Promise<Database> {
    const suffix = `${Date.now().toString(36)}${Math.floor(Math.random() * 1e9).toString(36)}`;
    const slug = label.replace(/[^a-z0-9]+/gi, "_").replace(/^_+|_+$/g, "").toLowerCase().slice(0, 24) || "test";
    const name = `conf_${slug}_${suffix}`;
    const password = randomBytes(16).toString("hex");
    const admin = await connectAdmin();
    try {
      await admin.admin.createDatabase(name, password);
    } finally {
      admin.close();
    }
    const url = databaseUrlFor(name, password);
    const client = await Client.connect({ ...configFromUrl(url), poolSize: 4 });
    return new Database(name, password, url, client);
  }

  /** Runs a query. */
  query(q: Query | ast.QuerySpec): Promise<Rows> {
    return this.client.query(q);
  }

  /** Runs a query and returns its first row, or `null`. */
  queryOpt(q: Query | ast.QuerySpec): Promise<Row | null> {
    return this.client.queryOpt(q);
  }

  /** Runs a query that must return exactly one row. */
  queryOne(q: Query | ast.QuerySpec): Promise<Row> {
    return this.client.queryOne(q);
  }

  /** Fetches the row with the given primary key, or `null`. */
  get(table: string, key: Iterable<Arg>): Promise<Row | null> {
    return this.client.get(table, key);
  }

  /** Runs an insert statement. */
  insert(ins: Insert | ast.InsertSpec): Promise<Rows> {
    return this.client.insert(ins);
  }

  /** Runs an update statement. */
  update(upd: Update | ast.UpdateSpec): Promise<Rows> {
    return this.client.update(upd);
  }

  /** Runs a delete statement. */
  delete(del: Delete | ast.DeleteSpec): Promise<Rows> {
    return this.client.delete(del);
  }

  /** Counts rows in `table`, optionally filtered by `filter`. */
  async count(table: string, filter?: Expr): Promise<number> {
    const base = Query.table(table).whole();
    const q = filter ? base.filter(filter) : base;
    const row = await this.client.queryOne(q.select("n", count()));
    return row.int("n");
  }

  /** Returns the database server's current clock. */
  now(): Promise<Timestamp> {
    return this.client.now();
  }

  /** Describes all tables in this database. */
  describe(): Promise<ast.TableSpec[]> {
    return this.client.describe();
  }

  async drop(): Promise<void> {
    this.client.close();
    const admin = await connectAdmin();
    try {
      await admin.admin.dropDatabaseIfExists(this.name);
    } finally {
      admin.close();
    }
  }
}
