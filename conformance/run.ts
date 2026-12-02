/**
 * Runs the conformance suite against the farm's server, then compares what
 * it answered with the committed fixtures (compare.ts).
 *
 *   bun conformance/run.ts                      # the whole suite, then the comparison
 *   bun conformance/run.ts tests/login.test.ts  # some files (any `bun test` argument passes through)
 *   bun conformance/run.ts --tz America/Los_Angeles
 *   bun conformance/run.ts --release            # the optimized server build
 *   bun conformance/run.ts --update-fixtures    # rewrite the fixtures of the files run from this run
 *   bun conformance/run.ts --no-compare         # skip the comparison
 *
 * Builds the server (unless CONFORMANCE_SERVER_BIN names a binary) and the
 * web client first: static serving needs the built client.
 *
 * Only a run of whole test files is compared: with any `bun test` argument
 * other than test files (a name pattern, a directory, a flag) the run may
 * skip tests, so the comparison is skipped and --update-fixtures refused.
 *
 * Needs a reachable Postgres whose user may create databases
 * (CONFORMANCE_PG_HOST / _PORT / _USER / _PASSWORD; default
 * postgres:postgres@127.0.0.1:5432) and the `openssl` command.
 */
import fs from "node:fs";
import path from "node:path";
import { compareWithFixtures, report, testFiles } from "./compare";
import { REPO_ROOT, TRANSCRIPT_DIR } from "./harness/config";

const args = process.argv.slice(2);
const take = (flag: string): string | undefined => {
  const at = args.indexOf(flag);
  if (at === -1) return undefined;
  const [, value] = args.splice(at, 2);
  return value;
};
const has = (flag: string): boolean => {
  const at = args.indexOf(flag);
  if (at === -1) return false;
  args.splice(at, 1);
  return true;
};

const tz = take("--tz") ?? process.env.TZ ?? "UTC";
const release = has("--release");
const update = has("--update-fixtures");
const skipCompare = has("--no-compare");
if (update && skipCompare) {
  console.error("--update-fixtures and --no-compare do not go together.");
  process.exit(2);
}

// Test paths are given relative to the repository root or to conformance/.
const conformanceDir = path.join(REPO_ROOT, "conformance");
const testArgs = args.map((arg) => {
  if (!arg.endsWith(".ts")) return arg;
  return path.isAbsolute(arg) ? path.relative(conformanceDir, arg) : arg.replace(/^(\.\/)?conformance\//, "");
});
const all = testFiles();
const named = testArgs.filter((arg) => arg.endsWith(".ts")).map((arg) => arg.replace(/^(\.\/)?tests\//, ""));
const unknown = named.filter((file) => !all.includes(file));
if (unknown.length > 0) {
  console.error(`No such test file under conformance/tests: ${unknown.join(", ")}`);
  process.exit(2);
}
const filtering = testArgs.some((arg) => !arg.endsWith(".ts"));
if (filtering && update) {
  console.error(`--update-fixtures needs whole test files; these arguments may skip tests: ${testArgs.filter((a) => !a.endsWith(".ts")).join(" ")}`);
  process.exit(2);
}
const files = named.length === 0 ? all : named;

const run = async (cmd: string[], cwd: string, env: Record<string, string | undefined>): Promise<{ code: number; output: string }> => {
  const child = Bun.spawn({ cmd, cwd, env: { ...process.env, ...env }, stdout: "pipe", stderr: "pipe" });
  const [out, err, code] = await Promise.all([new Response(child.stdout).text(), new Response(child.stderr).text(), child.exited]);
  return { code, output: out + err };
};

const build = async (what: string, cmd: string[]): Promise<void> => {
  console.log(`Building ${what}…`);
  const child = Bun.spawn({ cmd, cwd: REPO_ROOT, stdout: "inherit", stderr: "inherit" });
  if ((await child.exited) !== 0) process.exit(1);
};

const serverBinary = process.env.CONFORMANCE_SERVER_BIN ?? path.join("target", release ? "release" : "debug", "turnip-farm-server");
if (!process.env.CONFORMANCE_SERVER_BIN) {
  await build(`the server (${release ? "release" : "debug"})`, ["cargo", "build", "--bin", "turnip-farm-server", ...(release ? ["--release"] : [])]);
}
await build("the client", ["bun", "run", "build-client"]);

// A transcript left by an earlier run must not stand in for one this run
// did not write.
if (named.length === 0) fs.rmSync(TRANSCRIPT_DIR, { recursive: true, force: true });
else for (const file of named) fs.rmSync(path.join(TRANSCRIPT_DIR, `${file.replace(/\//g, "__")}.json`), { force: true });

// Tests start, restart and wait on real server processes, which can take
// longer than bun's default of 5 seconds on a slow machine. bunfig.toml cannot
// raise it (`bun test` does not read a timeout there), so it goes on the
// command line.
const TEST_TIMEOUT_MS = "30000";

console.log(`Running the conformance suite (TZ=${tz})…`);
const { code, output } = await run(["bun", "test", "--timeout", TEST_TIMEOUT_MS, ...testArgs], conformanceDir, {
  CONFORMANCE_SERVER_BIN: serverBinary,
  TZ: tz,
});

// Passing tests are noise at this size; failures and the summary are not.
console.log(output.split("\n").filter((line) => !line.startsWith("(pass)")).join("\n").trim());
let failed = code !== 0;

console.log("\n──────── transcripts vs fixtures ────────");
if (skipCompare) {
  console.log("Skipped (--no-compare).");
} else if (filtering) {
  console.log(`Skipped: these arguments may skip tests, so the transcripts are partial: ${testArgs.filter((a) => !a.endsWith(".ts")).join(" ")}`);
} else if (update && failed) {
  console.log("Not rewriting the fixtures: the run failed.");
} else {
  const ok = report(compareWithFixtures(files, { update, complete: named.length === 0 }), update);
  if (!ok) failed = true;
}

process.exit(failed ? 1 : 0);
