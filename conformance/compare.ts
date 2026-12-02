/**
 * The transcript comparison. Every request a test file made and every
 * upstream call the server made (harness/transcript.ts) is normalized and
 * compared with the file's committed fixture in `fixtures/transcripts/`, so
 * a change in what the server answers fails the run even in fields no
 * assertion looks at. A fixture change is a behaviour change: it is reviewed
 * as one.
 *
 *   bun conformance/compare.ts         # the last run's transcripts against the fixtures
 *   bun conformance/compare.ts login   # only test files whose name contains "login"
 *
 * `run.ts` does this after every run, and rewrites the fixtures with
 * `--update-fixtures`; this command re-checks a run's transcripts without
 * running the suite again, and never writes.
 *
 * Normalization masks what legitimately differs between two runs of the same
 * server: ids the server or the test generates, timestamps, tokens and
 * signatures. On top of that, a fixture is compared on another day, on
 * another machine and in another time zone, so what derives from the run's
 * date, ports and build is replaced by placeholders that keep the meaning:
 * a date becomes its distance from the exchange's UTC day (`<today-3d>`).
 * Arrays of objects are compared without regard to order, since rows keyed
 * by random ids sort differently on each run; tests assert order where it
 * matters.
 */
import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { CLIENT_DIR, FIXTURE_DIR, REPO_ROOT, TRANSCRIPT_DIR } from "./harness/config";
import type { HttpRecord, TranscriptRecord, UpstreamRecord } from "./harness/transcript";

const DAY = 86_400_000;

/** Bare dates and epoch seconds this close to the exchange's day are written relative to it. */
const RELATIVE_DAYS = 120;

export interface NormalizeContext {
  /** When the run happened, for records that carry no time of their own. */
  now: number;
  /** The built client the server served (CLIENT_DIR). */
  clientDir: string;
}

/** One request a test made and the server's answer. */
export interface FixtureExchange {
  /** `server <n> <METHOD> <path>`: which started server of the file answered, in start order. */
  request: string;
  status: number;
  headers: unknown;
  body: unknown;
}

/** One call the server made to a faked upstream. */
export interface FixtureCall {
  call: string;
  search: string;
  headers: unknown;
  body: unknown;
}

export interface Fixture {
  /** In the order the test sent them; `noCompare` exchanges are left out. */
  exchanges: FixtureExchange[];
  /** Per `server <n> → <host>`, in arrival order (see `upstreamCalls`). */
  upstream: Record<string, FixtureCall[]>;
}

interface ClientBuild {
  /** File contents (as the transcript caps a body) → placeholder. */
  contents: Map<string, string>;
  /** Content-hashed file names (`index-CoCm9D2Q.js`) → `index-<hash>.js`. */
  hashedNames: [string, string][];
}

const builds = new Map<string, ClientBuild>();

/**
 * What the static routes serve is the built client, whose bytes and
 * content-hashed asset names change with every client change, not with the
 * server's behaviour. A body that is exactly a built file becomes
 * `<client:path>`, and a hashed name its `<hash>` form, so the fixture pins
 * which file was served, not what the client holds.
 */
const clientBuild = (dir: string): ClientBuild => {
  const cached = builds.get(dir);
  if (cached) return cached;
  const build: ClientBuild = { contents: new Map(), hashedNames: [] };
  const walk = (at: string): void => {
    let entries: fs.Dirent[];
    try {
      entries = fs.readdirSync(at, { withFileTypes: true });
    } catch {
      return;
    }
    for (const entry of entries) {
      const full = path.join(at, entry.name);
      if (entry.isDirectory()) {
        walk(full);
        continue;
      }
      const hashed = /^(.+)-[A-Za-z0-9_-]{8}(\.[a-z0-9]+)$/.exec(entry.name);
      if (hashed) build.hashedNames.push([entry.name, `${hashed[1]}-<hash>${hashed[2]}`]);
      const text = fs.readFileSync(full, "utf8").slice(0, 20000);
      // An empty file would match every empty body.
      if (text.length > 0) build.contents.set(text, path.relative(dir, full).split(path.sep).join("/"));
    }
  };
  walk(dir);
  for (const [text, relative] of build.contents) {
    let named = relative;
    for (const [name, masked] of build.hashedNames) named = named.split(name).join(masked);
    build.contents.set(text, `<client:${named}>`);
  }
  builds.set(dir, build);
  return build;
};

const relativeDay = (ms: number, at: number): number => Math.floor(ms / DAY) - Math.floor(at / DAY);
const dayLabel = (offset: number): string => (offset === 0 ? "today" : `today${offset > 0 ? "+" : ""}${offset}d`);

/** Masks one string. `at` is when the exchange happened. */
const maskString = (text: string, at: number, build: ClientBuild): string => {
  let out = text;
  for (const [name, masked] of build.hashedNames) out = out.split(name).join(masked);
  return (
    out
      .replace(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/gi, "<uuid>")
      .replace(/\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z/g, "<timestamp>")
      .replace(/[A-Za-z0-9_-]{20,}\.[A-Za-z0-9_-]{20,}\.[A-Za-z0-9_-]{20,}/g, "<jwt>")
      // SigV4 embeds the date without dashes: X-Amz-Date=20261127T123456Z and
      // the credential scope 20261127/auto/s3/aws4_request, which a presigned
      // URL carries percent-encoded (20261127%2Fauto%2Fs3%2F). The ISO
      // timestamp mask above catches neither.
      .replace(/\d{8}T\d{6}Z/g, "<amz-date>")
      .replace(/\d{8}(?=\/auto\/s3\/|%2Fauto%2Fs3%2F)/g, "<amz-date>")
      .replace(/[A-Za-z0-9_-]{40,}/g, "<token>")
      .replace(/(127\.0\.0\.1|localhost)(:|%3A)\d{2,5}/gi, "$1$2<port>")
      // The Apple authorization code's hex is sha256(randomSub)[0:8] and the
      // refresh token embeds the random sub itself
      // (`apple-refresh-001234.<32hex>.<4hex>-<seq>`); the test generates a
      // fresh sub per run, so both legitimately differ. Mask them narrowly,
      // keeping the deterministic `code-<seq>-` prefix and the sub's
      // `001234.` prefix and sequence number.
      .replace(/(code-\d+-)[0-9a-f]{8}/g, "$1<code-hex>")
      .replace(/(001234\.)[0-9a-f]{32}(\.)[0-9a-f]{4}/g, "$1<sub>$2<sub>")
      // A bare date near the exchange's day (the stats series' UTC days) is
      // written as its distance from that day; one further away is kept.
      .replace(/\b(\d{4})-(\d{2})-(\d{2})\b(?!T\d)/g, (date) => {
        const ms = Date.parse(`${date}T00:00:00Z`);
        if (Number.isNaN(ms)) return date;
        const offset = relativeDay(ms, at);
        return Math.abs(offset) <= RELATIVE_DAYS ? `<${dayLabel(offset)}>` : date;
      })
      .replace(/\b\d{13}\b/g, (digits) => (Math.abs(Number(digits) - at) < 3 * DAY ? "<epoch-ms>" : digits))
      .replace(/\b1\d{9}\b/g, (digits) => {
        const ms = Number(digits) * 1000;
        const offset = relativeDay(ms, at);
        return Math.abs(offset) <= RELATIVE_DAYS ? `<epoch-s:${dayLabel(offset)}>` : `<epoch-s:day ${Math.round(ms / DAY)}>`;
      })
  );
};

/**
 * Orders strings with their digit runs compared as numbers, so a sorted
 * series reads `<today-1d>`, `<today-2d>`, … `<today-10d>`. Any fixed total
 * order would do for the comparison; this one keeps fixtures readable.
 */
const naturalCompare = (a: string, b: string): number => {
  const [x, y] = [a.match(/\d+|\D+/g) ?? [], b.match(/\d+|\D+/g) ?? []];
  for (let i = 0; i < Math.min(x.length, y.length); i++) {
    const [p, q] = [x[i]!, y[i]!];
    if (p === q) continue;
    if (/^\d/.test(p) && /^\d/.test(q)) return p.length !== q.length ? p.length - q.length : p < q ? -1 : 1;
    return p < q ? -1 : 1;
  }
  return x.length - y.length;
};
const byJson = (a: unknown, b: unknown): number => naturalCompare(JSON.stringify(a), JSON.stringify(b));

const canonical = (value: unknown, at: number, build: ClientBuild): unknown => {
  if (typeof value === "string") return maskString(value, at, build);
  if (typeof value === "number") return Math.abs(value - at) < 3 * DAY ? "<epoch-ms>" : value;
  if (Array.isArray(value)) {
    const items = value.map((item) => canonical(item, at, build));
    const allObjects = items.length > 1 && items.every((item) => typeof item === "object" && item !== null);
    return allObjects ? [...items].sort(byJson) : items;
  }
  if (typeof value === "object" && value !== null) {
    const sorted: Record<string, unknown> = {};
    for (const key of Object.keys(value).sort()) {
      sorted[maskString(key, at, build)] = canonical((value as Record<string, unknown>)[key], at, build);
    }
    return sorted;
  }
  return value;
};

/**
 * A body that is not text (a gzip blob, recorded as its first 20,000
 * characters decoded as UTF-8) becomes a digest of what was recorded: the
 * comparison stays as strict as comparing the decoded text, and the fixture
 * stays readable.
 */
const binaryDigest = (body: unknown): string | undefined => {
  if (typeof body !== "string" || !/[\ufffd\u0000-\u0008\u000e-\u001f]/.test(body)) return undefined;
  return `<binary sha256:${createHash("sha256").update(body, "utf8").digest("hex").slice(0, 16)}>`;
};

/**
 * The ingest poller's empty LIST: `GET /<bucket>?list-type=2&…&prefix=staging%2F`,
 * the background check for staged blobs. The poller ticks every 100 ms, so
 * how many of these a run makes depends on wall-clock time, not on what the
 * server does. The work a LIST triggers (GET staging, PUT poses, DELETE
 * staging) is still compared, so a broken poller is still caught: no work
 * calls, or a LIST whose query differs from this exact one (not filtered).
 */
const isPollerList = (r: UpstreamRecord): boolean =>
  r.method === "GET" && r.path === "/turnip-conformance" && r.search === "list-type=2&max-keys=1000&prefix=staging%2F";

/**
 * The server's calls to one upstream host, in arrival order, as compared.
 *
 * - The poller's empty LISTs are left out (see `isPollerList`).
 * - A consecutive duplicate GET of the same staged blob is collapsed. The
 *   poller re-attempts a staged blob that failed ingest on every tick until
 *   the test deletes it, so how many times it GETs a poisoned blob depends
 *   on wall-clock time, not on the server. The first GET proves the poller
 *   attempted the blob. Two consecutive reads of one blob within a single
 *   ingest collapse the same way. A re-ingest's second GET is NOT
 *   collapsed: the first ingest's PUT + DELETE sit between the two GETs.
 * - The calls of one `hub.unordered` window arrive in no fixed order: they
 *   are sorted.
 */
const upstreamCalls = (records: UpstreamRecord[], ctx: NormalizeContext, build: ClientBuild): FixtureCall[] => {
  const kept: UpstreamRecord[] = [];
  for (const r of records) {
    if (isPollerList(r)) continue;
    const prev = kept[kept.length - 1];
    if (
      prev && r.method === "GET" && prev.method === "GET" && r.path === prev.path &&
      r.path.startsWith("/turnip-conformance/staging/")
    ) continue;
    kept.push(r);
  }
  const calls = kept.map((r) => {
    const at = r.at ?? ctx.now;
    const { headers, body } = (r.body ?? {}) as { headers?: unknown; body?: unknown };
    return {
      call: maskString(`${r.method} ${r.path}`, at, build),
      search: maskString(r.search, at, build),
      headers: canonical(headers ?? {}, at, build),
      body: binaryDigest(body) ?? canonical(body ?? "", at, build),
    };
  });
  const out: FixtureCall[] = [];
  for (let start = 0; start < kept.length; ) {
    let end = start + 1;
    const window = kept[start]!.unordered;
    if (window !== undefined) while (end < kept.length && kept[end]!.unordered === window) end++;
    const slice = calls.slice(start, end);
    if (slice.length > 1) slice.sort(byJson);
    out.push(...slice);
    start = end;
  }
  return out;
};

/** A test file's transcript as its fixture holds it. */
export const normalizeTranscript = (records: TranscriptRecord[], ctx: NormalizeContext): Fixture => {
  const build = clientBuild(ctx.clientDir);
  const http = records.filter((r): r is HttpRecord => r.kind === "http").sort((a, b) => a.seq - b.seq);
  const exchanges = http.map((r): FixtureExchange => {
    const at = r.at ?? ctx.now;
    const served = typeof r.body === "string" ? build.contents.get(r.body) : undefined;
    return {
      request: `server ${r.stack} ${r.method} ${maskString(r.path, at, build)}`,
      status: r.status,
      headers: canonical(r.headers, at, build),
      body: served ?? binaryDigest(r.body) ?? canonical(r.body, at, build),
    };
  });
  const groups = new Map<string, UpstreamRecord[]>();
  for (const record of records) {
    if (record.kind !== "upstream") continue;
    const key = `server ${record.stack} → ${record.host}`;
    groups.set(key, [...(groups.get(key) ?? []), record]);
  }
  const upstream: Record<string, FixtureCall[]> = {};
  for (const key of [...groups.keys()].sort()) upstream[key] = upstreamCalls(groups.get(key)!, ctx, build);
  return { exchanges, upstream };
};

/**
 * Pretty-printed JSON with a value on one line when it fits, so a fixture
 * diff shows the field that changed. Keys are written in the order the
 * normalizer builds them (sorted below the top level), so the same answers
 * always give the same bytes.
 */
const WIDTH = 100;
const inline = (value: unknown): string => {
  if (Array.isArray(value)) return `[${value.map(inline).join(", ")}]`;
  if (typeof value === "object" && value !== null) {
    const entries = Object.entries(value);
    return entries.length === 0 ? "{}" : `{ ${entries.map(([k, v]) => `${JSON.stringify(k)}: ${inline(v)}`).join(", ")} }`;
  }
  return JSON.stringify(value) ?? "null";
};
const pretty = (value: unknown, indent: string, prefix: number): string => {
  const flat = inline(value);
  if (typeof value !== "object" || value === null || indent.length + prefix + flat.length <= WIDTH) return flat;
  const inner = `${indent}  `;
  if (Array.isArray(value)) {
    if (value.length === 0) return "[]";
    return `[\n${value.map((item) => inner + pretty(item, inner, 0)).join(",\n")}\n${indent}]`;
  }
  const lines = Object.entries(value).map(([k, v]) => {
    const key = `${JSON.stringify(k)}: `;
    return inner + key + pretty(v, inner, key.length);
  });
  return `{\n${lines.join(",\n")}\n${indent}}`;
};
export const formatFixture = (fixture: Fixture): string => `${pretty(fixture, "", 0)}\n`;

/** Lists, under `at`, the paths where `left` and `right` differ (at most 12). */
const differences = (left: unknown, right: unknown, at: string, out: string[]): void => {
  if (out.length >= 12) return;
  if (JSON.stringify(left) === JSON.stringify(right)) return;
  const bothObjects =
    typeof left === "object" && left !== null && typeof right === "object" && right !== null &&
    Array.isArray(left) === Array.isArray(right);
  if (!bothObjects) {
    const show = (value: unknown) => {
      const text = value === undefined ? "(absent)" : JSON.stringify(value);
      return text.length > 300 ? `${text.slice(0, 300)}…` : text;
    };
    out.push(`    ${at || "(whole value)"}\n      fixture: ${show(left)}\n      run:     ${show(right)}`);
    return;
  }
  const keys = new Set([...Object.keys(left as object), ...Object.keys(right as object)]);
  for (const key of keys) {
    differences(
      (left as Record<string, unknown>)[key],
      (right as Record<string, unknown>)[key],
      Array.isArray(left) ? `${at}[${key}]` : at ? `${at}.${key}` : key,
      out,
    );
  }
};

/**
 * Pairs two sequences by their longest common subsequence, so a request one
 * side lacks (a test that stopped early, or a new request) shows as missing
 * instead of shifting every pairing after it.
 */
const align = (left: string[], right: string[]): { fixture?: number; run?: number }[] => {
  const lcs: number[][] = Array.from({ length: left.length + 1 }, () => new Array<number>(right.length + 1).fill(0));
  for (let i = left.length - 1; i >= 0; i--) {
    for (let j = right.length - 1; j >= 0; j--) {
      lcs[i]![j] = left[i] === right[j] ? lcs[i + 1]![j + 1]! + 1 : Math.max(lcs[i + 1]![j]!, lcs[i]![j + 1]!);
    }
  }
  const steps: { fixture?: number; run?: number }[] = [];
  let [i, j] = [0, 0];
  while (i < left.length || j < right.length) {
    if (i < left.length && j < right.length && left[i] === right[j]) steps.push({ fixture: i++, run: j++ });
    else if (j < right.length && (i === left.length || lcs[i]![j + 1]! >= lcs[i + 1]![j]!)) steps.push({ run: j++ });
    else steps.push({ fixture: i++ });
  }
  return steps;
};

/** Every difference between a fixture and a run's normalized transcript of the same test file. */
export const diffFixture = (name: string, expected: Fixture, actual: Fixture): string[] => {
  const problems: string[] = [];
  const [want, got] = [expected.exchanges, actual.exchanges];
  for (const step of align(want.map((e) => e.request), got.map((e) => e.request))) {
    if (step.fixture === undefined) {
      problems.push(`${name}: request #${step.run} ${got[step.run!]!.request}: in the run, not in the fixture`);
      continue;
    }
    if (step.run === undefined) {
      problems.push(`${name}: request #${step.fixture} ${want[step.fixture]!.request}: in the fixture, not in the run`);
      continue;
    }
    const [a, b] = [want[step.fixture]!, got[step.run]!];
    const out: string[] = [];
    const pick = (e: FixtureExchange) => ({ status: e.status, headers: e.headers, body: e.body });
    differences(pick(a), pick(b), "", out);
    if (out.length > 0) problems.push(`${name}: request #${step.run} ${b.request}\n${out.join("\n")}`);
  }
  for (const key of new Set([...Object.keys(expected.upstream), ...Object.keys(actual.upstream)])) {
    const [a, b] = [expected.upstream[key] ?? [], actual.upstream[key] ?? []];
    if (a.length !== b.length) problems.push(`${name}: ${key}: the fixture has ${a.length} calls, the run ${b.length}`);
    for (let i = 0; i < Math.min(a.length, b.length); i++) {
      const out: string[] = [];
      differences(a[i], b[i], "", out);
      if (out.length > 0) problems.push(`${name}: ${key}: call #${i + 1} ${b[i]!.call}\n${out.join("\n")}`);
    }
  }
  return problems;
};

/** Every test file of the suite, relative to `tests/` (`sources.test.ts`). */
export const testFiles = (): string[] => {
  const root = path.join(REPO_ROOT, "conformance", "tests");
  const found: string[] = [];
  const walk = (dir: string): void => {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) walk(full);
      else if (entry.name.endsWith(".test.ts")) found.push(path.relative(root, full).split(path.sep).join("/"));
    }
  };
  walk(root);
  return found.sort();
};

const fileName = (testFile: string): string => `${testFile.replace(/\//g, "__")}.json`;
export const fixturePath = (testFile: string): string => path.join(FIXTURE_DIR, fileName(testFile));
const repoRelative = (file: string): string => path.relative(REPO_ROOT, file);

/** A test file's normalized transcript from the last run; a file that recorded nothing has an empty one. */
export const runTranscript = (testFile: string, ctx: NormalizeContext, dir = TRANSCRIPT_DIR): Fixture => {
  const file = path.join(dir, fileName(testFile));
  if (!fs.existsSync(file)) return { exchanges: [], upstream: {} };
  const records = JSON.parse(fs.readFileSync(file, "utf8")) as TranscriptRecord[];
  // Round-trip, so the run's side is compared exactly as a fixture reads back.
  return JSON.parse(JSON.stringify(normalizeTranscript(records, ctx))) as Fixture;
};

export interface CompareResult {
  compared: number;
  problems: string[];
  /** Fixtures `update` rewrote or removed. */
  updated: string[];
}

/**
 * Compares the last run's transcripts of `files` with their fixtures. With
 * `update`, rewrites the fixtures instead. `complete` says the run covered
 * every test file, so a fixture whose test file is gone is a problem (or,
 * with `update`, removed).
 */
export const compareWithFixtures = (
  files: string[],
  { update = false, complete = false, ctx = { now: Date.now(), clientDir: CLIENT_DIR } }: { update?: boolean; complete?: boolean; ctx?: NormalizeContext } = {},
): CompareResult => {
  const result: CompareResult = { compared: 0, problems: [], updated: [] };
  for (const testFile of files) {
    const actual = runTranscript(testFile, ctx);
    const target = fixturePath(testFile);
    const text = formatFixture(actual);
    if (update) {
      const before = fs.existsSync(target) ? fs.readFileSync(target, "utf8") : undefined;
      if (before !== text) {
        fs.mkdirSync(path.dirname(target), { recursive: true });
        fs.writeFileSync(target, text);
        result.updated.push(repoRelative(target));
      }
      result.compared++;
      continue;
    }
    if (!fs.existsSync(target)) {
      result.problems.push(`${testFile}: no fixture (${repoRelative(target)}); record one with --update-fixtures`);
      continue;
    }
    result.compared++;
    result.problems.push(...diffFixture(testFile, JSON.parse(fs.readFileSync(target, "utf8")) as Fixture, actual));
  }
  if (complete) {
    const known = new Set(testFiles().map(fileName));
    let stale: string[] = [];
    try {
      stale = fs.readdirSync(FIXTURE_DIR).filter((f) => f.endsWith(".json") && !known.has(f));
    } catch {
      // no fixtures yet
    }
    for (const file of stale) {
      const full = path.join(FIXTURE_DIR, file);
      if (update) {
        fs.rmSync(full);
        result.updated.push(`${repoRelative(full)} (removed)`);
      } else {
        result.problems.push(`${repoRelative(full)}: a fixture with no test file (tests/${file.replace(/\.json$/, "").replace(/__/g, "/")})`);
      }
    }
  }
  return result;
};

export const report = ({ compared, problems, updated }: CompareResult, update: boolean): boolean => {
  if (update) {
    if (updated.length === 0) console.log(`Fixtures already match the run across ${compared} test file(s).`);
    else console.log(`Rewrote ${updated.length} fixture(s):\n${updated.map((f) => `  ${f}`).join("\n")}`);
    return true;
  }
  if (problems.length > 0) {
    console.log(`The run differs from the fixtures in ${problems.length} place(s):\n`);
    for (const problem of problems) console.log(`  ${problem}\n`);
    console.log(
      "If the server's behaviour changed on purpose, rewrite the fixtures with `bun run test:conformance:update`\n" +
        "(or `bun conformance/run.ts <test files> --update-fixtures` for some files) and review their diff as a behaviour change.",
    );
    return false;
  }
  console.log(`Transcripts match the fixtures across ${compared} test file(s).`);
  return true;
};

if (import.meta.main) {
  const filters = process.argv.slice(2);
  if (filters.some((arg) => arg.startsWith("-"))) {
    console.error("Usage: bun conformance/compare.ts [test file filter…]; rewrite fixtures with `bun conformance/run.ts --update-fixtures`.");
    process.exit(2);
  }
  const all = testFiles();
  const files = filters.length === 0 ? all : all.filter((f) => filters.some((filter) => f.includes(filter)));
  if (files.length === 0) {
    console.error(`No test file matches ${filters.join(", ")}.`);
    process.exit(2);
  }
  const ok = report(compareWithFixtures(files, { complete: filters.length === 0 }), false);
  process.exit(ok ? 0 : 1);
}
