/**
 * Where a conformance run points: which server binary it starts, and the
 * hoie-database instance it makes its databases in. Everything is read from
 * the environment.
 */
import path from "node:path";

export const REPO_ROOT = path.resolve(import.meta.dir, "..", "..");

/** The command that starts the server under test, run from the repository root. */
export const serverCommand = (): string[] => {
  const explicit = process.env.CONFORMANCE_SERVER_BIN;
  return [explicit ? path.resolve(REPO_ROOT, explicit) : path.join(REPO_ROOT, "target", "debug", "turnip-farm-server")];
};

/** The directory the server serves the built client from (its CLIENT_DIR). */
export const CLIENT_DIR = path.join(REPO_ROOT, "build", "client");

/** Admin connection URL for creating and dropping per-stack databases. */
export const DATABASE_ADMIN_URL =
  process.env.CONFORMANCE_DATABASE_ADMIN_URL ||
  process.env.TEST_DATABASE_ADMIN_URL ||
  "database://turnip@127.0.0.1:5454";

/** Echo the server's output while tests run. */
export const VERBOSE = process.env.CONFORMANCE_VERBOSE === "1";

/** Fixed test constants for the fake upstreams (see conformance/README.md). */
export const APP_BUNDLE_ID = "kim.hoie.turnip.conformance";
export const APPLE_TEAM_ID = "TEAM123456";
export const APPLE_KEY_ID = "KEY1234567";
export const APPLE_ISSUER = "https://appleid.apple.com";
/** GOOGLE_CLIENT_ID: the web OAuth client the Android app names as its server client, the `aud` of its ID tokens. */
export const GOOGLE_CLIENT_ID = "123456789012-conformanceweb.apps.googleusercontent.com";
/** The Android OAuth client of the same project: the `azp` of the app's ID tokens, never their `aud`. */
export const GOOGLE_ANDROID_CLIENT_ID = "123456789012-conformanceandroid.apps.googleusercontent.com";
export const GOOGLE_ISSUER = "https://accounts.google.com";
/** APPLE_WEB_CLIENT_ID: the Services ID the /forget-me page signs in with, the `aud` of its Apple identity tokens. */
export const APPLE_WEB_CLIENT_ID = "kim.hoie.turnip.conformance.web";
export const R2_ACCOUNT_ID = "conformance-account";
export const R2_BUCKET = "turnip-conformance";
export const R2_ACCESS_KEY_ID = "conformance-access";
export const R2_SECRET_ACCESS_KEY = "conformance-secret";
export const PIPELINE_KEY = "conformance-pipeline-key";
export const ADMIN_ISSUER = "https://auth.example.test";
export const ADMIN_CLIENT_ID = "turnip-farm";
export const ADMIN_CLIENT_SECRET = "conformance-admin-secret";

/** Fixed APPLE_REFRESH_TOKEN_KEY: 32 bytes of 0x07, base64. Never the zero key the unit tests use. */
export const REFRESH_TOKEN_KEY_B64 = Buffer.alloc(32, 7).toString("base64");

/** The R2 hosts the fake answers for, derived from the test R2 config above. */
export const R2_VIRTUAL_HOST = `${R2_BUCKET}.${R2_ACCOUNT_ID}.r2.cloudflarestorage.com`;
export const R2_PATH_HOST = `${R2_ACCOUNT_ID}.r2.cloudflarestorage.com`;

/**
 * A fresh ES256 (P-256) keypair per run for APPLE_PRIVATE_KEY. The harness
 * keeps the public key so FakeApple can verify the farm's client-secret
 * JWTs.
 */
export interface FarmAppleKey {
  pem: string;
  publicKey: CryptoKey;
}

let farmAppleKey: Promise<FarmAppleKey> | undefined;

export const getFarmAppleKey = (): Promise<FarmAppleKey> =>
  (farmAppleKey ??= (async () => {
    const key = await crypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, true, ["sign", "verify"]);
    const pkcs8 = Buffer.from(await crypto.subtle.exportKey("pkcs8", key.privateKey)).toString("base64");
    return {
      pem: `-----BEGIN PRIVATE KEY-----\n${pkcs8}\n-----END PRIVATE KEY-----`,
      publicKey: key.publicKey,
    };
  })());
