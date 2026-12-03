/**
 * A fake OIDC auth service for the admin sign-in: discovery, an Ed25519
 * key set, and token / revocation /
 * end-session endpoints whose answers a test replaces through `state`.
 * Tokens name the `https` issuer; the server reaches this fake over plain
 * HTTP through `AUTH_BACKCHANNEL_URL`, and the test drives the authorize
 * step through the same fake's local listener.
 *
 * Every request is checked against the auth service's contract before any
 * answer a test set in `state`: the rules of the real service's endpoints
 * (the auth repository's src/oauth.rs, src/clients.rs and src/http.rs),
 * with its error answers. One that breaks them gets that answer and is
 * recorded on the hub as a contract violation, which fails the test. An
 * authorization code the fake does not know (used, made up) is not a broken
 * contract: the service answers `invalid_grant` and the test decides.
 *
 * A test that needs an answer `state` cannot express (another status for
 * discovery or the key set, a slow endpoint) registers its own handler on
 * `stack.upstream.hub` for the issuer host: the newest handler is asked first.
 */
import { createHash, generateKeyPairSync, sign as edSign, type KeyObject } from "node:crypto";
import { ADMIN_CLIENT_ID, ADMIN_CLIENT_SECRET, ADMIN_ISSUER } from "../config";
import { jsonResponse, type UpstreamHub, type UpstreamRequest } from "./hub";

export const AUTH_ISSUER = ADMIN_ISSUER;
export const AUTH_HOST = "auth";
export const AUTH_PUBLIC_HOST = new URL(AUTH_ISSUER).host;

const nowS = () => Math.floor(Date.now() / 1000);

/** The service's error answer: `{"error", "error_description"}` (src/http.rs). */
const authError = (status: number, error: string, description: string, headers: Record<string, string> = {}): Response =>
  jsonResponse(status, { error, error_description: description }, headers);

/** The authorize endpoint's page for an error it cannot send back to the client (src/oauth.rs authorize_error_page). */
const authorizeErrorPage = (message: string): Response =>
  new Response(`<!doctype html><title>This sign-in link is not valid</title><p>${message}</p>`, {
    status: 400,
    headers: { "Content-Type": "text/html;charset=utf-8" },
  });

/** The endpoints and their one method (src/routes.rs); `/jwks` is where this fake's discovery puts the key set. */
const ENDPOINTS: Record<string, string> = {
  "/.well-known/openid-configuration": "GET",
  "/jwks": "GET",
  "/oauth/authorize": "GET",
  "/oauth/token": "POST",
  "/oauth/revoke": "POST",
  "/logout": "GET",
};

/** `content_type_is` in src/http.rs: the media type, case-insensitive, then nothing or a non-word character. */
const isForm = (request: UpstreamRequest): boolean =>
  /^application\/x-www-form-urlencoded(?![A-Za-z0-9_])/i.test(request.headers["content-type"] ?? "");

/** RFC 7636 §4.1 (src/oauth.rs is_verifier). */
const VERIFIER = /^[A-Za-z0-9._~-]{43,128}$/;

type Handler = (form: URLSearchParams, request: UpstreamRequest) => Response | Promise<Response>;

interface CodeEntry {
  sub: string;
  sid: string;
  username: string;
  name: string;
  state: string;
  nonce: string;
  challenge: string;
  redirectUri: string;
  used: boolean;
}

export class FakeAuth {
  private readonly privateKey: KeyObject;
  private readonly jwk: Record<string, unknown>;
  private server: ReturnType<typeof Bun.serve>;
  private unreachable = false;
  private readonly codes = new Map<string, CodeEntry>();
  private readonly refreshTokens = new Map<string, { sub: string; sid: string; username: string; name: string }>();
  /** The farm's registered redirect URIs: each `env()` registers the one it sets. */
  private readonly redirectUris = new Set<string>();
  private codeSeq = 0;
  private refreshSeq = 0;
  readonly port: number;
  /** Refresh tokens the farm asked to revoke, oldest first. */
  readonly revoked: string[] = [];
  state!: {
    /** The role the next tokens carry. */
    role: string;
    /** The `amr` the next ID token carries. */
    amr: string[];
    /** Seconds to age `auth_time` by (stale sign-in tests). */
    authTimeAgeSec: number;
    token: Handler;
    revoke: Handler;
    down: boolean;
    discovery: Record<string, unknown>;
  };

  constructor(private readonly hub: UpstreamHub) {
    const { publicKey, privateKey } = generateKeyPairSync("ed25519");
    this.privateKey = privateKey;
    this.jwk = { ...publicKey.export({ format: "jwk" }), kid: "k1", alg: "EdDSA", use: "sig" };
    this.reset();
    hub.on(AUTH_HOST, (request) => this.handle(request));
    hub.on(AUTH_PUBLIC_HOST, (request) => this.handle(request));
    this.server = this.listen(0);
    this.port = this.server.port!;
  }

  private listen(port: number): ReturnType<typeof Bun.serve> {
    return Bun.serve({ port, hostname: "127.0.0.1", fetch: (request) => this.hub.answer(request, AUTH_HOST) });
  }

  get backChannelUrl(): string {
    return `http://127.0.0.1:${this.port}`;
  }

  /** The environment that turns admin sign-in on against this fake; registers its redirect URI with the fake. */
  env(redirectUri: string, overrides: Record<string, string> = {}): Record<string, string> {
    this.redirectUris.add(overrides.AUTH_REDIRECT_URI ?? redirectUri);
    return {
      AUTH_ISSUER,
      AUTH_CLIENT_ID: ADMIN_CLIENT_ID,
      AUTH_CLIENT_SECRET: ADMIN_CLIENT_SECRET,
      AUTH_REDIRECT_URI: redirectUri,
      AUTH_BACKCHANNEL_URL: this.backChannelUrl,
      ...overrides,
    };
  }

  private defaultDiscovery(): Record<string, unknown> {
    const at = (p: string) => `${AUTH_ISSUER}${p}`;
    return {
      issuer: AUTH_ISSUER,
      authorization_endpoint: at("/oauth/authorize"),
      token_endpoint: at("/oauth/token"),
      jwks_uri: at("/jwks"),
      revocation_endpoint: at("/oauth/revoke"),
      end_session_endpoint: at("/logout"),
    };
  }

  /** Puts every answer back to its default. The request log lives on the hub. */
  reset(): void {
    this.state = {
      role: "admin",
      amr: ["mfa"],
      authTimeAgeSec: 0,
      token: (form) => this.defaultToken(form),
      revoke: (form) => {
        this.revoked.push(form.get("token") ?? "");
        // 200 `{}` whether or not the token was known (src/oauth.rs revoke).
        return jsonResponse(200, {});
      },
      down: false,
      discovery: this.defaultDiscovery(),
    };
    this.codes.clear();
    this.refreshTokens.clear();
    this.revoked.length = 0;
  }

  private handle(request: UpstreamRequest): Response | Promise<Response> {
    if (this.state.down) return new Response(null, { status: 503 });
    const method = ENDPOINTS[request.path];
    if (method === undefined) {
      return this.hub.refuse(request, "auth service: no such endpoint", authError(404, "not_found", "No such endpoint."));
    }
    if (request.method !== method) {
      return this.hub.refuse(
        request,
        `auth service: this endpoint takes ${method}`,
        authError(405, "method_not_allowed", `Use ${method}.`, { Allow: method }),
      );
    }
    switch (request.path) {
      case "/.well-known/openid-configuration":
        return jsonResponse(200, this.state.discovery);
      case "/jwks":
        return jsonResponse(200, { keys: [this.jwk] });
      case "/oauth/authorize":
        return this.authorize(request);
      case "/oauth/token":
        return this.backChannel(request, "token") ?? this.state.token(request.form, request);
      case "/oauth/revoke":
        return this.backChannel(request, "revoke") ?? this.state.revoke(request.form, request);
    }
    // /logout: the browser's call, never the server's (the farm only
    // builds its URL, which admin.test.ts asserts).
    return new Response(null, { status: 200 });
  }

  /**
   * The token and revoke endpoints' contract (src/oauth.rs token, revoke;
   * src/clients.rs authenticate_client; src/http.rs read_form): the refusal
   * of a request that breaks it, or nothing.
   */
  private backChannel(request: UpstreamRequest, endpoint: "token" | "revoke"): Response | undefined {
    const refuse = (rule: string, answer: Response) => this.hub.refuse(request, `auth service: ${rule}`, answer);
    if (!isForm(request)) {
      return refuse(
        `the body must be application/x-www-form-urlencoded, not ${JSON.stringify(request.headers["content-type"] ?? "")}`,
        authError(415, "invalid_request", "Send application/x-www-form-urlencoded."),
      );
    }
    // The farm is a confidential client: HTTP Basic, the id and secret each
    // form-encoded (RFC 6749 §2.3.1). With no Authorization header the
    // service looks for a public client, finds none, and answers 401
    // without a challenge; a bad one gets the Basic challenge.
    const unauthorized = (rule: string, challenge: boolean) =>
      refuse(
        rule,
        authError(401, "invalid_client", "Client authentication failed.", challenge ? { "WWW-Authenticate": 'Basic realm="auth"' } : {}),
      );
    const header = (request.headers["authorization"] ?? "").trim();
    if (header === "") return unauthorized("a confidential client authenticates with HTTP Basic; there is no Authorization header", false);
    const basic = /^Basic ([A-Za-z0-9+/=]{1,1024})$/.exec(header);
    const pair = basic ? Buffer.from(basic[1]!, "base64").toString("utf8") : "";
    const colon = pair.indexOf(":");
    const formDecode = (part: string) => {
      try {
        return decodeURIComponent(part.replace(/\+/g, " "));
      } catch {
        return undefined;
      }
    };
    const id = colon === -1 ? undefined : formDecode(pair.slice(0, colon));
    const secret = colon === -1 ? undefined : formDecode(pair.slice(colon + 1));
    if (id !== ADMIN_CLIENT_ID || secret !== ADMIN_CLIENT_SECRET) {
      return unauthorized("the Authorization header is not HTTP Basic with the farm's client id and secret", true);
    }
    const form = request.form;
    const named = form.get("client_id");
    if (named !== null && named !== ADMIN_CLIENT_ID) return unauthorized(`the form's client_id ${JSON.stringify(named)} is not the Basic one`, true);
    // Each parameter the service reads must come once.
    const read = endpoint === "revoke" ? ["client_id", "token"] : ["client_id", "grant_type", "code", "redirect_uri", "code_verifier", "refresh_token"];
    const repeated = read.find((name) => form.getAll(name).length > 1);
    if (repeated) return refuse(`${repeated} is repeated`, authError(400, "invalid_request", "A parameter is repeated."));
    const invalid = (rule: string, description: string) => refuse(rule, authError(400, "invalid_request", description));
    if (endpoint === "revoke") {
      return form.get("token") ? undefined : invalid("token is required", "token is required.");
    }
    const grant = form.get("grant_type");
    if (grant === "authorization_code") {
      const code = form.get("code");
      const redirectUri = form.get("redirect_uri");
      const verifier = form.get("code_verifier");
      if (!code || !redirectUri || !verifier) {
        return invalid("the authorization_code grant needs code, redirect_uri and code_verifier", "code, redirect_uri and code_verifier are required.");
      }
      if (!VERIFIER.test(verifier)) return invalid("code_verifier must be 43 to 128 unreserved characters", "code_verifier is malformed.");
      // A code this fake issued: the farm must send the redirect URI it
      // authorized with and the verifier of its challenge. The service
      // answers invalid_grant to either mismatch.
      const entry = this.codes.get(code);
      if (entry && !entry.used) {
        const mismatch =
          redirectUri !== entry.redirectUri
            ? `redirect_uri ${JSON.stringify(redirectUri)} is not the one the code was issued for`
            : createHash("sha256").update(verifier).digest("base64url") !== entry.challenge
              ? "code_verifier does not match the code_challenge (S256)"
              : undefined;
        if (mismatch) {
          // The service marks the code used before it checks anything else.
          entry.used = true;
          return refuse(mismatch, authError(400, "invalid_grant", "The authorization code is invalid, expired or used."));
        }
      }
      return undefined;
    }
    if (grant === "refresh_token") {
      return form.get("refresh_token") ? undefined : invalid("the refresh_token grant needs refresh_token", "refresh_token is required.");
    }
    return refuse(
      `grant_type ${JSON.stringify(grant)} is neither authorization_code nor refresh_token`,
      authError(400, "unsupported_grant_type", "Use authorization_code or refresh_token."),
    );
  }

  /**
   * The authorize endpoint (src/oauth.rs authorize): the client and its
   * registered redirect URI first, answered with an error page; then
   * response_type=code, a state, PKCE with S256, a nonce with the openid
   * scope, and prompt / max_age when given, each answered by sending the
   * error back to the redirect URI. A request that keeps all of them gets a
   * code for the maintainer.
   */
  private authorize(request: UpstreamRequest): Response {
    const params = new URLSearchParams(request.search);
    const single = (name: string): string | null | false => (params.getAll(name).length > 1 ? false : params.get(name));
    const refuse = (rule: string, answer: Response) => this.hub.refuse(request, `auth service: ${rule}`, answer);
    const clientId = single("client_id");
    const redirectUri = single("redirect_uri");
    if (clientId === false || redirectUri === false) {
      return refuse("client_id or redirect_uri is repeated", authorizeErrorPage("A parameter is repeated."));
    }
    if (clientId !== ADMIN_CLIENT_ID) {
      return refuse(`client_id ${JSON.stringify(clientId)} is not a registered client`, authorizeErrorPage("The app that sent you here is not registered."));
    }
    if (redirectUri === null || !this.redirectUris.has(redirectUri)) {
      return refuse(
        `redirect_uri ${JSON.stringify(redirectUri)} is not registered (${[...this.redirectUris].join(", ") || "none"})`,
        authorizeErrorPage("The app sent you here with a return address it hasn't registered."),
      );
    }
    const back = (rule: string, error: string, description: string, state: string | null) => {
      const location = new URL(redirectUri);
      location.searchParams.append("error", error);
      location.searchParams.append("error_description", description);
      if (state !== null) location.searchParams.append("state", state);
      return refuse(rule, new Response(null, { status: 302, headers: { Location: location.toString() } }));
    };
    const sentState = single("state") || null;
    const names = ["response_type", "state", "code_challenge", "code_challenge_method", "scope", "nonce", "prompt", "max_age"];
    const repeated = names.find((name) => single(name) === false);
    if (repeated) return back(`${repeated} is repeated`, "invalid_request", "A parameter is repeated.", sentState);
    const q = Object.fromEntries(names.map((name) => [name, params.get(name)]));
    if (q.response_type !== "code") {
      return back(`response_type must be code, not ${JSON.stringify(q.response_type)}`, "unsupported_response_type", "Only response_type=code is supported.", q.state);
    }
    if (!q.state) return back("state is required", "invalid_request", "state is required.", q.state);
    if (q.state.length > 1024) return back("state is over 1024 characters", "invalid_request", "state is at most 1024 characters.", q.state);
    if (!/^[A-Za-z0-9_-]{43}$/.test(q.code_challenge ?? "") || q.code_challenge_method !== "S256") {
      return back(
        "PKCE is required: a 43-character base64url code_challenge with code_challenge_method=S256",
        "invalid_request",
        "PKCE is required: code_challenge with code_challenge_method=S256.",
        q.state,
      );
    }
    const openid = (q.scope ?? "").split(" ").includes("openid");
    if (openid && !q.nonce) return back("the openid scope needs a nonce", "invalid_request", "nonce is required with the openid scope.", q.state);
    if ((q.nonce ?? "").length > 1024) return back("nonce is over 1024 characters", "invalid_request", "nonce is too long.", q.state);
    if (q.prompt !== null && q.prompt !== "none" && q.prompt !== "login") {
      return back("prompt may be none or login", "invalid_request", "prompt may be none or login.", q.state);
    }
    if (q.max_age !== null && !/^[0-9]{1,9}$/.test(q.max_age)) {
      return back("max_age must be a whole number of seconds", "invalid_request", "max_age must be a whole number of seconds.", q.state);
    }
    const code = `auth-code-${++this.codeSeq}`;
    this.codes.set(code, {
      sub: "admin-sub-1",
      sid: `admin-sid-${this.codeSeq}`,
      username: "maintainer",
      name: "Maintainer",
      state: q.state,
      nonce: q.nonce ?? "",
      challenge: q.code_challenge!,
      redirectUri,
      used: false,
    });
    const redirect = new URL(redirectUri);
    redirect.searchParams.append("code", code);
    redirect.searchParams.append("state", q.state);
    return new Response(null, { status: 302, headers: { Location: redirect.toString() } });
  }

  /** The grants, past the contract (backChannel): a code or refresh token this fake issued gets tokens. */
  private async defaultToken(form: URLSearchParams): Promise<Response> {
    const invalidGrant = () => authError(400, "invalid_grant", "The authorization code is invalid, expired or used.");
    if (form.get("grant_type") === "authorization_code") {
      const entry = this.codes.get(form.get("code") ?? "");
      if (!entry || entry.used) return invalidGrant();
      entry.used = true;
      return jsonResponse(200, this.tokenSet(entry));
    }
    const held = this.refreshTokens.get(form.get("refresh_token") ?? "");
    if (!held) return authError(400, "invalid_grant", "The refresh token is invalid, expired or revoked.");
    // The refresh grant carries the role auth holds now.
    return jsonResponse(200, this.tokenSet({ ...held, role: this.state.role }));
  }

  private tokenSet(entry: { sub: string; sid: string; username: string; name: string; nonce?: string; role?: string }): Record<string, unknown> {
    const role = entry.role ?? this.state.role;
    const refreshToken = `fake-refresh-${++this.refreshSeq}`;
    this.refreshTokens.set(refreshToken, { sub: entry.sub, sid: entry.sid, username: entry.username, name: entry.name });
    const accessToken = this.jwt(
      { alg: "EdDSA", typ: "at+jwt", kid: "k1" },
      {
        iss: AUTH_ISSUER,
        sub: entry.sub,
        aud: ADMIN_CLIENT_ID,
        iat: nowS(),
        exp: nowS() + 600,
        sid: entry.sid,
        username: entry.username,
        name: entry.name,
        role,
      },
    );
    const idToken = this.jwt(
      { alg: "EdDSA", typ: "jwt", kid: "k1" },
      {
        iss: AUTH_ISSUER,
        sub: entry.sub,
        aud: ADMIN_CLIENT_ID,
        iat: nowS(),
        exp: nowS() + 600,
        nonce: entry.nonce ?? "",
        auth_time: nowS() - this.state.authTimeAgeSec,
        amr: this.state.amr,
      },
    );
    return { access_token: accessToken, id_token: idToken, refresh_token: refreshToken, token_type: "Bearer", expires_in: 600 };
  }

  /** Stops accepting connections, the way an unreachable provider looks; `false` brings it back. */
  setUnreachable(unreachable: boolean): void {
    if (unreachable === this.unreachable) return;
    this.unreachable = unreachable;
    if (unreachable) this.server.stop(true);
    else this.server = this.listen(this.port);
  }

  /** The requests for `path`, over the back channel or at the issuer's own host. */
  seen(path: string): UpstreamRequest[] {
    return this.hub.requests.filter(
      (request) => (request.host === AUTH_HOST || request.host === AUTH_PUBLIC_HOST) && request.path === path,
    );
  }

  jwt(header: object, payload: object, key: KeyObject = this.privateKey): string {
    const h = Buffer.from(JSON.stringify(header)).toString("base64url");
    const p = Buffer.from(JSON.stringify(payload)).toString("base64url");
    return `${h}.${p}.${edSign(null, Buffer.from(`${h}.${p}`), key).toString("base64url")}`;
  }

  /** A security event token carrying `events`, e.g. `{ "session.ended": { sid: "…" } }`. */
  event(type: string, fields: Record<string, string | null>): string {
    return this.jwt(
      { alg: "EdDSA", typ: "secevent+jwt", kid: "k1" },
      { iss: AUTH_ISSUER, aud: ADMIN_CLIENT_ID, iat: nowS(), jti: `evt_${crypto.randomUUID()}`, events: { [type]: fields } },
    );
  }

  /** A token signed by a key the provider never published. */
  foreignKeyToken(payload: object, header: object): string {
    return this.jwt(header, payload, generateKeyPairSync("ed25519").privateKey);
  }

  stop(): void {
    this.server.stop(true);
  }
}
