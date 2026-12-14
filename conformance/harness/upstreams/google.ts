/**
 * A fake Sign in with Google, served through the hub's CONNECT proxy like
 * FakeApple: the farm's Google host is hardcoded, so interception is the
 * only way to fake it without touching production code.
 *
 * The farm calls Google for one thing: its JWKS,
 * `GET https://www.googleapis.com/oauth2/v3/certs` (Google's "Verify the
 * Google ID token on your server side"). That GET takes no parameters, so a
 * GET to it cannot break Google's contract; any other method or path is a
 * call this fake does not model, which the hub records as a violation and
 * answers 502. `state.certs` is the replaceable answer, for outage tests.
 *
 * `idToken()` mints ID tokens shaped like the ones Credential Manager hands
 * the Android app (turnip-android `CredentialManagerGoogleSignIn`): signed
 * RS256 with a `kid`, the web client ID as `aud`, the Android client ID as
 * `azp`, and the account's email, name and picture, which the farm must
 * never keep.
 */
import { exportJWK, generateKeyPair, SignJWT } from "jose";
import { GOOGLE_ANDROID_CLIENT_ID, GOOGLE_CLIENT_ID, GOOGLE_ISSUER } from "../config";
import { jsonResponse, type UpstreamHub, type UpstreamRequest } from "./hub";

export const GOOGLE_HOST = "www.googleapis.com";
export const GOOGLE_CERTS_PATH = "/oauth2/v3/certs";

const nowS = () => Math.floor(Date.now() / 1000);

/** What a Google ID token says about the account, besides `sub`: the claims the farm must never store or log. */
export const GOOGLE_PROFILE = {
  email: "skater.conformance@gmail.com",
  name: "Conformance Skater",
  given_name: "Conformance",
  family_name: "Skater",
  picture: "https://lh3.googleusercontent.com/a/conformance-picture",
} as const;

export interface GoogleIdTokenOptions {
  sub?: string;
  kid?: string;
  /** Another signing key: an RSA key Google does not publish, or HS256 bytes. */
  key?: CryptoKey | Uint8Array;
  /** Claims to add or override; `undefined` removes one. */
  claims?: Record<string, unknown>;
}

export class FakeGoogle {
  private keys: { kid: string; privateKey: CryptoKey; jwk: Record<string, unknown> }[] = [];
  state!: { certs: (request: UpstreamRequest) => Response | Promise<Response> };

  private constructor(hub: UpstreamHub) {
    this.reset();
    hub.on(GOOGLE_HOST, (request) => this.handle(request));
  }

  static async create(hub: UpstreamHub): Promise<FakeGoogle> {
    const fake = new FakeGoogle(hub);
    await fake.addKey("g1");
    return fake;
  }

  /** Adds another RS256 key to the JWKS (Google publishes two or three at a time). */
  async addKey(kid: string): Promise<void> {
    const pair = await generateKeyPair("RS256", { extractable: true });
    const jwk = { ...(await exportJWK(pair.publicKey)), kid, alg: "RS256", use: "sig" };
    this.keys.push({ kid, privateKey: pair.privateKey, jwk });
  }

  /** Puts the JWKS answer back to Google's: the published keys, cacheable for hours. */
  reset(): void {
    this.state = {
      certs: () =>
        jsonResponse(
          200,
          { keys: this.keys.map((k) => k.jwk) },
          { "Cache-Control": "public, max-age=21600, must-revalidate, no-transform" },
        ),
    };
  }

  private async handle(request: UpstreamRequest): Promise<Response | undefined> {
    if (request.path === GOOGLE_CERTS_PATH && request.method === "GET") return this.state.certs(request);
    // Anything else is a call this fake does not model: the hub records it.
    return undefined;
  }

  /**
   * An RS256 ID token as Google issues it to the Android app for the farm.
   * `nonce` goes in `claims`: the already-hashed value the farm compares
   * against sha256Hex(raw nonce).
   */
  async idToken({ sub = "110169484474386276334", kid = "g1", key, claims = {} }: GoogleIdTokenOptions = {}): Promise<string> {
    const signingKey = key ?? this.keys.find((k) => k.kid === kid)?.privateKey;
    if (!signingKey) throw new Error(`no fake Google key ${kid}`);
    const alg = signingKey instanceof Uint8Array ? "HS256" : "RS256";
    const payload: Record<string, unknown> = {
      iss: GOOGLE_ISSUER,
      azp: GOOGLE_ANDROID_CLIENT_ID,
      aud: GOOGLE_CLIENT_ID,
      sub,
      email_verified: true,
      ...GOOGLE_PROFILE,
      iat: nowS(),
      exp: nowS() + 3600,
      ...claims,
    };
    for (const name of Object.keys(payload)) if (payload[name] === undefined) delete payload[name];
    return new SignJWT(payload)
      .setProtectedHeader({ alg, kid, typ: "JWT" })
      .sign(signingKey as never);
  }
}
