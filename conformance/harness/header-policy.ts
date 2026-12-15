/**
 * The server's response-header policy, and the check the test client runs on
 * every answer it receives (harness/client.ts): an answer that breaks the
 * policy fails the test that made the request.
 *
 * The policy is read off the server code, not off what the server answers
 * today: each rule names the code that sets the header. Every header in
 * MANAGED is checked both ways, on every answer: present with the value a
 * rule gives where one applies, absent everywhere else. Any other header
 * fails the check unless it is one of the TRANSPORT headers hyper adds on its
 * own, so a header the server starts sending fails too. So a change to this
 * table is a change to the server's header contract, made on purpose and
 * reviewed as one (docs/agents/turnip-farm-reviewer.md).
 *
 * The server sets no security headers of its own (no HSTS, CSP or frame
 * options): TLS terminates at Caddy in front of it (docs/DEPLOYMENT.md §6),
 * and `Strict-Transport-Security` is managed here so that adding one is a
 * deliberate policy change too. The one such header it sends is
 * `X-Content-Type-Options: nosniff`, on the admin pose download.
 *
 * Where the server falls short of its own documented contract, the gap is an
 * entry in SERVER_GAPS, with the code and the document it departs from:
 * the suite passes on today's server, and the gap stays visible here.
 */
import fs from "node:fs";
import path from "node:path";
import { CLIENT_DIR } from "./config";

/** One answer, as the client received it. */
export interface Answer {
  method: string;
  /** The request path, without the query. */
  path: string;
  status: number;
  headers: Headers;
  text: string;
  json: unknown;
  setCookies: string[];
}

/**
 * Headers outside the policy that any answer may carry: the ones hyper adds
 * to an HTTP/1.1 answer on its own (`date`, framing and connection
 * management). The server sets none of these itself. Any header that is in
 * neither this list nor MANAGED fails the check, so a header the server
 * starts sending (CORS, `Vary`, framing options, …) needs a rule first.
 */
export const TRANSPORT = ["date", "content-length", "transfer-encoding", "connection", "keep-alive", "server"] as const;

/** The headers this policy owns: each is checked both ways on every answer. */
export const MANAGED = [
  "content-type",
  "cache-control",
  "etag",
  "www-authenticate",
  "retry-after",
  "location",
  "set-cookie",
  "x-content-type-options",
  "strict-transport-security",
] as const;
export type Managed = (typeof MANAGED)[number];

/** What one header must be: an exact value, a pattern, or a check of the value. */
type Want = string | RegExp | ((value: string) => boolean);

/** One cookie a redirect must set: `name=value; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=<maxAge>`. */
interface CookieWant {
  name: string;
  /** `true`: a non-empty value (a new token); `false`: empty (a deletion). */
  value: boolean;
  maxAge: number;
}

type HeaderWants = Partial<Record<Exclude<Managed, "set-cookie">, Want>>;

interface Expected {
  /** Each expected header, with the rule that wants it (for the failure message). */
  headers: Partial<Record<Exclude<Managed, "set-cookie">, { want: Want; why: string }>>;
  cookies: CookieWant[];
}

const JSON_TYPE = "application/json;charset=utf-8";
const NO_STORE = "no-store";

// src/server/src/auth/admin.rs and auth/auth_client.rs.
const ADMIN_COOKIE = "__Host-turnip-admin";
const LOGIN_COOKIE = "__Host-login";
const ADMIN_SESSION_TTL_S = 12 * 60 * 60;
const LOGIN_TTL_S = 300;

/** `content_type_for` in src/server/src/static_files.rs, by extension. */
const STATIC_TYPES: Record<string, string> = {
  html: "text/html;charset=utf-8",
  js: "text/javascript;charset=utf-8",
  mjs: "text/javascript;charset=utf-8",
  css: "text/css;charset=utf-8",
  json: "application/json",
  map: "application/json",
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  gif: "image/gif",
  svg: "image/svg+xml",
  ico: "image/x-icon",
  webp: "image/webp",
  avif: "image/avif",
  woff: "font/woff",
  woff2: "font/woff2",
  ttf: "font/ttf",
  otf: "font/otf",
  txt: "text/plain;charset=utf-8",
  xml: "application/xml",
};

let spaShell: string | undefined;
/** The built client's index.html: what the SPA fallback serves for an unknown path. */
const shell = (): string => (spaShell ??= fs.readFileSync(path.join(CLIENT_DIR, "index.html"), "utf8"));

const isApiPath = (p: string): boolean => /^\/(api|auth)(\/|$)/.test(p);
const isAdminApi = (p: string): boolean => p.startsWith("/api/admin/");

/**
 * The kind of answer, which fixes its body headers. Exactly one applies, in
 * this order.
 */
const KINDS: { kind: string; source: string; applies: (a: Answer) => boolean; headers: (a: Answer) => HeaderWants }[] = [
  {
    // A body over 1 MiB (by Content-Length, before routing, or read past the
    // cap in a 1 MiB route) or one that never arrives: no body, no farm
    // error shape, `connection: close`.
    kind: "bare 413/408",
    source: "src/server/src/server.rs too_large_response, body_timeout_response",
    applies: (a) => (a.status === 413 || a.status === 408) && a.text === "",
    headers: () => ({}),
  },
  {
    // The admin sign-in's redirects; cookies are checked below.
    kind: "redirect",
    source: "src/server/src/auth/admin.rs redirect_response",
    applies: (a) => a.status === 302 || a.status === 303,
    headers: () => ({ location: (v) => v.length > 0, "cache-control": NO_STORE }),
  },
  {
    // 204s (consent, sign-out, account and source deletion, purge, auth
    // events), the 202s of label candidates and synonyms, and the 200 of
    // an accepted Apple notification: built on `empty()`, no Content-Type.
    kind: "empty",
    source:
      "src/server/src/contrib/mod.rs empty_response; auth/sessions.rs handle_sign_out; auth/account.rs; " +
      "auth/notifications.rs; auth/admin.rs handle_auth_events; pipeline/quarantine.rs purge",
    applies: (a) => a.text === "",
    headers: () => ({}),
  },
  {
    // A non-API GET the router does not match: a file of the built client,
    // or the SPA shell for any other path.
    kind: "static file",
    source: "src/server/src/server.rs dispatch; static_files.rs file_response, content_type_for",
    applies: (a) => a.method === "GET" && a.status === 200 && !isApiPath(a.path) && a.path !== "/healthz",
    headers: (a) => {
      if (a.text === shell()) return { "content-type": STATIC_TYPES.html };
      const ext = /\.([A-Za-z0-9]+)$/.exec(a.path)?.[1] ?? "";
      return { "content-type": STATIC_TYPES[ext] ?? "application/octet-stream" };
    },
  },
  {
    // The pose download: the blob's bytes, never sniffed, never cached.
    kind: "admin pose download",
    source: "src/server/src/pipeline/admin.rs handle_get_admin_source_pose",
    applies: (a) => a.method === "GET" && a.status === 200 && /^\/api\/admin\/sources\/[^/]+\/pose$/.test(a.path),
    headers: () => ({ "content-type": "application/gzip", "cache-control": NO_STORE, "x-content-type-options": "nosniff" }),
  },
  {
    // Every other answer: a route's JSON, the farm error shape, the 404
    // fallback, a rate limit's 429, a caught panic's 500.
    kind: "JSON",
    source: "src/server/src/errors.rs json_response; pipeline/mod.rs json_response_headers; contrib/labels.rs export",
    applies: () => true,
    headers: () => ({ "content-type": JSON_TYPE }),
  },
];

/** Headers that come with a route or a status, on top of the kind's. */
const RULES: { rule: string; source: string; applies: (a: Answer) => boolean; headers: (a: Answer) => HeaderWants }[] = [
  {
    rule: "a 429 says when to retry",
    source: "src/server/src/errors.rs ApiError::into_response (RATE_LIMITED only)",
    applies: (a) => a.status === 429,
    headers: () => ({ "retry-after": /^\d+$/ }),
  },
  {
    // RFC 9110 §15.5.2: a 401 carries a challenge. The bearer-token routes
    // send `Bearer`; see SERVER_GAPS for the two that send none.
    rule: "a 401 challenges for a bearer token",
    source: "src/server/src/contrib/mod.rs unauthenticated; auth/sessions.rs unauthenticated; pipeline/pipeline.rs (pipeline key)",
    applies: (a) => a.status === 401 && a.path.startsWith("/api/"),
    headers: () => ({ "www-authenticate": "Bearer" }),
  },
  {
    rule: "the taxonomy is cached an hour, tagged with its version",
    source: "src/server/src/pipeline/taxonomy.rs handle_get_taxonomy_current",
    applies: (a) => a.method === "GET" && a.path === "/api/taxonomy/current" && a.status === 200,
    headers: (a) => {
      const version = (a.json as { taxonomy_version?: unknown } | undefined)?.taxonomy_version;
      // Over no rows the version is null and the ETag "-Infinity".
      return { "cache-control": "max-age=3600", etag: `"${version ?? "-Infinity"}"` };
    },
  },
  {
    rule: "the model manifest is cached five minutes, tagged with its version",
    source: "src/server/src/pipeline/models.rs handle_get_models_current",
    applies: (a) => a.method === "GET" && a.path === "/api/models/current" && a.status === 200,
    headers: (a) => ({ "cache-control": "max-age=300", etag: `"${(a.json as { version?: unknown } | undefined)?.version}"` }),
  },
  {
    rule: "the web sign-in client IDs are cached five minutes, with no ETag",
    source: "src/server/src/auth/forget.rs handle_web_config",
    applies: (a) => a.method === "GET" && a.path === "/api/auth/web" && a.status === 200,
    headers: () => ({ "cache-control": "max-age=300" }),
  },
  {
    rule: "the stats are cached a minute, with no ETag",
    source: "src/server/src/pipeline/stats.rs handle_get_stats",
    applies: (a) => a.method === "GET" && a.path === "/api/stats" && a.status === 200,
    headers: () => ({ "cache-control": "max-age=60" }),
  },
  {
    // BACKEND_DESIGN.md §7.1 "Admin": admin responses are no-store. See
    // SERVER_GAPS for the answers that carry none.
    rule: "admin answers are never stored",
    source: "src/server/src/pipeline/mod.rs NO_STORE; auth/admin.rs admin_auth_error_response, handle_admin_session",
    applies: (a) => isAdminApi(a.path),
    headers: () => ({ "cache-control": NO_STORE }),
  },
];

/**
 * Where the server departs from its own contract. Each entry drops the
 * headers it names from what the rules above expect, for the answers it
 * matches, so the suite passes; fixing the server means deleting the entry.
 */
const SERVER_GAPS: { gap: string; source: string; applies: (a: Answer) => boolean; drop: Managed[] }[] = [
  {
    // RFC 9110 §15.5.2 requires a WWW-Authenticate challenge on every 401.
    // The admin routes answer their 401 (`Sign in at /auth/login`) with
    // Cache-Control: no-store and no challenge.
    gap: "the admin 401 carries no WWW-Authenticate challenge",
    source: "src/server/src/auth/admin.rs admin_auth_error_response; pipeline/admin.rs DbAdminAuthenticator::unauthenticated",
    applies: (a) => a.status === 401 && isAdminApi(a.path),
    drop: ["www-authenticate"],
  },
  {
    // The same RFC rule: a forged or malformed Apple notification payload is
    // a 401 built from ApiError, with no challenge.
    gap: "the Apple notifications 401 carries no WWW-Authenticate challenge",
    source: "src/server/src/auth/notifications.rs handle_apple_notifications",
    applies: (a) => a.status === 401 && a.method === "POST" && a.path === "/api/auth/apple/notifications",
    drop: ["www-authenticate"],
  },
  {
    // BACKEND_DESIGN.md §7.1 "Admin" and pipeline/mod.rs say every admin
    // response is no-store; the server adds it only to successes and to the
    // 401. Its 403 (wrong Origin), 404 (admin sign-in off, unknown id), 422,
    // 429 (the pre-route bucket) and 503 (auth unreachable) carry none.
    gap: "admin answers other than 200 and 401 carry no Cache-Control: no-store",
    source: "src/server/src/auth/admin.rs require_admin_session (403/404/503); server.rs rate_limit_response (429); pipeline/admin.rs (422)",
    applies: (a) => isAdminApi(a.path) && a.status !== 200 && a.status !== 401,
    drop: ["cache-control"],
  },
];

/** The cookies a redirect must set, by route and destination. */
const redirectCookies = (a: Answer): CookieWant[] => {
  const location = a.headers.get("location") ?? "";
  // src/server/src/auth/admin.rs handle_admin_login: the redirect to auth
  // carries the login cookie; the local fallback (/admin?signin=unavailable)
  // carries none.
  if (a.method === "GET" && a.path === "/auth/login") {
    return location.startsWith("/") ? [] : [{ name: LOGIN_COOKIE, value: true, maxAge: LOGIN_TTL_S }];
  }
  // handle_admin_callback: success clears the login cookie and sets the
  // session; a failure (/admin?signin=<reason>) sets nothing.
  if (a.method === "GET" && a.path === "/auth/callback") {
    return location.includes("signin=")
      ? []
      : [
          { name: LOGIN_COOKIE, value: false, maxAge: 0 },
          { name: ADMIN_COOKIE, value: true, maxAge: ADMIN_SESSION_TTL_S },
        ];
  }
  // handle_admin_logout: always clears the session cookie.
  if (a.method === "POST" && a.path === "/auth/logout") return [{ name: ADMIN_COOKIE, value: false, maxAge: 0 }];
  return [];
};

/** What the policy expects of `answer`. */
export const expectedHeaders = (answer: Answer): Expected => {
  const kind = KINDS.find((k) => k.applies(answer))!;
  const headers: Expected["headers"] = {};
  const add = (wants: HeaderWants, why: string) => {
    for (const [name, want] of Object.entries(wants)) headers[name as keyof HeaderWants] = { want, why };
  };
  add(kind.headers(answer), `a ${kind.kind} answer (${kind.source})`);
  for (const rule of RULES) if (rule.applies(answer)) add(rule.headers(answer), `${rule.rule} (${rule.source})`);
  const cookies = kind.kind === "redirect" ? redirectCookies(answer) : [];
  for (const gap of SERVER_GAPS) {
    if (!gap.applies(answer)) continue;
    for (const name of gap.drop) delete headers[name as Exclude<Managed, "set-cookie">];
  }
  return { headers, cookies };
};

const matches = (want: Want, value: string): boolean =>
  typeof want === "string" ? value === want : want instanceof RegExp ? want.test(value) : want(value);

/** `__Host-<name>=<value>; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=<n>`: auth/admin.rs session_cookie, auth/auth_client.rs. */
const COOKIE = /^(__Host-[A-Za-z0-9-]+)=([^;]*); Path=\/; Secure; HttpOnly; SameSite=Lax; Max-Age=(\d+)$/;

/** The ways `answer` breaks the policy; empty when it keeps it. */
export const headerPolicyProblems = (answer: Answer): string[] => {
  const { headers, cookies } = expectedHeaders(answer);
  const problems: string[] = [];
  const known = new Set<string>([...MANAGED, ...TRANSPORT]);
  for (const [name, value] of answer.headers) {
    if (!known.has(name)) problems.push(`${name} is not in the header policy, got ${JSON.stringify(value)}: add a rule for it first`);
  }
  for (const name of MANAGED) {
    if (name === "set-cookie") continue;
    const expected = headers[name];
    const value = answer.headers.get(name);
    if (expected === undefined) {
      if (value !== null) problems.push(`${name} must be absent, got ${JSON.stringify(value)}`);
    } else if (value === null) {
      problems.push(`${name} is missing: ${expected.why}`);
    } else if (!matches(expected.want, value)) {
      problems.push(`${name} is ${JSON.stringify(value)}, want ${String(expected.want)}: ${expected.why}`);
    }
  }
  const got = answer.setCookies.map((cookie) => COOKIE.exec(cookie));
  for (const [i, cookie] of answer.setCookies.entries()) {
    if (!got[i]) problems.push(`set-cookie ${JSON.stringify(cookie)} lacks the __Host- name or Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age`);
  }
  const parsed = got.filter((m): m is RegExpExecArray => m !== null).map(([, name, value, maxAge]) => ({ name, value, maxAge: Number(maxAge) }));
  for (const want of cookies) {
    const found = parsed.find((c) => c.name === want.name);
    if (!found) problems.push(`set-cookie for ${want.name} is missing`);
    else if ((found.value !== "") !== want.value || found.maxAge !== want.maxAge) {
      problems.push(
        `set-cookie for ${want.name} is ${found.value === "" ? "empty" : "a value"} with Max-Age=${found.maxAge} ` +
          `(want ${want.value ? "a value" : "empty"} with Max-Age=${want.maxAge})`,
      );
    }
  }
  for (const extra of parsed.filter((c) => !cookies.some((w) => w.name === c.name))) {
    problems.push(`set-cookie for ${extra.name} must not be sent here`);
  }
  return problems;
};

/** Answers that broke the policy and have not failed a test yet. */
const violations: string[] = [];

/**
 * Checks `answer` and, when it breaks the policy, records it and throws. The
 * throw fails the test at the request; the record fails it in preload.ts's
 * afterEach even if the test swallowed the rejection (a `.then(ok, err)` over
 * concurrent requests).
 */
export const enforceHeaderPolicy = (answer: Answer): void => {
  const problems = headerPolicyProblems(answer);
  if (problems.length === 0) return;
  const message =
    `${answer.method} ${answer.path} answered ${answer.status} against the header policy (harness/header-policy.ts):\n` +
    problems.map((problem) => `  - ${problem}`).join("\n");
  violations.push(message);
  throw new Error(message);
};

/**
 * The same check for an answer a test reads with raw `fetch` (a body it
 * streams itself): `body` is a stand-in for the body's text, which decides
 * only whether the answer counts as empty.
 */
export const enforceHeaderPolicyOnResponse = (method: string, path: string, response: Response, body: string): void =>
  enforceHeaderPolicy({
    method,
    path,
    status: response.status,
    headers: response.headers,
    text: body,
    json: undefined,
    setCookies: response.headers.getSetCookie(),
  });

/** The recorded violations, forgotten as they are returned. */
export const takeHeaderPolicyViolations = (): string[] => violations.splice(0);
