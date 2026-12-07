/**
 * Runs the conformance suite against the farm's server.
 *
 *   bun conformance/run.ts                      # the whole suite
 *   bun conformance/run.ts tests/login.test.ts  # some files (any `bun test` argument passes through)
 *   bun conformance/run.ts --tz America/Los_Angeles
 *   bun conformance/run.ts --release            # the optimized server build
 *
 * Builds the server (unless CONFORMANCE_SERVER_BIN names a binary) and the
 * web client first: static serving needs the built client.
 *
 * Needs a reachable hoie-database server with an administrator URL
 * (`CONFORMANCE_DATABASE_ADMIN_URL`, or `TEST_DATABASE_ADMIN_URL`; default
 * `database://turnip@127.0.0.1:5454`) and the `openssl` command.
 */
import path from "node:path";
import { REPO_ROOT } from "./harness/config";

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

// Test paths are given relative to the repository root or to conformance/.
const conformanceDir = path.join(REPO_ROOT, "conformance");
const testArgs = args.map((arg) => {
  if (!arg.endsWith(".ts")) return arg;
  return path.isAbsolute(arg) ? path.relative(conformanceDir, arg) : arg.replace(/^(\.\/)?conformance\//, "");
});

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
process.exit(code === 0 ? 0 : 1);
