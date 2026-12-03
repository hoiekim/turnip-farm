/**
 * Runs once before the conformance test files. Removes the sandbox's own
 * proxy settings from this process, so the test client talks to the server
 * under test directly; the servers get a proxy of their own (see stack.ts).
 * Registers the global afterEach that fails a test whose requests got an
 * answer against the header policy (harness/header-policy.ts), even where
 * the test caught the client's error, or during which the server sent an
 * upstream fake a request the real service would refuse
 * (harness/upstreams/hub.ts).
 */
import { afterEach } from "bun:test";
import { takeHeaderPolicyViolations } from "./header-policy";
import { describeViolations, takeAllContractViolations } from "./upstreams/hub";

for (const name of ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]) {
  delete process.env[name];
}
process.env.NO_PROXY = "*";
process.env.no_proxy = "*";

afterEach(() => {
  const problems = takeHeaderPolicyViolations();
  const violations = takeAllContractViolations();
  if (violations.length > 0) problems.push(describeViolations(violations));
  if (problems.length > 0) throw new Error(problems.join("\n"));
});
