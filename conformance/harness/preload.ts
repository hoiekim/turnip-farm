/**
 * Runs once before the conformance test files. Removes the sandbox's own
 * proxy settings from this process, so the test client talks to the server
 * under test directly; the servers get a proxy of their own (see stack.ts).
 * Registers the global afterEach that fails a test whose requests got an
 * answer against the header policy (harness/header-policy.ts), even where
 * the test caught the client's error.
 */
import { afterEach } from "bun:test";
import { takeHeaderPolicyViolations } from "./header-policy";

for (const name of ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]) {
  delete process.env[name];
}
process.env.NO_PROXY = "*";
process.env.no_proxy = "*";

afterEach(() => {
  const violations = takeHeaderPolicyViolations();
  if (violations.length > 0) throw new Error(violations.join("\n"));
});
