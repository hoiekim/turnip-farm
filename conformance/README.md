# Conformance suite

The tests for the farm's HTTP API, run against the server (`src/server`,
built to `target/debug/turnip-farm-server`). The tests drive a real server
process over HTTP against a real PostgreSQL database, with every outside
service (Apple, R2, the admin auth service) replaced by a fake. The server
has no test-only code: it is started the way production starts it.

```bash
bun run test:conformance                 # builds the server and the client, runs the suite, compares with the fixtures
bun conformance/run.ts tests/sources.test.ts --tz America/Los_Angeles
bun run test:conformance:update          # the same, then rewrites the fixtures from this run (see "Fixtures")
bun conformance/run.ts tests/sources.test.ts --update-fixtures   # rewrites only that file's fixture
bun conformance/compare.ts               # compares the last run's transcripts again, without running
cd conformance && bun test --timeout 30000 tests/sources.test.ts   # one file, directly, against an existing build (no comparison)
```

It needs a PostgreSQL the run may create databases in (default
`postgres:postgres@127.0.0.1:5432`; override with `CONFORMANCE_PG_HOST`,
`_PORT`, `_USER`, `_PASSWORD`), with `max_connections` of a few hundred
since each started server keeps a pool, and the `openssl` command.
`CONFORMANCE_VERBOSE=1` echoes each server's log, and
`CONFORMANCE_SERVER_BIN` runs a server binary other than the debug build
(`run.ts --release` builds and runs the release one). `run.ts --no-compare`
skips the fixture comparison; any `bun test` argument other than test files
(a name pattern, a directory) skips it too, since the run may then leave
tests out.

## How it works

- **`harness/stack.ts`** — `startStack(options)` makes an empty database,
  runs `dbmate migrate` against it, starts the fakes, and starts the server
  on a free port. It returns
  a `Stack`: clients (`stack.anonymous()`, `stack.pipeline()`), the database
  (`stack.db`), the fakes (`stack.upstream`), the server's log (`stack.logs`,
  `stack.waitForLog`, `stack.logCount`), and `stack.restart()` (re-runs
  startup retention, resets in-memory rate limits). A file starts one stack
  in `beforeAll` and stops it in `afterAll`; a file that needs other settings
  (admin sign-in on, the ingest poller on) starts its own with `admin` /
  `ingestIntervalMs` / `beforeStart` / `env`. Static serving needs the
  built client (`bun run build-client`, done by `run.ts`).
- **`harness/upstreams/hub.ts`** — the server calls its upstreams at fixed
  `https://` hosts. Each server is started with `HTTPS_PROXY` pointing at a
  local proxy that hands every connection to one TLS server holding a
  throwaway certificate the server is told to trust (`harness/certs.ts`). Fakes
  register handlers per host with `hub.on(host, handler)`; every call is
  logged in `hub.requests` (`hub.seen(host, pathPrefix?)`). It also holds
  the contract violations the fakes record (see "The fakes check every
  request").
- **`harness/upstreams/apple.ts`** (`FakeApple`) — Sign in with Apple:
  RS256 JWKS (`kid k1`, `addKey()` for rotation), single-use codes, identity
  tokens (the farm must never store the `email` / `is_private_email`
  claims), notification payloads, and Apple's contract on every token and
  revoke call. `state.token` / `state.revoke` are replaceable handlers,
  asked only once a request keeps the contract.
- **`harness/upstreams/r2.ts`** (`FakeR2`) — one shared in-memory store,
  served two ways: the virtual host the presigned URLs use and the path host
  the ingest store's header-signed requests use (S3's contract, SigV4
  included, checked on both).
  A plain-HTTP local endpoint (`localOrigin`, `localUrl()`) lets tests PUT
  and GET through presigned URLs. Hooks: `failNext(operation, status)`
  (one-shot), `lieAboutLength(key, declaredBytes)` (streams that many zero
  bytes with no Content-Length — see "Pinned behaviours"),
  `gateGet(key)` (holds GETs until released).
- **`harness/upstreams/auth.ts`** (`FakeAuth`) — the admin OIDC service:
  Ed25519 JWKS, discovery, authorize (code bound to `state` / `nonce` /
  PKCE), token (Basic auth, authorization-code and refresh-token grants),
  revocation, end-session, and security-event tokens (`event(type,
  fields)`), with the real service's contract on every endpoint. `state`
  replaces role, `amr`, `auth_time` age, and the token/revoke handlers;
  `setUnreachable(bool)` stops the listener.
- **`harness/client.ts`** — an HTTP client that keeps cookies like a browser
  tab and never follows redirects. Paths are under `/api` unless written
  with a leading `//`. It carries a bearer token as well as cookies
  (`withBearer()`, `fresh()` clears both). It checks every answer against
  the header policy (below) and throws on one that breaks it.
- **`harness/header-policy.ts`** — the server's response-header policy (see
  "The header policy").
- **`harness/postgres.ts`** — `stack.db.query/one/insert/rows` on the
  server's own database: seed what no endpoint creates, assert what a
  request stored. BIGINT columns come back as strings, TIMESTAMPTZ as
  `Date`.
- **`harness/transcript.ts` and `compare.ts`** — every exchange, and every
  upstream call, is recorded per test file into `conformance/.transcripts/`
  (git-ignored). After the tests, `compare.ts` normalizes each transcript
  and diffs it with the file's fixture in `fixtures/transcripts/` (see
  "Fixtures"). The test code being the same, any difference is a
  difference in what the server answered, including in fields no
  assertion looked at.
- **`harness/tkp1.ts`** — TKP1 fixtures, reimplemented from
  `docs/POSE_FORMAT.md` (not imported from `src/`): `encodeStagedTkp1`
  (gzip), `decodeTkp1`, `makeFrame`,
  `GAP_FRAME`, `sha256Hex`. The canonical gzip is the farm's own blocked
  framing, so fixtures are staged blobs, never canonical ones.
- **`harness/apple.ts`, `harness/admin.ts`, `harness/seed/*`** — the
  sign-in driver (`signIn`, `consented`, `videoId`, `sourceKey`,
  `nextAddress`), the admin login driver (`adminLogin`,
  `seedAdminSession`, `postAuthEvent`), and direct-DB seeders
  (`seedSession`, `seedSource`, `seedClip`, `seedModel`,
  `seedQuarantine`, `candidateHash`).

## Writing tests

A test file covers one group of endpoints, **every branch of each**: read the
route and the functions it calls, and write a case for every `return`, every
thrown error, and every condition that changes what is stored. The stored
result is read back through `stack.db`, not only the response; what the server
asked its upstreams is asserted through `stack.upstream.<fake>.seen()`.
Assert whole response bodies with `toEqual`, building the expected value from
what the test created; match generated values by shape
(`expect.stringMatching`, `expect.any(String)`). Do not assume a time zone or
today's date — compute dates from `new Date()` with local-time methods.

- Every `POST /api/consent` and `POST /api/sources` carries
  `"storefront_country": "USA"` unless the test is about the region gate —
  otherwise the region refusal fires before auth and the test fails for the
  wrong reason.
- Sign-in is per-IP rate limited (10/min): `signIn` takes a fresh
  `X-Forwarded-For` address per call unless the test is probing the bucket
  itself. Give requests that touch a rate limit their own address via
  `nextAddress()`; limits are per address and live for the server process.
- Where the order of concurrent requests is racy, assert on the outcome
  (the set of answers, what was stored), not on which request won; say so
  in a comment.
- Mark an exchange whose answer is inherently different per run with
  `noCompare: true` so the transcript comparison skips it; say why in a
  comment. Concurrent requests whose answers do not depend on which lands
  first (the five identical replaces of the concurrent same-label test in
  `clips.test.ts`) are compared.
- Wrap a request whose upstream calls the server starts at once, and which
  reach the upstream in no fixed order, in
  `stack.upstream.hub.unordered(() => …)`: the comparison then compares the
  calls that arrived meanwhile as a set, per host. Use it only where the
  server's own order is racy, and say why in a comment.
- The ingest poller's background calls are timing-dependent, so the
  comparison (`compare.ts`) excludes them and compares the work they
  trigger instead: the empty `GET /<bucket>?list-type=2&…&prefix=staging%2F`
  LISTs (how many ticks fire depends on wall-clock time) and consecutive
  duplicate GETs of the same staged blob (the poller re-attempts a blob
  that failed ingest on every tick until the test deletes it). A LIST with
  a different query, a blob the poller never attempts, and a re-ingest's
  second GET (separated from the first by its PUT + DELETE) are all still
  compared, so a broken poller is still caught.
- Wait for background effects with `stack.waitFor(() => …)` or
  `stack.waitForLog(…)`, never with a fixed sleep. The one exception is the
  single refill wait in `ratelimit.test.ts`, which waits on a token
  refilling (about a second) through `waitFor`, not a sleep.
- A new test file, or new requests in one, need their fixture: run them
  with `--update-fixtures` and review the recorded answers as you would
  the assertions.

## The header policy

`harness/header-policy.ts` holds the headers the server must send, read off
the code that sets them: `Content-Type` by kind of answer (the JSON of
every route and error, a static file's type by extension, none on an empty
answer, a redirect or the bare 413), `Cache-Control` and `ETag` on the
routes that set them, `WWW-Authenticate` on a 401, `Retry-After` on a 429,
`Location` on a redirect, the admin sign-in's cookies (`__Host-` names,
`Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age`) and nothing else that
sets a cookie. Each header it manages is checked on every answer the client
receives, both ways: present with the right value where a rule applies,
absent everywhere else. A violation throws from the client call, and the
global `afterEach` in `harness/preload.ts` fails the test even where it
caught that error.

- **A new header, or a header on a new route**: add the rule to `KINDS`
  (what kind of answer it is) or `RULES` (what a route or status adds),
  naming the server code that sets it. The server sends nothing the policy
  does not name, so a header added without a rule fails the suite.
- **Where the server departs from its own contract** (the design doc or the
  HTTP RFCs): an entry in `SERVER_GAPS`, with the code and the document it
  departs from. Fixing the server means deleting the entry.
- **A test that checks an exception on purpose** passes
  `headerPolicyException: "<why>"` with that one request. Keep these rare.

## The fakes check every request

Each fake checks every request the server sends it the way the real service
does, before any answer a test set: the credentials, the method, the
content type, the parameters the service requires, and what it requires of
their values. A request that breaks a rule gets the real service's error
answer, so the server's handling of it runs as it would in production, and
is recorded on the hub as a contract violation. A violation nobody claimed
fails the test it happened in (the global `afterEach` in
`harness/preload.ts`), or the stack's `stop()` when it came after the
file's last test. A call no fake models (a host or path nobody registered,
a method a fake does not serve) is a violation too.

The rules, each with the service's answer:

- **Apple** (`apple.ts`, from Apple's "Generate and validate tokens",
  "Revoke tokens" and "Creating a client secret"; errors are 400
  `{"error": …}`): token and revoke take
  `application/x-www-form-urlencoded` (`invalid_request`); `client_id` is
  required (`invalid_request`) and is the app's identifier
  (`invalid_client`); `client_secret` is required (`invalid_request`) and
  is an ES256 JWT signed with the registered key, `kid` that key,
  `iss` the team, `aud` `https://appleid.apple.com`, `sub` the
  `client_id`, not expired and living at most six months
  (`invalid_client`). Token: `grant_type` is required
  (`invalid_request`), `authorization_code` needs `code` and
  `refresh_token` needs `refresh_token` (`invalid_request`), any other
  grant is `unsupported_grant_type`. Revoke: `token` is required
  (`invalid_request`); `token_type_hint`, when sent, is `refresh_token`
  or `access_token` (`unsupported_token_type`). The farm's own 5-minute
  secret lifetime is asserted in `auth-apple.test.ts`, not by the fake.
- **The admin auth service** (`auth.ts`, from the auth repository's
  `src/oauth.rs`, `src/clients.rs`, `src/http.rs`; errors are
  `{"error", "error_description"}`): each endpoint takes one method (405)
  and an unknown path is 404. Authorize: a registered `client_id` and the
  `redirect_uri` the farm was started with (a 400 error page otherwise),
  then `response_type=code`, a `state` of at most 1024 characters, a
  43-character `code_challenge` with `code_challenge_method=S256`, a
  `nonce` with the `openid` scope, `prompt` `none` or `login` and a
  whole-number `max_age` when sent (each sent back to the redirect URI as
  `error=…`). Token and revoke: a form body (415), HTTP Basic with the
  farm's client id and secret, form-encoded (401 `invalid_client`, with
  `WWW-Authenticate: Basic realm="auth"` when a header was sent), a form
  `client_id`, when sent, matching it, and no parameter it reads
  repeated. Token: `authorization_code` needs `code`, `redirect_uri` and a
  43–128 character `code_verifier`; for a code the fake issued the
  `redirect_uri` must be the authorized one and the verifier must hash to
  the challenge (`invalid_grant`); `refresh_token` needs
  `refresh_token`; any other grant is `unsupported_grant_type`. Revoke:
  `token` is required.
- **R2** (`r2.ts`, S3's API, which R2 answers with S3's error documents):
  presigned (virtual-host) requests carry every `X-Amz-*` query parameter
  (`AuthorizationQueryParametersError`; none at all is an anonymous
  `AccessDenied`), `AWS4-HMAC-SHA256`, a credential of the bucket's key
  (`InvalidAccessKeyId`) whose scope names the request's date, R2's region
  and `s3`, an `X-Amz-Expires` of 1 to 604800 that has not passed
  (`AccessDenied` "Request has expired"), `host` signed, and the
  signature (`SignatureDoesNotMatch`). Header-signed (path-style) requests
  carry `Authorization` (`AccessDenied` without it), `x-amz-date` within
  15 minutes of now (`RequestTimeTooSkewed`), `x-amz-content-sha256`
  (`InvalidRequest`) equal to the body's SHA-256
  (`XAmzContentSHA256Mismatch`), `host` and every `x-amz-*` header signed
  (`AccessDenied`), and the signature; a PUT carries a `Content-Length`
  that matches the body (`MissingContentLength`, `IncompleteBody`) and a
  matching `x-amz-checksum-sha256` when it sends one (`BadDigest`); the
  bucket is the farm's (`NoSuchBucket`); a list is ListObjectsV2 with a
  whole-number `max-keys`.

The local endpoint the tests upload and download through stands in for the
app, not the server, and checks nothing.

- **A new outbound call, or a new parameter of one**: add the service's
  rule to that fake's contract check, from the service's documentation or
  code, with its real error answer, before the call's first test. A rule
  the fake makes up passes a server that the real service would refuse, or
  the reverse.
- **A test that makes the server break a contract on purpose** claims the
  violation with `stack.upstream.hub.takeViolations(match?)`, which
  returns what it took, and asserts on it.
- **An answer a test sets** (`state.token`, `state.revoke`, `failNext`)
  only runs for a request that kept the contract: it changes what the
  service answers, not what it accepts. A handler a test registers with
  `hub.on` runs before the fake's and checks nothing of its own; give it
  the fake's rules for what it answers.

## Fixtures

`fixtures/transcripts/<test file>.json` holds, for each test file, every
exchange it makes but those marked `noCompare`, in the order the test
sends them: `server <n> <METHOD> <path>` (`n` counts the file's started
servers), the status, the headers other than `date`, `content-length`,
`transfer-encoding`, `connection`, `keep-alive` and `server`, and the
body. It also holds every call the server makes to a faked upstream, per
started server and host, in arrival order: method, path, query, the
`authorization`, `content-type`, `x-amz-date` and `x-amz-content-sha256`
headers, and the body. Request bodies are the test's own input and are not
kept. Every run compares its transcripts with the fixtures; a difference,
a test file with no fixture, or a fixture with no test file fails the run
with a diff naming the request and the field.

The fixtures were recorded from this server and checked against the Bun
server it replaced: the Bun server's answers, normalized the same way, give
the same fixtures except in the concurrent same-label replace test, where
the Bun server answered some of the five replaces 500 and the fixture holds
five 200s. So the fixtures carry the Bun server's behaviour forward, field
by field, including what no test asserts.

**A fixture change is a behaviour change.** Rewrite the fixtures only when
the server's answers change on purpose, with `bun run
test:conformance:update` (the whole suite; it also removes the fixture of
a deleted test file) or `bun conformance/run.ts <test files>
--update-fixtures` (only those files' fixtures). A failing run rewrites
nothing. The fixture diff then goes in the same PR as the change and is
reviewed as an API change: every changed answer is one a client sees.

A fixture must not depend on when or where the run happens, so the
transcripts are normalized first:

- Generated values: UUIDs, ISO timestamps, JWTs, SigV4 dates (`X-Amz-Date`
  and the credential scope, also percent-encoded in presigned URLs),
  base64url/hex runs of 40 characters or more (tokens, SHA-256 digests,
  signatures), Apple codes' and subjects' random parts, epoch milliseconds
  within three days of the exchange.
- Ports on `127.0.0.1` / `localhost`, also percent-encoded in a
  `redirect_uri`.
- Dates: a bare `YYYY-MM-DD` (the stats series) or epoch seconds within
  120 days of the exchange becomes its distance from the exchange's UTC
  day, `<today>`, `<today-3d>`, `<epoch-s:today+1d>`. Further away, a
  bare date is kept and epoch seconds keep their absolute day
  (`<epoch-s:day 20424>`). The day is UTC because the server buckets in
  UTC, so the fixtures hold in every zone (CI runs UTC and
  America/Los_Angeles).
- The built client: a body that is exactly a file of `build/client` becomes
  `<client:index.html>`, and a content-hashed asset name
  `index-<hash>.js`, so a client change does not touch the server's
  fixtures.
- A body that is not text (a gzip blob, which the transcript keeps as its
  first 20,000 characters decoded as UTF-8) becomes a digest of what was
  kept, `<binary sha256:…>`.
- Arrays of objects are sorted (digit runs as numbers), since rows keyed by
  random ids come back in a different order each run; tests assert order
  where it matters.

A run that straddles UTC midnight between seeding a row and reading the
stats can place the row a day off; run it again.

### Pinned behaviours

Where the server does something that looks like a bug, the suite pins what
it does: clients already see it. Each test that pins one says so in a
comment above it, and the fixtures hold the answers. Fixing one means
changing the server, that test and its fixture together.

| Behaviour | Pinned in |
|---|---|
| The server normalizes `..` and `%2e%2e` segments in the request target before the handler sees them, so `/../package.json` answers like `/package.json` (the SPA shell). Encoded-slash (`/..%2f…`) and NUL (`/..%00…`) escapes do reach the handler and answer 404. The escape paths are probed with a raw TCP socket because `fetch` normalizes them first. | `static.test.ts` |
| `Bun.serve`, which the fakes run on, rewrites a stream `Response`'s `Content-Length` to the actual body length, so a fake cannot lie about a blob's length through a header. `FakeR2.lieAboutLength` instead streams the declared number of zero bytes with no Content-Length, and the farm's counted-bytes cap rejects past 64 MiB. The declared-length header-check branch is unit-level only. | `clips.test.ts`, `admin-sources.test.ts` |
| A body over 1 MiB on a 1 MiB route never reaches the handler: the server reads every body under the largest route cap (1 MiB) first, so the answer is a bare 413 — empty body, `connection: close` — not the route's 422 `VALIDATION_ERROR`. The 422 only fires for routes whose cap sits below 1 MiB (sources 64 KiB, models 128 KiB). | `http.test.ts`, `clips.test.ts`, `quarantine.test.ts` |
| On `GET /api/admin/sources/:id/pose` the cap is raised by the response stream, not by `get_stream`: the handler has already answered 200 and the body read fails after at most one chunk past 64 MiB. | `admin-sources.test.ts` |
| The canonical gzip is the farm's own blocked framing (mtime 0, 64 KiB deflate blocks with `Z_SYNC_FLUSH`), not a plain `gzipSync` of the payload — so canonical bytes differ from the staged bytes even for a 10 Hz passthrough. What is identical is the decoded content. The canonical header keeps the source sample rate; the frames are the 10 Hz resample. | `ingest.test.ts` |
| HEAD on a GET route is 404: the farm's router matches the method exactly and does not synthesize a HEAD answer from a GET route. | `http.test.ts` |
| A wrong method on a known path is 404 in the API error shape, never 405. | `http.test.ts`, `health.test.ts` |

## Deviations from the design doc

Two places where the code, not `conformance-design.md`, is authoritative; the
tests assert the code and the PR notes both.

- **Model publish consumes every staged page for the version.**
  The server deletes all `model_training_source_pages` for the version
  on publish, not only the pages whose `sha256` matches the published model
  as §5 says. Pinned in `models.test.ts`.
- **Over-1MiB bodies answer 413, not 422.** The design's "clips body over
  1 MiB → 422" does not hold (see the 413 row above).
  Pinned in `http.test.ts`, `clips.test.ts`, `quarantine.test.ts`.

## Open questions (design §9)

- The TKP1 fixtures are reimplemented from `POSE_FORMAT.md` plus the codec;
  cross-check them once against the farm's `decodeTkp1` in a one-off script,
  not a suite test.
- The untrusted-peer `X-Forwarded-For` branch is untestable over HTTP
  (unit-test only).
