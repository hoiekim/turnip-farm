# The server

The farm's backend in Rust: the HTTP API (`docs/BACKEND_DESIGN.md` §7)
against the `hoie-database` schema defined declaratively in
`src/schema.rs` (`hoie-database-client` 0.2.0; 16 live tables plus the v1
`label_taxonomy` seed). The modules are listed in `src/lib.rs`;
`src/bin/healthcheck.rs` is the image's `HEALTHCHECK` (`Dockerfile`).

Build, lint, migrate and test with the pinned toolchain (`rust-toolchain.toml`):

```sh
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --bin turnip-farm-server   # target/debug/turnip-farm-server
DATABASE_URL=database://turnip:turnip@127.0.0.1:5454 \
  cargo run --bin turnip-farm-server -- migrate
```

To run the database-backed Rust unit tests (`db.rs`, `clips.rs`
concurrency, `worker.rs` ingest), start a local `hoie/database:0.2.0`
server, create the `turnip` database, migrate it, and point
`TEST_DATABASE_URL` at it (defaults to
`database://turnip:turnip@127.0.0.1:5454` when unset; those tests skip if
no database is reachable, and CI fails if any skip):

```sh
docker run -d --name turnip-db -p 127.0.0.1:5454:5454 \
  -e DATABASE_ADMIN_PASSWORD=turnip \
  hoie/database:0.2.0
docker exec -e DATABASE_PASSWORD=turnip turnip-db \
  database create --if-not-exists turnip
DATABASE_URL=database://turnip:turnip@127.0.0.1:5454 \
  cargo run --bin turnip-farm-server -- migrate
TEST_DATABASE_URL=database://turnip:turnip@127.0.0.1:5454 cargo test
```

## AppState

Every handler receives the same shared state:

```rust
pub struct AppState {
    pub config: Arc<Config>,          // validated env (config.rs)
    pub pool: DbPool,                 // hoie-database-client lazy pool; no migrations on run()
    pub http_client: reqwest::Client, // rustls, system proxy (HTTPS_PROXY)
    pub admin_http_client: reqwest::Client, // 30 s total deadline, never follows redirects
    pub limits: RateLimits,           // the four token buckets
    pub jwks_cache: RwLock<JwksCache>, // Apple identity-token JWKS, replaced wholesale on refetch
    pub notification_jwks_cache: RwLock<JwksCache>, // Apple notification JWKS (separate)
    pub google_jwks_cache: RwLock<JwksCache>, // Google ID-token JWKS (separate)
    pub admin_authenticator: Arc<dyn AdminAuthenticator>, // admin-session lookup
}
```

- `config` is validated once at startup; an invalid config exits 1 with
  `Invalid configuration:\n  - ...` listing every problem.
- `pool` is created lazily via `Client::lazy` (`db::create_pool`): building
  it opens no connections, so a server with an unreachable database still
  starts and answers `/healthz`. `server::run()` never runs migrations —
  the conformance harness runs `turnip-farm-server migrate` before
  starting, and production runs `turnip-farm-server migrate --wait` in the
  image's start command (`Dockerfile`; `--wait` retries connection for up
  to 60 s and acquires the `"turnip-farm.migrate"` advisory lock). Unless
  overridden in `DATABASE_URL`'s query string, `db::parse_config` defaults
  the pool size to 20 (`DEFAULT_POOL_SIZE`, `?pool=`), the TCP connect
  timeout to 10 s (`DB_CONNECT_TIMEOUT`, `?connect_timeout=`), and the
  client name to `"turnip-farm"` (`?name=`). Without the connect timeout a
  blackholed database hangs each checkout for the OS TCP timeout, and the
  startup retention run happens before the socket binds.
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
  tighter per-request 10 s timeout (`APPLE_TIMEOUT` in `auth/apple.rs`),
  and so does Google's JWKS fetch (`GOOGLE_TIMEOUT` in `auth/google.rs`).
- `admin_http_client` is the admin auth-service client: 10 s to connect
  plus a 30 s total deadline (`HTTP_REQUEST_TIMEOUT` in `server.rs`) —
  not the same timeouts as `http_client`, which bounds idle reads and
  imposes no total deadline — and it never follows redirects, so a 3xx
  from the auth service is answered as-is instead of followed to wherever
  it points.
  Only the admin client differs; Apple and R2 keep reqwest's default
  redirect policy.
- `jwks_cache` holds the Apple identity-token JWKS only (fetched on
  first use; a refetch replaces the key set wholesale, never merging by
  `kid`). Apple server-to-server notifications use the separate
  `notification_jwks_cache`, and Google ID tokens `google_jwks_cache` —
  one cache per verifier, all three filled by `auth/jwks.rs`. The admin auth
  service never uses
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
  `read_json_body(&mut request, body_cap_for(&method, &path)).await`:
  over the route's cap is a 422 with `details.maxBytes`; anything that is
  not a JSON object is a 422 "body must be a JSON object".
- Handlers never return an error — convert failures to responses with
  `ApiError::into_response`, so an unexpected failure is a 500, never a
  dropped connection.

## Rate limits

The pre-route per-IP limits run in the server, before routing (and
before any session lookup for the admin bucket):

- `POST /api/auth/apple`, `POST /api/auth/google`,
  `POST /api/auth/apple/notifications` and `POST /api/account/forget` —
  the `ip` bucket, 10/min per IP.
- `GET /api/taxonomy/current`, `/api/models/current`, `/api/stats`,
  `/api/auth/web` — the `public_ip` bucket, 30/min per IP.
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

The largest route cap (1 MiB) is the global cap: the server reads every
request body with it first, so a body over 1 MiB never reaches the
handler and answers a bare 413 — empty body, `connection: close`, no farm
error shape (conformance/README.md, "Pinned behaviours"). Exactly 1 MiB reaches the
handler. Within the handler, `read_json_body` enforces the route's own
cap: 1 MiB on `POST /api/clips` and `POST /api/quarantine`, 128 KiB on
`POST /api/models*`, 64 KiB everywhere else — over it is a 422
`VALIDATION_ERROR` with `details.maxBytes`.

## Static files

`GET` for a non-API, non-auth path serves the built client from
`CLIENT_DIR`, with an SPA fallback to `index.html` when built, else 404. `/api/*` and `/auth/*` never fall through to the client.
No `Cache-Control` or `ETag` is set.

Pinned behaviour (conformance/README.md): `..` and `%2e%2e` segments in
the request target are normalized before the handler sees them, so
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

The fresh-compressor-per-block choice is load-bearing for byte identity
with the canonical fixtures in `tests/fixtures/` (made with a new zlib
context per block, and now the spec for the canonical bytes: never
regenerate them from this code), and only the `zlib-ng` flate2 backend
at the default level 6 matches them — miniz_oxide and stock zlib produce
different bytes. That is why `Cargo.toml` pins `flate2` with
`features = ["zlib-ng"]`; do not switch backends. A future zlib-ng
version drift fails the byte-exact unit tests in `tkp1.rs` first — the
conformance suite itself only requires the framing properties plus
decoded-content equality.

## Implementation notes

- **R2:** `presign_put` / `presign_get` use 900 s; the 60 s expiry
  applies only to the `get_stream` / `delete_object` paths.
  `content-length` is not added to the signed headers on PUT; reqwest
  sets it from the sized body. `BlobUpload` has no `size` field — the
  body is a `Vec<u8>`, so `size == body.len()` by construction.
  `canonicalize_staged` streams internally (one frame at a time, 64 KiB
  deflate blocks, byte-identical output), and the resampled frame count
  is bounded from the header before any frame is read: an input whose
  canonical plain bytes would exceed 64 MiB is rejected while the encoded
  bytes are still small. A 200,000-frame ingest still exceeds the 64 MiB
  budget (about 90–105 MiB measured), because the staged bytes (27 MB)
  and the canonical gzip (27 MB) are both held whole — see
  `docs/BACKEND_DESIGN.md` item 30. The worker reads the staged object
  once per ingest. Clock injection is a `fn() -> DateTime<Utc>`
  (`with_clock`); production uses `Utc::now`.
- **Auth:** each JWKS cache serves one verifier (Apple identity tokens,
  Apple notifications, Google ID tokens; `auth/jwks.rs`) and a refetch
  replaces the key set wholesale (never merging by `kid`); the admin
  auth service keeps its own JWKS in its per-process registry and never
  uses this cache. A fetch failure on a fresh process is 500, a refetch
  that still doesn't know the `kid` is 401. The Apple client secret is
  minted per call (ES256, `exp` = `iat` + 300 s). Error mapping:
  exchange `invalid_grant` → 401, other 4xx → 500,
  5xx/unreachable/timeout → 503. Google sign-in calls nothing but
  Google's JWKS: unreachable, timeout or 5xx → 503 `GOOGLE_UNAVAILABLE`,
  any other unusable answer → 500; its `users.id` is a keyed hash of
  Google's `sub` (`google::user_id`). Sessions: 90-day expiry, sliding at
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
  `js_trim` (`contrib/validate.rs`), JavaScript's `trim` whitespace set,
  not Rust's `str::trim`.
- **Pipeline:** pose streaming buffers, then sends — the body type
  cannot carry a stream error, so the capped R2 stream (≤64 MiB,
  admin-only) is collected first and sent as a single chunk. Model
  publish consumes every staged page for the version inside the same
  transaction as the `models` insert. `hoie-database-client`
  binds typed `Value`s directly (`Json`, `Timestamp`, `Uuid`, `Int` as
  `i64`, `Float` as `f64`, `List<Text>`); timestamp formatting uses
  `db::format_timestamp_us` (microsecond UTC for export cursors) and
  `db::format_timestamp_ms` (millisecond UTC for API responses), and
  calendar-month retention cutoffs use `db::sub_calendar_months`.

## Environment

The variables in `.env.example` and `docs/DEPLOYMENT.md` §2, including
the two background-job intervals, plus `CLIENT_DIR` (the built client's
directory). The interval cap: `INGEST_POLL_INTERVAL_MS` and
`RETENTION_INTERVAL_MS` above 2147483647 fall back to their defaults
(30000 / 3600000), as `docs/DEPLOYMENT.md` §2 documents.
