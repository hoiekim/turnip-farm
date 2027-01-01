# Turnip Farm — Database + API Design

**Scope.** This document is the detailed backend design for `turnip-farm`,
implementing the contract in the master plan
(`https://github.com/hoiekim/turnip-farm/blob/main/docs/MASTER_PLAN.md`,
Rev 5). It specifies the `hoie-database` schema, index strategy, upsert
semantics, the training-data export pattern, and the full REST API, at a
level of detail intended to be implementable without guessing. Companion
documents: the pose wire-format specification (`POSE_FORMAT.md`); the iOS
contribution design and the ML training design are specified separately.
Stack: a Rust server (`src/server`) + `hoie-database` (`hoie/database:0.3.0`,
`hoie-database-client` 0.3.0) + R2, with the web client and the maintainer
scripts in TypeScript on Bun (`@hoie/database-client` 0.3.0); the conformance
suite (`conformance/README.md`) pins the server's HTTP behaviour.

## 1. Design decisions

### 1.1 Labels: Clip → Label is one-to-many (explicit decision)

The master plan states the hierarchy **Source → Clip → Label, one-to-many
at every level**, but its drafted schema also said `labels.clip_id UNIQUE`
with exactly one label row per clip holding a `TEXT[]` of trick names —
which is effectively Clip → Label one-to-one with the multiplicity pushed
into an array column. This document resolves that inconsistency **in favor
of the stated one-to-many hierarchy**:

- **One label row per `(clip_id, trick_name)`.**
- Each row carries its own `origin` (§1.2.18), `taxonomy_version`,
  `created_at`, `updated_at`.
- Re-submission of a clip's labels **replaces the clip's whole label set in
  a single transaction** (DELETE existing rows for the clip, INSERT the new
  set). No merge logic, no array surgery.

**Rationale.** The maintainer specified one-to-many at every level; per-name
rows make per-name provenance exact (which taxonomy version was in effect
when *that* name was confirmed, when it was first seen) instead of smearing
it across an array; set-replacement keeps the client's "confirm →
contribute" flow idempotent; and `UNIQUE(clip_id, trick_name)` gives the
database, not application code, the job of deduplicating re-submissions.

Two departures from the master plan's label draft follow from this:

- **No per-label `user_id`.** Only the source's owner ever submits labels
  (the confirmed contribution flow has no community labeling queue), so
  attribution is `labels → clips → sources → source_attribution`, which
  is also the attribution the quarantine flow uses, and it is deleted
  with the account (§1.2.17). A per-label `user_id` would be a second
  link to the same account for deletion to chase.
- **No per-label `start_frame` / `end_frame`.** The label window *is* the
  clip window. The training target is one segment per confirmed clip window
  (master plan §6), so a second, label-level window is redundant. If a
  labeler tightens a window, they edit the clip and re-confirm.

### 1.2 Judgment calls (master plan silent or ambiguous)

1. `models.sha256` added — the model manifest must carry a checksum
   (master plan §4), so the digest lives on the row.
2. `data_quarantine.metrics` (`Json`) kept from the master plan draft — a
   snapshot of the regression metrics that triggered the quarantine, for
   the review queue.
3. **Purge = hard delete of the source row** (cascades to clips/labels;
   the R2 blob is deleted too). Consequence: "exclude quarantined sources
   from training" is implemented as "exclude sources with an *open*
   (unresolved) quarantine row". A released source rejoins training; a
   purged source is gone entirely.
4. One open quarantine per source, enforced by a partial unique index.
5. Single-resource GETs return **404 (not 403)** for resources the caller
   does not own, so resource IDs are not usable as an ownership oracle.
6. Follows the master plan's `GET /api/models/current` naming for the
   model manifest endpoint (an earlier draft used `/latest`).
7. Pipeline endpoints (`POST /api/models`, `GET /api/labels/export`)
   authenticate with a **service API key**, not Sign in with Apple.
8. Current taxonomy version = `max(taxonomy_version)` over
   `label_taxonomy`; the seed migration inserts version 1, so it is always
   defined.
9. `r2_key` is deterministic: `poses/<source_id>.tkp1.gz`.
   Re-contribution overwrites the same key.
10. Blob integrity is two-layered, because the farm resamples on ingest
    and stores canonical-only (POSE_FORMAT.md §6):
    - **Transport.** The presigned PUT URL requires the client to attach
      a content checksum (`Content-MD5` or `x-amz-checksum-sha256`);
      storage rejects a corrupted upload at write time. The client never
      supplies the stored digest.
    - **Stored.** `sources.sha256` is the SHA-256 of the **canonical**
      `.tkp1.gz` blob bytes as stored — computed by the farm at ingest,
      after resampling to 10 Hz; NULL until ingest completes. A digest of
      the as-sent bytes would be invalidated by ingest for every
      non-10 Hz contribution, so it is never stored.
    A farm-side ingest worker resamples the staged upload to canonical
    10 Hz, stores it at `r2_key`, sets `sources.sha256`, and deletes the
    staged object. It streams both, never holding a blob whole: a staged
    upload over `MAX_CANONICAL_BLOB_BYTES`, compressed or decompressed, or
    one whose canonical blob would be, fails ingest and stays staged. Clip submission re-verifies the stored blob against
    `sources.sha256` (`422 BLOB_DIGEST_MISMATCH`); a NULL digest means
    the blob is not ingested yet (`422 BLOB_MISSING`). A source row
    registered but never uploaded is a harmless dangling row that
    self-heals on re-contribution.
11. `updated_at` is set explicitly in every upsert's conflict-update
    clause; no database triggers.
12. Label names are trimmed at the API boundary; case-insensitive
    duplicates are deduped pre-insert (§5) — a unique index rejects
    duplicates, it does not collapse them. Uniqueness is enforced on
    `(clip_id, lower(trick_name))`; the original casing is preserved in
    storage and the raw string is never altered.
13. **Source ownership is first-writer-wins, proven by a source key.**
    The first contribution of a `video_id` sets its source key: 32 random
    bytes the client generates and keeps (§7.2); the farm stores only
    `sources.source_key_hash`, which is never overwritten. Every later
    read or write of that source must present the key. Rationale: for
    imported files the `video_id` is `SHA-256(file bytes)`, so two
    contributors importing the byte-identical file compute the identical
    ID (master plan §1 caveat). Transferring ownership to the second
    writer would let strangers claim each other's sources; keeping the
    first writer also matches the dedup intent (the second identical
    contribution carries no new bytes). A second contributor registering
    an already-claimed `video_id` without its key receives
    `409 SOURCE_ALREADY_CLAIMED`. Ownership is a key rather than an
    account, so the farm can serve owners without linking sources to
    accounts (§1.2.17).
14. **Sessions, not per-request identity tokens.** Apple's guidance is
    to verify the identity token once and then run your own session:
    "After verifying the identity token, your app is responsible for
    managing the user session", and "User interaction is required any
    time a new identity token is requested" (Apple, *Verifying a user*).
    Identity tokens are observed to expire about ten minutes after issue
    (Apple doesn't document the figure), and the device cannot refresh
    them silently, so verifying them on every request would lock users
    out minutes after sign-in. The farm verifies the identity token
    once, at `POST /api/auth/apple`, and issues its own opaque session
    token (§7.1). The API stays stateless in the deployment sense:
    sessions live in `hoie-database`, not in process memory.
15. **Apple's refresh token is kept, encrypted, for revocation only.**
    App Review guideline 5.1.1(v) requires in-app account deletion, and
    apps using Sign in with Apple should revoke the user's tokens through
    the REST API when an account is deleted. Revocation needs a refresh
    or access token, so sign-in exchanges the authorization code and
    stores the refresh token encrypted (§3, §7.1). Revoking it
    invalidates "the tokens and associated user authorizations for a
    user" (Apple, *Token revocation*), so the latest token per user is
    enough even across devices; each sign-in replaces it. The farm does
    **not** run Apple's optional daily refresh-token validation: Apple
    throttles it, server-to-server notifications (§7.3) report revoked
    consent and deleted Apple Accounts, and the client checks
    `getCredentialState` on launch (§7.1).
16. **Blocked users can still leave.** `is_blocked` removes contribution
    rights, not the right to sign out or delete the account (§7.1).
17. **Contributions stay linked to an account until it is deleted.**
    *Changed 2026-11 by the maintainer's privacy plan* (§8.1), written
    with an AI legal-risk review rather than counsel. `sources` carries
    no account column. Instead, a `source_attribution` row links a
    source to the account that last wrote it, and every contribution
    write refreshes it. The row lasts until the account is deleted: by
    the user (`DELETE /api/account`), by Apple's `account-deleted`
    notification, or by the farm after 24 months without activity
    (`users.last_active_at`, set at sign-in and, at most hourly, by
    authenticated requests). A retention job deletes idle accounts
    through the same steps as `DELETE /api/account` (§7.3), so their
    attributed sources go with them. Every one of those deletions is
    full: the account and every contribution attributed to it, with
    nothing kept de-linked (§7.3, §8). What outlives it is disclosed
    (§7.1): models already trained on the data, and database backups,
    kept at most 30 days.
    The link serves two purposes: finding and blocking an account that
    poisons the dataset (master plan §6), and letting account deletion
    reach every contribution the account made. Ownership is still the
    source key (§1.2.13), training splits by source, and
    reputation is still not computed from contributions (§9 Q2).
    *Why the change:* the plan treats unlinked pose sequences as
    personal data anyway, since a sequence can be matched against a
    public video of the person in it and anyone holding an imported file
    can recompute its `video_id` (§9 Q9). On that view the 30-day unlink
    removed the user's ability to delete their data without making the
    data anonymous. Keeping the link makes deletion complete.
    *Consent:* the farm records each agreement to the app's contribution
    disclosure (`consents`, §7.3 `POST /api/consent`), and contribution
    writes require the current version (`CURRENT_DISCLOSURE_VERSION`,
    3). Version 3 is the first that says attribution is kept until
    deletion. An account that never agreed to version 3 or later was
    told 30 days, so its attribution keeps the 30-day purge (§4); it
    cannot write again until it agrees to the current version.
    Reports are the one other place an account meets a contribution:
    `reports.reporter_user_id` sits next to a `target_id`, and since
    only a source's key holder can see it, the reporter is usually its
    contributor. Reports are still deleted 30 days after they are filed
    (§4). Logs and backups keep their 30-day caps (§8).
    *History:* from 2026-10-12 to 2026-11 the link was deleted 30 days
    after the source's last write, re-weighed and kept on 2026-10-15
    (master plan §1). The client still keeps every source's key, so
    `DELETE /api/sources/:id` works whether or not the source is
    attributed.
18. **Labels carry provenance, never identity.** Each label row records
    its `origin`: `typed` (typed by hand), `vocabulary` (picked from the
    vocabulary's suggestions), or `model` (pre-filled by the trick model
    and kept). Each clip records `proposal_model_version` (the
    `models.version` that proposed its window or names; NULL for the
    heuristic detector or a manual clip), `suggested_names` (the names
    that model pre-filled — or, on a blind clip, would have — kept or
    removed, so a removed suggestion is a known disagreement;
    `MODEL_CONTRACT.md` §3.3), and `suggestions_withheld` (the client
    showed no model names for this clip: the blind sample, master plan
    §6).
    Training needs all four to tell a name the user gave from a
    suggestion the user let stand (`TRAINING_DESIGN.md`). They are
    client-reported and unverifiable, like the names themselves, and
    describe how a label was made, not who made it.
    `proposal_model_version` is TEXT without a foreign key: a client
    can report a version the farm has since rolled back past, and
    `models` rows are never deleted anyway.
19. **The manifest and the vocabulary are public.**
    `GET /api/models/current` and `GET /api/taxonomy/current` need no
    session (§7.1). Neither holds
    anything user-specific, and the app has to reach both for users who
    never sign in: naming and the Profile work without an account, and
    a model that only signed-in users could download would leave
    everyone else on the heuristic detector. Both are rate-limited per
    client IP.
20. **Training membership is source-level.** `model_training_sources`
    records which sources trained each promoted model, so an owner can
    see that their contribution went into a model
    (`GET /api/sources/:id` → `trained_in`). The pipeline sends the list
    with `POST /api/models`, the ids past its first 1,000 in pages ahead
    of it (`POST /api/models/training-sources`, §7.3). It holds no
    account and cascades with the source; ids of sources deleted between
    training and publish are skipped, not rejected.
21. **No profile state.** The app's Profile tab (achievements, levels,
    progress, the gallery, highlights) is computed on the device and
    never sent here (master plan §1). There is no profile,
    achievement, score, or leaderboard table, and adding one needs the
    master plan's reopen condition first: it would have to know whose
    contributions are whose, which §1.2.17 removes.
22. **Quarantine review transitions are pipeline-key endpoints.**
    `POST /api/quarantine/:source_id/release` and `/purge` authenticate
    with the pipeline service key — the only non-user credential in the
    system; the maintainer operates the pipeline, so no separate admin
    auth exists for them. (The holdout page signs the maintainer in
    through the auth service instead, §1.2.28, §7.1; an admin session
    does not open these.) Purge hard-deletes the source (§1.2.3), so a
    `resolution='purged'` row never survives on its own: the quarantine
    row cascades with the source it condemned.
23. **The export page size is a deployment constant, not a parameter.**
    `GET /api/labels/export` pages at a fixed 10000 rows; the pipeline
    never asks for a different size, and a client-controlled limit is a
    memory-exhaustion knob on a joined query. Tests override it through
    the handler's deps to cross the `LIMIT` boundary cheaply.
24. **Training segments — removed.** *Added 2026-11 by the privacy
    plan; removed 2026-11 by the maintainer.* For a short time the
    training export served short segments (POSE_FORMAT.md §12, `TKS1`)
    instead of whole recordings: a window cut around each labeled clip,
    re-targeted onto a standard body, noised, and given a random id, so
    that the data the farm kept, de-linked, after an account was deleted
    could not easily be traced back to a person. Account deletion now
    deletes every contribution of the account (§1.2.17, §7.3
    `DELETE /api/account`), so nothing is kept de-linked and the
    segments protected nothing; and they hurt training, since a window
    with half a second of context gives the model too few "no trick"
    frames. The export serves one row per labeled clip name with the
    source's whole-recording `TKP1` blob again (§6, §7.3), and
    `POST /api/models` and `POST /api/quarantine` take source ids only.
    A data migration deleted every segment row, and
    `bun run segments:purge-blobs` deletes their blobs under `segments/`
    (DEPLOYMENT.md §7). The emptied tables `training_segments`,
    `training_segment_labels` and `segment_sources`, and the unused columns
    `sources.segments_dirty_at` and `segments_cut_at`, were initially kept
    empty under the additive-migrations rule and were dropped during the
    2026-12 migration to `hoie-database` (recorded maintainer decision in
    §2). Two things outlive a deleted contribution and are disclosed
    (§7.1): models already trained on it, and backups, kept at most 30
    days (§8).
25. **Labels come only from the vocabulary.** *Added 2026-11 by the
    privacy plan* (§8.1). A free-text name is whatever the user typed,
    which can be a name, a place or a joke about a friend; the farm has
    no use for that next to a pose sequence. `POST /api/clips` and
    `POST /api/clips/:id/labels` accept only **known** names and answer
    `422 UNKNOWN_LABEL` with the unknown names otherwise. The rule is
    shared with the app (turnip-ios #314): a name is known when its
    normalized form (trimmed, runs of whitespace collapsed to one space,
    lowercased; `normalize_name` in `src/server/src/contrib/validate.rs`) equals the
    normalized form of any `label_taxonomy` **raw or canonical**, at any
    taxonomy version (versions are append-only). A canonical counts even
    with no raw row of its own, as `labels:promote raiz "raiz flip"`
    leaves "raiz flip", because the app lists canonicals for the user to
    pick. **Whitespace is ASCII only:** space, tab, line feed, vertical
    tab, form feed and carriage return (`\t \n \v \f \r`), in the app,
    in the farm's checks and trimming, and in the export canonicalization
    (`normalize_name`), which spells the ASCII whitespace set out
    explicitly rather than relying on locale-dependent whitespace classes.
    Any other character, a no-break space
    (U+00A0) or an em space included, is part of the name, so a name
    containing one matches nothing and is unknown on both sides alike.
    A name is stored as the client sent it, trimmed: its casing
    and inner spacing stay. The export resolves each stored name to its
    canonical by the same rule (§7.3 `GET /api/labels/export`).
    A name the vocabulary lacks goes to `POST /api/labels/candidates`
    instead, into `label_candidates`:
    - no account id is stored: each row carries `account_hash`, the
      HMAC-SHA-256 of the account id under a key derived with HKDF from
      `APPLE_REFRESH_TOKEN_KEY` (info `"turnip-farm label candidates
      v1"`), so the maintainer can count distinct accounts per name and
      one account counts once;
    - a row is deleted 30 days after the account first submitted the name
      (the retention purge, §4), and with the account (§7.3);
    - the maintainer reviews candidates with `bun run labels:candidates`
      and promotes one with `bun run labels:promote <name> [<canonical>]`,
      which adds the name to `label_taxonomy` at a new version and drops
      its candidates. The web client's `/admin/labels` page does both over
      two admin endpoints (§7.3 `GET /api/admin/label-candidates`,
      `POST /api/admin/label-candidates/promote`), which run the scripts'
      list, capped, and their promotion, and need an admin session (§7.1
      "Admin").
    The 30-day expiry is a judgment call (`LABEL_CANDIDATE_TTL_DAYS` in
    `src/server/src/contrib/labels.rs`). Labels already stored keep their names.
26. **Public counts are coarse.** *Added 2026-11 by the privacy plan*
    (§8.1). `GET /api/stats` is public and refreshed every minute, so an
    exact count lets anyone who knows a person just joined or labeled
    confirm it, from a day with one signup or from the totals ticking
    up by one. Every published count, the daily series and the totals
    alike, is rounded down to a multiple of 5 (`STATS_COUNT_STEP` in
    `src/server/src/pipeline/stats.rs`, a judgment call): a day with 1–4 reads 0, and the
    totals move in steps of 5.
27. **The export counts contributors per trick, for the hold-back.**
    *Added 2026-11 by the privacy plan* (§8.1, §9 Q8). A model can
    memorize a trick that only one or two people ever performed, and
    every device receives the model, so turnip-ml holds back a trick
    until enough people contributed it. Only the farm knows who
    contributed, so the export carries `trick_contributors`: per
    canonical trick, the number of distinct accounts whose exported
    rows carry it, counted through each row's source attribution over
    every exported row, not just one page (§6), excluding quarantined
    sources. A source with no attribution left (only an account that
    never agreed to disclosure version 3, §1.2.17) counts for nobody, so
    the count errs toward holding back. A name resolves to its canonical
    as each export row's `canonical` does (§7.3), so aliases count once; a name with no
    match (only labels from before §1.2.25) counts as its normalized
    self. A trick absent from the list has no known contributor.
    The export also carries `contributor_minimum`, the hold-back
    threshold (`HOLD_BACK_MIN_CONTRIBUTORS` in `src/server/src/contrib/labels.rs`, a
    judgment call), so the pipeline and the farm read one value. Counts
    only: no account id leaves the farm. Holdout sources (§1.2.28) are
    not counted: they are never trained on.
    *Changed 2026-12 by the maintainer:* the threshold is 0, which turns
    the hold-back off. Traffic is too low for any trick to reach the
    original 5, so with 5 nothing trained at all. The counts are still
    exported, so raising the constant turns the hold-back back on.
28. **The curated holdout is a flag on the source.** *Added 2026-11 by
    the maintainer.* turnip-ml evaluates every candidate on an
    admin-curated holdout, the maintainer's own footage of people
    outside the contributor pool (master plan §6). It used to pin those
    sources by id in turnip-ml's own config; with whole recordings back
    in the export (§1.2.24) the farm carries the flag instead, so one
    place says which sources are holdout. `sources.holdout` (default
    false) is set and cleared only by the maintainer, either with
    `bun run sources:holdout <video_id> [--clear]` or from the web
    client's `/admin` page, whose admin endpoints (§7.3,
    `PUT`/`DELETE /api/admin/sources/:id/holdout`) run the same write
    (`set_holdout` in `src/server/src/pipeline/holdout.rs`; `setHoldout`
    in `scripts/lib/holdout.ts` for the script). A contributor can't set it: the
    endpoints take an admin session from a sign-in through the auth
    service (§7.1 "Admin"), never an app session or a source key. The page also lists sources and plays their pose blobs, so
    the maintainer can check the footage before flagging it. Changing it moves the
    source's `updated_at`, so the change reaches the export cursor (§6).
    The export carries `holdout` on every row (§7.3), and turnip-ml
    evaluates on those rows and never trains on them. Holdout sources
    are left out of `trick_contributors` (§1.2.27): the footage is the
    maintainer's, and counting it would let a trick pass the hold-back
    on data no model trains on. The flag lives on the source row, so
    it goes with the source if the source is deleted, and a source
    registered again under the same `video_id` starts unflagged.
29. **App users suggest synonyms; the maintainer merges them.**
    *Added 2026-11 by the maintainer.* Tricks go by several names
    (`cartfull` and `cartwheel full twist`, `cork` and `corkscrew`), and
    the people naming clips are the ones who know which. The app lets a
    user mark two of their tricks as one; the merge applies on their
    device at once, and the app sends the pair to
    `POST /api/labels/synonyms` (§7.3), into `synonym_candidates`. A
    pair is a suggestion for the shared vocabulary, never applied by the
    farm on its own: one account could otherwise fold any trick into any
    other for every user and every training label, since the export
    canonicalizes through `label_taxonomy` (§7.3). It is kept as
    `label_candidates` are (§1.2.25): under `account_hash`, never the
    account id; deleted 30 days after the account first sent it
    (`LABEL_CANDIDATE_TTL_DAYS`) and with the account; once per account
    and ordered pair, case-insensitively, since which name to keep is
    part of the suggestion. A pair whose two names already resolve to
    one canonical is skipped. A name resolves as a label's does in the
    export (§6): its normalized form through the greatest-version raw
    mapping first, else as a canonical itself, so a canonical with no
    raw row of its own counts as known. The maintainer reviews pairs with
    `bun run labels:synonyms [--min N]` and applies one with
    `bun run labels:merge <name> <same_as>`, which merges the whole
    trick `<name>` resolves to into the trick `<same_as>` resolves to
    (each resolved as above) at a new `taxonomy_version`, the way a
    rename resolves forward (§3):
    every raw resolving to the old canonical, the canonical itself
    included, gets a row pointing at the new one. A `<name>` the
    vocabulary lacks is added under the trick, a `<same_as>` it lacks
    becomes a canonical of its own, and the label candidates and pairs
    the merge settles are dropped. The app picks the merge up from
    `GET /api/taxonomy/current`. The web client's `/admin/synonyms`
    page does both over two admin endpoints (§7.3
    `GET /api/admin/synonyms`, `POST /api/admin/merges`), which run the
    scripts' list, capped, and their merge, and need an admin
    session (§7.1 "Admin"). No pair count applies a merge by itself
    (§9 Q5). Not gated on consent:
    a pair carries two names and nothing about a clip, a source or a
    pose. *(Judgment calls: maintainer-applied rather than automatic at
    a threshold of accounts, and the candidates' 30 days.)*
30. **Rust backend, conformance-first, with a 64 MiB memory budget.**
    The server was ported from Bun + TypeScript to Rust (`src/server`),
    serving the same HTTP API against the same schema, and replaced the
    Bun server. The conformance suite (`conformance/`) proved the port
    against the Bun server and now pins the HTTP behaviour on its own.
    Until December 2026 it did so by comparing every exchange with
    committed transcript fixtures, recorded from the Rust server and
    checked against the Bun server's answers when they were recorded (the
    two differed in one test: of five concurrent identical label
    replaces, the Bun server answered some 500). The fixtures were then
    replaced by whole-body assertions plus two checks in the harness: the
    test client holds every answer to the server's header policy
    (`conformance/harness/header-policy.ts`), and every fake of an
    outside service checks each request the way that service does and
    fails the test on one it would refuse. The reason was a measurement:
    on a sample of mutations to the server's answers and calls, the
    assertions alone caught 38 of 40 removed response fields, 5 of 12
    removed headers and 14 of 16 broken outbound calls, where the fixtures
    caught all 68; with the two checks the suite catches all 12 and all
    16, and the two fields are now asserted. Beyond that the fixtures only
    cost a rewrite and review on every intended change and normalization
    of every generated value and date (`conformance/README.md`, "How
    answers are checked").
    The server's memory budget
    is 64 MiB for realistic workloads: the machine-driven jobs that
    each hold tens of MiB at their caps — an export page and one
    source's ingest — take turns through a single slot so their peaks
    never add up, staged blobs are capped at 64 MiB, and the server
    allocates with mimalloc, which hands freed memory back to the
    system. Known exception: a 200,000-frame ingest still exceeds the
    budget (about 90–105 MiB measured, against about 350 MiB before the
    streaming rewrite) because
    the staged bytes (27 MB) and the canonical gzip (27 MB) are both
    held whole. `canonicalize_staged` streams the transform itself —
    gunzipping one frame at a time and emitting canonical plain bytes
    into 64 KiB deflate blocks, byte-identical output — and the worker
    canonicalizes once and reuses those bytes as the PUT body, so the
    peak is the two blobs plus the server baseline, not several copies
    of each.
31. **Android signs in with Google, and the farm keeps nothing of
    Google's.** *Added 2026-12 for turnip-android.* Android has no Sign
    in with Apple, so the Android app signs in with Google at
    `POST /api/auth/google` (§7.3) and gets the same farm session. From
    then on an Android account works like an iOS one. Where Google
    sign-in differs from Apple's, each difference is deliberate:
    - **The account's ID is a keyed hash.** Apple's `sub` is different
      for each app. Google's is the account's single ID across every
      app and on Google's own public pages, so a stored `sub` would let
      anyone holding the table match an account to a Google profile.
      `users.id` is therefore `google:` followed by the lowercase hex
      HMAC-SHA-256 of `sub`. The key is derived with HKDF from
      `APPLE_REFRESH_TOKEN_KEY` (info
      `"turnip-farm google accounts v1"`, §3), so rotating that key
      changes every Google account's ID (§9 Q6). The prefix keeps a
      Google account apart from an Apple one.
    - **No code exchange and no stored token.** The farm checks the ID
      token and nothing else. It asks Google for no scope and keeps no
      Google token, so deleting the account has nothing at Google to
      revoke (§7.3 `DELETE /api/account`), and `apple_refresh_token`
      stays NULL. Google Play requires in-app account deletion too, and
      the same endpoint serves it.
    - **No list of used tokens.** Apple's authorization code works only
      once, so a captured Apple sign-in can't be reused. A Google ID
      token works for its hour, and anyone holding the token and its raw
      nonce can open another session for the same account in that time.
      Both travel only in the sign-in request body, over TLS, and are
      never logged. Anyone who can read that request can also read the
      session token sent back, so a list of used tokens would add little.
    - **No account events.** Apple's server-to-server notifications end
      the sessions of a user who revokes consent, and delete the account
      of a user whose Apple Account is deleted (§7.3). Google's
      counterpart, Cross-Account Protection, isn't subscribed (§9 Q12).
      A farm session therefore outlives a Google-side sign-out until the
      user signs out, deletes the account, or the session expires. A
      deleted Google account's farm account waits for the 24-month idle
      deletion (§1.2.17).
    - **Off unless configured.** With `GOOGLE_CLIENT_ID` unset, the route
      answers `404 NOT_FOUND` as an unknown path does. The farm runs as
      before until the maintainer creates the OAuth client (§7.1).
32. **A web page deletes accounts and contributions without the app.**
    *Added 2026-12 for Google Play's account deletion requirement.*
    Google Play requires a web page where users can request deletion
    "without sending the user back to the app and requiring them to
    re-download it". The farm serves `/forget-me` for both apps. It shows
    the in-app steps, and what is deleted and kept, for how long. It also
    lets a visitor sign in with Apple or Google and either delete the
    account or delete what they contributed in a recent period
    (`POST /api/account/forget`, §7.3). Each choice is deliberate:
    - **Sign-in, not email, proves ownership.** The farm stores no email
      address (§8), so a confirmed email would name no account. Signing
      in with the same Apple ID or Google account names it exactly, as
      the app's own sign-in does.
    - **One request, nothing kept.** The page sends the provider's ID
      token with the chosen action. The farm verifies the token, finds
      the account, acts, and answers. It opens no session and creates no
      account: an identity with no account gets `404`.
    - **Apple on the web is a Services ID.** Sign in with Apple for the
      web issues tokens to a Services ID (`APPLE_WEB_CLIENT_ID`), grouped
      with the app's primary App ID. The farm relies on Apple giving a
      user the same `sub` there as in the app. If it didn't, every Apple
      visitor would get `404`, never another person's account. Only the
      identity token is verified, with no code exchange, so the web
      sign-in leaves no Apple token on the farm. Deleting the account
      still revokes the app's stored refresh token (§7.3
      `DELETE /api/account`, step 1).
    - **Google on the web is the same client.** The page asks for an ID
      token for `GOOGLE_CLIENT_ID`, the web client the Android app
      already uses as its server client ID (§1.2.31). Google's `sub` is
      the same for every client, so the keyed hash names the same
      account.
    - **Contributions by period.** The visitor picks the last day, week
      or month, or all time. The period selects sources by
      `source_attribution.attributed_at`, which every contribution write
      refreshes (§4). Each source the account contributed to in the
      period is deleted whole: its pose blob, clips and labels. So are
      the account's label and synonym candidates submitted in the period.
      The account, its consents, its reports and older sources stay. A
      period is the farm's clock minus 1, 7 or 30 days.
    - **No third-party script until asked.** The page loads Apple's and
      Google's sign-in scripts only after the visitor chooses what to
      delete, so reading the page sends nothing to either.
    - **Off per provider unless configured.** With `APPLE_WEB_CLIENT_ID`
      or `GOOGLE_CLIENT_ID` unset, the page hides that provider and the
      farm answers `404` for it; the in-app steps are always shown.

## 2. Conventions

- `hoie-database` (`hoie/database:0.3.0`), accessed from the Rust server via
  `hoie-database-client` 0.3.0 and from the TypeScript maintainer scripts and
  tests via `@hoie/database-client` 0.3.0. There is no SQL and no `dbmate`:
  all 16 live tables, their columns, check constraints, foreign keys,
  indexes, and the v1 `label_taxonomy` seed live declaratively in
  `src/server/src/schema.rs` as the single source of truth.
- Schema setup runs idempotently via `turnip-farm-server migrate` (with
  `--wait` retrying connection for up to 60 seconds while a newly started
  database container initializes), serialized under the server-side advisory
  lock `"turnip-farm.migrate"`. Every table is created with
  `create_table_if_not_exists`, and the v1 `label_taxonomy` seed is inserted
  inside an exclusive transaction with
  `on_conflict_do_nothing_on("label_taxonomy_raw_version_uniq")`. CI runs
  `bun run db:migrate` twice in a row to verify idempotency.
- Schema evolution is additive by convention (new tables, nullable or
  defaulted columns, new indexes); destructive drops require a recorded
  maintainer decision here. Recorded exceptions:
  1. **2026-10-12 (pre-launch):** unlinking sources from accounts (§1.2.17)
     dropped `sources.user_id` and `data_quarantine.user_id` before the
     first deployment, when no environment held data.
  2. **2026-12 (PostgreSQL 16 → `hoie-database` migration):** migrating the
     farm off PostgreSQL 16 + `dbmate` onto `hoie-database` dropped the 3
     emptied training-segment tables (`training_segments`,
     `training_segment_labels`, `segment_sources`) and the 2 unused
     `sources` columns (`segments_dirty_at`, `segments_cut_at`, together with
     the partial index `sources_segments_dirty_idx`) that had been kept
     empty and unread since training segments were removed (§1.2.24). The
     cutover release (PR #117) carried a one-shot script
     (`scripts/migrate-from-postgres.ts`, removed once the cutover
     completed) that copied existing PostgreSQL 16 rows for the 16 live
     tables into `hoie-database` (`DEPLOYMENT.md` §11).
- Column types use `hoie-database`'s type system: `Text`, `Int` (64-bit),
  `Float`, `Bool`, `Bytes`, `Uuid`, `Timestamp` (UTC microseconds,
  `default_now()`), `Json`, and `List<Text>`. Because `hoie-database` has no
  regular expressions, 64-character lowercase hex checks (`is_hex64(col)`)
  are expressed as `length(col) = 64` and stripping all 16 lowercase hex
  digits (`0`–`9`, `a`–`f`) via `replace` yields `""`; trimmed non-empty
  checks (`is_trimmed_nonempty(col)`) are `col <> '' AND col = trim(col)`.
- Every `hoie-database` table requires a primary key. Identifiers:
  `sources.id` is the deterministic 64-char lowercase hex digest from the
  client; `clips.id` is a client-minted UUIDv4 the farm never mints;
  `consents`, `source_attribution`, `model_training_sources`, and
  `model_training_source_pages` use natural/composite primary keys; every
  other table — including `label_candidates` and `synonym_candidates`, which
  gained surrogate `id: Uuid` primary keys during the `hoie-database`
  migration — uses `Uuid` with `default_random_uuid()`.
- Transactions and concurrency: `hoie-database` serves consistent snapshot
  reads (readers never wait) and commits one writer at a time per database
  (`db.exclusive` holds the write lock for the transaction; `db.transaction`
  runs optimistically and retries automatically, escalating to exclusive on
  conflict). There are no row locks (`FOR UPDATE`), no `LOCK TABLE`, and no
  deadlocks.
- No PII columns anywhere (see §8).

## 3. Tables

All 16 live tables in topological foreign-key creation order, matching
`src/server/src/schema.rs` (`tables()`). Columns are `NOT NULL` unless
marked `nullable`.

```text
TABLE users
  id                  Text       PRIMARY KEY
    -- Sign in with Apple `sub` claim: per-app opaque pseudonymous subject.
    -- A Google account (§1.2.31) is `google:` and the lowercase hex
    -- HMAC-SHA-256 of Google's `sub`, under a key derived with HKDF from
    -- APPLE_REFRESH_TOKEN_KEY (info "turnip-farm google accounts v1").
    -- No name, email, or other Apple or Google profile data is stored.
  reputation          Float      DEFAULT 1.0
    -- Unused: reputation is not computed from contributions (§1.2.17, §9 Q2).
  is_blocked          Bool       DEFAULT false
  created_at          Timestamp  DEFAULT now()
  updated_at          Timestamp  DEFAULT now()
  apple_refresh_token Bytes      nullable
    -- Apple refresh token from the sign-in code exchange (§7.1), used only
    -- to revoke the user's authorization on account deletion (§1.2.15).
    -- AES-256-GCM under APPLE_REFRESH_TOKEN_KEY with users.id as additional
    -- authenticated data, stored as 12-byte nonce || ciphertext || 16-byte
    -- tag. NULL after consent-revoked (§7.3), and always NULL for a Google
    -- account, whose sign-in holds no token (§1.2.31).
  last_active_at      Timestamp  DEFAULT now()
    -- Set at sign-in and, at most hourly, by authenticated requests (§7.1).
    -- Accounts idle for 24 months are deleted (§1.2.17).
  INDEX users_last_active_at_idx (last_active_at)

TABLE sessions
  id           Uuid       PRIMARY KEY DEFAULT random_uuid()
  user_id      Text       FK -> users(id) ON DELETE CASCADE
  token_hash   Text
    -- Lowercase hex SHA-256 of the session token (§7.1). The token itself
    -- is never stored, so a leaked table or backup yields no credentials.
  created_at   Timestamp  DEFAULT now()
  last_used_at Timestamp  DEFAULT now()
    -- Refreshed at most once a day (§7.1), so reads don't become writes.
  expires_at   Timestamp
    -- Idle expiry: 90 days after last_used_at.
  UNIQUE sessions_token_hash_key (token_hash)
  INDEX  sessions_user_id_idx (user_id)
  INDEX  sessions_expires_at_idx (expires_at)
  CHECK  sessions_token_hash_hex: is_hex64(token_hash)

TABLE consents
  user_id            Text       FK -> users(id) ON DELETE CASCADE
  disclosure_version Int
    -- The contribution disclosure the account agreed to; the app shows it
    -- with the 16+ confirmation (§7.1).
  agreed_at          Timestamp  DEFAULT now()
    -- The first agreement to that version; agreeing again keeps it.
  PRIMARY KEY (user_id, disclosure_version)
  CHECK consents_disclosure_version_check: disclosure_version > 0

TABLE sources
  id              Text       PRIMARY KEY
    -- Deterministic video_id (master plan §1): SHA-256 hex of
    -- "turnip:phasset:" + PHAsset.localIdentifier (Photos videos) or of the
    -- file bytes (imports). The farm never mints source identities.
  frame_count     Int
    -- Canonical 10 Hz frame count of the stored pose sequence. The client
    -- computes it from its analysis rate via the POSE_FORMAT.md §6 resampling map;
    -- clip windows are validated against it, so every index the API
    -- accepts is canonical.
  sample_rate     Float
    -- As-sent analysis rate, provenance only. Stored pose data is canonical
    -- 10 Hz pose format (see POSE_FORMAT.md §6).
  keypoint_format Text       DEFAULT 'tkp1'
  pose_engine     Text       DEFAULT 'movenet-mp-lightning-384'
    -- Pose model that produced the TKP1 keypoints (validated against
    -- ALLOWED_POSE_ENGINES: movenet-mp-lightning-384, rtmpose-t-256x192,
    -- rtmpose-s-256x192). Defaults to movenet-mp-lightning-384 when omitted
    -- by older clients.
  r2_key          Text
    -- Deterministic: poses/<id>.tkp1.gz. Holds the canonical 10 Hz blob;
    -- the as-sent upload lands on a staging key and is promoted at ingest
    -- (§1.2.10). Re-contribution overwrites.
  sha256          Text       nullable
    -- SHA-256 of the canonical `.tkp1.gz` blob bytes as stored. Computed
    -- by the farm at ingest (POSE_FORMAT.md §6 resampling); never client-supplied;
    -- NULL until the canonical blob is stored. Distinct from `id`
    -- (digest of the asset identity).
  created_at      Timestamp  DEFAULT now()
  updated_at      Timestamp  DEFAULT now()
  source_key_hash Text
    -- Lowercase hex SHA-256 of the owner's source key (§1.2.13, §7.2). Set
    -- by the first contribution, never overwritten. There is no account
    -- column: the link to an account lives in source_attribution.
  holdout         Bool       DEFAULT false
    -- The maintainer's curated holdout (§1.2.28): exported, evaluated on,
    -- never trained on. Set only by the maintainer: `bun run
    -- sources:holdout`, or the admin endpoints (§7.3).
  ingested_at     Timestamp  nullable
    -- When the ingest worker last stored the canonical blob, set with
    -- sha256. NULL before the first ingest, and for sources ingested before
    -- the column existed (the farm kept no record of that time).
  INDEX sources_created_id_idx (created_at DESC, id DESC)
    -- Keyset pagination index for GET /api/admin/sources (§7.3).
  CHECK sources_id_hex:              is_hex64(id)
  CHECK sources_frame_count_check:   frame_count > 0
  CHECK sources_sha_hex:             sha256 IS NULL OR is_hex64(sha256)
  CHECK sources_source_key_hash_hex: is_hex64(source_key_hash)

TABLE source_attribution
  source_id     Text       PRIMARY KEY FK -> sources(id) ON DELETE CASCADE
  user_id       Text       FK -> users(id) ON DELETE CASCADE
    -- The account that last wrote the source (§1.2.17): the only link
    -- between a contribution and an account, kept for anti-poisoning and
    -- for account deletion.
  attributed_at Timestamp  DEFAULT now()
    -- Refreshed by every contribution write (§4). Deleted with the account,
    -- or 30 days after it for an account that never agreed to disclosure
    -- version 3 (§4). The farm keeps no other record of the link.
  INDEX source_attribution_user_id_idx (user_id)
  INDEX source_attribution_attributed_at_idx (attributed_at)

TABLE clips
  id                     Uuid        PRIMARY KEY DEFAULT random_uuid()
    -- Client-minted once per clip; recovered from the server after
    -- reinstall (master plan §5.1), never re-derived, never minted here.
  source_id              Text        FK -> sources(id) ON DELETE CASCADE
  start_frame            Int
  end_frame              Int
    -- Frame indices into the source's canonical 10 Hz pose sequence.
    -- end_frame <= sources.frame_count is enforced at the API layer
    -- (cross-table checks are not expressible in table constraints).
  auto_detected          Bool        DEFAULT false
  created_at             Timestamp   DEFAULT now()
  updated_at             Timestamp   DEFAULT now()
  proposal_model_version Text        nullable
    -- models.version of the trick model that proposed this clip's window or
    -- names; NULL for the heuristic detector or a manual clip (§1.2.18).
  suggested_names        List<Text>  DEFAULT []
    -- The names that model pre-filled for the clip, kept or removed. On a
    -- blind-sample clip, the names it would have pre-filled.
  suggestions_withheld   Bool        DEFAULT false
    -- Blind sample: the client showed no model names for this clip, so its
    -- labels are independent of the model (master plan §6).
  INDEX clips_source_id_idx (source_id)
  CHECK clips_start_frame_check: start_frame >= 0
  CHECK clips_frame_order:       end_frame > start_frame
  CHECK clips_suggestions_need_model:
    proposal_model_version IS NOT NULL OR
    (list_len(suggested_names) = 0 AND suggestions_withheld = false)

TABLE labels
  id               Uuid       PRIMARY KEY DEFAULT random_uuid()
  clip_id          Uuid       FK -> clips(id) ON DELETE CASCADE
  trick_name       Text
    -- A label_taxonomy raw name (§1.2.25), stored trimmed and as the client
    -- cased it. Canonicalization happens at training-curation time via
    -- label_taxonomy.
  taxonomy_version Int
    -- Vocabulary version in effect when THIS name was confirmed.
  created_at       Timestamp  DEFAULT now()
  updated_at       Timestamp  DEFAULT now()
  origin           Text       DEFAULT 'typed'
    -- How this name was given (§1.2.18): typed by hand, picked from the
    -- vocabulary's suggestions, or pre-filled by the trick model and kept.
  UNIQUE INDEX labels_clip_trick_uniq (clip_id, lower(trick_name))
  CHECK labels_trick_name_check: is_trimmed_nonempty(trick_name)
  CHECK labels_origin_check:     origin IN ('typed', 'vocabulary', 'model')

TABLE label_taxonomy
  id               Uuid       PRIMARY KEY DEFAULT random_uuid()
  raw              Text
  canonical        Text
  taxonomy_version Int
    -- Monotonic int, bumped when canonical names are added or changed.
  first_seen       Timestamp  DEFAULT now()
  UNIQUE label_taxonomy_raw_version_uniq (raw, taxonomy_version)
  INDEX  label_taxonomy_lookup_idx (raw, taxonomy_version DESC)

TABLE label_candidates
  id           Uuid       PRIMARY KEY DEFAULT random_uuid()
    -- Surrogate primary key added for hoie-database (§2).
  name         Text
  account_hash Text
    -- HMAC-SHA-256 of the account id under a server key (§1.2.25): counts
    -- distinct accounts per name without storing the id.
  submitted_at Timestamp  DEFAULT now()
    -- The account's first submission of the name; deleted 30 days after it.
  UNIQUE INDEX label_candidates_name_account_uniq (lower(name), account_hash)
  INDEX        label_candidates_account_hash_idx (account_hash)
  INDEX        label_candidates_submitted_at_idx (submitted_at)
  CHECK label_candidates_name_check:       is_trimmed_nonempty(name) AND length(name) <= 64
  CHECK label_candidates_account_hash_hex: is_hex64(account_hash)

TABLE synonym_candidates
  id           Uuid       PRIMARY KEY DEFAULT random_uuid()
    -- Surrogate primary key added for hoie-database (§2).
  name         Text
  same_as      Text
    -- The name the account wants kept: `name` goes under `same_as` (§1.2.29).
  account_hash Text
    -- The same HMAC-SHA-256 of the account id as label_candidates (§1.2.25).
  submitted_at Timestamp  DEFAULT now()
    -- The account's first submission of the pair; deleted 30 days after it.
  UNIQUE INDEX synonym_candidates_pair_account_uniq (lower(name), lower(same_as), account_hash)
  INDEX        synonym_candidates_account_hash_idx (account_hash)
  INDEX        synonym_candidates_submitted_at_idx (submitted_at)
  CHECK synonym_candidates_name_check:       is_trimmed_nonempty(name) AND length(name) <= 64
  CHECK synonym_candidates_same_as_check:    is_trimmed_nonempty(same_as) AND length(same_as) <= 64
  CHECK synonym_candidates_account_hash_hex: is_hex64(account_hash)

TABLE models
  id                    Uuid       PRIMARY KEY DEFAULT random_uuid()
  version               Text
    -- e.g. trick-v1.2. Immutable: a version is never re-published.
  model_type            Text       DEFAULT 'trick-detection'
  taxonomy_version      Int
    -- Vocabulary version the model trained on.
  r2_key                Text
  sha256                Text
    -- Digest of the model artifact bytes; shipped in the manifest so the
    -- client can verify the download.
  byte_size             Int        nullable
    -- Artifact size in bytes; the client uses it for the download
    -- progress UI and a pre-flight storage check.
  min_client_version    Text       nullable
    -- Minimum client build that may install this model (OTA skip gate).
  input_desc            Json       nullable
    -- Model input descriptor (feature layout, e.g. the T×52 gap-channel
    -- tensor) so the client can construct the input.
  output_desc           Json       nullable
    -- Model output descriptor (segment + trick-name schema).
  holdout_report_r2_key Text       nullable
    -- R2 key of the holdout evaluation report for this version.
  training_run_id       Text       nullable
    -- Training-pipeline run that produced this version (provenance).
  val_metrics           Json       DEFAULT {}
  promoted_at           Timestamp  nullable
    -- NULL = trained but not champion. The current model is the row with the
    -- greatest non-null promoted_at.
  created_at            Timestamp  DEFAULT now()
  name_metrics          Json       DEFAULT {}
    -- Per canonical name: holdout precision and recall plus holdout_count and
    -- train_count (example counts), e.g. {"gainer": {"precision": 0.9,
    -- "recall": 0.84, "holdout_count": 31, "train_count": 412}}. Shipped in
    -- the manifest as the app's impact feedback (master plan §6).
  UNIQUE models_version_key (version)
  INDEX  models_promoted_at_idx (promoted_at DESC) WHERE promoted_at IS NOT NULL
    -- Direct index for GET /api/models/current (newest promoted model).
  CHECK models_model_type_check: model_type = 'trick-detection'
  CHECK models_sha256_hex:       is_hex64(sha256)

TABLE model_training_sources
  model_version Text  FK -> models(version) ON DELETE RESTRICT
  source_id     Text  FK -> sources(id) ON DELETE CASCADE
    -- The sources a promoted model trained on (§1.2.20). No account column.
  PRIMARY KEY (source_id, model_version)
  INDEX model_training_sources_model_version_idx (model_version)

TABLE model_training_source_pages
  model_version Text
  model_sha256  Text
  source_id     Text       FK -> sources(id) ON DELETE CASCADE
  staged_at     Timestamp  DEFAULT now()
    -- Training sources sent ahead of a publish, keyed by the version and
    -- the artifact digest it will carry (§7.3). The publish moves them into
    -- model_training_sources; pages no publish takes are deleted a day
    -- after they arrive. No account column.
  PRIMARY KEY (model_version, model_sha256, source_id)
  INDEX model_training_source_pages_staged_at_idx (staged_at)
  CHECK model_training_source_pages_sha_hex: is_hex64(model_sha256)

TABLE data_quarantine
  id             Uuid       PRIMARY KEY DEFAULT random_uuid()
  source_id      Text       FK -> sources(id) ON DELETE CASCADE
    -- No user_id: who uploaded the bad data is read from source_attribution
    -- while it exists (§1.2.17), never copied here.
  reason         Text
  metrics        Json       nullable
    -- Snapshot of the regression metrics that triggered the quarantine.
  quarantined_at Timestamp  DEFAULT now()
  resolved_at    Timestamp  nullable
  resolution     Text       nullable
  UNIQUE INDEX data_quarantine_open_uniq (source_id) WHERE resolved_at IS NULL
  INDEX        data_quarantine_open_idx (quarantined_at) WHERE resolved_at IS NULL
  CHECK data_quarantine_resolution_check:
    resolution IS NULL OR resolution IN ('released', 'purged')
  CHECK quarantine_resolution_consistent:
    (resolved_at IS NULL AND resolution IS NULL) OR
    (resolved_at IS NOT NULL AND resolution IS NOT NULL)

TABLE reports
  id               Uuid       PRIMARY KEY DEFAULT random_uuid()
  reporter_user_id Text       FK -> users(id) ON DELETE CASCADE
    -- Usually the target's own contributor (§1.2.17), so a report is
    -- deleted 30 days after created_at (§4).
  target_type      Text
  target_id        Text
  reason           Text
  status           Text       DEFAULT 'open'
  created_at       Timestamp  DEFAULT now()
  INDEX reports_status_idx (status, created_at) WHERE status = 'open'
  CHECK reports_target_type_check: target_type IN ('source', 'clip', 'label')
  CHECK reports_status_check:      status IN ('open', 'reviewed', 'dismissed')

TABLE admin_sessions
  id            Uuid       PRIMARY KEY DEFAULT random_uuid()
  token_hash    Text
    -- SHA-256 of the __Host-turnip-admin cookie's token (§7.1 "Admin").
  auth_sub      Text
  auth_sid      Text
    -- The maintainer's user and sign-in at the auth service, so its events
    -- end the right sessions. An admin is not a farm user: no row here
    -- refers to users, sessions or sources.
  username      Text
  role          Text
  refresh_token Text       nullable
    -- auth's refresh token, usable only with the client secret (auth's §7.6).
  recheck_at    Timestamp
    -- When the access token expires: the next request refreshes it.
  verified_at   Timestamp  DEFAULT now()
    -- The last successful check; requests ride out an auth outage for an hour.
  created_at    Timestamp  DEFAULT now()
  expires_at    Timestamp
    -- 12 hours after sign-in; expired rows go with the retention jobs.
  UNIQUE admin_sessions_token_hash_key (token_hash)
  INDEX  admin_sessions_auth_sid_idx (auth_sid)
  INDEX  admin_sessions_auth_sub_idx (auth_sub)
  INDEX  admin_sessions_expires_at_idx (expires_at)
  CHECK  admin_sessions_token_hash_hex: is_hex64(token_hash)

TABLE source_poses
  source_id     Text       REFERENCES sources(id) ON DELETE CASCADE
  engine        Text
    -- Alternate pose-engine run for side-by-side comparison in Pose Studio
    -- (e.g. "movenet", "rtmpose-s+cal", "rtmo-s+cal").
  r2_key        Text
    -- Deterministic: "poses/<source_id>/<engine>.tkp1.gz".
  sha256        Text
  frame_count   Int
  sample_rate   Float
  created_at    Timestamp  DEFAULT now()
  PRIMARY KEY (source_id, engine)
  INDEX  source_poses_source_id_idx (source_id)
  CHECK  source_poses_engine_check: is_trimmed_nonempty(engine) AND length(engine) <= 64
  CHECK  source_poses_sha_hex: is_hex64(sha256)
  CHECK  source_poses_frame_count_check: frame_count > 0

TABLE source_eval_meta
  source_id     Text       PRIMARY KEY REFERENCES sources(id) ON DELETE CASCADE
  label_name    Text
    -- Maintainer-only display / video filename for evaluation sources; absent on contributor sources.
  eval_group    Text
    -- Evaluation group for labels.json export (e.g. "camera-roll", "app-recording", "tripod").
  updated_at    Timestamp  DEFAULT now()
  CHECK  source_eval_meta_label_name_check: is_trimmed_nonempty(label_name) AND length(label_name) <= 256
  CHECK  source_eval_meta_eval_group_check: is_trimmed_nonempty(eval_group) AND length(eval_group) <= 64

TABLE eval_draft_clips
  id            Uuid       PRIMARY KEY DEFAULT random_uuid()
  source_id     Text       REFERENCES sources(id) ON DELETE CASCADE
  start_frame   Int
  end_frame     Int
  names         List<Text> DEFAULT []
  status        Text       DEFAULT 'draft'
    -- 'draft' (auto-generated or unverified) or 'confirmed' (maintainer verified).
    -- Separate from clips/labels so drafts never enter GET /api/labels/export.
  updated_at    Timestamp  DEFAULT now()
  INDEX  eval_draft_clips_source_id_idx (source_id)
  CHECK  eval_draft_clips_start_frame_check: start_frame >= 0
  CHECK  eval_draft_clips_frame_order: end_frame > start_frame
  CHECK  eval_draft_clips_status_check: status IN ('draft', 'confirmed')
```

`turnip-farm-server migrate` seeds the version-1 taxonomy rows (`SEED_TAXONOMY_V1`
in `src/server/src/schema.rs`) idempotently with
`on_conflict_do_nothing_on("label_taxonomy_raw_version_uniq")`:

```text
('cork',      'cork',     1)
('corkscrew', 'cork',     1)
('gainer',    'gainer',   1)
('cartfull',  'cartfull', 1)
('hook',      'hook',     1)
('scoot',     'scoot',    1)
```

(The real seed list comes from the standard tricking vocabulary; the
curation process itself is a separate concern — master plan §9 Q1. The
iOS app bundles the same list as its offline vocabulary seed, so it can
suggest and group names before it ever reaches the farm.)

**Renames resolve forward.** Every canonical name is also a `raw` row
mapping to itself, as in the seed. Renaming a canonical name therefore
adds, at the new version, a row for every raw string that mapped to the
old canonical — the old canonical itself included — pointing at the new
one, plus the new canonical mapping to itself. Renaming `cartfull` to
`cart full` at version 5 adds `('cartfull', 'cart full', 5)` and
`('cart full', 'cart full', 5)`, and the same for every other alias of
`cartfull`. Labels given under the old name, and the app's achievements
counted on it, then resolve to the new one through the usual
greatest-version lookup instead of falling out of the vocabulary.
Remapping only the old canonical is not enough: an alias left at its
old version still points at the old name, which the vocabulary then
lists as a canonical of its own.

## 4. Upsert semantics

Every write is keyed on a client-supplied identity, which is what makes
re-submission idempotent. No `Idempotency-Key` header is needed; the IDs
*are* the idempotency keys. All writes use the typed `hoie-database-client`
builders (`Insert`, `Update`, `Delete`, `Query`) inside `db.exclusive` or
`db.transaction` (§2).

**`users`** — identity row, written only at sign-in (§7.1), keyed by the
Apple `sub`; a re-sign-in replaces only the stored Apple refresh token and
touches `updated_at` / `last_active_at`:

```text
Insert::into("users")
  .set("id", sub)
  .set("apple_refresh_token", encrypted_refresh_token)
  .on_conflict_update(PRIMARY)
  .update("apple_refresh_token", excluded("apple_refresh_token"))
  .update("updated_at", now())
  .update("last_active_at", now())
  .returning(["is_blocked"])
```

A Google sign-in (§1.2.31) has no token to store. It inserts the
keyed-hash ID, and a re-sign-in touches only `last_active_at`:

```text
Insert::into("users")
  .set("id", google_user_id)
  .on_conflict_update(PRIMARY)
  .update("last_active_at", now())
```

Contribution never writes `users`. `reputation` / `is_blocked` change only
through the moderation path.

**`sessions`** — one row per sign-in; a user may hold several (one per
device or install). Inside the sign-in transaction, expired rows are purged
before inserting the new session:

```text
Delete::from("sessions")
  .index("sessions_expires_at_idx", KeyRange::lt([now()]))
Insert::into("sessions")
  .set("user_id", sub)
  .set("token_hash", token_hash)
  .set("expires_at", now() + 90 days)
```

**`sources`** — full replace on re-contribution, except ownership and
`sha256`. Because `hoie-database` has no Postgres `xmax` system column,
registration runs inside an optimistic `db.transaction` and checks the
existing row by primary key:

```text
in db.transaction:
  existing = Query::table("sources").key([video_id])
  if existing is None:
    Insert::into("sources")
      .set("id", video_id)
      .set("source_key_hash", key_hash)
      .set("frame_count", frame_count)
      .set("sample_rate", sample_rate)
      .set("keypoint_format", "tkp1")
      .set("r2_key", "poses/<video_id>.tkp1.gz")
      .set("updated_at", now())
    -- new row -> 201, blob_present = false
  else if existing.source_key_hash != key_hash:
    -- first writer wins (§1.2.13) -> 409 SOURCE_ALREADY_CLAIMED
  else:
    -- source_key_hash is deliberately NOT overwritten (§1.2.13).
    -- sha256 is deliberately NOT overwritten: owned by ingest (§1.2.10).
    Update::table("sources").key([video_id])
      .set("frame_count", frame_count)
      .set("sample_rate", sample_rate)
      .set("keypoint_format", "tkp1")
      .set("r2_key", "poses/<video_id>.tkp1.gz")
      .set("updated_at", now())
    -- existing row -> 200, blob_present = (existing.sha256 is Some)
```

**`source_attribution`** — every contribution write (`POST /api/sources`,
`POST /api/clips`, `POST /api/clips/:id/labels`) records the caller as
the source's last writer, in the same transaction:

```text
Insert::into("source_attribution")
  .set("source_id", video_id)
  .set("user_id", user_id)
  .on_conflict_update(PRIMARY)
  .update("user_id", excluded("user_id"))
  .update("attributed_at", now())
```

The row lasts until the account is deleted (§1.2.17). The farm process
runs its retention jobs at startup and every `RETENTION_INTERVAL_MS`
(default hourly) (`src/server/src/pipeline/retention.rs`):

- Delete `source_attribution` rows with `attributed_at < now - 30 days`
  whose `user_id` has no `consents` row with `disclosure_version >= 3`
  (accounts that only ever agreed to the 30-day disclosure).
- Delete `reports` with `created_at < now - 30 days`.
- Delete `label_candidates` and `synonym_candidates` with
  `submitted_at < now - 30 days`.
- Delete expired `admin_sessions` (`expires_at <= now`) and stale
  `model_training_source_pages` (`staged_at < now - 1 day`).
- Query up to 100 idle accounts via `users_last_active_at_idx` with
  `last_active_at < sub_calendar_months(now, 24)` (`src/server/src/db.rs`),
  ordered by `(last_active_at ASC, id ASC)`, and delete each through the
  `DELETE /api/account` steps (§7.3); one that fails (Apple unreachable,
  R2 down) is retried on the next run.

Reads of `source_attribution` (account deletion, the moderation lookup)
take every row; there is no window to filter on.

**`clips`** — batch upsert inside the write transaction, replacing the
window and provenance fields on conflict with `PRIMARY`:

```text
Insert::into("clips")
  ... -- (id, source_id, start_frame, end_frame, auto_detected,
      --  proposal_model_version, suggested_names, suggestions_withheld, updated_at)
  .on_conflict_update(PRIMARY)
  .update("source_id",              excluded("source_id"))
  .update("start_frame",            excluded("start_frame"))
  .update("end_frame",              excluded("end_frame"))
  .update("auto_detected",          excluded("auto_detected"))
  .update("proposal_model_version", excluded("proposal_model_version"))
  .update("suggested_names",        excluded("suggested_names"))
  .update("suggestions_withheld",   excluded("suggestions_withheld"))
  .update("updated_at",             now())
```

The provenance columns are replaced like the window: the client's
current record of the clip is the truth (§1.2.18).

**`labels`** — never upserted per-row; the whole set per clip is replaced
(§5).

**`label_taxonomy`** — mappings are immutable per version (curation path):

```text
Insert::into("label_taxonomy")
  .set("raw", raw)
  .set("canonical", canonical)
  .set("taxonomy_version", version)
  .on_conflict_do_nothing_on("label_taxonomy_raw_version_uniq")
```

**`models`** — versions are never re-published:

```text
Insert::into("models")
  ... -- (version, taxonomy_version, r2_key, sha256, byte_size, min_client_version,
      --  input_desc, output_desc, holdout_report_r2_key, training_run_id,
      --  val_metrics, name_metrics, promoted_at = now())
  .on_conflict_do_nothing_on("models_version_key")
-- affected() == 0 -> 409 VERSION_EXISTS
```

**`model_training_sources`** — written in the same transaction as the
`models` insert, only when that insert added a row: the server gathers
inline `training_source_ids` and any staged `model_training_source_pages`
for `(version, sha256)`, verifies which `source_id`s still exist in
`sources` (skipping ids of sources deleted since the training run,
§1.2.20), inserts `(model_version, source_id)` with
`on_conflict_do_nothing()`, and deletes the version's staged pages.

**`data_quarantine`** — plain append-only `Insert` with
`on_conflict_do_nothing_on("data_quarantine_open_uniq")`; the partial unique
index rejects a second open quarantine for the same source.

## 5. Label-set replacement transaction

`POST /api/clips` (batch) and `POST /api/clips/:id/labels` converge on one
primitive: **replace the label set of a clip**. It runs inside the same
`db.exclusive` transaction as the clip upserts, so a batch is
all-or-nothing. Because `db.exclusive` holds the database write lock for
the duration of the transaction (§2), concurrent replaces on the same clip
serialize automatically without `SELECT ... FOR UPDATE` and never collide
on `labels_clip_trick_uniq`:

```text
in db.exclusive:
  -- 1. current taxonomy version, once per transaction
  v_tax = max(taxonomy_version) from label_taxonomy

  -- 2. batch clip upserts (§4), or single-clip existence + source-key check

  -- 3. per clip in the batch:
  --    trim and deduplicate incoming labels on lower(trim(name)) in Rust
  --    before insert (keeping the alphabetically-first trimmed casing per
  --    group and, for that casing, the alphabetically-first origin; blank
  --    entries dropped).
  Delete::from("labels")
    .index("labels_clip_trick_uniq", KeyRange::eq([clip_id]))
  for each deduped (name, origin):
    Insert::into("labels")
      .set("clip_id", clip_id)
      .set("trick_name", name)
      .set("origin", origin)
      .set("taxonomy_version", v_tax)
  -- (empty array -> DELETE only; the clip is left unlabeled)

  -- 4. upsert source_attribution for each distinct source in the batch (§4)
```

Properties:

- **Idempotent.** Submitting the same set twice yields the same rows
  (same `(clip_id, lower(trick_name))`, fresh timestamps on the second
  write — timestamps are provenance, not identity).
- **Atomic.** A batch that fails validation rolls back entirely; the
  farm never holds half a contribution.
- **No merge logic.** The client is the source of truth for "what are
  this clip's names right now"; the farm does not diff.

## 6. Training-data queries (quarantine exclusion)

The training export serves whole recordings: one row per (source, clip,
label), each carrying its source's canonical `TKP1` blob reference. It
must exclude quarantined sources. Because a purge hard-deletes the
source row (§1.2.3), "quarantined" for training purposes means **has an
open (unresolved) quarantine row**.

Because `hoie-database` has no SQL or regular expressions, the export runs
inside a consistent read snapshot (`db.read`) and resolves label names with
the shared Rust normalizer (`normalize_name` in
`src/server/src/contrib/validate.rs`, ASCII whitespace only, §1.2.25):

```text
in db.read:
  -- 1. Load label_taxonomy ordered by (taxonomy_version DESC, raw ASC).
  --    Build raw_map (norm(raw) -> greatest-version canonical) and
  --    canonical_map (norm(canonical) -> greatest-version canonical).

  -- 2. Read sources with sha256 IS NOT NULL and NOT EXISTS (open quarantine
  --    row in data_quarantine_open_uniq with resolved_at IS NULL), joined with
  --    clips (by clips_source_id_idx) and labels (by labels_clip_trick_uniq):
  --      row_cursor = greatest(s.updated_at, c.updated_at, l.updated_at)
  --      canonical  = raw_map.get(norm(l.trick_name))
  --                     .or_else(|| canonical_map.get(norm(l.trick_name)))
  --    Filter (row_cursor, c.id, l.trick_name) > since_cursor.
  --    Order ascending by (row_cursor, c.id, l.trick_name).
  --    Take at most 10,000 rows (EXPORT_PAGE_LIMIT).
```

Notes:

- Sources with no labels contribute no rows. (Unlabeled *regions* of
  labeled sources serve as background negatives — derived from clip
  windows, not from label-less sources.)
- Keyset is on `(row_cursor, clip_id, trick_name)`, not `row_cursor`
  alone: `row_cursor` ties are guaranteed, not rare — §5 replaces a
  clip's label set in the same transaction as the clip upserts, and
  `hoie-database`'s `now()` reads the same throughout a transaction, so
  every row a batch touches shares the exact same `updated_at`. Keying on
  `row_cursor` alone with `next_cursor = max(row_cursor)` would silently
  skip rows sharing the max cursor value past the `LIMIT` boundary. The
  first page has no lower bound (equivalent to `(-infinity, nil UUID, '')`).
- `next_cursor` is the opaque encoding of the last returned row's
  `(row_cursor, clip_id, trick_name)`; the training job passes it back
  as `since`. It is non-null whenever `rows` is non-empty and null only
  on an empty page, so the pipeline gets an exact watermark for the cost
  of one extra empty request per pull (maintainer decision 2026-10-14).
  It carries `row_cursor` at full UTC microsecond precision, formatted as
  `YYYY-MM-DDTHH:MM:SS.uuuuuuZ` (`format_timestamp_us` in
  `src/server/src/db.rs`): `Timestamp` stores microseconds, and a
  millisecond cursor would make the `>` predicate match the page's last
  row again, so the cursor would never advance.
- `blob_sha256` is never null in export rows: the query filters
  `s.sha256 IS NOT NULL` explicitly. Label submission already requires
  an ingested blob (`BLOB_MISSING`), so this only states it; the
  pipeline fails the run if it ever sees a null rather than training on
  a row it can't fetch (maintainer decision 2026-10-14).
- **The export carries no deletions.** A source deleted by its owner,
  by account deletion, or by a quarantine purge, and a label dropped
  when a clip's label set is replaced, simply stop appearing. An
  incremental pull never learns of them. The training job therefore
  builds every dataset from a **full pull** (no `since`) and discards
  any locally cached pose blob whose source is absent from it. `since`
  is only for cheap change detection, such as counting new labels
  before deciding to train.
- No account identifier is exported (§1.2.17). Training splits by
  source.
- Provenance (§1.2.18) rides on every row: `origin` per label, and the
  clip's `proposal_model_version`, `suggested_names` and
  `suggestions_withheld` repeated on each of its label rows. The app
  contributes a clip only once it has at least one name
  (`CONTRIBUTION_DESIGN.md` §3.3), so a clip whose suggestions were all
  removed still exports through the name the user gave instead; only a
  clip whose label set was later cleared to `[]` drops out, with its
  provenance.
- `norm` is the label-name normalization of §1.2.25 (`normalize_name`),
  with whitespace spelled out as ASCII. Each row's `canonical` resolves
  its name through the greatest-version raw mapping first, else as a
  canonical itself; `null` when neither matches (only labels from before
  §1.2.25). The training job can also canonicalize from the `taxonomy`
  block shipped with the export response (§7.3 `GET /api/labels/export`).
  The farm resolves too because `trick_contributors` (§1.2.27) has to be
  counted per canonical, and only the farm knows the accounts. It is
  counted in the same read snapshot over every exported row, not just the
  page:

```text
For every exported (source, clip, label) row where
  s.sha256 IS NOT NULL
  AND s.id not in open_quarantine
  AND NOT s.holdout          -- the maintainer's own footage (§1.2.28)
  AND source_attribution has (s.id -> user_id):
  key = canonical.unwrap_or_else(|| norm(l.trick_name))
  add user_id to contributors[key]

Emit sorted by canonical ASC: (canonical, contributors[canonical].len())
```

## 7. API

Base path `/api`. JSON request/response bodies, UTF-8. Timestamps are
RFC 3339 (`2026-10-06T07:30:00Z`).

### 7.1 Authentication

**Client sessions** (every endpoint not named below). The client signs
in once and receives a farm session token (§1.2.14). iOS signs in with
`POST /api/auth/apple` and Android with `POST /api/auth/google` (§7.3).
These are the only client endpoints that see Apple's or Google's tokens.
Every other client request sends `Authorization: Bearer <session token>`.
The farm hashes the token and looks it up:

```sql
SELECT s.id, s.user_id, s.last_used_at, u.is_blocked
FROM sessions s
JOIN users u ON u.id = s.user_id
WHERE s.token_hash = $1 AND s.expires_at > now();
```

No row → `401 UNAUTHENTICATED`; the client discards the token and signs
in again. `is_blocked` → `403 ACCOUNT_BLOCKED`, except on
`POST /api/auth/signout` and `DELETE /api/account` (§1.2.16). Otherwise
the request runs as the session's user. Account data (sessions, the
account itself) is scoped with `user_id = <session user_id>`;
contributions are reached only through source keys (§7.2), so there is
no cross-user access either way. When `last_used_at` is more than a day
old, the session slides forward:

```sql
UPDATE sessions
SET last_used_at = now(), expires_at = now() + interval '90 days'
WHERE id = $1 AND last_used_at < now() - interval '1 day';
```

A session token is 32 bytes from a CSPRNG, base64url-encoded without
padding (43 characters); the farm stores only its lowercase hex SHA-256
(`sessions.token_hash`). The token carries no claims. The row is the
source of truth, so sign-out, revoked consent, and account deletion end
sessions immediately. Sessions expire after 90 days without use; Apple
notes that "User sessions are long-lived on device".

**Pipeline** (`POST /api/models`, `POST /api/models/training-sources`,
`GET /api/labels/export`): pre-shared
service key, `Authorization: Bearer <TURNIP_PIPELINE_KEY>`.

**Admin** (`/api/admin/*` and `/auth/*`, §7.3): the maintainer signs
in to the `/admin` page through the auth service (`hoiekim/auth`), as a
web app of that service's: a confidential OpenID Connect client, by the
contract in auth's `docs/DESIGN.md` §7.1, §7.6 and §12.1. auth's client
library does the protocol; the farm ports it at a pinned commit
(`src/server/src/auth/auth_client.rs`). Neither the pipeline key nor an app
session opens an admin route, and an admin session opens nothing else.
- **Off unless configured:** with the `AUTH_*` variables unset, every
  admin route answers `404 NOT_FOUND`, as an unknown path does. Set,
  they need `AUTH_ISSUER`, `AUTH_CLIENT_ID`, `AUTH_CLIENT_SECRET` and
  `AUTH_REDIRECT_URI` (the farm's own `https://…/auth/callback`)
  together; `AUTH_BACKCHANNEL_URL` and `AUTH_AUDIENCE` are optional.
  The farm refuses to start on a partial or malformed set.
- **Who is an admin:** auth's deployment declares the farm as a service
  whose only role is `admin`, with `mfa_roles: ["admin"]` and
  `signup: "closed"` (DEPLOYMENT.md §9). At the callback the farm checks
  both again: the access token's `role` must be `admin`, and the ID
  token's `amr` must hold `mfa`; otherwise it opens no session and
  revokes the refresh token. A sign-in older than a day is redone
  (`max_age=86400`).
- **The session:** a random 32-byte token in a `__Host-turnip-admin`
  cookie (`Secure; HttpOnly; SameSite=Lax; Path=/`), stored as its
  SHA-256 in `admin_sessions` (§3) with auth's `sub`, `sid`, the
  username, the role and the refresh token, which is useless without the
  client secret (auth's §7.6). A session ends 12 hours after sign-in.
- **Re-checks:** when the access token it was issued with expires (10
  minutes), the next request refreshes it over the back channel and
  reads the role auth holds now. A refused grant, a lost role or a bad
  token ends the session (`401 UNAUTHENTICATED`). If auth is
  unreachable, requests go through while the last good check is under
  an hour old, then answer `503 AUTH_UNAVAILABLE` (auth's §7.1).
- **Events:** auth pushes `session.ended`, `user.disabled`,
  `user.deleted` and `access.changed` to `POST /auth/events` (auth's
  §7.4); the farm verifies each with the client library and deletes the
  sessions it names (all but an `access.changed` that keeps `admin`),
  so a sign-out elsewhere or a removed role ends access at once.
- **Writes:** every `/api/admin/*` request but a `GET` or `HEAD` (each
  `PUT`, `DELETE` and `POST`), and `POST /auth/logout`, need an `Origin`
  header naming the farm's own origin (from `AUTH_REDIRECT_URI`), else
  `403 FORBIDDEN`; with `SameSite=Lax` that keeps another site from
  writing with the maintainer's cookie.
- **Limits:** `/api/admin/*` and `/auth/*` share a per-IP bucket (§7.2),
  taken before any session lookup or call to auth. Admin responses are
  `Cache-Control: no-store`.
- **In the browser:** the `/admin` page is served to anyone, like the
  rest of the site, but shows nothing until `GET /api/admin/session`
  answers; hiding the page is not the control.

**Apple** (`POST /api/auth/apple/notifications`): no bearer token; the
body is a JWT signed by Apple, verified as below.

**Public** (`GET /api/models/current`, `GET /api/taxonomy/current`,
`GET /api/stats`): no
bearer token and no user (§1.2.19). A client that has a session may
send it; the farm ignores it on these endpoints, so a request never
ties a manifest, vocabulary, or stats fetch to an account.
`GET /api/auth/web` is public the same way.

**Web deletion** (`POST /api/account/forget`, §1.2.32): no bearer token.
The body carries an Apple or Google ID token, verified as below, and the
request acts on the account it names. It opens no session.

**Verifying an Apple JWT.** The identity token at sign-in, the `id_token`
returned by the code exchange, and server-to-server notifications are
checked the same way: RS256 signature against Apple's JWKS
(`https://appleid.apple.com/auth/keys`; cached, key matched by `kid`,
refetched when an unknown `kid` appears), `iss = https://appleid.apple.com`,
`aud = APP_BUNDLE_ID`, and `exp` within a 60-second clock-skew leeway.
Notifications carry `iat` and `jti` but no `exp`, so `exp` is required
only on identity tokens. The farm reads only `sub` (and, for
notifications, `events`); Apple's email claims are never stored or
logged (§8).

**Apple credentials.** The code exchange and token revocation
authenticate the farm to Apple with `client_id = APP_BUNDLE_ID` and a
client secret: an ES256 JWT signed with the Sign in with Apple private
key, header `{"alg": "ES256", "kid": APPLE_KEY_ID}`, claims
`iss = APPLE_TEAM_ID`, `sub = APP_BUNDLE_ID`,
`aud = https://appleid.apple.com`, `iat` = now, and `exp` no more than
six months later (Apple's limit). Configuration: `APP_BUNDLE_ID`,
`APPLE_TEAM_ID`, `APPLE_KEY_ID`, `APPLE_PRIVATE_KEY` (the `.p8` PEM), and
`APPLE_REFRESH_TOKEN_KEY` (32 random bytes, base64: the AES-256-GCM key
for `users.apple_refresh_token`).

**Verifying a Google ID token.** `POST /api/auth/google` checks the ID
token as Google's "Verify the Google ID token on your server side"
describes:
- an RS256 signature against Google's JWKS
  (`https://www.googleapis.com/oauth2/v3/certs`), cached and refetched
  as Apple's is;
- `iss` is `https://accounts.google.com` or `accounts.google.com`;
- `aud = GOOGLE_CLIENT_ID`;
- `exp` and `nbf`, the latter when present, within the same 60-second
  leeway as Apple's;
- `iat` no more than 60 seconds ahead;
- a non-empty `sub`.

The farm reads only `sub` and `nonce`. Google's email, name and picture
claims are never stored or logged (§8).

**Google configuration.** `GOOGLE_CLIENT_ID` is optional. It is the
OAuth client ID of type "Web application" in the Google Cloud project
that also holds the app's Android client (its package name and signing
certificate). The app asks for ID tokens with this ID as its server
client ID, so it is every token's `aud`. Unset, `POST /api/auth/google`
answers `404 NOT_FOUND`. When set, it must end in
`.apps.googleusercontent.com`, or the farm refuses to start. For the
`/forget-me` page (§1.2.32) the same client also lists the farm's own
origin, `https://turnip.hoie.kim`, as an authorized JavaScript origin.

**Apple on the web.** `APPLE_WEB_CLIENT_ID` is optional: the identifier
of a Services ID with Sign in with Apple enabled, grouped with the app's
App ID as primary, with the farm's domain and
`https://turnip.hoie.kim/forget-me` as its return URL. A web identity
token is verified as an Apple JWT (above) with
`aud = APPLE_WEB_CLIENT_ID` in place of `APP_BUNDLE_ID`. Unset, the
page offers no Apple sign-in. When set, it must be a reverse-DNS
identifier (ASCII letters, digits, `-` and `.`, with at least one `.`)
other than `APP_BUNDLE_ID`, or the farm refuses to start.

**Client contract** (turnip-ios):

- Per sign-in attempt, generate a random raw nonce, set
  `ASAuthorizationAppleIDRequest.nonce` to its lowercase hex SHA-256, and
  send the raw nonce with `identityToken` and `authorizationCode` to
  `POST /api/auth/apple`. The code is single-use and valid for five
  minutes, so send it right away.
- Keep the session token in the Keychain with
  `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly`, so background
  uploads can read it and it never migrates to another device.
- On launch, call `getCredentialState(forUserID:)`. On `.revoked` or
  `.notFound`, call `POST /api/auth/signout`, delete the token, and show
  the signed-out state. Also observe `credentialRevokedNotification`.
- On any `401`, delete the token and sign in again.
- When a source is first contributed, generate its source key (§7.2)
  and keep it in the Keychain under its `video_id`, with the same
  accessibility as the session token. Keychain items survive app
  deletion and reinstall on current iOS, but Apple doesn't guarantee
  it, so a lost key is an expected state, not an error.
- Account deletion: Settings offers one choice, "Delete my account",
  which deletes the account and all its contributions. Delete every
  source the app holds a key for, then call `DELETE /api/account`, then
  delete the local keys and session token (§7.3). Older builds that
  still offer a second choice and send `?contributions=keep` or
  `=delete` get the same full deletion either way.
- Consent: the contribution sheet shows the disclosure with a required
  "I'm 16 or older" confirmation, and Confirm calls `POST /api/consent`
  with the disclosure's version (§7.3). On `403 CONSENT_REQUIRED` from
  a contribution write, the app shows the sheet again. Both
  `POST /api/consent` and `POST /api/sources` carry the App Store
  storefront's country as `storefront_country`, which the farm
  requires (§7.2 "Country backstop"). With no storefront (no App Store
  account, the simulator) the app hides contribution. On
  `403 REGION_UNAVAILABLE`, it stops offering contribution.
- Disclosure (version 3), shown at contribution consent and again at
  account deletion: contributions stay linked to the account until the
  account is deleted, by the user or after 24 months without use.
  Deleting your account deletes all your contributions; models already
  trained on them stay, and backups are kept up to 30 days (§7.3, §8).
  The earlier version-3 wording kept short, de-linked training segments
  unless the user also chose to delete them; the farm now deletes more
  than that wording promised, never less, so agreements to it stand.
  The consent copy also asks users
  to contribute only clips of themselves, or of people who agreed: the
  person in a clip may not be the account holder. Versions 1 and 2 said
  contributions were unlinked 30 days after the last edit; the farm
  still honors that for accounts that agreed only to them (§1.2.17).

**Client contract** (turnip-android): the same as turnip-ios's, except:

- Per sign-in attempt, generate a random raw nonce. Ask Credential
  Manager's Sign in with Google (`GetSignInWithGoogleOption`) for an ID
  token, with the nonce's lowercase hex SHA-256 as its nonce and
  `GOOGLE_CLIENT_ID` as the server client ID. Send the token and the raw
  nonce to `POST /api/auth/google` right away, since the token expires
  an hour after issue. Ask for no other scope.
- Keep the session token in Keystore-backed storage on the device, out
  of backups.
- Google offers apps no credential-state check, so there is nothing to
  call on launch. A `401` still deletes the token and signs in again.
- Android has no store country an app can read. `storefront_country` is
  the device's region instead: the SIM's country, else the mobile
  network's, else the locale's, as ISO 3166-1 alpha-3. With none, the
  app hides contribution (§7.2 "Country backstop").

### 7.2 Conventions

- **Idempotency** comes from client-supplied IDs (§4); no extra headers.
- **Errors** share one shape:

  ```json
  {"error": {"code": "VALIDATION_ERROR", "message": "...", "details": {}}}
  ```

  Codes: `UNAUTHENTICATED` (401), `ACCOUNT_BLOCKED` (403),
  `REGION_UNAVAILABLE` (403: the request names no storefront country,
  `details.reason = "storefront_missing"`, or one where contribution is
  switched off, `"storefront_blocked"`; see "Country backstop" below),
  `FORBIDDEN` (403: an admin write from another origin, §7.1 "Admin"),
  `CONSENT_REQUIRED` (403: the account has not agreed to the current contribution
  disclosure, §7.3 `POST /api/consent`), `NOT_FOUND`
  (404), `NO_MODEL` (404), `VALIDATION_ERROR` (422), `UNKNOWN_LABEL` (422:
  a label name outside the vocabulary, §1.2.25), `UNSUPPORTED_FORMAT` (422),
  `BLOB_MISSING` (422), `BLOB_DIGEST_MISMATCH` (422), `BLOB_TOO_LARGE`
  (422: a stored blob over the farm's read cap),
  `SOURCE_ALREADY_CLAIMED` (409), `VERSION_EXISTS` (409),
  `RATE_LIMITED` (429), `INTERNAL` (500), `APPLE_UNAVAILABLE` (503:
  Apple's token or revocation endpoint is unreachable or answered 5xx;
  retry later), `GOOGLE_UNAVAILABLE` (503: Google's JWKS endpoint was
  unreachable or answered 5xx when the farm needed its keys; retry
  later), `AUTH_UNAVAILABLE` (503: the auth service has been
  unreachable past the admin re-check window, or an event can't be
  verified yet, §7.1 "Admin").
- **Source keys** prove ownership of a source (§1.2.13).
  - **What a key is:** 32 random bytes the client generates once per
    source when it first contributes it, sent base64url-encoded without
    padding (43 characters). The farm stores only its SHA-256 hex
    (`sources.source_key_hash`).
  - **How it travels:**
    - the `source_key` field on `POST /api/sources` and
      `POST /api/clips/:id/labels`;
    - a per-clip `source_key` in the `POST /api/clips` batch;
    - a `Source-Key` header on `GET /api/sources/:id`,
      `GET /api/sources/:id/pose` and `DELETE /api/sources/:id`.
  - **Two credentials:** contribution endpoints need both a session and
    the key. The session is for rate limiting, blocking, and attribution
    (§1.2.17); the key is for ownership.
  - **Losing it:** a client that loses a key (e.g. its Keychain is
    gone) can no longer manage that source. It treats the source as
    contributed but unmanageable.
- **Ownership privacy:** a missing or wrong source key gets
  `404 NOT_FOUND` (not 403) on reads, deletes, and clip writes, so
  resource IDs are not usable as an ownership oracle. Registration is
  the one exception: a `video_id` already claimed under another key
  gets `409 SOURCE_ALREADY_CLAIMED`.
- **Country backstop:** contribution is switched off in the EU 27,
  Iceland, Liechtenstein, Norway and the UK (§8). The app hides it on
  those App Store storefronts, and the contribution entry points
  (`POST /api/consent` and `POST /api/sources`) require a
  `storefront_country` body field: the storefront's ISO 3166-1 alpha-3
  code, as StoreKit's `Storefront.countryCode` gives it. The farm
  refuses the request with `403 REGION_UNAVAILABLE` and
  `details.reason = "storefront_missing"` when the field is absent or
  JSON `null` (or the body is not a JSON object). Otherwise it
  uppercases the code and refuses the request with
  `403 REGION_UNAVAILABLE` and `details.reason = "storefront_blocked"`
  when it is one of `AUT BEL BGR HRV CYP CZE DNK EST FIN FRA DEU GRC HUN
  IRL ITA LVA LTU LUX MLT NLD POL PRT ROU SVK SVN ESP SWE`, `ISL LIE
  NOR` or `GBR` (`src/server/src/contrib/region.rs`; the same list as the app's). The
  storefront, not the connection's country, decides, so a user
  traveling abroad with the same phone can still contribute.
  - **Order:** the refusal runs before authentication (which can
    write the session's and account's activity times) and before rate
    limiting, so a refused request touches nothing.
  - **Validation:** a value that is not a string of exactly three ASCII
    letters is `422 VALIDATION_ERROR` with `details.field =
    "storefront_country"`, checked with the endpoint's other fields
    after the session, rate-limit and consent checks.
  - **Required, but client-supplied:** a device with no storefront (no
    App Store account, the simulator) can't contribute, and neither can
    an app build that predates the field (turnip-ios #318 added it).
    The value is still whatever the client says, so this remains a
    backstop behind the app's own check, not an enforcement: a client
    that sends a false country gets past it, and the farm can't tell.
    turnip-android has no store country to read and sends the device's
    region instead (§7.1). That is a weaker signal, and the farm can't
    tell the two apart.
  - **Not kept:** the value is read only to decide the refusal; it is
    never stored or logged (§8).
- **Request bodies** are read as they arrive, up to a cap per route:
  1 MiB for `POST /api/clips` (about 3,000 clips) and
  `POST /api/quarantine`, 128 KiB for `POST /api/models` and
  `POST /api/models/training-sources` (1,000 training source ids plus the
  manifest), 64 KiB for every other route. A body over its route's cap
  gets `422 VALIDATION_ERROR` with `details.maxBytes`; one over 1 MiB is
  refused by the server with a bare `413` before any route reads it.
- **Rate limiting:** per-user token bucket on POST endpoints
  (suggested: 60 requests/minute; `429 RATE_LIMITED` with
  `Retry-After`). `POST /api/auth/apple`, `POST /api/auth/google` and
  `POST /api/account/forget` have no user yet, so they share one
  per-client-IP bucket (suggested: 10 requests/minute), and so are the
  four public endpoints (suggested: 30 requests/minute; all are
  cacheable, see §7.3), and so is every `/api/admin/*` and `/auth/*`
  request (60 requests/minute), before any session lookup. The client IP is the socket peer's address,
  with IPv6 limited per /64, unless the peer is a trusted proxy:
  loopback (a reverse proxy on the same host), or an address in the
  optional `TRUSTED_PROXIES` setting, a comma-separated list of
  addresses and CIDR ranges (a container network's subnet, a CDN's
  ranges). From a trusted peer, the client is read from
  `X-Forwarded-For`, last entry first: the first address that is not
  itself a trusted proxy. Each proxy appends the address it saw, so a
  client can add entries only to the left of the ones trusted proxies
  appended, and the walk never reaches them. A missing or malformed
  entry ends the walk at the last trusted address. Trusting a range
  trusts everything that can connect from it, so it must hold only
  proxies.

### 7.3 Endpoints

#### `POST /api/auth/apple` — sign in, get a session token

No session required. Request:

```json
{
  "identity_token": "<ASAuthorizationAppleIDCredential.identityToken>",
  "authorization_code": "<ASAuthorizationAppleIDCredential.authorizationCode>",
  "nonce": "<raw nonce; its SHA-256 hex was set on the Apple request>"
}
```

Behavior, in order:

1. Verify `identity_token` as an Apple JWT (§7.1), and require its
   `nonce` claim to equal the lowercase hex SHA-256 of the request's
   `nonce`. Any failure → `401 UNAUTHENTICATED`.
2. Exchange the code: `POST https://appleid.apple.com/auth/token`, form
   fields `client_id`, `client_secret` (§7.1), `code`,
   `grant_type=authorization_code` (no `redirect_uri` for a native app).
   Apple's `invalid_grant` (code expired, already used, or revoked) →
   `401 UNAUTHENTICATED`. Unreachable, timeout, or 5xx →
   `503 APPLE_UNAVAILABLE`. Any other error (e.g. `invalid_client`)
   means the farm is misconfigured → `500 INTERNAL`.
3. Verify the response's `id_token` as an Apple JWT (§7.1); its `sub`
   must equal the identity token's `sub`, else `401 UNAUTHENTICATED`.
4. In one transaction: upsert the user with the encrypted
   `refresh_token`, purge expired sessions, and insert the new session
   (§4).

A blocked user still gets a session (§1.2.16); every other endpoint
then answers `403 ACCOUNT_BLOCKED`.

Response `200`:

```json
{"session_token": "<43-char base64url>", "expires_at": "2027-01-04T07:00:00Z"}
```

#### `POST /api/auth/google` — sign in with Google, get a session token

The Android app's sign-in (§1.2.31). No session required. With
`GOOGLE_CLIENT_ID` unset, it answers `404 NOT_FOUND` without reading the
body. Request:

```json
{
  "id_token": "<GoogleIdTokenCredential.idToken>",
  "nonce": "<raw nonce; its SHA-256 hex was set on the Google request>"
}
```

Each field must be a non-empty string, else `422 VALIDATION_ERROR`.

Behavior, in order:

1. Verify `id_token` (§7.1 "Verifying a Google ID token"), and require
   its `nonce` claim to equal the lowercase hex SHA-256 of the request's
   `nonce`. A token that fails either check → `401 UNAUTHENTICATED`.
   When the farm needs Google's keys and the JWKS endpoint is
   unreachable, times out or answers 5xx → `503 GOOGLE_UNAVAILABLE`.
   Any other answer it can't use (4xx, not JSON, no keys) →
   `500 INTERNAL`.
2. In one transaction: upsert the user `google:<keyed hash of sub>`
   (§3, §4) with no token, purge expired sessions, and insert the new
   session.

A blocked user still gets a session (§1.2.16). Response `200`, the same
as `POST /api/auth/apple`:

```json
{"session_token": "<43-char base64url>", "expires_at": "2027-01-04T07:00:00Z"}
```

#### `POST /api/auth/signout` — end this session

Deletes the session whose `token_hash` matches the bearer token, if
any. `204` whether or not a session matched, so a client can always
sign out cleanly. Allowed for blocked users.

#### `DELETE /api/account` — delete my account

App Review guideline 5.1.1(v), and Google Play's account deletion
requirement for the Android app. Session required; allowed for blocked
users. Deletes the account and everything it contributed: its sessions,
its Apple refresh token, its consents, its attribution, its label and
synonym candidates, its reports, and every source attributed to it with that
source's pose blob, clips and labels. Nothing attributed to it is kept
de-linked ("Client first" below covers sources it no longer holds the
attribution for).

The query parameter `contributions` is ignored. Older app builds send
`keep` or `delete`; any value, or none, gets the same full deletion.

**Client first.** Before calling this endpoint, the app deletes every
source it holds a key for, with `DELETE /api/sources/:id`. The farm
deletes every source attributed to the account itself (step 2), so this
step only matters for sources the account no longer holds the
attribution for: ones another account wrote last, and, for an account
that agreed only to the 30-day disclosure, ones past that window
(§1.2.17). Those remain as training data that no record links to the
user, though they can still be matched to a video of the same clip
(§9 Q9).

**Then the server**, in order, so a retry after a partial failure
finishes the job:

1. If `users.apple_refresh_token` is set, decrypt it and revoke it (a
   Google account never has one, so its deletion starts at step 2):
   `POST https://appleid.apple.com/auth/revoke`, form fields
   `client_id`, `client_secret` (§7.1), `token`,
   `token_type_hint=refresh_token`. Apple answers `200` both when it
   revokes the token and when the token was already invalid.
   Unreachable, timeout, or 5xx → `503 APPLE_UNAVAILABLE` with nothing
   deleted. Any other error is logged and deletion proceeds: the user's
   right to delete does not depend on Apple's answer.
2. Delete every source attributed to the user (§4): first its R2 blob
   and any staged upload, then the rows. Clips, labels, quarantine rows,
   training membership and attribution cascade, and the account's label
   and synonym candidates are deleted in the same transaction.
3. `DELETE FROM users WHERE id = $1`. Sessions, consents and reports
   cascade.

Response `204`. A retry after success gets `401` (the session is gone).
The idle-account job runs the same three steps for accounts idle
for 24 months (§1.2.17, §4), and so does the `account-deleted`
notification (steps 2 and 3).

#### `GET /api/auth/web` — the client IDs the `/forget-me` page signs in with

Public (§7.1). Response `200`, `Cache-Control: max-age=300`:

```json
{"apple_client_id": "com.example.turnip.web", "google_client_id": "1234-abc.apps.googleusercontent.com"}
```

Each is the configured `APPLE_WEB_CLIENT_ID` or `GOOGLE_CLIENT_ID`, or
`null` when unset; the page offers only the providers that are set.

#### `POST /api/account/forget` — delete an account or its recent contributions, from the web

The `/forget-me` page's deletion (§1.2.32). No session. Request:

```json
{
  "provider": "apple",
  "id_token": "<Apple or Google ID token for the web client>",
  "nonce": "<raw nonce; its SHA-256 hex was set on the sign-in request>",
  "delete": "contributions",
  "period": "week"
}
```

- `provider`: `apple` or `google`.
- `id_token`, `nonce`: non-empty strings.
- `delete`: `account` or `contributions`.
- `period`: with `contributions`, one of `day`, `week`, `month` or `all`;
  with `account`, absent or `null`.

Anything else → `422 VALIDATION_ERROR` with `details.field`.

Behavior, in order:

1. The provider must be configured (`APPLE_WEB_CLIENT_ID` or
   `GOOGLE_CLIENT_ID`), else `404 NOT_FOUND`.
2. Verify `id_token` (§7.1: "Apple on the web", or "Verifying a Google
   ID token"), and require its `nonce` claim to equal the lowercase hex
   SHA-256 of the request's `nonce`. A failure → `401 UNAUTHENTICATED`.
   Google's JWKS unreachable → `503 GOOGLE_UNAVAILABLE`, as at sign-in.
3. The account is the Apple `sub`, or `google:<keyed hash of sub>`
   (§3). No `users` row → `404 NOT_FOUND`
   (`details.reason = "no_account"`); nothing is created. A blocked
   account may delete (§1.2.16).
4. `account`: the steps of `DELETE /api/account`, from step 1. Response
   `204`; Apple unreachable → `503 APPLE_UNAVAILABLE` with nothing
   deleted.
5. `contributions`: with `since` = now minus 1, 7 or 30 days (no bound
   for `all`), delete every source attributed to the account with
   `attributed_at >= since`: first each pose blob and staged upload,
   then, in one transaction, the source rows still attributed to the
   account among those whose blobs were deleted (clips, labels,
   quarantine rows, training membership and attribution cascade). The
   same transaction deletes the account's label and synonym candidates
   with `submitted_at >= since`. Response `200`:

   ```json
   {"sources_deleted": 3}
   ```

   A blob store failure → `500 INTERNAL` with the rows kept, so a retry
   finishes the job.

An app that still holds a key for a deleted source gets `404` for it,
as after `DELETE /api/sources/:id`.

#### `POST /api/consent` — record agreement to the contribution disclosure

Session required. Request:

```json
{"disclosure_version": 3, "age_confirmed": true, "storefront_country": "USA"}
```

`storefront_country` is required: the App Store storefront's ISO
3166-1 alpha-3 code (§7.2 "Country backstop").

Refused first with `403 REGION_UNAVAILABLE` when `storefront_country`
is absent or `null` (`details.reason = "storefront_missing"`) or names
a storefront where contribution is off (`"storefront_blocked"`; §7.2
"Country backstop"). Then the usual session checks and the per-user
POST bucket (§7.2).

Validation: `disclosure_version` is an integer from 1 to 2147483647;
otherwise `422 VALIDATION_ERROR` with `details.field =
"disclosure_version"`. `age_confirmed` must be the JSON value `true`
(the user confirmed they are 16 or older); missing, `false` or any other
value is `422 VALIDATION_ERROR` with `details.field = "age_confirmed"`.
`storefront_country` is three ASCII letters in any case; any other
value (a string of another shape, a number, a boolean, an array or an
object) is `422 VALIDATION_ERROR` with
`details.field = "storefront_country"`.

Behavior: records the agreement in `consents`. Agreeing again to a
version already recorded keeps the first `agreed_at`. Any positive
version is recorded, but contribution writes need the current one.

Response `204`, no body.

**The gate.** `POST /api/sources`, `POST /api/clips` and
`POST /api/clips/:id/labels` answer `403 CONSENT_REQUIRED` unless the
account has a `consents` row with `disclosure_version >=
CURRENT_DISCLOSURE_VERSION` (configuration, default 3). The check runs
after authentication and rate limiting, before validation, and
`details.disclosure_version` carries the version the farm requires:

```json
{"error": {"code": "CONSENT_REQUIRED", "message": "...", "details": {"disclosure_version": 3}}}
```

Raising `CURRENT_DISCLOSURE_VERSION` asks every account to agree again
on its next contribution. An app release with the new wording has to
ship first, since an older app can only send the version it shows.

#### `POST /api/auth/apple/notifications` — Apple server-to-server notifications

Apple posts here when a user changes their Sign in with Apple account;
the URL is registered for the App ID in the Apple Developer account
(§9). No session; authenticity comes from Apple's signature. Body:

```json
{"payload": "<JWT signed by Apple>"}
```

Verify `payload` as an Apple JWT (§7.1); failure → `401`. The `events`
claim is documented as an object; parse it if it arrives as a
JSON-encoded string instead. Apple's documented shape:

```json
{
  "iss": "https://appleid.apple.com",
  "aud": "<APP_BUNDLE_ID>",
  "iat": 1508184845,
  "jti": "abede...67890",
  "events": {
    "type": "consent-revoked",
    "sub": "820417.faa325acbc78e1be1668ba852d492d8a.0219",
    "event_time": 1508184845
  }
}
```

By `events.type`, for the user `events.sub`:

- `consent-revoked` (the user stopped using Sign in with Apple for the
  app): delete all their sessions and set `apple_refresh_token = NULL`
  (Apple has already invalidated it). Contributions stay; the user can
  sign in again, or delete the account.
- `account-deleted` (the user deleted their Apple Account; Apple has
  invalidated all their tokens, and they can never sign in again to
  delete their data): run `DELETE /api/account` steps 2 and 3.
- `email-enabled`, `email-disabled`: ignored. These events carry an
  email address, which the farm never stores or logs.

An unknown `sub` or `type` is a no-op. Response `200` once handled;
`500` on a transient failure (e.g. R2 unreachable), since whether Apple
redelivers is undocumented (§9).

#### `POST /api/sources` — register a source, get the blob upload URL

Request:

```json
{
  "video_id": "<64-char lowercase hex>",
  "source_key": "<43-char base64url; generated by the client for this source>",
  "frame_count": 600,
  "sample_rate": 10.0,
  "keypoint_format": "tkp1",
  "pose_engine": "movenet-mp-lightning-384",
  "storefront_country": "USA"
}
```

`storefront_country` is required: the App Store storefront's ISO
3166-1 alpha-3 code (§7.2 "Country backstop"). `pose_engine` is optional
and defaults to `"movenet-mp-lightning-384"` when omitted or `null`.

Refused first with `403 REGION_UNAVAILABLE` when `storefront_country`
is absent or `null` (`details.reason = "storefront_missing"`) or names
a storefront where contribution is off (`"storefront_blocked"`; §7.2
"Country backstop"), then, after the session and rate-limit checks, with
`403 CONSENT_REQUIRED` unless the account agreed to the current
disclosure (§7.3 `POST /api/consent`).

Validation: `video_id` matches `^[0-9a-f]{64}$`; `source_key` is 43
base64url characters (§7.2); `frame_count > 0`; `sample_rate` in
`1..30` Hz (the normative client analysis range, POSE_FORMAT.md §6);
`keypoint_format` must be `tkp1` (anything else →
`422 UNSUPPORTED_FORMAT`); `pose_engine`, when present and non-null, must
be one of `movenet-mp-lightning-384`, `rtmpose-t-256x192`,
`rtmpose-s-256x192` (anything else → `422 VALIDATION_ERROR`);
`storefront_country` is three ASCII letters in any case (any other
non-null value → `422 VALIDATION_ERROR` with
`details.field = "storefront_country"`).

Behavior: upserts the source row per §4 (`r2_key =
poses/<video_id>.tkp1.gz`; `source_key_hash` set on insert and never
overwritten; `sha256` left for ingest), and records the caller in
`source_attribution` (§4). If the `video_id` is already claimed under a
different key → `409 SOURCE_ALREADY_CLAIMED` (the farm already holds
this source).

Response (`201` new, `200` re-registered):

```json
{
  "source_id": "<video_id>",
  "r2_key": "poses/<video_id>.tkp1.gz",
  "upload_url": "<presigned R2 PUT, 15-minute expiry>",
  "upload_expires_at": "2026-10-06T08:00:00Z",
  "blob_present": false
}
```

`blob_present` is true when the canonical blob is stored
(`sources.sha256 IS NOT NULL`); the client skips the PUT and goes
straight to clip submission. `frame_count` is the canonical 10 Hz count
(client computes it per POSE_FORMAT.md §6); clip windows submitted later are
validated against it, so the whole API speaks canonical indices.

The client then `PUT`s the `.tkp1.gz` blob to `upload_url` with
`Content-Type: application/gzip` and a `Content-MD5` (or
`x-amz-checksum-sha256`) checksum header — the URL rejects a checksum
mismatch at write time, which is the transport-integrity layer
(§1.2.10). The upload lands on a staging key; the ingest worker
resamples it to canonical 10 Hz, stores it at `r2_key`, sets
`sources.sha256`, and deletes the staged object. The client waits for
ingest (poll registration until `blob_present`, or retry clip
submission), then submits clips (§7.3 `POST /api/clips`). A source row
with no ingested blob yet is a harmless dangling row; it self-heals
when the client re-registers and uploads.

#### `POST /api/clips` — batch upsert clips + replace their label sets

Request:

```json
{
  "clips": [
    {
      "clip_id": "<uuidv4, client-minted>",
      "source_id": "<64-char hex>",
      "source_key": "<the source's key>",
      "start_frame": 120,
      "end_frame": 175,
      "auto_detected": true,
      "proposal_model_version": "trick-v1.3",
      "suggested_names": ["cork", "gainer"],
      "suggestions_withheld": false,
      "labels": [{"name": "cork", "origin": "model"}]
    }
  ]
}
```

`proposal_model_version` (default `null`), `suggested_names` (default
`[]`) and `suggestions_withheld` (default `false`) are the clip's
provenance (§1.2.18). Each `labels` entry is an object; `origin` is
required, one of `typed | vocabulary | model`. Every `name` must be
known (§1.2.25: its normalized form matches a taxonomy raw or canonical):
the first clip with an unknown name fails the
batch with `422 UNKNOWN_LABEL`, `details = {"index": <clip index>,
"field": "labels", "names": ["<unknown>", ...]}`, after the other body
checks and before any source is read.

After the session and rate-limit checks, an account that has not agreed
to the current disclosure gets `403 CONSENT_REQUIRED` (§7.3
`POST /api/consent`).

Behavior, in a single transaction:

1. For each clip: the source must exist, its `source_key` must match,
   and an existing `clip_id` must already belong to that source (clips
   never move between sources). Otherwise the whole batch fails with
   `404 NOT_FOUND`.
2. `0 <= start_frame < end_frame <= source.frame_count`, else
   `422 VALIDATION_ERROR` (with the batch index and field in `details`).
   Also `422`: an `origin` outside the three values; a non-empty
   `suggested_names`, `suggestions_withheld: true`, or a label with
   `origin: "model"` on a clip with no `proposal_model_version`; or a
   label with `origin: "model"` on a clip with
   `suggestions_withheld: true` (nothing was shown to keep).
3. **Blob verification** (once per distinct source in the batch): the
   canonical blob must be ingested — `sources.sha256 IS NULL` →
   `422 BLOB_MISSING` (the client waits for ingest, re-uploads via
   `POST /api/sources`, and retries). Otherwise fetch the R2 object at
   `r2_key` and compare its SHA-256 against `sources.sha256`; a
   mismatch → `422 BLOB_DIGEST_MISMATCH`. The farm verifies two blobs
   at a time across all requests and queues eight more; past that the
   batch gets `429 RATE_LIMITED` with `Retry-After` and writes nothing.
4. Upsert the clip rows (§4).
5. Replace each clip's label set (§5); `labels` is optional per clip and
   may be `[]` (clears the set).
6. Record the caller in `source_attribution` for each distinct source
   (§4).

Response `200`:

```json
{
  "clips": [
    {"clip_id": "<uuid>", "labels": [{"name": "cork", "origin": "model"}], "taxonomy_version": 3}
  ]
}
```

`labels` entries are trimmed; blank entries are dropped;
case-insensitive duplicates are deduped before insert (§5).

#### `POST /api/clips/:id/labels` — replace one clip's label set

Request:

```json
{
  "source_key": "<the key of the clip's source>",
  "labels": [
    {"name": "hook", "origin": "vocabulary"},
    {"name": "scoot", "origin": "vocabulary"},
    {"name": "gainer", "origin": "typed"},
    {"name": "cartfull", "origin": "vocabulary"}
  ]
}
```

Behavior: `403 CONSENT_REQUIRED` as on `POST /api/clips`; then the clip
must exist and `source_key` must match its source (`404` otherwise); labels validate as in `POST /api/clips` against the
clip's stored provenance, and an unknown name is
`422 UNKNOWN_LABEL` with `details = {"field": "labels", "names": [...]}`,
checked before the ownership lookup; runs the §5 replacement for that clip only
and records the caller in `source_attribution` (§4). Idempotent:
submitting the current set is a no-op semantically.

Response `200`:

```json
{"clip_id": "<uuid>", "labels": [{"name": "hook", "origin": "vocabulary"}, "..."], "taxonomy_version": 3}
```

There is no "list my sources" endpoint: the farm doesn't know which
sources are whose (§1.2.17). The client knows, from the source keys it
holds.

#### `POST /api/labels/candidates` — suggest names the vocabulary lacks

Session required; per-user POST bucket (§7.2). Not gated on consent:
it stores no pose and no account id. Request:

```json
{"names": ["raiz", "butterfly twist"]}
```

Validation: `names` is an array of 1 to 20 strings, each 1 to 64
characters after trimming; otherwise `422 VALIDATION_ERROR` with
`details.field = "names"` (and `details.index` for a bad entry).

Behavior: known names (§1.2.25) are skipped. Each other name is stored
with runs of whitespace collapsed to one space, in `label_candidates`
with the caller's `account_hash` (§1.2.25), once per account and name,
case-insensitively; resubmitting
keeps the first `submitted_at`. The app sends a typed name here when
the user names a clip with something the vocabulary lacks, and labels
the clip with vocabulary names only.

Response `202`, no body.

#### `POST /api/labels/synonyms` — suggest that two names are one trick

Session required; per-user POST bucket (§7.2). Not gated on consent
(§1.2.29). Request:

```json
{"synonyms": [{"name": "cartwheel full twist", "same_as": "cartfull"}]}
```

`name` is the name to go under `same_as`, the name the user kept.
Either may be outside the vocabulary.

Validation: `synonyms` is an array of 1 to 20 objects, each with
`name` and `same_as` strings of 1 to 64 characters after trimming whose
normalized forms (§1.2.25) differ; otherwise `422 VALIDATION_ERROR`
with `details.field = "synonyms"` (and `details.index` for a bad
entry).

Behavior: a pair whose two names already resolve to one canonical is
skipped, each name resolving as a label's does in the export (§6):
through the greatest-version raw mapping first, else as a canonical
itself. Each other
pair is stored with runs of whitespace collapsed to one space, in
`synonym_candidates` with the caller's `account_hash` (§1.2.25), once
per account and ordered pair, case-insensitively; resubmitting keeps
the first `submitted_at`. Nothing changes in the vocabulary until the
maintainer runs `labels:merge` (§1.2.29).

Response `202`, no body.

#### `GET /api/sources/:id` — source with confirmed clips + labels

`Source-Key` header required. Response `200` (`404` if missing or the
key doesn't match):

```json
{
  "source": {
    "id": "<video_id>",
    "frame_count": 600,
    "sample_rate": 10.0,
    "keypoint_format": "tkp1",
    "pose_engine": "movenet-mp-lightning-384",
    "sha256": "<canonical blob digest; null until ingested>",
    "trained_in": ["trick-v1.3", "trick-v1.4"],
    "created_at": "2026-10-06T07:00:00Z",
    "updated_at": "2026-10-06T07:00:00Z"
  },
  "clips": [
    {
      "id": "<uuid>",
      "start_frame": 120,
      "end_frame": 175,
      "auto_detected": true,
      "proposal_model_version": "trick-v1.3",
      "suggested_names": ["cork", "gainer"],
      "suggestions_withheld": false,
      "labels": [
        {"name": "cork", "origin": "model", "taxonomy_version": 3, "created_at": "..."}
      ]
    }
  ]
}
```

This is the reinstall-reconciliation read. The client reads the source
keys left in its Keychain (stored per `video_id`), recomputes the
`video_id`s of the videos it still has, and pulls each matching
source's clips + labels, adopting the server's clip IDs into its
rebuilt local state (master plan §5.1).

It is also the impact read. `trained_in` lists the promoted model
versions whose training set held this source (`model_training_sources`,
§1.2.20), oldest first; `[]` until a model trains on it. The app reads
it for the sources it holds keys for, to tell the user which models
their contributions went into.

#### `GET /api/sources/:id/pose` — owner-only pose blob download

`Source-Key` header required. Response `200` (`404` if missing or the
key doesn't match):

```json
{
  "url": "<presigned R2 GET for poses/<id>.tkp1.gz, 15-minute expiry>",
  "expires_at": "2026-10-06T08:00:00Z"
}
```

Used by a device that no longer holds the local video but still holds
the key (e.g. reinstall restore) to render skeleton previews from
keypoints alone. Presigned per request, scoped to the single blob; the
key requirement is what keeps one contributor's pose sequences from
ever being downloadable by another.

#### `DELETE /api/sources/:id` — owner-only hard delete

`Source-Key` header required. Deletes the R2 blob, then the source row;
clips, labels, quarantine rows, and attribution cascade. `204` on
success (`404` if missing or the key doesn't match). This is the "keep
forever, user-deletable" retention posture (master plan §4): deletable
by whoever holds the key.

#### `GET /api/models/current` — trick-model manifest

Public: no session (§7.1). Response `200`:

```json
{
  "version": "trick-v1.2",
  "model_type": "trick-detection",
  "taxonomy_version": 3,
  "r2_key": "models/trick-v1.2.mlmodelc.zip",
  "url": "<presigned R2 GET, 15-minute expiry>",
  "sha256": "<64-char hex of the artifact bytes>",
  "byte_size": 48203110,
  "min_client_version": "2.4.0",
  "input_desc": {"layout": "T×52", "channels": "gap-channel pose features", "rate_hz": 10},
  "output_desc": {"segments": "source-frame coordinates", "trick_names": "string[]", "name_scores": "number[]", "is_combo": "derived"},
  "holdout_report_r2_key": "reports/trick-v1.2-holdout.json",
  "training_run_id": "run-20261006-01",
  "val_metrics": {"seg_map_05": 0.62, "name_accuracy": 0.81},
  "name_metrics": {
    "cork": {"precision": 0.88, "recall": 0.79, "holdout_count": 24, "train_count": 310},
    "gainer": {"precision": 0.9, "recall": 0.84, "holdout_count": 31, "train_count": 412}
  },
  "vocabulary": [
    {"canonical": "cork", "aliases": ["cork", "corkscrew"]},
    {"canonical": "gainer", "aliases": ["gainer"]}
  ],
  "promoted_at": "2026-10-06T06:00:00Z"
}
```

`vocabulary` is built from `label_taxonomy` at the model's
`taxonomy_version`: one entry per canonical name, `aliases` = every raw
string mapped to it. `name_metrics` is the `models` column as published
(§3): per canonical name the model knows, holdout precision and recall
and the holdout and training example counts — the app's "how well the
model knows this trick", and its list of tricks the model is still
learning. The client verifies the download against `sha256` before
installing. `404 NO_MODEL` when nothing has been promoted yet.

The response is the same for every caller until the next promotion, so
it is served with an `ETag` of the model `version` and
`Cache-Control: max-age=300`. The presigned `url` inside it is valid
for 15 minutes, longer than the cache lifetime.

#### `GET /api/taxonomy/current` — the current vocabulary

Public: no session (§7.1). The vocabulary at the farm's current
`taxonomy_version` (§1.2.8), independent of any model, so the app can
suggest and group names before the first promotion and pick up
curation between promotions. Response `200`:

```json
{
  "taxonomy_version": 7,
  "vocabulary": [
    {"canonical": "cork", "aliases": ["cork", "corkscrew"]},
    {"canonical": "gainer", "aliases": ["gainer"]}
  ]
}
```

Same entry shape as the manifest's `vocabulary`, assembled the same way:
each raw string resolves through its greatest `taxonomy_version`
mapping (so a renamed canonical lists its old name as an alias, §3).
Served with an `ETag` of the `taxonomy_version` and
`Cache-Control: max-age=3600`. Always `200`: the seed migration defines
version 1.

#### `GET /api/stats` — community totals and daily series

Public: no session (§7.1). Aggregate-only totals and daily series for
the public site's stats section: user signups and labeling
contributions over the last 90 UTC days, including today. Every count
is rounded down to a multiple of 5, so 1–4 reads 0 (§1.2.26). Response
`200`:

```json
{
  "totals": {"users": 10, "sources": 45, "clips": 210, "labels": 530},
  "users_by_day": [{"date": "2026-10-29", "count": 0}],
  "labels_by_day": [{"date": "2026-10-29", "count": 5}]
}
```

Each series has one row per UTC day for the window, including days
with no rows, so the frontend draws one bar per day. Bucketing is
UTC-explicit (`(created_at AT TIME ZONE 'UTC')::date`), independent of
the session timezone. Counts include every row, quarantined or not:
this is community activity, not the training set (§6's quarantine
exclusion does not apply). The queries never join
`source_attribution` or any other per-account link, so no response can
tie a contribution to an account (§1, §1.2.17). Served with
`Cache-Control: max-age=60` and no ETag — the payload has no single
version to hash. Always `200`: an empty farm reports zeros.

#### `POST /api/models` — pipeline publishes the champion (service key)

Request:

```json
{
  "version": "trick-v1.2",
  "taxonomy_version": 3,
  "r2_key": "models/trick-v1.2.mlmodelc.zip",
  "sha256": "<64-char hex>",
  "byte_size": 48203110,
  "min_client_version": "2.4.0",
  "input_desc": {"layout": "T×52", "channels": "gap-channel pose features", "rate_hz": 10},
  "output_desc": {"segments": "source-frame coordinates", "trick_names": "string[]", "name_scores": "number[]", "is_combo": "derived"},
  "holdout_report_r2_key": "reports/trick-v1.2-holdout.json",
  "training_run_id": "run-20261006-01",
  "val_metrics": {"seg_map_05": 0.62, "name_accuracy": 0.81},
  "name_metrics": {
    "gainer": {"precision": 0.9, "recall": 0.84, "holdout_count": 31, "train_count": 412}
  },
  "training_source_ids": ["<64-char hex>", "..."]
}
```

`training_source_ids` (optional, at most 1000) names the exported
sources the model trained on: the export rows' `source_id`. A model that
trained on more sends the rest first with
`POST /api/models/training-sources`, below.
`training_segment_ids` is no longer read (training segments are removed,
§1.2.24); a body that still carries it is accepted, and those ids record
nothing.

Behavior: inserts per §4 with `promoted_at = now()`, and in the same
transaction records `training_source_ids` and the pages sent ahead for
this `version` and `sha256` in `model_training_sources` (§4), skipping
ids whose source no longer exists, then deletes the version's pages. The
model is current only once that transaction commits, so it is never
current with part of its list. Pages sent for another `sha256` (an
earlier attempt with another artifact) are not recorded. An existing
`version` → `409 VERSION_EXISTS` (bump the version instead), with
nothing recorded. A rollback publish (`TRAINING_DESIGN.md` §8) sends
the re-promoted champion's own source list. Response `201`:
`{"id": "<uuid>", "version": "...", "promoted_at": "...",
"training_sources_recorded": 1287}`, counting the inline ids and the
pages.

#### `POST /api/models/training-sources` — a page of training sources ahead of a publish (service key)

Request:

```json
{"version": "trick-v1.2", "sha256": "<64-char hex of the artifact>", "training_source_ids": ["<64-char hex>", "..."]}
```

At most 1000 ids per page; send as many pages as needed, then
`POST /api/models` with the same `version` and `sha256`. Ids of sources
that no longer exist are skipped, and a page sent twice stages nothing
new, so a retried publish re-sends every page. A `version` that is already
published → `409 VERSION_EXISTS`, with nothing staged. Pages no publish
takes are deleted a day after they arrive. Response `200`:
`{"version": "trick-v1.2", "training_sources_staged": 1000}`, the ids
this page added.

#### `GET /api/labels/export?since=` — training pull (service key)

Serves whole recordings: one row per label row, that is, per
(source, clip, label), each carrying its source's canonical `TKP1` blob
(POSE_FORMAT.md). `since` is the opaque cursor from the previous
response's `next_cursor` (the §6 `(row_cursor, clip_id, trick_name)`
triple, encoded opaquely); omit it for a full pull, which is how every
dataset is built (§6). A malformed cursor, including a `[segment_id]`
cursor from the removed segment export (§1.2.24), is
`422 VALIDATION_ERROR`. Quarantined sources and sources not yet ingested
are excluded; rows are ordered by cursor ascending, at most 10000 per
page (§1.2.23).

The response, exactly (the contract turnip-ml builds against):

```json
{
  "rows": [
    {
      "source_id": "<video_id>",
      "r2_key": "poses/<video_id>.tkp1.gz",
      "blob_sha256": "<64-char hex of the stored .tkp1.gz bytes>",
      "pose_engine": "movenet-mp-lightning-384",
      "holdout": false,
      "clip_id": "<uuid>",
      "start_frame": 120,
      "end_frame": 175,
      "proposal_model_version": "trick-v1.3",
      "suggested_names": ["cork", "gainer"],
      "suggestions_withheld": false,
      "trick_name": "Cork",
      "canonical": "cork",
      "origin": "model",
      "taxonomy_version": 3
    }
  ],
  "taxonomy": [
    {"raw": "corkscrew", "canonical": "cork", "taxonomy_version": 3}
  ],
  "trick_contributors": [
    {"canonical": "cork", "contributors": 12},
    {"canonical": "gainer", "contributors": 3}
  ],
  "contributor_minimum": 0,
  "next_cursor": "<opaque>"  // non-null when rows is non-empty; null only on an empty page
}
```

Row fields:

- `source_id` (string, 64-char lowercase hex): the source's video id.
  Training splits train and holdout by source, and `POST /api/models`
  and `POST /api/quarantine` take these ids back.
- `r2_key` (string), `blob_sha256` (string, 64-char lowercase hex, never
  null): the source's whole-recording canonical 10 Hz `TKP1` blob,
  `poses/<video_id>.tkp1.gz`, and the SHA-256 of its stored (gzipped)
  bytes. The training job fetches it from R2 itself and verifies the
  digest. Every row of a source carries the same pair.
- `holdout` (boolean): the source is the maintainer's curated holdout
  (§1.2.28). Evaluate on it; never train on it. The same on every row
  of a source.
- `clip_id` (string, UUID), `start_frame`, `end_frame` (integers): the
  clip window in source frames of the canonical blob, end exclusive
  (`0 <= start_frame < end_frame`). Frames outside every clip of a
  source are unlabeled background.
- `proposal_model_version` (string or null), `suggested_names` (string
  array), `suggestions_withheld` (boolean): the clip's provenance
  (§1.2.18), repeated on each of its label rows.
- `trick_name` (string): the label as the user gave it, trimmed. A clip
  with N labels is N rows sharing `clip_id`.
- `canonical` (string or null): the farm's resolution of `trick_name`
  by its normalized form (§1.2.25): the greatest-version canonical of a
  matching raw, else a matching canonical itself, else `null` (a
  pre-§1.2.25 free-text label). Use `canonical` rather than looking
  `trick_name` up in `taxonomy`: an exact raw lookup misses a name
  accepted through a canonical with no raw row, or one with different
  spacing or case.
- `origin` (`"typed"`, `"vocabulary"` or `"model"`), `taxonomy_version`
  (integer): the label's provenance (§1.2.18).

No row carries an account id or anything derived from one (§1.2.17).

Whole-dataset fields, the same on every page:

- `taxonomy`: the whole `label_taxonomy` table (`raw → canonical` per
  version), so the training job can canonicalize without a second call.
  Shipping only "the versions present in `rows`" would silently unmap a
  raw string whose labels all sit at an old version (versions are
  append-only: a bump adds only new or changed mappings, which the
  `(raw, taxonomy_version DESC)` lookup assumes). The table is small;
  it ships on every page. The training job pins to the greatest version
  in it, so curation applies at the next run (maintainer decision
  2026-10-14).
- `trick_contributors`: per canonical trick under the current taxonomy,
  sorted by `canonical`, the number of distinct accounts whose exported,
  non-quarantined, non-holdout rows carry it, counted through each row's
  source attribution (§1.2.27, §1.2.28, §6). A canonical absent from the list has 0
  known contributors. A label with a `null` canonical appears as its
  normalized name.
- `contributor_minimum` (integer): the hold-back threshold. turnip-ml
  trains a trick only when its `contributors >= contributor_minimum`
  (§9 Q8). Currently 0: the hold-back is off and every trick trains
  (§1.2.27).

#### `POST /api/quarantine` — pipeline reports regressing sources (service key)

Request:

```json
{
  "source_ids": ["<64-char hex>", "..."],
  "reason": "fixture regression: challenger 0.61 < champion 0.66",
  "metrics": {"challenger": 0.61, "champion": 0.66}
}
```

`source_ids` is required: a non-empty array of at most 10000 source ids
(the export rows' `source_id`), else `422 VALIDATION_ERROR`.
`segment_ids` is no longer read (training segments are removed,
§1.2.24), so a body carrying only `segment_ids` is a `422`.

Inserts one `data_quarantine` row per id (`reason`, `metrics` JSONB
object; the farm assigns `id` and `quarantined_at`). Ids that already
have an open quarantine are skipped — the `data_quarantine_open_uniq`
partial index makes resubmission a no-op, not an error
(`ON CONFLICT ... DO NOTHING`). Unknown source ids are reported, not
fatal: a source can be owner-deleted between the pipeline's export pull
and this call, and quarantining a deleted source is meaningless.
Response `200`:

```json
{"quarantined": ["<id>", "..."], "already_open": ["<id>"], "unknown": ["<id>"]}
```

The id list is explicit, not a farm-side time window: the pipeline
builds it from a `since=<watermark>` export pull taken after the
dataset pull (every source with a label row changed since the
watermark, including relabels of old sources — `TRAINING_DESIGN.md`
§7). The farm doesn't know the pipeline's watermark, and the Discord
alert and the quarantine list must be the same list (maintainer
decision 2026-10-14 on #19).

#### `POST /api/quarantine/:source_id/release` — maintainer releases (service key)

The review queue marks a row released (good data): sets `resolved_at =
now()`, `resolution = 'released'` on the open quarantine row, and the
source rejoins the export on the next pull. `404` when no open
quarantine row exists for the source. Response `200`:
`{"source_id": "<id>", "resolution": "released"}`.

#### `POST /api/quarantine/:source_id/purge` — maintainer purges (service key)

The review queue marks a row purged (bad data): sets `resolved_at =
now()`, `resolution = 'purged'`, then hard-deletes the source row —
cascades to clips/labels, and the R2 blob is deleted too (§1.2.3), so
poisoned data is gone entirely rather than merely excluded. R2 is
deleted before the row (the `DELETE /api/sources/:id` order); if
either delete throws, the source row survives so the call can be
retried. `404` when no open quarantine row exists. Response `204`.

#### `GET /auth/login`, `GET /auth/callback`, `POST /auth/logout`, `POST /auth/events` — admin sign-in (auth service)

The routes auth's web-app contract asks for (its §7.6), outside `/api`
because auth's deployment registers their URLs; like `/api`, an unknown
`/auth` path is a JSON `404`, never the web client. All answer `404`
when admin sign-in isn't configured. §7.1 "Admin" has the rules.
- `GET /auth/login`: `302` to auth's authorize endpoint, with auth's
  short-lived login cookie.
- `GET /auth/callback`: finishes the sign-in. Success: `302 /admin`
  with the session cookie. Failure: `302 /admin?signin=<reason>`, one
  of `failed`, `unavailable`, `forbidden` (no `admin` role) or
  `mfa_required`, which the page explains.
- `POST /auth/logout`: same origin only. Deletes the session, revokes
  its refresh token, clears the cookie and answers `303` to auth's
  logout, which returns to `/admin`.
- `POST /auth/events`: a Security Event Token from auth, at most
  64 KiB. `204` when handled or ignored; `422 VALIDATION_ERROR` when it
  doesn't verify; `503 AUTH_UNAVAILABLE` when auth's keys can't be
  fetched, so auth retries.

#### `GET /api/admin/session` — the signed-in admin (admin session)

Response `200`: `{"username": "alice", "role": "admin"}`; `401` without
a live admin session. The page reads it to know whether to offer
sign-in.

#### `GET /api/admin/sources?holdout=&cursor=` — browse sources (admin session)

The holdout page's source list (§1.2.28), newest first. `holdout` is
`all` (the default), `true` (holdout only) or `false` (not holdout);
`cursor` is the previous page's `next_cursor`. Pages hold 50 sources
(a deployment constant, as in §1.2.23), keyset-ordered by
`(created_at, id)` descending, so sources registered in one
transaction still page in a total order. A bad `holdout` or `cursor`
is `422 VALIDATION_ERROR` with `details.field`. Response `200`:

```json
{
  "sources": [
    {
      "id": "<video_id>",
      "created_at": "2026-11-02T10:00:00.000001Z",
      "ingested_at": "2026-11-02T10:00:41.000001Z",
      "frame_count": 600,
      "sample_rate": 30.0,
      "ingested": true,
      "holdout": false,
      "quarantined": false,
      "clips": [
        {"id": "<uuid>", "start_frame": 120, "end_frame": 175, "names": ["cork", "gainer"]}
      ],
      "label_name": "IMG_7402.MOV",
      "eval_group": "camera-roll",
      "engines": ["movenet", "rtmpose-s+cal"],
      "eval_clips": [
        {"id": "<uuid>", "start_frame": 48, "end_frame": 81, "names": ["cork"], "status": "draft"}
      ]
    }
  ],
  "next_cursor": "<opaque, or null on the last page>"
}
```

`created_at` is the source's registration time and `ingested_at` its
last ingest (§3; `null` before the first, and for sources ingested
before the farm recorded the time); `ingested` says whether the
canonical blob is stored (`sha256` set). `quarantined` is an open quarantine row.
`clips` is ordered by window; `names` is the clip's distinct label
names. `label_name` and `eval_group` come from `source_eval_meta` (`null`
for contributor sources); `engines` lists alternate pose-engine blobs in
`source_poses` for side-by-side comparison; `eval_clips` lists maintainer
draft/confirmed evaluation windows from `eval_draft_clips` (kept separate
from `clips`/`labels` so drafts never enter `GET /api/labels/export`).
Nothing here comes from `source_attribution` or names an account (§8).

#### `PUT /api/admin/sources/:id/holdout`, `DELETE …` — set or clear the holdout flag (admin session)

`PUT` flags the source as holdout, `DELETE` clears the flag: the same
write as `bun run sources:holdout` (§1.2.28), so a change moves
`updated_at` and reaches the export cursor, and setting the state the
source already has changes nothing. Same origin only (§7.1 "Admin").
`404` for an unknown source.
Response `200`: `{"source_id": "<id>", "holdout": true, "changed": true}`.

#### `GET /api/admin/sources/:id/pose?engine=&format=tkp1|people` — a source's pose blob (admin session)

The canonical `poses/<id>.tkp1.gz` bytes as stored (or, when `engine` is
set, the `source_poses` blob `poses/<id>/<engine>.tkp1.gz` for that pose
engine), `Content-Type: application/gzip`, for the page's player to
decode (POSE_FORMAT.md). When `format=people` is passed (default `tkp1`),
the farm derives the optional multi-person sidecar key by replacing the
`.tkp1.gz` suffix of the database-verified `r2_key` with
`.people.jsonl.gz` (e.g. `poses/<id>/<engine>.people.jsonl.gz`,
POSE_FORMAT.md §13) and streams it with the same `Content-Type`,
`nosniff`, `no-store`, and `MAX_CANONICAL_BLOB_BYTES` cap.
The farm streams the blob from R2 through to the browser rather than
presigning a URL: a browser fetch of a presigned R2 URL needs a CORS rule
on the bucket, which the app's downloads don't, and the farm already reads
canonical blobs under the `MAX_CANONICAL_BLOB_BYTES` cap. `422 VALIDATION_ERROR`
when `engine` exceeds 64 chars or `format` is neither `tkp1` nor `people`;
`404 NOT_FOUND` for an unknown source, an unknown engine, or a missing
`format=people` sidecar; `422 BLOB_MISSING` when the source isn't ingested
yet or its `.tkp1.gz` blob is gone from R2; `422 BLOB_TOO_LARGE` when its
declared size is over the cap. A blob that passes the cap without
declaring its size is cut off mid-response.

#### `PUT /api/admin/sources/:id/eval-clips` — replace a source's evaluation trick windows (admin session)

Replaces the `eval_draft_clips` rows for a source in one transaction
(and optionally updates `source_eval_meta` when `label_name` and
`eval_group` are supplied). Same origin only (§7.1 "Admin"). Validates
`0 <= start_frame < end_frame <= frame_count`, `status` in
`("draft", "confirmed")`, and trimmed non-empty trick names (`<= 64`
chars). `404` for an unknown source; `422 VALIDATION_ERROR` for invalid
frames or names. Response `200`: `{"source_id": "<id>", "eval_clips": [...]}`.

#### `GET /api/admin/labels-export?include_drafts=false|true` — export `labels.json` (admin session)

Exports all sources with `source_eval_meta` in the `EvaluationManifest`
`labels.json` format consumed by `TrickDetectionEvaluationTests` and
`PoseModels/spike/report_spike.py`:
`{"clips": [{"video": "<label_name>", "group": "<eval_group>", "tricks": [{"window": [start_s, end_s], "names": [...]}]}]}`.
By default (`include_drafts=false`), only `confirmed` eval clips are
included.

#### `GET /api/admin/label-candidates?min=` — pending label candidates (admin session)

The labels page's list (§1.2.25): what `bun run labels:candidates`
prints, capped. One entry per name, case-insensitively, with the number
of distinct accounts that sent it, most first; `min` (default 1) keeps
names at least that many accounts sent. At most 100 names (a deployment
constant, as in §1.2.23): those most accounts sent, ties in name order.
`truncated` says more names meet `min`. A bad `min` is `422
VALIDATION_ERROR` with `details.field = "min"`. Response `200`:

```json
{
  "candidates": [
    {
      "name": "backflip",
      "accounts": 3,
      "first_submitted_at": "2026-11-19T10:00:00.000001Z"
    }
  ],
  "truncated": false
}
```

Counts only: no `account_hash` and no account id (§8).

#### `POST /api/admin/label-candidates/promote` — promote a trick name (admin session)

The same promotion as `bun run labels:promote` (§1.2.25), in one
transaction. Same origin only (§7.1 "Admin"). Request:

```json
{"name": "backflip", "canonical": "backflip"}
```

`name` is a string of 1 to 64 characters after normalization (§1.2.25);
`canonical` is optional (defaults to `name`; if supplied and non-null,
must also be 1 to 64 characters after normalization). Otherwise `422
VALIDATION_ERROR` with `details.field`. If `canonical` already resolves
to a canonical in the vocabulary, that canonical spelling is kept.
Response `200`:

```json
{
  "promoted": true,
  "name": "backflip",
  "canonical": "backflip",
  "taxonomy_version": 8,
  "candidates_dropped": 2,
  "synonyms_dropped": 0
}
```

A `name` already in the vocabulary changes nothing and answers
`{"promoted": false, "name": …, "canonical": …}`.

#### `GET /api/admin/synonyms?min=` — synonym candidates (admin session)

The synonyms page's list (§1.2.29): what `bun run labels:synonyms`
prints, capped. One entry per ordered pair, case-insensitively, with the
number of distinct accounts that sent it, most first; `min` (default 1)
keeps pairs at least that many accounts sent. At most 100 pairs (a
deployment constant, as in §1.2.23): those most accounts sent, ties in
name order. `truncated` says more pairs meet `min`; raising `min` reaches
the pairs more accounts agree on. A bad `min` is `422 VALIDATION_ERROR`
with `details.field = "min"`. Response `200`:

```json
{
  "synonyms": [
    {
      "name": "cartwheel full twist",
      "same_as": "cartfull",
      "accounts": 3,
      "name_canonical": null,
      "same_as_canonical": "cartfull",
      "first_submitted_at": "2026-11-19T10:00:00.000001Z"
    }
  ],
  "truncated": false
}
```

`name_canonical` and `same_as_canonical` are the canonical each name
resolves to now, resolving as a label's does in the export (§6), or
`null` for a name the vocabulary lacks; a
pair something other than a merge has since made one trick, such as a
`labels:promote`, shows the same canonical on both sides.
`first_submitted_at` is the earliest `submitted_at` of the pair's rows.
Counts only: no `account_hash` and no account id (§8).

#### `POST /api/admin/merges` — merge two tricks (admin session)

The same merge as `bun run labels:merge` (§1.2.29), in one transaction.
Same origin only (§7.1 "Admin"). Request:

```json
{"name": "cartwheel full twist", "same_as": "cartfull"}
```

`name` and `same_as` are strings of 1 to 64 characters whose
normalized forms (§1.2.25) differ; otherwise `422 VALIDATION_ERROR`
with `details.field`. Either may be outside the vocabulary. Response
`200`:

```json
{
  "merged": true,
  "name": "cartwheel full twist",
  "canonical": "cartfull",
  "taxonomy_version": 8,
  "remapped": 1,
  "synonyms_dropped": 2,
  "candidates_dropped": 1
}
```

`canonical` is the trick both names now resolve to. Two names already
one trick change nothing and answer `{"merged": false, "name": …,
"canonical": …}`, as setting a holdout flag a source already has does.

#### `POST /api/reports` — report a bad label/clip

Request:

```json
{"target_type": "clip", "target_id": "<uuid>", "reason": "wrong trick name"}
```

`target_type` ∈ `source | clip | label`. Response `201`:
`{"id": "<report uuid>"}`. Reports are a moderation queue for future
use; they do not change training data by themselves. A report is
deleted 30 days after it is filed (§1.2.17, §4), reviewed or not.

## 8. What the farm never accepts or stores

Restating the privacy boundary (master plan §1) as an implementation
checklist:

- No video pixels, audio, thumbnails, or contact sheets — in any table,
  blob, log, or error payload.
- No location, EXIF, photo-library identifiers, or device identifiers.
  The `PHAsset.localIdentifier` **never leaves the device**; the farm
  sees only its SHA-256-derived digest, which it cannot reverse. The
  App Store storefront's country, or on Android the device's region
  (§7.2 "Country backstop"), is read only to refuse a request; it is
  never stored or logged.
- No Apple profile data beyond the `sub` claim: no name, no email.
  Identity tokens and email notifications carry an email address; it is
  discarded unread.
- No Google profile data. Google's ID tokens carry the account's email,
  name and picture, which are discarded unread. Google's `sub` is kept
  only as a keyed hash, never as itself (§1.2.31).
- The `/forget-me` page loads no Apple or Google script until the
  visitor chooses what to delete, and its deletion request keeps
  nothing: no session, no token (§1.2.32).
- No free-text label names: labels come only from the vocabulary, and
  a candidate name or synonym pair is kept 30 days under a keyed hash
  of the account, never its id (§1.2.25, §1.2.29).
- No app profile state: no achievements, levels, progress, scores,
  gallery grouping, highlights, favorites, spots, or which clips show
  the user (§1.2.21). Provenance fields (§1.2.18) say how a label was
  made, never who made it.
- R2 keys contain only the opaque source ID
  (`poses/<video_id>.tkp1.gz`); presigned URLs are per-request,
  single-blob, short-lived.
- Credentials are stored only in protected form: session tokens as
  SHA-256 hashes, Apple refresh tokens AES-256-GCM encrypted (§3).
- Request logs and error payloads never contain Apple identity tokens,
  authorization codes, refresh tokens, Google ID tokens, session tokens,
  source keys, or pose data.
- Contributions carry no account identifier. The only link is
  `source_attribution`, kept until the account is deleted (§1.2.17),
  and no other copy of it may outlive a deletion by more than 30 days:
  - **Logs:** request logs never record a user ID or session ID next to
    a source or clip ID. The farm's logs and the reverse proxy's access
    logs are kept 30 days at most.
  - **Backups:** database backups are kept 30 days at most, so a
    deleted account leaves the backups within 30 days.
  - **Alerts:** anti-poisoning alerts name sources and counts, never
    accounts. The maintainer reads attribution from the database.
  - **Exports:** nothing exported to training carries an account
    identifier (§6); the export counts contributors per trick but sends
    only the counts (§1.2.27).
  - **Reports:** deleted 30 days after they are filed, since the
    reporter is usually the target's contributor (§1.2.17).
- Consent is recorded per account and disclosure version (`consents`),
  and contribution requires the current version and a 16+ confirmation
  (§7.3 `POST /api/consent`).
- Account deletion (§7.3) removes the account, its sessions, its Apple
  token, its consents, its attribution, its label and synonym candidates
  and reports, and every contribution attributed to it or still keyed on
  the device: the pose blob, clips and labels. Nothing derived from
  them is kept de-linked (training segments are removed, §1.2.24).
  There is one way to delete an account and it deletes everything; the
  `contributions` query parameter is ignored. Accounts idle for 24
  months, and accounts whose Apple account was deleted, are deleted the
  same way (§1.2.17). Data deleted outright leaves the next training
  dataset, because training rebuilds from a full pull (§6). Two things
  outlive it, and the disclosure says so (§7.1): database backups, for
  at most 30 days, and models already trained on it.
  Models already trained on it are treated as anonymous, pending the
  assessment in §9 Q8.
- Contribution is switched off in the EU, EEA and UK: the app hides it
  on those App Store storefronts, and the farm, as a backstop, refuses
  a contribution request that names one of those storefronts or names
  none (§7.2 "Country backstop"). The country is client-supplied, so
  the backstop can't catch a client that lies about it.

### 8.1 Planned changes (privacy plan, 2026-11)

The maintainer's privacy plan changes the farm before contribution goes
live. Items move out of this list into the sections above as they are
built; until then, the sections above describe the code. The app side
is in turnip-ios `CONTRIBUTION_DESIGN.md` §8.1.

- **Kept training data.** *Withdrawn 2026-11* (§1.2.24): the farm
  keeps no training data de-linked after an account is deleted, so
  there is no kept set to make a commitment about.

## 9. Open questions

1. **Pipeline key management.** Who issues and rotates
   `TURNIP_PIPELINE_KEY`, and where is it stored? (Ops decision.)
2. **Reputation formula.** *Settled by §1.2.17:* reputation is not
   computed from contributions, which keep no lasting account link, and
   `users.reputation` stays unused. Any future per-account signal has
   to come from account-level events, such as confirmed reports.
3. **Apple token verification cost.** *Resolved:* identity tokens are
   verified once, at sign-in; requests carry farm session tokens
   (§1.2.14, §7.1).
4. **R2 topology.** Bucket, region, and presigned-URL TTL policy are ops
   details not specified here (15-minute TTLs assumed above).
5. **Taxonomy curation.** Who canonicalizes new names and bumps
   `taxonomy_version` (master plan §9 Q1). The mechanics are specified
   (§1.2.25: candidates, `labels:promote`; §1.2.29: synonym pairs from
   app users, `labels:merge`); the human process and a promotion
   threshold are not.
6. **Apple key and secret management.** Where `APPLE_PRIVATE_KEY` and
   `APPLE_REFRESH_TOKEN_KEY` live, and how the latter rotates. A
   rotation needs a key ID on the stored ciphertext, which §3 does not
   have yet. Two values are also derived from the key (§1.2.25,
   §1.2.31), and they rotate differently. A candidate's `account_hash`
   hashes its account's `users.id`, so a rotation can recompute it from
   `users`. A Google account's `users.id` hashes Google's `sub`, which
   the farm doesn't keep, so no rotation can recompute it. Keeping
   Google accounts across a rotation means keeping the old key, and at
   each Google user's next sign-in finding `google:` and the old hash
   and moving that account to the new ID. Without that, each Google
   user starts over with a new, empty account, and the old one waits
   for the 24-month idle deletion (§1.2.17). Deriving the Google key
   from a separate secret that never rotates would avoid this.
   (Ops decision.)
7. **Server-to-server notifications.** The endpoint URL must be
   registered for the App ID in the Apple Developer account, and Apple
   does not document redelivery. A missed `account-deleted` leaves that
   user's data until an operator removes it. (Ops decision.)
8. **Trained-model anonymity.** Every device receives the model, so
   treating it as anonymous needs a documented assessment (EDPB Opinion
   28/2024): a membership-inference check in the holdout evaluation,
   and confirmation that no pose sequences ship inside model artifacts.
   Owned by the training design. *Proposed (§8.1):* also no
   per-example embeddings in a model, and rare tricks held back until
   enough people contribute them. The farm's part of the hold-back is
   built: the export's `trick_contributors` and `contributor_minimum`
   (§1.2.27), though the minimum is 0 (off) while traffic is low.
9. **Residual linkage.** Unlinked contributions can still be matched
   against a public video of the person in them, and an imported
   file's `video_id` can be recomputed by anyone holding the file
   (§1.2.17). Counsel should confirm whether that leaves them personal
   data. The answer is now also a reopen trigger for unlinking itself:
   if unlinked pose sequences are personal data anyway, linking may be
   the better trade (§1.2.17). *Working answer (2026-11), not from
   counsel:* treat them as personal data and keep the link until
   deletion; built (§1.2.17). Counsel's answer is still wanted.
10. **Log and backup retention.** §8 caps logs and database backups at
    30 days; the deployment runbook has to implement that for database
    backups, the farm's logs, and the reverse proxy's access logs.
11. **Landed or bailed.** An optional per-clip `outcome`
    (`landed | bailed`) is undecided (master plan §9 Q4). It would be
    one more nullable `clips` column and one more optional field on
    `POST /api/clips`, additive whenever it lands.
12. **Google account events.** Google's Cross-Account Protection (RISC)
    sends security events about Google accounts, such as one that was
    hijacked or disabled, to a receiver an app registers. The farm
    registers none (§1.2.31), so it learns nothing after sign-in. A
    session outlives a Google-side sign-out, and the farm account of a
    deleted Google account waits for the 24-month idle deletion.
    Subscribing needs a public receiver endpoint, a service account
    allowed to use the RISC API, and verification of each event's
    signed token. Open: whether that is worth it, and which events
    should end sessions or delete the account. (Product decision.)
