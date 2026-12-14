/**
 * The Google sign-in driver: mints an ID token through FakeGoogle and posts
 * it to POST /api/auth/google the way the Android app does (turnip-android
 * `FarmClient.signIn`: `{"id_token", "nonce"}`, the raw nonce, whose SHA-256
 * hex is the token's `nonce` claim), and returns a client carrying the farm
 * session token as a bearer token.
 */
import { randomBytes, randomInt } from "node:crypto";
import { nextAddress, sha256Hex, type SignedIn } from "./apple";
import { REFRESH_TOKEN_KEY_B64 } from "./config";
import type { Stack } from "./stack";

/** A fresh Google `sub`: 21 decimal digits, like the real ones. */
export const randomGoogleSub = (): string =>
  `1${Array.from({ length: 20 }, () => randomInt(10)).join("")}`;

let accountKeyPromise: Promise<CryptoKey> | undefined;

/**
 * The farm's `users.id` for the Google account `sub`: `google:` and the hex
 * HMAC-SHA-256 of `sub` under a key derived from APPLE_REFRESH_TOKEN_KEY
 * with HKDF-SHA-256 (empty salt, info "turnip-farm google accounts v1").
 * Reimplemented here from BACKEND_DESIGN.md §3, not imported from `src/`.
 */
export const googleUserId = async (sub: string): Promise<string> => {
  accountKeyPromise ??= (async () => {
    const raw = Buffer.from(REFRESH_TOKEN_KEY_B64, "base64");
    const base = await crypto.subtle.importKey("raw", raw as unknown as Uint8Array<ArrayBuffer>, "HKDF", false, ["deriveKey"]);
    return crypto.subtle.deriveKey(
      { name: "HKDF", hash: "SHA-256", salt: new Uint8Array(0), info: new TextEncoder().encode("turnip-farm google accounts v1") },
      base,
      { name: "HMAC", hash: "SHA-256", length: 256 },
      false,
      ["sign"],
    );
  })();
  const mac = await crypto.subtle.sign("HMAC", await accountKeyPromise, new TextEncoder().encode(sub));
  return `google:${Buffer.from(mac).toString("hex")}`;
};

/**
 * Signs in as the Google account `sub` (a fresh one by default) and returns
 * a bearer-token client; `userId` is the farm's id for the account. Throws
 * unless the server answers 200 with `{session_token, expires_at}`.
 */
export const signInWithGoogle = async (
  stack: Stack,
  sub: string = randomGoogleSub(),
  options: { forwardedFor?: string } = {},
): Promise<SignedIn> => {
  const rawNonce = randomBytes(32).toString("base64url");
  const idToken = await stack.upstream.google.idToken({
    sub,
    claims: { nonce: await sha256Hex(new TextEncoder().encode(rawNonce)) },
  });
  const client = stack.anonymous();
  const result = await client.post<{ session_token: string; expires_at: string }>(
    "/auth/google",
    { id_token: idToken, nonce: rawNonce },
    // Sign-in is per-IP rate limited (10/min, shared with Apple's); each
    // sign-in gets its own address unless the test is probing the bucket.
    { headers: { "X-Forwarded-For": options.forwardedFor ?? nextAddress() } },
  );
  if (result.status !== 200) {
    throw new Error(`Google sign-in as ${sub} failed: ${result.status} ${result.text}`);
  }
  const sessionToken = result.body.session_token;
  if (typeof sessionToken !== "string" || sessionToken.length !== 43) {
    throw new Error(`Google sign-in as ${sub} returned a malformed session token: ${result.text}`);
  }
  return { client: client.withBearer(sessionToken), userId: await googleUserId(sub), sessionToken };
};
