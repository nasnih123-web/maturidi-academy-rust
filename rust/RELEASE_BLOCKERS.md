# Release Blockers — what still blocks a production cutover

Wave 9 PR-3 (ADR-163). Every incomplete feature / unverified
dependency that blocks cutting production traffic over to the Rust
backend. An entry leaves this list only when its **unblock
condition is proven with evidence**, not when its code lands.
Owners: PR-3 (this PR) or PR-4 (staging deployment). The list is
linked from `rust/MAP.md` and `README.md`.

## Open

### 1. Live mail/SMS credentials + a real delivery test — PR-4
- **What:** `RESEND_API_KEY` (or SMTP credentials) and `SMS_API_KEY`
  (Kavenegar) are not set anywhere, and no real email or SMS has ever
  been sent by the Rust binary. The transport is implemented and
  mock-tested (ADR-158), but a mock proves the request shape, not
  that Resend/Kavenegar accept the project's credentials.
- **Why it blocks:** registration, password reset and phone-code
  verification all depend on delivery. Without it, users cannot
  sign up or recover accounts.
- **Unblocks when:** the staging deploy sets the real keys and one
  verification email and one phone-code SMS are sent end-to-end from
  the Rust binary and confirmed received (inbox + handset), with the
  honest-failure path also shown (unset key → logged error, flow
  continues, resend works).

### 2. The 8 sidecar routes against the real Python sidecar — PR-4
- **What:** the forwarder is hardened and mock-tested (ADR-159,
  `rust/app-cases/wave9/sidecar-contract.md`), but no request has
  ever travelled Rust → real Python sidecar → Rust.
- **Why it blocks:** fatwa ask (incl. SSE streaming), the receipt
  PDF, the four hifz ASR routes and voice transcribe/ask are all
  user-facing; a shape mismatch, a quota difference or a timeout
  misestimate only shows up against the real sidecar.
- **Unblocks when:** in staging, each of the 8 routes is called
  against the real sidecar and returns the documented shape; the
  SSE stream arrives event-by-event; the voice quotas are consumed
  before processing; and stopping the sidecar yields the documented
  503 codes.

### 3. Real ARQ workers on all six queues — PR-4
- **What:** the queue machinery is proven at the ARQ level and the
  real media startup gate is proven to fail loud without its tools
  (ADR-160), but no real `python -m app.worker <queue>` process has
  run, on any queue.
- **Why it blocks:** transcription, OCR, subtitles, fatwa ingestion
  and telegram distribution all happen in workers. A queue that
  never processes is a feature that never happens.
- **Unblocks when:** in staging, one real job per queue is enqueued
  and observed completing in the worker logs; the six
  `railway.worker-*.toml` services start on the new Railway project;
  cron jobs fire on schedule; the dispatcher marks `domain_events`
  rows processed.

### 4. S3 bucket provisioning + live round-trip + local → S3 migration — PR-4
- **What:** the S3 provider is implemented (SigV4, boot validation)
  and proven against a mock server and the AWS signing vectors
  (ADR-162), but no bucket exists and no byte has ever been stored
  in S3 by this binary. The existing local files (`./storage` on the
  live project — including the receipt images that survived) have not
  been migrated.
- **Why it blocks:** uploads, receipts, library files and fonts all
  depend on durable storage; the 2026-11-19 loss happened exactly
  because storage was local and ephemeral.
- **Unblocks when:** the bucket is provisioned (R2 or MinIO — PR-4
  deployment decision), a live put → presigned GET → delete
  round-trip succeeds from the Rust binary, and the migration in
  `rust/app-cases/wave9/storage-migration.md` (`mc mirror` +
  SHA-256 sampling) has run against the real file set.

### 5. Railway Postgres `vector` / `pg_trgm` unverified — PR-4
- **What:** the extensions are proven on the CI service image
  (`pgvector/pgvector:pg16`) and on local Postgres, but not on
  Railway's managed Postgres.
- **Why it blocks:** embeddings search (`vector`) and trigram search
  (`pg_trgm`) are load-bearing (fatwa retrieval, library search);
  a managed Postgres without them fails the migration that creates
  them.
- **Unblocks when:** the staging Railway Postgres runs the Alembic
  migration that creates both extensions (or they are verified
  creatable there first).

### 6. Widget CORS wildcard must come from the deploy layer — PR-4
- **What:** the widget `*` CORS wildcard is a deploy-layer concern
  (ADR-121); the Rust binary only enforces `CORS_ALLOW_ORIGINS` for
  the `/ws/events` Origin check.
- **Why it blocks:** widgets embedded on third-party pages need the
  wildcard at the edge, or they break in production while working
  in dev.
- **Unblocks when:** the staging deploy configuration sets the
  wildcard and a widget loads cross-origin against it.

### 7. Sync `seq` MAX+1 race — PR-4 or later (ADR-113)
- **What:** `sync_changelog.seq` is assigned MAX+1, which races
  under concurrent writers. The Rust port carries the same race as
  Python (deliberate parity, ADR-113).
- **Why it blocks:** under production concurrency two changelog rows
  can share a `seq`, breaking sync ordering for the apps.
- **Unblocks when:** the sequence is assigned atomically (a Postgres
  sequence or an advisory lock) in both implementations, with a test
  that hammers it concurrently.

### 8. Admin rate limits not enforced — PR-4 or later (ADR-090)
- **What:** Python throttles some admin endpoints at 20–30/min; the
  Rust port does not enforce those limits.
- **Why it blocks:** admin endpoints without rate limits are an
  abuse vector in production (bulk export, broadcast, user listing).
- **Unblocks when:** the Python limits are ported and a test proves
  the 429 at the documented threshold.

### 9. Certificate PDF sidecar trigger unspecified — PR-4 (ADR-061)
- **What:** the certificate record is issued natively and the PDF
  download 404s until the Python sidecar renders
  `certificates/{code}.pdf` — but whether the sidecar is triggered
  by polling or by queue is still unspecified.
- **Why it blocks:** a certificate that is issued but never rendered
  is a broken promise to the learner (LMS completion flow).
- **Unblocks when:** the trigger is specified, implemented, and a
  certificate issued in staging renders its PDF end-to-end.

### 10. Subtitle generation sidecar trigger — PR-4 (ADR-045)
- **What:** subtitle generation stays a Python sidecar; the trigger
  returns 202 `enqueued: false` and the sidecar half is unwired.
- **Why it blocks:** videos without subtitles in fa/ar/en/ur/dari
  are an incomplete videos feature (the user's 2026-10-26 spec).
- **Unblocks when:** the trigger path is wired and a video's
  subtitles generate end-to-end in staging.

### 11. Dockerfile / railway.toml first Railway build — PR-4
- **What:** the Dockerfile builds in CI (PR-2 `docker` job, SBOM
  attached) but has never been built on Railway, and `railway.toml`
  has never been consumed by a Railway project.
- **Why it blocks:** CI proves the image builds; only Railway proves
  the project deploys from it (start command, healthcheck, port,
  env).
- **Unblocks when:** the staging Railway project builds from this
  Dockerfile and serves `/health` + `/ready`.

### 12. Backup / restore + rollback test — PR-4
- **What:** no backup/restore run and no rollback run exist for the
  Rust deployment.
- **Why it blocks:** a production cutover without a proven way back
  is not a cutover, it is a gamble.
- **Unblocks when:** a staging backup is restored to a fresh
  database and serves, and a rollback (Rust → Python sidecar, or
  previous image) is executed once.

### 13. Load test + FastAPI comparison — PR-4
- **What:** no load test and no benchmark against the FastAPI
  implementation exist for the Rust binary.
- **Why it blocks:** the Wave 9 completion criteria (user
  2026-11-22) require a benchmark and a comparison before any
  traffic moves.
- **Unblocks when:** a staging load test (representative endpoints,
  sustained concurrency) and a FastAPI-vs-Rust comparison report are
  delivered.

### 14. Re-lock to the live original `main` + port the API deltas — before PR-4
- **What:** the locked base (`scripts/locked-base.env`, Alembic head `f2a3b4c5d6e7`) is behind the live original `main` (PRs #195–#205 incl. the Quran children section, library permanent delete, and 4 migrations → head `0f64b32a1eae`). Work in progress on branch `port/sync-original-main`.
- **Why it blocks:** a restore of the live DB lands at the live head, which `cutover.sh` and `release-migrate.sh` correctly refuse; and the Rust API would be missing live routes.
- **Unblocks when:** the deltas are ported with tests, `locked-base.env` is moved to the new commit/tree/head by a new ADR, and `alembic` + `schema-migrated` pass on it.

### 15. `cutover.sh` rejected every valid production storage config — this branch (ADR-169)
- **What:** Step 1 required `STORAGE_PROVIDER=local` while the binary exits 1 on `local` in production (ADR-162): no config could pass both.
- **Why it blocks:** the preflight could never say GO for a bootable deploy.
- **Unblocks when:** the ADR-169 script change and its `wave9_pr1` `cutover_env_only_*` tests are merged with CI green. Move to "Closed" then.

### 16. General HTTP CORS + security headers absent from the binary — PR-4 or a security PR
- **What:** only `/ws/events` checks `CORS_ALLOW_ORIGINS`; there is no CORS layer, no security headers, no request IDs / access log for the HTTP routes (widget wildcard: #6).
- **Why it blocks:** browser clients on other origins (web, CRM) cannot call the API cross-origin, and responses lack the original's hardening headers.
- **Unblocks when:** a middleware matching the original's CORS + headers lands with tests, and a cross-origin call from the staging web origin succeeds.

### 17. Production secret boot guard + trusted-proxy handling — branch `fix/security-hardening`
- **What:** `JWT_SECRET` / `ENCRYPTION_KEY` default to `CHANGE_ME` and main does not refuse to boot on them; X-Forwarded-For trust (`TRUSTED_PROXIES` / `TRUSTED_PROXY_HOPS`) and brute-force keying are ported Python bugs.
- **Why it blocks:** a deploy missing one variable would sign tokens with a public string; rate limits key on spoofable IPs.
- **Unblocks when:** the security branch is merged with CI green and `cutover.sh` / `.env.example` agree with its boot checks.

### 18. Data-integrity fixes — branch `fix/data-integrity`
- **What:** non-transactional donation finalization and `raised_amount` race, Fernet padding mismatch with Python, blocking Argon2 on async threads, lossy realtime poller, fixed pool size (`DB_POOL_MAX`, `DB_POOL_ACQUIRE_TIMEOUT_SECS`, `REALTIME_POLL_OVERLAP_SECS`, `ARGON2_MAX_CONCURRENCY`).
- **Why it blocks:** money and encrypted settings shared with the Python sidecar must be correct before real traffic.
- **Unblocks when:** the branch is merged with CI green.

### 19. TEST_SCHEMA vs migrated-schema drift — this branch (ADR-170)
- **What:** every Rust test runs on hand-written `TEST_SCHEMA`; production runs on the Alembic schema. The `schema-migrated` CI job measures the difference (`schema-diff.py`) and runs every PG smoke on the migrated schema (`pg-smoke-migrated.sh`).
- **Why it blocks:** each finding is a query that can fail only in production.
- **Measured (first CI run, 2026-12-02, head `f2a3b4c5d6e7`):** 121 schema findings, all baselined in `scripts/schema-drift-baseline.txt` — 104 columns `jsonb` in TEST_SCHEMA but `json` when migrated (`json` has no equality operator, so any `=`/`DISTINCT`/`GROUP BY` on them would fail in production), 3 `int4` vs `int8` (`donations.amount`, `media_assets.size_bytes`, `sync_tombstones.version` — a Rust `i32` decode of a migrated `int8` fails), 2 `float4` vs `float8`, `users.date_of_birth` text vs `date`, 8 nullable-in-test but NOT NULL in production (`donations.gateway`, `.gateway_reference`, `.payment_intent_id`, `fatwa_sessions.locale`, `item_subtitles.updated_at`, `platform_settings.updated_at`, `user_video_progress.updated_at`, `verification_checks.input_excerpt`), 2 TEST_SCHEMA columns production lacks (`notification_preferences.created_at`, `permissions.created_at`), and `user_roles.created_at` NOT NULL with no default that TEST_SCHEMA does not have. PG smokes on the migrated schema (same run, CI 46884484112): 14 of 17 binaries fail, all baselined in `scripts/pg-smoke-migrated-baseline.txt`; `wave9_pr1/2/3` pass.
- **CRITICAL — registration is broken on the real schema:** `POST /api/v1/auth/register` answers 500 on the migrated database because `routes_auth.rs` (register) inserts `notification_preferences.created_at`, which the original schema never had (model `NotificationPreference` and migration `bd898906c7e2` have no such column). 12 smokes fail at that call. Fix first: drop the column from the INSERT and from TEST_SCHEMA (a separate PR with a test on the migrated schema). `wave8` / `wave8_projects` fail in their own fixtures on `permissions.created_at` (test-side only).
- **Unblocks when:** `scripts/schema-drift-baseline.txt` and `scripts/pg-smoke-migrated-baseline.txt` are both empty (every entry fixed in TEST_SCHEMA or in the Rust code) and `schema-migrated` becomes a required check.

### 20. Railway config-as-code deprecated — PR-4 (ADR-172)
- **What:** Railway stops reading `railway.toml` on 2027-01-01 and new services cannot opt in; the deploy is documented as manual dashboard settings in `RAILWAY.md`.
- **Why it blocks:** a dashboard-only config can drift silently from the documented one.
- **Unblocks when:** the staging project is created with exactly the `RAILWAY.md` §2/§6 settings (screenshots or a Railway IaC file reviewed against it).

### 21. Sidecar `start.sh` migrates and seeds on every boot — PR-4 (ADR-171)
- **What:** the original `apps/api/start.sh` runs `alembic upgrade head` and `python -m app.seed` before uvicorn on every boot.
- **Why it blocks:** the schema would move implicitly from whatever sidecar image deploys, outside `release-migrate.sh`.
- **Unblocks when:** the staging sidecar runs with the RAILWAY.md §6 start command override (uvicorn only), and its deploy log shows no alembic/seed run.

## Closed by PR-3 (recorded here so they are not re-raised)

- **sqlx audit ignores (ADR-152 → ADR-157):** sqlx 0.9.1 +
  libsqlite3-sys 0.40.0; `cargo audit` exits 0 with no ignores.
  Closed 2026-11-23.
- **Avatar ClamAV gate (ADR-051 → ADR-164):** avatars now use the
  shared ADR-051 scanner like every other upload; the dead
  `CLAMAV_ALLOW_INSECURE_DEV_BYPASS` flag is removed. Closed
  2026-11-23.
- **Mail/SMS stub (ADR-015 → ADR-158):** real Resend/SMTP/Kavenegar
  transport landed; only the live-key test (blocker #1) remains.
- **2 MB upload cap (ADR-082 → ADR-161):** handler caps restored
  as the real limits; a 3 MB upload is proven to reach its handler.
- **Sidecar forwarder gaps (ADR-134 → ADR-159):** timeouts, body
  caps, streaming, no-retries rule landed; only the real-sidecar
  pairing (blocker #2) remains.
- **Storage decision (ADR-015 → ADR-162):** S3-compatible decided,
  provider implemented, boot validation landed; only provisioning +
  migration (blocker #4) remain.
- **Workers machinery (ADR-125 → ADR-160):** ARQ-level proof done;
  only the real-worker runs (blocker #3) remain.

## Not blockers (recorded, no action)

- **chrono RUSTSEC-2026-0543 (unmaintained):** warning only,
  `cargo audit` exits 0; no fixed upgrade exists; migrating off
  chrono is out of scope (ADR-152/157).
- **512 MB library uploads buffer in memory:** Python's own
  behaviour, ported (ADR-161). A streaming-upload follow-up is a
  possible optimisation, not a cutover blocker.
