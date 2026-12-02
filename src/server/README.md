# The Rust server

The farm's backend in Rust, serving the same HTTP API, against the same
PostgreSQL schema, as the Bun backend in `src/`. The layout mirrors it
module for module:

| Rust | Bun |
| --- | --- |
| `config.rs` | `src/config.ts` + the interval parsers in `src/index.ts` |
| `errors.rs` | `src/errors.ts` |
| `db.rs` | the pool in `src/index.ts` (`new SQL(config.databaseUrl)`) |
| `ratelimit.rs` | `src/ratelimit.ts` |
| `server.rs` | `src/app.ts` + `src/index.ts` (startup, shutdown) |
| `static_files.rs` | the client serving in `src/app.ts` |
| `bin/healthcheck.rs` | none: the image's `HEALTHCHECK` (`Dockerfile`) runs it |

Build, lint and test with the pinned toolchain (`rust-toolchain.toml`):

```sh
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --bin turnip-farm-server   # target/debug/turnip-farm-server
```

## AppState

Every handler receives the same shared state:

```rust
pub struct AppState {
    pub config: Arc<Config>,          // validated env (config.rs)
    pub pool: DbPool,                 // deadpool-postgres pool; no migrations
    pub http_client: reqwest::Client, // rustls, system proxy (HTTPS_PROXY)
    pub admin_http_client: reqwest::Client, // 30 s total deadline, never follows redirects
    pub limits: RateLimits,           // the four token buckets
    pub jwks_cache: RwLock<JwksCache>, // Apple identity-token JWKS, replaced wholesale on refetch
    pub notification_jwks_cache: RwLock<JwksCache>, // Apple notification JWKS (separate)
    pub admin_authenticator: Arc<dyn AdminAuthenticator>, // admin-session lookup
}
```

- `config` is validated once at startup; an invalid config exits 1 with
  `Invalid configuration:\n  - ...` listing every problem.
- `pool` is created lazily: building it opens no connections, so a server
  with an unreachable database still starts and answers `/healthz`. The
  server never runs migrations — the harness runs `dbmate migrate` before
  starting, and production runs it in the image's start command. A new
  connection may take at most 10 s to establish (`PG_CONNECT_TIMEOUT` in
  `db.rs`; an explicit `connect_timeout` in `DATABASE_URL` wins) — without
  it a blackholed Postgres hangs each checkout for the OS TCP timeout,
  and the startup retention run happens before the socket binds.
- `http_client` is built with the system proxy, so it honours
  `HTTPS_PROXY` (the conformance harness points it at a CONNECT proxy for
  Apple/R2/the auth service), and with the system roots, so it trusts the
  harness CA through `SSL_CERT_FILE`. Outbound calls are bounded: 10 s to
  connect (`HTTP_CONNECT_TIMEOUT` in `server.rs`), and R2 downloads are
  bounded by a 30 s idle-per-read timeout (`HTTP_READ_TIMEOUT`):
  reqwest's `read_timeout` resets after each successful read, so a
  stalled download times out but a slow-but-moving 64 MiB download is
  not cut off. This client imposes no total deadline. R2 uploads do not
  use it: `ReqwestTransport` routes PUTs to a separate client with no
  `read_timeout` — which would cap every upload at 30 s, since it never
  resets while the body is uploading — and a per-request total timeout
  of 30 s plus 1 s per 256 KiB of content-length (`put_timeout_for` in
  `r2/transport.rs`; a 64 MiB blob gets 286 s). Apple's calls carry a
  tighter per-request 10 s timeout (`APPLE_TIMEOUT` in `auth/apple.rs`).
- `admin_http_client` is the admin auth-service client: 10 s to connect
  plus a 30 s total deadline (`HTTP_REQUEST_TIMEOUT` in `server.rs`) —
  not the same timeouts as `http_client`, which bounds idle reads and
  imposes no total deadline — and it never follows redirects — Bun sets
  `redirect: "manual"` (`src/auth/auth-client.ts`), so a 3xx from the auth
  service is answered as-is instead of followed to wherever it points.
  Only the admin client differs; Apple and R2 keep reqwest's default
  redirect policy.
- `jwks_cache` holds the Apple identity-token JWKS only (fetched on
  first use; a refetch replaces the key set wholesale, never merging by
  `kid`). Apple server-to-server notifications use the separate
  `notification_jwks_cache` — one cache per verifier, as Bun creates one
  `createRemoteJWKSet` per verifier. The admin auth service never uses
  this cache: its JWKS lives in its own per-process registry in
  `auth/auth_client.rs`.
- `admin_authenticator` is the admin-session lookup the `/api/admin/*`
  routes use (`AuthAdminAuthenticator`, which delegates to
  `require_admin_session` in `auth::admin`).

## Adding a route

Add an entry to `routes()` in `server.rs`. A handler is an `async fn`
taking `Arc<AppState>` and a `Request`, answering with a `Response<Body>`:

```rust
Route {
    method: Method::POST,
    pattern: &["api", "sources", ":id", "pose"],
    handler: handler(|state, request| async move {
        let id = request.params["id"].clone();
        // ... use state.pool, state.http_client, state.limits ...
        ApiError::new(ErrorCode::NotFound, "Not found").into_response()
    }),
},
```

- The router matches `(method, path)` exactly: a wrong method on a known
  path is 404 in the API error shape (never 405), and HEAD on a GET route
  is 404.
- A pattern segment starting with `:` captures one path segment into
  `request.params`.
- `Request.body` is the still-unread body stream; the server never
  reads it. A handler reads it, after authenticating, with
  `read_json_body(&mut request, body_cap_for(&method, &path)).await`,
  which is `readJsonObject` in `src/contrib/validate.ts`: over the
  route's cap is a 422 with `details.maxBytes`; anything that is not a
  JSON object is a 422 "body must be a JSON object".
- Handlers never return an error — convert failures to responses with
  `ApiError::into_response`, so an unexpected failure is a 500, never a
  dropped connection.

## Rate limits

The pre-route per-IP limits from `startServer` in `src/app.ts` run in the
server, before routing (and before any session lookup for the admin
bucket):

- `POST /api/auth/apple` and `POST /api/auth/apple/notifications` — the
  `ip` bucket, 10/min per IP.
- `GET /api/taxonomy/current`, `/api/models/current`, `/api/stats` — the
  `public_ip` bucket, 30/min per IP.
- Every `/api/admin/*` and `/auth/*` request, any method — the `admin_ip`
  bucket, 60/min per IP.
- `GET /healthz` is in no bucket.

A refused request answers 429 `RATE_LIMITED` with a `Retry-After` header.
The client IP is the socket peer, or X-Forwarded-For walked from the last
entry while the peer is trusted (loopback is always trusted); IPv6 is
keyed per /64 (see `ratelimit::client_address`).

The per-user bucket (`limits.user`, 60/min) is for the route handlers to
take once they know the user.

## Body caps

`Bun.serve`'s `maxRequestBodySize` is the largest route cap (1 MiB), so
the server reads every request body with that global cap first: a body
over 1 MiB never reaches the handler and answers a bare 413 — empty body,
`connection: close`, no farm error shape. Exactly 1 MiB reaches the
handler. Within the handler, `read_json_body` enforces the route's own
cap: 1 MiB on `POST /api/clips` and `POST /api/quarantine`, 128 KiB on
`POST /api/models*`, 64 KiB everywhere else — over it is a 422
`VALIDATION_ERROR` with `details.maxBytes`.

## Static files

`GET` for a non-API, non-auth path serves the built client from
`CLIENT_DIR` (an env var the Rust server reads; the Bun server derives it
from the bundle location), with an SPA fallback to `index.html` when
built, else 404. `/api/*` and `/auth/*` never fall through to the client.
No `Cache-Control` or `ETag` is set.

Pinned Bun behaviour, reproduced here: Bun normalizes `..` and `%2e%2e`
segments in the request target before the handler sees them, so
`/../package.json` answers like `/package.json` (the SPA shell) —
`server::normalize_path` does that normalization. Encoded-slash
(`/..%2f…`) and NUL (`/..%00…`) escapes DO reach the handler and answer
404 — `static_files::serve_client_file` fully percent-decodes the path,
so `%2f` becomes a real slash that can only escape the client directory,
and rejects NUL bytes.

## Startup and shutdown

`server::run()` loads the config, builds the pool and the HTTP client,
listens on `0.0.0.0:$PORT`, and logs `turnip-farm listening on
http://localhost:$PORT`. On SIGTERM it logs `turnip-farm shutting down`,
stops accepting connections, lets in-flight requests finish (hyper's
graceful shutdown closes idle keep-alive connections), closes the pool,
and exits 0.

`server::run()` also runs the retention job once before listening, then
starts the retention loop and the ingest poller (see
`pipeline::retention` and `ingest::worker`). On SIGTERM the retention
timer is cleared and the poller stops before the pool closes.

## Canonical gzip

The canonical pose blob (`ingest::tkp1::canonical_gzip`) is one gzip
member, mtime 0, the payload deflated in 64 KiB blocks: each block is
compressed by a FRESH deflate stream and sync-flushed (`Z_SYNC_FLUSH`),
then a final empty finished block, CRC-32 and size trailer.

The fresh-compressor-per-block choice is load-bearing for byte
identity: Bun's `deflateRawSync` creates a new zlib context per call,
and only the `zlib-ng` flate2 backend at the default level 6 matches
its bytes — miniz_oxide and stock zlib produce different bytes. That is
why `Cargo.toml` pins `flate2` with `features = ["zlib-ng"]`; do not
switch backends. A future zlib-ng version drift fails the byte-exact
unit tests in `tkp1.rs` first — the conformance suite itself only
requires the framing properties plus decoded-content equality.

## Deliberate divergences from Bun

All behaviour-preserving: the answers are the same, the shape differs.

- **R2:** `presign_put` / `presign_get` use 900 s, as `presign.ts`;
  the 60 s expiry applies only to the `get_stream` / `delete_object`
  paths. `content-length` is not added to the signed headers on PUT;
  reqwest sets it from the sized body, so the wire bytes are identical.
  `BlobUpload` has no `size` field — the body is a `Vec<u8>`, so
  `size == body.len()` by construction. `canonicalize_staged` streams
  internally (one frame at a time, 64 KiB deflate blocks, byte-identical
  output), and the resampled frame count is bounded from the header
  before any frame is read: an input whose canonical plain bytes would
  exceed 64 MiB is rejected while the encoded bytes are still small. A
  200,000-frame ingest still exceeds the 64 MiB budget (about 90–105
  MiB measured; Bun measures about 125–170 MiB there), because the
  staged bytes (27 MB) and the canonical gzip (27 MB) are both held
  whole — see `docs/BACKEND_DESIGN.md` item 30. The worker reads the
  staged object once per ingest (Bun reads it twice — once to
  canonicalize for the digest, once for the PUT body), so the transcript
  compare's collapse of consecutive duplicate staged GETs
  (`conformance/compare.ts`) also absorbs that difference. Clock
  injection is a `fn() -> DateTime<Utc>` (`with_clock`); production
  uses `Utc::now`.
- **Auth:** the JWKS cache is Apple identity-token only and a refetch
  replaces the key set wholesale (never merging by `kid`); the admin
  auth service keeps its own JWKS in its per-process registry and never
  uses this cache. A fetch failure on a fresh process is 500, a refetch
  that still doesn't know the `kid` is 401. The Apple client secret is
  minted per call (ES256, `exp` = `iat` + 300 s). Error mapping follows
  `src/auth/apple.ts`: exchange `invalid_grant` → 401, other 4xx → 500,
  5xx/unreachable/timeout → 503. Sessions: 90-day expiry, sliding at
  most once a day, `last_active_at` touched at most hourly. Account
  deletion runs revoke-then-delete in order; revoke 503 aborts with
  nothing deleted.
- **Contrib:** blob verification holds the slot across the whole fetch
  and hash, hashing chunk-by-chunk as the stream arrives (a
  `StreamExt::next()` loop feeding `Sha256`), never holding the blob
  whole, so the 11th concurrent submission still answers 429. Export reads the page into `Vec<Value>` (bounded
  by the 10,000-row page limit) before serializing, and answers
  `Content-Type: application/json;charset=utf-8`. The `since` cursor
  decode accepts padded base64url too. Report `reason` trimming uses
  Rust's Unicode `trim`, the same as JS `trim`.
- **Pipeline:** pose streaming buffers, then sends — the body type
  cannot carry a stream error, so the capped R2 stream (≤64 MiB,
  admin-only) is collected first and sent as a single chunk. Model
  publish consumes every staged page for the version. Model
  descriptors/metrics are stored as jsonb strings (double-encoded
  through `::text::jsonb`), matching what bun:sql stores; quarantine
  metrics use the opposite cast, so null metrics is the jsonb value
  `null`, not SQL NULL. tokio-postgres binding rules: bind JSON as text
  through `::text::jsonb` and timestamps as text through
  `::text::timestamptz`; `INTERVAL '1 day' * $n` takes an `f64`, `LIMIT
  $n` takes an `i64`, and `max(taxonomy_version) + 1` reads as
  `Option<i32>`.

## Environment

All of `src/config.ts`'s variables, plus the two intervals from
`src/index.ts` and `CLIENT_DIR` (Rust only). See `.env.example` and
`conformance-design.md` §4 for the full contract. The timer cap:
`INGEST_POLL_INTERVAL_MS` and `RETENTION_INTERVAL_MS` above 2147483647
fall back to their defaults (30000 / 3600000) instead of firing every
millisecond.
