# turnip-farm

Backend and training dataset for [Turnip](https://github.com/hoiekim/turnip-ios).
The farm collects confirmed trick clips and vocabulary trick names from the
iOS app, stores them against on-device pose keypoint sequences, and serves
that dataset to the training pipeline. It never receives video: what leaves
the device is an opaque video ID, the pose keypoints, and the user's
confirmed labels.

How it fits with the other repos:

- [`turnip-ios`](https://github.com/hoiekim/turnip-ios) captures video, runs
  pose detection on-device, and lets the user confirm clips and trick names.
  On confirm it contributes keypoints and labels to the farm.
- **`turnip-farm`** (this repo) is a Rust API over `hoie-database` (metadata and
  labels) and Cloudflare R2 (pose blobs and model artifacts), with a
  TypeScript web client and maintainer scripts run with Bun.
- [`turnip-ml`](https://github.com/hoiekim/turnip-ml) pulls the labeled
  dataset from the farm each night, trains the trick-detection model, and
  publishes the champion back through the farm. The iOS app downloads it
  over the air.

The design documents are the contract. Read them before changing behavior:

- [`docs/MASTER_PLAN.md`](docs/MASTER_PLAN.md): purpose, privacy boundary,
  and phased rollout across all three repos.
- [`docs/BACKEND_DESIGN.md`](docs/BACKEND_DESIGN.md): database schema, upsert
  semantics, and the full REST API.
- [`docs/POSE_FORMAT.md`](docs/POSE_FORMAT.md): the `TKP1` pose wire and
  storage format.

Deploying is covered by [`docs/DEPLOYMENT.md`](docs/DEPLOYMENT.md), the
production runbook. It is a draft: nothing is deployed yet, and it lays
out the open ops decisions rather than settling them.

## Status

Every BACKEND_DESIGN.md §7.3 endpoint is in place. The service validates
its configuration and serves `GET /healthz`; the `hoie-database` schema (§3) is
defined declaratively in `src/server/src/schema.rs` and applied by
`turnip-farm-server migrate`.

- **Accounts (§7.1):** Sign in with Apple for iOS and Sign in with
  Google for Android (`POST /api/auth/apple`, `POST /api/auth/google`,
  the latter off until `GOOGLE_CLIENT_ID` is set), farm sessions
  (`POST /api/auth/signout`), account deletion (`DELETE /api/account`),
  deletion without the app for the `/forget-me` page (`GET /api/auth/web`,
  `POST /api/account/forget`, §1.2.32), and Apple's server-to-server
  notifications (`POST /api/auth/apple/notifications`).
- **Contributions:** `POST /api/sources`, `GET /api/sources/:id`,
  `GET /api/sources/:id/pose`, `DELETE /api/sources/:id`,
  `POST /api/clips`, and `POST /api/clips/:id/labels`, with source-key
  ownership (§7.2). An ingest worker polls R2 and turns each staged
  upload into the canonical 10 Hz blob (§1.2.10).
- **Training:** the vocabulary (`GET /api/taxonomy/current`), the
  label export (`GET /api/labels/export`), the quarantine flow
  (`POST /api/quarantine` with its release and purge calls), and the
  model registry (`POST /api/models`, `GET /api/models/current`).
- **Moderation:** `POST /api/reports`, and maintainer scripts to resolve
  a source to the account that last wrote it and to block or
  unblock an account (see [Moderation](#moderation)). Blocked accounts
  get `403 ACCOUNT_BLOCKED` everywhere except sign-out and account
  deletion (§1.2.16).
- **Consent and retention (§1.2.17):** `POST /api/consent` records
  agreement to the contribution disclosure, and contribution writes
  require the current version. Attribution is kept until the account
  is deleted. Jobs at startup and hourly delete reports 30 days after
  they are filed, and accounts idle for 24 months.

The server also serves a public website at `/`, built from `src/client`
(Vite + React): `vite build` into `build/client`, the server binary into
`build/server/`.
The site is the marketing home page, the support and privacy pages
(ported from the turnip-ios repo's `site/`), the Android app's privacy
page at `/privacy/android` (ported from the turnip-android repo's
`site/`), the account deletion page
at `/forget-me` (BACKEND_DESIGN.md §1.2.32: the in-app steps, deletion
of the account or of recent contributions after signing in with Apple
or Google, and what is deleted and kept), and the read-only status
page at `/status`, showing service health, the current champion model,
the vocabulary, and community stats (user signups and labeling
contributions over the last 90 days, from the public `GET /api/stats`
endpoint, every count rounded down to a multiple of 5). The status page reads only the public endpoints
above; it never authenticates and never shows the model's presigned R2
URL. The only pages that authenticate are the maintainer's: `/admin`,
the holdout page (BACKEND_DESIGN.md §1.2.28), which browses the ingested
sources, plays a source's pose, and marks or unmarks holdout sources;
and `/admin/synonyms` (§1.2.29), which lists the synonym pairs app users
sent and merges two tricks, as `labels:synonyms` and `labels:merge` do.
Both go through admin endpoints that need a sign-in through the auth
service (`hoiekim/auth`) with the `admin` role and a second factor; they
are off when the `AUTH_*` variables are unset. Neither is linked from
the site.

## Layout

```
src/
  server/          the server (Rust; Cargo.toml at the root): the API, the ingest
                   poller and the retention jobs, and the built client at `/`;
                   see src/server/README.md
    src/
      main.rs        entry point (server::run)
      server.rs      routing, rate limits, body caps, startup and SIGTERM shutdown
      config.rs      env-based configuration; fails fast on missing variables
      errors.rs      the API error shape (BACKEND_DESIGN.md §7.2)
      ratelimit.rs   per-user and per-IP token buckets, and the client address they key on (§7.2)
      static_files.rs  the built client at `/`
      db.rs          the hoie-database client pool
      schema.rs      declarative schema and idempotent migrate subcommand
      auth/          Sign in with Apple, sessions, account deletion, Apple notifications,
                     and the maintainer's /admin sign-in through the auth service (§7.1)
      contrib/       sources, clips, labels and candidates, consent, region, reports,
                     and the training export (§6, §7.3)
      ingest/        staged upload → canonical TKP1 blob (POSE_FORMAT.md), and its poller
      pipeline/      pipeline-key auth, models, quarantine, the public reads (taxonomy,
                     stats), the /admin endpoints, and the retention jobs (§1.2.17)
      r2/            R2 client, presigned URLs, key conventions
      bin/healthcheck.rs  the image's health check
    tests/fixtures/  canonical-gzip fixtures the ingest unit tests compare against
  client/          the web client (Vite + React): the public site — the
                   marketing home at `/`, support and privacy pages (iPhone
                   at `/privacy`, Android at `/privacy/android`), the
                   account deletion page at `/forget-me`, and the
                   read-only status page at `/status` — and the
                   maintainer's holdout and synonyms pages at `/admin` and
                   `/admin/synonyms`; builds into build/client
    pages/         Home, Support, Privacy, PrivacyAndroid, ForgetMe, Status, Admin; App.tsx
                   is the shell (header/footer) and pathname router
    forget.ts      the /forget-me page's request and answer handling
    admin/         the admin pages' API calls, the pose player (with its TKP1 decoder)
                   and the synonyms view
scripts/           maintainer scripts, run with bun run (see Moderation), plus the
                   one-shot Postgres-to-hoie-database migrator (migrate-from-postgres.ts)
  lib/             what the maintainer scripts run: moderation, vocabulary candidates
                   and merges, the holdout flag, and the segment-blob purge (§1.2.24);
                   tests next to the code
conformance/       the HTTP test suite, run against the server (conformance/README.md)
db/
  schema.test.ts   checks a migrated database against BACKEND_DESIGN.md §3
  testing.ts       helpers for tests that need a database
docs/              design documents (see above)
Dockerfile         the production image (see Deployment)
.github/workflows/ CI: install, migrate, re-run migrate, typecheck, test, build
                   the client; the server's Clippy, unit tests and the conformance suite;
                   and build the image; CD: publish the image and deploy it once CI
                   passes on main
```

## Development

Requires [Bun](https://bun.sh) 1.4.4, the version pinned by `packageManager`
in `package.json` and installed by CI, for the client, the scripts and the
tests; and Rust (`rustup`), whose version `rust-toolchain.toml` pins, for
the server.

```sh
bun install
cp .env.example .env   # then fill in the values
bun run dev            # API on :3000 + Vite dev server on :5173
curl -i localhost:3000/healthz
```

`bun run dev` runs the API (`cargo run`, with `.env` loaded) and the Vite
dev server together; Vite proxies `/api` to the API, and the site is at
http://localhost:5173 (the status page at /status). In production
`bun run build` produces `build/server/turnip-farm-server` and
`build/client/`, and the server serves the built client at `/` itself.

| Command               | What it does                                  |
| --------------------- | --------------------------------------------- |
| `bun run test`        | Run the client, script and database tests     |
| `bun run typecheck`   | Type-check with `tsc --noEmit`                |
| `cargo clippy --all-targets -- -D warnings` | Lint the server, as CI does |
| `cargo test`          | Run the server's unit tests (see src/server/README.md) |
| `bun run test:conformance` | Run the HTTP suite against the server (conformance/README.md) |
| `bun run build`       | Build the server (release) and the web client into `build/` |
| `bun run start`       | Build, then run `build/server/turnip-farm-server` (serves the client at `/`) |
| `bun run dev`         | API + Vite dev server on :5173 (proxies `/api`) |
| `bun run db:migrate`  | Create tables/indexes and seed v1 taxonomy on `DATABASE_URL` |
| `bun run db:migrate-from-postgres` | Copy existing Postgres 16 data (`SOURCE_POSTGRES_URL`) into `TARGET_DATABASE_URL` |

### Database

Schema setup and the v1 taxonomy seed live in `src/server/src/schema.rs` and
run idempotently via `turnip-farm-server migrate` against `DATABASE_URL`. A
throwaway local `hoie/database` server:

```sh
docker run -d --name turnip-db -p 5454:5454 \
  -e DATABASE_ADMIN_PASSWORD=turnip \
  hoie/database:0.2.0
docker exec -e DATABASE_PASSWORD=turnip turnip-db database create turnip
DATABASE_URL=database://turnip:turnip@localhost:5454 bun run db:migrate
```

Tests that need a database (`db/schema.test.ts` and the maintainer
scripts' tests) run only when `TEST_DATABASE_URL` names a migrated database. They never
read `DATABASE_URL`, and every test rolls its transaction back, so
pointing them at the local database above is safe. CI sets it, and the
tests fail rather than skip when it is missing there.

### Moderation

Two maintainer scripts work on the database at `DATABASE_URL`, for
quarantine review (BACKEND_DESIGN.md §1.2.16, §1.2.17, master plan §6):

```sh
bun run moderation:source-account <source_id>   # the account that last wrote it
bun run moderation:block <account_id>           # block the account
bun run moderation:block --clear <account_id>   # unblock it
```

`moderation:source-account` answers while the source is attributed:
until its account is deleted (§1.2.17). It prints the account ID
without the source ID. Keep it that way wherever you copy it: an
account ID must not sit next to a source ID in anything that can
outlive the account, such as alerts, issues, or notes (§8). Blocking stops new
contributions at once and keeps the account's sessions, so it can still
sign out and delete itself. To remove what the account already
contributed, purge the quarantined sources.

### Vocabulary candidates

Label names the vocabulary lacks arrive as candidates
(`POST /api/labels/candidates`, BACKEND_DESIGN.md §1.2.25) and expire
after 30 days. Two scripts review and promote them:

```sh
bun run labels:candidates [--min N]            # names by distinct accounts
bun run labels:promote <name> [<canonical>]    # add to the taxonomy at a new version
```

App users can also mark two names as one trick. The pairs arrive as
synonym candidates (`POST /api/labels/synonyms`, BACKEND_DESIGN.md
§1.2.29), expire after 30 days, and change nothing until merged:

```sh
bun run labels:synonyms [--min N]              # pairs by distinct accounts, as "<name> → <same_as>"
bun run labels:merge <name> <same_as>          # fold <name>'s trick into <same_as>'s at a new version
```

The `/admin/synonyms` page does the same from a browser, signed in as the
maintainer: it lists the pairs with each name's current canonical, merges
one either way after a confirmation, merges any two typed names, and shows
the vocabulary as it stands.

### Curated holdout

The maintainer's own footage of people outside the contributor pool is
the holdout every candidate model is evaluated on (BACKEND_DESIGN.md
§1.2.28). Flag a source as holdout, or clear the flag, by its video id:

```sh
bun run sources:holdout <video_id>           # evaluate on it, never train on it
bun run sources:holdout <video_id> --clear   # back to ordinary training data
```

The export carries `holdout` on every row, and holdout sources don't
count toward a trick's contributors.

### Configuration

All configuration comes from environment variables. `bun run dev` and
`bun run start` load `.env` for the server, and Bun loads it for the
scripts. When anything required is missing or invalid, the server exits
with status 1 and lists every problem at once.

| Variable                  | Required | Purpose                                                       |
| ------------------------- | -------- | ------------------------------------------------------------- |
| `PORT`                    | no       | HTTP listen port (default `3000`)                             |
| `DATABASE_URL`            | yes      | `hoie-database` connection URL (`database://...`)             |
| `R2_ACCOUNT_ID`           | yes      | Cloudflare account that owns the R2 bucket                    |
| `R2_ACCESS_KEY_ID`        | yes      | R2 API token access key                                       |
| `R2_SECRET_ACCESS_KEY`    | yes      | R2 API token secret                                           |
| `R2_BUCKET`               | yes      | Bucket for pose blobs and model artifacts                     |
| `APP_BUNDLE_ID`           | yes      | `aud` of Sign in with Apple tokens; Apple `client_id`         |
| `APPLE_TEAM_ID`           | yes      | Apple Developer team ID (client-secret issuer)                |
| `APPLE_KEY_ID`            | yes      | ID of the Sign in with Apple key                              |
| `APPLE_PRIVATE_KEY`       | yes      | That key's `.p8` PEM; on one line, newlines as `\n`           |
| `APPLE_REFRESH_TOKEN_KEY` | yes      | 32 random bytes, base64: encrypts stored Apple refresh tokens; also keys Google account IDs |
| `TURNIP_PIPELINE_KEY`     | yes      | Service key for the training pipeline's endpoints             |
| `AUTH_ISSUER`, `AUTH_CLIENT_ID`, `AUTH_CLIENT_SECRET`, `AUTH_REDIRECT_URI` | no (all or none) | The `/admin` page's sign-in through the auth service; unset turns it off (§7.1) |
| `AUTH_BACKCHANNEL_URL`, `AUTH_AUDIENCE` | no | A private URL for the auth service, and its `aud` for the farm when it isn't the client id |
| `GOOGLE_CLIENT_ID`        | no       | Web OAuth client ID, `aud` of the Android app's Google ID tokens and the `/forget-me` page's; unset turns `POST /api/auth/google` and the page's Google sign-in off (§7.1) |
| `APPLE_WEB_CLIENT_ID`     | no       | Services ID for Sign in with Apple on the `/forget-me` page; unset turns the page's Apple sign-in off (§7.1) |
| `TRUSTED_PROXIES`         | no       | Trusted proxy addresses and CIDRs, comma-separated (§7.2)     |
| `CURRENT_DISCLOSURE_VERSION` | no    | Disclosure version contribution requires (default `3`, §7.3)  |

## Deployment

[`docs/DEPLOYMENT.md`](docs/DEPLOYMENT.md) is the production runbook. The
farm also ships as a Docker image, `turnip-farm`, built from the
`Dockerfile`: the server (`src/server`) and the client in the `build/`
layout.

- On start it runs `turnip-farm-server migrate --wait`, waiting for a
  database that is still starting, then runs the server. Schema setup and
  the v1 seed are idempotent (BACKEND_DESIGN.md §2), so every restart is
  safe.
- Configuration is the environment in [Configuration](#configuration);
  the image holds no `.env`. The healthcheck (`GET /healthz`) follows
  `PORT`.
- It runs as the unprivileged `turnip` user. It holds no `bun` and no
  scripts, so the maintainer scripts run with Bun from a checkout:
  `bun --env-file=<env file> run moderation:block <account_id>`
  ([`docs/DEPLOYMENT.md`](docs/DEPLOYMENT.md) §5).

The CD workflow runs once CI passes on a push to `main`. It builds
`main`'s tip, and only once CI has passed for that commit, so CI runs that
finish out of order never deploy an older commit. It pushes
`turnip-farm:latest` and `turnip-farm:sha-<short sha>` to Docker Hub,
then calls the host's deploy hook.
Runs queue rather than cancel each other. A
hook that is busy with another deploy or briefly unreachable is called
again a minute later, up to 10 tries. It needs four repository secrets:
`DOCKER_HUB_USERNAME`, `DOCKER_HUB_ACCESS_TOKEN`, `DEPLOY_URL` and
`DEPLOY_SECRET`.

## Contributing

1. **Start from an issue.** Work is tracked in GitHub issues. Each one cites
   the design-doc section it implements.
2. **Change the design first.** A change to the schema, the API, or the pose
   format goes to `docs/` in its own PR before any code depends on it.
3. **Respect the privacy boundary.** The farm never accepts or stores video
   pixels, audio, location, device identifiers, or Apple profile data beyond
   the `sub` claim. Logs never record identity tokens. See
   BACKEND_DESIGN.md §8.
4. **Open a PR against `main`.** Start the description with a
   `## Design alignment` section naming the doc sections it implements, then
   a summary. CI (migrate, re-run, typecheck, test, build) must be green.
5. **Migrations are additive.** Never edit or drop an applied migration; add
   a new one. Keep every statement re-runnable (`IF NOT EXISTS`,
   `ON CONFLICT DO NOTHING`) and leave `migrate:down` empty; CI unrecords
   the newest migration and applies it again to check. The one exception
   so far, dropping two `user_id` columns before the first deployment, is
   recorded in BACKEND_DESIGN.md §2.
