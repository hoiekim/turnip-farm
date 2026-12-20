# Deployment runbook

Covers turnip-farm#12. The first production farm: one DigitalOcean Basic
droplet (Ubuntu 24.04) running the farm's server under systemd, self-hosted
`hoie-database` (`hoie/database:0.2.0`), Caddy as the TLS reverse proxy,
Cloudflare DNS, and R2 for pose blobs and model artifacts only — never
video (`docs/MASTER_PLAN.md` §1).
The API is stateless in the deployment sense (`docs/BACKEND_DESIGN.md`
§7.1): everything durable lives in `hoie-database` and R2. Budget is roughly
$15–30/month; moving `hoie-database` to a dedicated host later is a
`database dump` / `database restore` and a `DATABASE_URL` swap (§11).

Production runs the farm's Docker image (`Dockerfile`), which CD
publishes as `turnip-farm`: the server (`src/server`) plus the client in
the `build/` layout. The maintainer scripts run with Bun from
a checkout (§5).

## 0. Before the first deployment — blockers

These are decisions, not tasks. They land **before** the first deploy:

- **Unlinking: final or reversed** (`BACKEND_DESIGN.md` §9 Q9, master plan
  §1). If counsel's answer reverses unlinking contributions from accounts,
  the reversal lands while restoring `sources.user_id` is still a plain
  additive schema change.
- **Multi-device `video_id`** (master plan §9 Q2). Whether `video_id`
  derives from an identifier that is the same on all of a user's devices
  has to be settled before the first contribution ships — changing the
  derivation afterwards orphans every contributed source.

## 1. Provisioning

1. Create the droplet: DigitalOcean Basic, Ubuntu 24.04, in the region
   closest to most contributors.
2. Point DNS at it (Cloudflare): `A farm.example.com → <droplet ip>`.
   The exact hostname is the maintainer's call; `farm.example.com` below
   is a placeholder.
   The farm reads no Cloudflare header, so a DNS-only record works. A
   proxied record (orange cloud) puts Cloudflare's edge in front of
   Caddy: then add Cloudflare's published IP ranges to
   `TRUSTED_PROXIES` (§2), or every client shares the per-IP rate limit
   of the edge address it came through.
3. Create a non-root deploy user, lock down SSH (key-only), enable
   `ufw` allowing 22, 80, 443.
4. Create the service user and its layout (as root) — the systemd unit
   in §4 runs as this user:
   `useradd --system --shell /usr/sbin/nologin turnip-farm`
   `mkdir -p /opt/turnip-farm /etc/turnip-farm`
   `chown turnip-farm:turnip-farm /opt/turnip-farm /etc/turnip-farm`
5. Install the runtime and build dependencies:
   - Bun, installed system-wide: `BUN_INSTALL=/usr/local bash` on the
     bun.sh installer gives `/usr/local/bin/bun` (see `packageManager`
     in `package.json` for the pinned version). Do NOT install as root into
     `/root/.bun` — `/root` is mode `0700`, so the service user gets
     EACCES on the binary itself. Bun builds the client and runs the
     maintainer scripts.
   - Rust, owned by the service user, which builds the server (§5): as
     root `install -d -o turnip-farm -g turnip-farm /opt/rust`, then as
     `turnip-farm` run the rustup.rs installer with
     `RUSTUP_HOME=/opt/rust/rustup CARGO_HOME=/opt/rust/cargo` and
     `-y --no-modify-path --default-toolchain none`. The first build
     installs the version `rust-toolchain.toml` pins. The native
     dependencies also need `build-essential` and `cmake` (as the
     `Dockerfile`'s server stage installs them).
   - Docker (to run `hoie/database:0.2.0`, §3; the container image ships the
     `database` binary, which is both the server and the admin/backup CLI).
     No separate migration tool is needed — schema setup and the v1
     taxonomy seed are built into `turnip-farm-server migrate`.
   - Caddy.

## 2. Environment

The server fails fast at startup (`src/server/src/config.rs`): every
variable in `REQUIRED_ENV` must be present and non-empty, and all
problems are reported together.
Keep them in a systemd `EnvironmentFile` (e.g.
`/etc/turnip-farm/env`), owned by the service user, mode `600`.

| Variable | Source |
|---|---|
| `DATABASE_URL` | `database://turnip:<password>@localhost:5454` (optional query parameters: `?pool=20&connect_timeout=10&name=turnip-farm`, `&tls=on` / `&tls_ca=<path>` across hosts, or `?socket=<path>` for a local Unix socket; `BACKEND_DESIGN.md` §2) |
| `R2_ACCOUNT_ID`, `R2_ACCESS_KEY_ID`, `R2_SECRET_ACCESS_KEY`, `R2_BUCKET` | Cloudflare R2; one bucket for pose blobs and model artifacts |
| `APP_BUNDLE_ID` | The iOS app's bundle id — the Sign in with Apple `aud` claim (`BACKEND_DESIGN.md` §7.1) |
| `APPLE_TEAM_ID`, `APPLE_KEY_ID` | Apple Developer account |
| `APPLE_PRIVATE_KEY` | PKCS#8 PEM of the `.p8` key, on one line with newlines as `\n` (the server decodes them). A literal multiline PEM does NOT work: systemd's `EnvironmentFile` ignores lines without `=`, so only the first line would load — it passes the PKCS#8-header shape check, then fails the ES256 key check at startup and the service exits 1 |
| `APPLE_REFRESH_TOKEN_KEY` | 32 random bytes (base64) — the AES-256-GCM key for `users.apple_refresh_token`, and the HKDF secret behind Google account IDs (`BACKEND_DESIGN.md` §1.2.31). Generate with `openssl rand -base64 32` |
| `GOOGLE_CLIENT_ID` | Optional: Sign in with Google for the Android app and the `/forget-me` page (`BACKEND_DESIGN.md` §7.1). The client ID of the "Web application" OAuth client, ending in `.apps.googleusercontent.com`. Unset, `POST /api/auth/google` answers 404 and the page offers no Google sign-in. See §9 |
| `APPLE_WEB_CLIENT_ID` | Optional: Sign in with Apple on the `/forget-me` page (`BACKEND_DESIGN.md` §1.2.32, §7.1). The identifier of a Services ID, not `APP_BUNDLE_ID`. Unset, the page offers no Apple sign-in. See §9 |
| `TURNIP_PIPELINE_KEY` | Random service key for the pipeline endpoints (`BACKEND_DESIGN.md` §7.1). See §9 for rotation |
| `AUTH_ISSUER`, `AUTH_CLIENT_ID`, `AUTH_CLIENT_SECRET`, `AUTH_REDIRECT_URI` | Optional, all or none: the `/admin` holdout page's sign-in through the auth service (`BACKEND_DESIGN.md` §7.1 "Admin"). `AUTH_REDIRECT_URI` is `https://<farm host>/auth/callback`. Unset, the admin routes answer 404. See §9 |
| `AUTH_BACKCHANNEL_URL`, `AUTH_AUDIENCE` | Optional: a private-network URL for the auth service, for the farm's server-to-server calls; and the farm's `aud` when the service name differs from the client id |
| `PORT` | Optional; defaults to `3000` |
| `CLIENT_DIR` | Optional; directory holding the built web client served at `/` (`build/client`). Set in the `Dockerfile` and the systemd unit (§4) |
| `INGEST_POLL_INTERVAL_MS` | Optional; ingest poll interval, defaults to `30000`. `0` disables the poller (e.g. when R2 event notifications drive ingest instead). Values above `2147483647` (~24.8 days, the timer cap) fall back to the default |
| `RETENTION_INTERVAL_MS` | Optional; retention interval, defaults to `3600000` (1 hour). `0` disables the repeat — the startup run still happens. Values above `2147483647` (~24.8 days, the timer cap) fall back to the default |
| `CURRENT_DISCLOSURE_VERSION` | Optional; defaults to `3`. The contribution disclosure version an account must have agreed to (`POST /api/consent`) before contributing (`BACKEND_DESIGN.md` §7.3). Raise it only after the app release with the new wording is live: every account is then asked again on its next contribution |
| `TRUSTED_PROXIES` | Optional; trusted proxy addresses and CIDRs, comma-separated (the server validates the entries at startup and feeds them to the rate-limit client-address walk). Set it to the proxy's subnet when the service sits behind a proxy on a non-loopback network (e.g. the Docker/CD image path) — otherwise every client looks like the proxy's address. Harmless to omit behind Caddy on loopback (`BACKEND_DESIGN.md` §7.2) |

## 3. hoie-database

> **Upgrading from `0.1.x`:** Upgrade `hoie/database` to `0.2.0` **before**
> deploying the `0.2.0` server image. `hoie/database:0.2.0` accepts protocol
> versions 2..10, whereas `hoie/database:0.1.4` rejects protocol 10 from
> `0.2.0` clients with `ProtocolMismatch`.

1. Prepare the persistent data and backup directories (as root; the
   `hoie/database` container runs as uid `1000`, so `/var/lib/turnip-db`
   must be writable by uid `1000`) and start `hoie/database:0.2.0` bound to
   loopback only (without TLS the protocol is cleartext, so never publish
   port `5454` beyond loopback or a private network):

   ```sh
   install -d -o 1000 -g 1000 /var/lib/turnip-db
   install -d -m 700 /var/backups/turnip-db
   docker run -d --name turnip-db --restart unless-stopped \
     -p 127.0.0.1:5454:5454 \
     -e DATABASE_ADMIN_PASSWORD='<admin password>' \
     -v /var/lib/turnip-db:/data \
     hoie/database:0.2.0
   ```

2. Create the farm's database once (pass the password through
   `DATABASE_PASSWORD`, not as a CLI argument):

   ```sh
   docker exec -e DATABASE_PASSWORD='<password>' turnip-db \
     database create --if-not-exists turnip
   ```

3. Apply the declarative schema and seed v1 taxonomy: with `DATABASE_URL`
   in the environment, run `turnip-farm-server migrate --wait` (or
   `bun run db:migrate` from a checkout). `--wait` retries connecting for up
   to 60 seconds while a newly started database initializes, and a
   server-side advisory lock (`"turnip-farm.migrate"`) serializes concurrent
   starts. Schema setup and seeding are idempotent (`BACKEND_DESIGN.md` §2),
   and the `Dockerfile` entrypoint runs `turnip-farm-server migrate --wait`
   automatically on every container start.

4. Backups (§8 / §9 Q10 — **30 days max**): nightly `database dump` streams
   a consistent snapshot of the `turnip` database without blocking writers.
   Compress to `/var/backups/turnip-db` (encrypting with `age` if copied
   off-host), then prune anything older than 30 days:

   ```sh
   docker exec turnip-db database dump turnip \
     | gzip > /var/backups/turnip-db/turnip-$(date -u +%Y%m%d).dump.gz
   find /var/backups/turnip-db -name '*.dump.gz' -mtime +30 -delete
   ```

   Restore a backup into `turnip-db` and verify its pages:

   ```sh
   gunzip -c /var/backups/turnip-db/turnip-<YYYYMMDD>.dump.gz \
     | docker exec -i turnip-db database restore --replace
   docker exec turnip-db database check
   ```

   `database restore` builds the restored database under a temporary name
   and swaps it in only after the whole checksummed stream passes, so a
   truncated or damaged dump leaves the running database untouched. A backup
   older than 30 days still holds deleted accounts and their contributions:
   a privacy defect, not an ops nicety.

## 4. The service

Build once per deploy: `bun install --frozen-lockfile && bun run build`
produces `build/` (the server binary in `build/server/` and the web
client in `build/client/`). Start with `bun run start`
(`build/server/turnip-farm-server`, serving the client from
`CLIENT_DIR`).

systemd unit (`/etc/systemd/system/turnip-farm.service`):

```ini
[Unit]
Description=Turnip farm API
After=network.target docker.service

[Service]
User=turnip-farm
WorkingDirectory=/opt/turnip-farm
EnvironmentFile=/etc/turnip-farm/env
Environment=CLIENT_DIR=/opt/turnip-farm/build/client
ExecStartPre=/opt/turnip-farm/build/server/turnip-farm-server migrate --wait
ExecStart=/opt/turnip-farm/build/server/turnip-farm-server
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
```

Process supervision is systemd's `Restart=always` — a crash restarts in
5 seconds. `GET /healthz` answers `{"status":"ok"}` and is the
load-balancer / smoke-test probe.

## 5. Deploy and rollback

Deploy (from the droplet). Steps 1–3 run **as the `turnip-farm` service
user** (e.g. `sudo -u turnip-farm -s` from the deploy user): §1 step 4
chowns `/opt/turnip-farm` to `turnip-farm:turnip-farm`, so running them
as the deploy user fails with EACCES. Step 4 needs root/sudo (systemd).

1. `git pull` the release ref.
2. `bun install --frozen-lockfile && bun run build`, with Rust from §1 on
   the path:
   `export RUSTUP_HOME=/opt/rust/rustup CARGO_HOME=/opt/rust/cargo PATH=/opt/rust/cargo/bin:$PATH`.
3. Verify schema setup with `DATABASE_URL` set:
   `/opt/turnip-farm/build/server/turnip-farm-server migrate --wait`
   (or `bun run db:migrate`; `ExecStartPre` also runs it on service start).
4. `systemctl restart turnip-farm`, then `curl localhost:3000/healthz`.

Rollback: keep the previous `build/` as `build.prev` before step 2
(`cp -r build build.prev`). To roll back, restore it and restart; schema
changes are additive by convention (`BACKEND_DESIGN.md` §2), so rollbacks
do not touch the database.

With Docker, roll back by pinning the deployment to an earlier
`turnip-farm:sha-<7>`: CD pushes one for every build, and the start
command's `turnip-farm-server migrate --wait` is idempotent and additive,
so an older server runs on the newer schema.

### Maintainer scripts

The scripts run with Bun from a checkout of this repository, never
from the Docker image: the image holds only the client and the server
binaries (`Dockerfile`), so `docker exec <container> bun run ...` does not
work on it. From the droplet's checkout, as the service user, with the
runbook's env file:

```sh
cd /opt/turnip-farm && bun --env-file=/etc/turnip-farm/env run moderation:block <account_id>
```

`/etc/turnip-farm/env` is the runbook's env file (§2), whose
`DATABASE_URL` points at `localhost:5454`, `hoie-database` on the droplet
itself (§3). Bun expands `$NAME` inside the file's values, quoted or
not, where systemd does not: a value with a literal `$` (a password,
say) reaches the script cut short. Give the scripts a copy of the file
with each such `$` written `\$`. Any other checkout works the same way after
`bun install --frozen-lockfile`, given an env file whose `DATABASE_URL`
(and `R2_*`, for the scripts that touch R2) reach production. Check out
the deployed commit, so the scripts match the schema they run against.

This covers the eight operational scripts — `moderation:block`,
`moderation:source-account`, `labels:candidates`, `labels:promote`,
`labels:synonyms`, `labels:merge`, `sources:holdout` and
`segments:purge-blobs` — plus the one-shot Postgres cutover script
`db:migrate-from-postgres` (§11). Holdout and synonym merge also have
admin-page equivalents, so they can be done without a checkout; blocking an
account does not, so the checkout is required for those. (The
alternative — a CLI in the server's binary for the scripts — was not
built; the server's moderation code exists but is not wired to any
binary.)

## 6. Caddy

Reverse-proxy to the service with automatic TLS:

```
farm.example.com {
    reverse_proxy localhost:3000
    log {
        output file /var/log/caddy/farm-access.log
    }
}
```

Access logs fall under the same 30-day cap as everything else (§8):
rotate with `logrotate`, keeping 30 days at most. Request logs never
record a user ID or session ID next to a source or clip ID (§8) — if a
log line ever does, that's a code bug, not a log-config problem.

## 7. R2

- One bucket (`R2_BUCKET`) holds pose blobs (`poses/<video_id>.tkp1.gz`)
  and model artifacts. Keys contain only the opaque source ID; nothing
  in a key identifies a person or a device (§8).
- Presigned URLs are per-request, single-blob, short-lived. The design
  doc assumes 15-minute TTLs (`BACKEND_DESIGN.md` §9 Q4); the TTL is
  fixed in code at `PRESIGN_TTL_SEC = 15 * 60` (`src/server/src/r2/presign.rs`) —
  changing it is a code change, not an operator knob.
- The client uploads staged blobs (`staging/<video_id>.tkp1.gz`) with a
  presigned PUT; the ingest worker canonicalizes them (see §8 below).
- **Once, if a bucket ever held training segments** (`BACKEND_DESIGN.md`
  §1.2.24): the `training_segment*` tables were emptied and then dropped
  in the `hoie-database` migration (`BACKEND_DESIGN.md` §2), and any
  leftover blobs under `segments/` can be removed with
  `bun --env-file=/etc/turnip-farm/env run segments:purge-blobs`, as
  the service user from `/opt/turnip-farm` (§5). It
  needs only the `R2_*` variables, prints how many blobs it deleted, and
  is safe to re-run: it lists the prefix, so a run cut short by an R2
  error resumes where it stopped. A bucket that never held segments has
  nothing under the prefix and it deletes 0.

## 8. Ingest trigger: poller vs. R2 event notifications

Today ingest is an **in-process poller**: `start_ingest_poller`
(`src/server/src/ingest/worker.rs`) sweeps the `staging/` prefix every
`INGEST_POLL_INTERVAL_MS` (default 30 s), canonicalizes each staged blob
to `poses/<video_id>.tkp1.gz`, and deletes the staged object. Re-ingest
is byte-identical, hence idempotent, and a failed ingest leaves
`sources.sha256` NULL with no partial blob at the canonical key.

R2 event notifications are the alternative: lower ingest latency, but a
new webhook surface to authenticate and operate. The code already
anticipates the switch — setting `INGEST_POLL_INTERVAL_MS=0` disables the
poller. Recommendation: ship the poller; revisit notifications only if
ingest latency ever matters to users (it doesn't today — the client
polls `blob_present` and `POST /api/clips` answers `422 BLOB_MISSING`
until ingest completes).

## 9. Ops decisions (from `BACKEND_DESIGN.md` §9)

Each is the maintainer's call; the recommendation is the runbook's
starting position.

- **Q1 — pipeline key management.** Generate `TURNIP_PIPELINE_KEY` with
  `openssl rand -base64 32`, store it in `/etc/turnip-farm/env` like the
  other secrets. Rotation: deploy the new value, then update the
  pipeline consumer (turnip-ml's training job) in the same window —
  there is exactly one consumer, so a flag day is acceptable.
- **Admin sign-in.** Set it up only where the maintainer uses the
  `/admin` holdout page. In the auth service's services file, declare
  the farm (auth's `docs/DESIGN.md` §6):
  ```json
  {
    "name": "turnip-farm",
    "roles": ["admin"],
    "mfa_roles": ["admin"],
    "signup": "closed",
    "clients": [{
      "id": "turnip-farm",
      "type": "confidential",
      "redirect_uris": ["https://<farm host>/auth/callback"],
      "post_logout_redirect_uris": ["https://<farm host>/admin"]
    }],
    "events_url": "https://<farm host>/auth/events"
  }
  ```
  Restart auth, print the client secret with
  `bun cli.ts client secret turnip-farm` on auth's side, and grant the
  maintainer `turnip-farm:admin`. Then set the `AUTH_*` variables above
  in `/etc/turnip-farm/env` and restart the farm. The farm also checks
  for the `admin` role and a second-factor sign-in, so keep `mfa_roles`
  as shown: without it, signing in ends at `/admin?signin=mfa_required`.
  `events_url` may be a private-network URL if auth reaches the farm
  that way. Rotation: `bun cli.ts client secret turnip-farm` again,
  update `AUTH_CLIENT_SECRET`, restart, then
  `bun cli.ts client retire-old-secrets turnip-farm`.
- **Google sign-in (Android).** Set it up when the Android app ships
  with contributing. In the Google Cloud console, in one project:
  1. Configure the OAuth consent screen (Google Auth Platform): the
     app's name, a support email and the Android privacy page
     (`https://turnip.hoie.kim/privacy/android`). The app
     asks for an ID token only, with no extra scopes.
  2. Create an OAuth client of type **Android** with the package name
     `com.hoiekim.turnip` and the SHA-1 of a signing certificate. Make
     one for the app signing key (Play Console's app signing page) and
     one for the upload or debug key used for local builds.
  3. Create an OAuth client of type **Web application** with the
     authorized JavaScript origin `https://turnip.hoie.kim` (for the
     `/forget-me` page) and no redirect URIs. Its client ID is
     `GOOGLE_CLIENT_ID` here, and turnip-android's
     `turnip.googleServerClientId`.
  Then set `GOOGLE_CLIENT_ID` in `/etc/turnip-farm/env` and restart the
  farm. The Android client is never named on the farm: Google issues
  tokens for the web client ID only to apps whose package and
  certificate match an Android client in the same project.
- **Deletion page (`/forget-me`).** Google Play's "Delete account URL"
  is `https://turnip.hoie.kim/forget-me`. The page always shows the
  in-app steps; deleting without the app needs a sign-in provider:
  - Google: `GOOGLE_CLIENT_ID`, with the JavaScript origin above.
  - Apple: in the Apple Developer account (Certificates, Identifiers &
    Profiles > Identifiers), create a **Services ID** (for example the
    bundle ID plus `.web`). Enable Sign in with Apple on it, choose the
    app's App ID as the primary App ID, and add the domain
    `turnip.hoie.kim` with the return URL
    `https://turnip.hoie.kim/forget-me`. Set its identifier as
    `APPLE_WEB_CLIENT_ID` in `/etc/turnip-farm/env` and restart the
    farm. Tokens for it carry the same `sub` as the app's, so they name
    the same account.
  Check: `curl https://turnip.hoie.kim/api/auth/web` lists both client
  IDs. Then, on the page, choose **Only my contributions** from the last
  day and sign in with each provider, using an account the app uses that
  contributed nothing that day. "There was nothing to delete" shows the
  page found the account; "There's no Turnip account" means it did not.
- **Q4 — R2 topology.** Single bucket, 15-minute presigned-URL TTLs
  (see §7).
- **Q6 — Apple keys.** `APPLE_PRIVATE_KEY` comes from the Apple
  Developer account (Services ID key). `APPLE_REFRESH_TOKEN_KEY` is
  generated locally as above. Note: rotating the refresh-token key
  needs a key ID on the stored ciphertext, which §3 does not have yet —
  that's a schema task before the first rotation, not during it. The
  rotation also changes two values derived from that key. Each label
  candidate's `account_hash` can be recomputed from `users.id`. A
  Google account's ID can't be: it hashes Google's `sub`, which the
  farm doesn't keep. Unless the farm can match a Google account under
  the old key at its next sign-in, a rotation leaves each Google user a
  new, empty account (`BACKEND_DESIGN.md` §9 Q6).
- **Q7 — server-to-server notifications.** Register the notification
  endpoint URL for the App ID in the Apple Developer account. Apple
  does not document redelivery: a missed `account-deleted` leaves that
  user's data until an operator removes it manually — document the
  manual deletion query next to this runbook when the endpoint goes
  live.

## 10. Retention — the 30-day rule

`BACKEND_DESIGN.md` §8 caps all three at 30 days; this runbook
implements it:

| Data | Implementation |
|---|---|
| `hoie-database` backups | Nightly `database dump`; prune `> 30` days (§3) |
| Farm logs | systemd journal with `MaxRetentionSec=30day`, or file + `logrotate` keeping 30 days |
| Caddy access logs | `logrotate`, 30 days max (§6) |

Plus the in-app jobs that need no ops work (every `RETENTION_INTERVAL_MS`, in process):
reports are deleted 30 days after filing, and accounts idle for 24
months are deleted with their attributed contributions
(`BACKEND_DESIGN.md` §1.2.17). `source_attribution` itself is kept
until its account is deleted.

## 11. Cutover from PostgreSQL 16 (and moving hosts)

### One-shot cutover from an existing PostgreSQL 16 instance

For an environment that still holds PostgreSQL 16 data from before the
`hoie-database` migration (`BACKEND_DESIGN.md` §2):

1. Provision `hoie/database:0.2.0` and create the `turnip` database (§3).
2. Stop the farm service so no writes land in PostgreSQL while the copy
   runs (`systemctl stop turnip-farm`).
3. Initialize the 16 live tables and v1 seed on the target `hoie-database`:

   ```sh
   DATABASE_URL='database://turnip:<password>@localhost:5454' \
     /opt/turnip-farm/build/server/turnip-farm-server migrate --wait
   ```

4. Run the one-shot migrator (`scripts/migrate-from-postgres.ts`) from the
   checkout as the service user, passing the source PostgreSQL URL in
   `SOURCE_POSTGRES_URL` and the target `hoie-database` URL in
   `TARGET_DATABASE_URL` (both read only by this script, never by
   `turnip-farm-server`):

   ```sh
   cd /opt/turnip-farm && \
   SOURCE_POSTGRES_URL='postgres://<role>:<password>@localhost:5432/turnip_farm' \
   TARGET_DATABASE_URL='database://turnip:<password>@localhost:5454' \
   bun run db:migrate-from-postgres
   ```

   The script copies all 16 live tables in topological foreign-key order
   (minting surrogate UUID `id`s on `label_candidates` and
   `synonym_candidates`, and skipping the dropped `training_segment*`
   tables and `sources.segments_*` columns) and verifies row counts.
5. Update `DATABASE_URL` in `/etc/turnip-farm/env` to
   `database://turnip:<password>@localhost:5454`, start the new
   `turnip-farm` service, and run §12.
6. Remove the old PostgreSQL data directory and any PostgreSQL backups
   within the 30-day retention cap (§10).

### Moving `hoie-database` to a dedicated host

When the time comes: provision `hoie/database:0.2.0-tls` on the new host with
TLS (`DATABASE_TLS_CERT` / `DATABASE_TLS_KEY`), stream a backup with
`database dump` / `database restore` (§3), update `DATABASE_URL` (adding
`?tls=on` or `?tls_ca=<path>`), run `turnip-farm-server migrate --wait`
to confirm the schema state, restart the service, and verify `/healthz`.
Keep the 30-day backup cap on the new host.

## 12. Verify the deploy

1. `curl https://farm.example.com/healthz` → `{"status":"ok"}`.
2. `docker exec turnip-db database ping` and `docker exec turnip-db database check`,
   then `curl https://farm.example.com/api/taxonomy/current` (confirms the
   server reaches `hoie-database` and the v1 taxonomy seed is present).
3. Sign in with Apple in a dev build against the farm URL; confirm a
   staged upload ingests (`sources.sha256` set, staged object gone).
4. Confirm the 30-day prunes ran at least once (backup dir, log ages).
