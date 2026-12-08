# PR-4 Staging Deployment — execution plan

Wave 9 PR-4. Status: **PLAN ONLY — nothing is deployed, nothing is
created, nothing is proven.** Base: main HEAD `76405b0` (PR-3 merged,
all four CI jobs green on main, run #123). This plan is the first
phase of PR-4 (2026-11-24); each phase below ends with the evidence
that closes it. A blocker leaves `rust/RELEASE_BLOCKERS.md` only
when its unblock condition is proven with evidence.

## 0. What is BLOCKED right now — access (must resolve before any other phase)

**No Railway access exists on this VM.** Verified 2026-11-24:

- Railway CLI is **not installed** (`command -v railway` → not found).
- No `~/.railway` config directory.
- The only `RAILWAY*` environment variable is `JARVIS_TRACE_CONTEXT`
  (a tracing variable, not a Railway credential).
- No Railway token is visible to this agent. The cloud browser's
  Railway login state is unknown to this agent (a subagent cannot
  drive the browser).

**Exactly what is needed (one of the two):**

- **Option A — CLI token (preferred for repeatable work):** a Railway
  API token for the account `hosseinyar0000@gmail.com` (Account →
  Tokens in the Railway dashboard), supplied through the secure
  credential flow — never pasted in chat. Then:
  `npm i -g @railway/cli` and `railway login` / `RAILWAY_TOKEN`
  for non-interactive use. (The CLI install lives outside `~` and
  must be repeated after a VM replacement, like `chrome-devtools-mcp`.)
- **Option B — browser only:** the parent drives the logged-in cloud
  browser on railway.app (login as `hosseinyar0000@gmail.com`) and
  creates the project + services through the dashboard; connection
  strings come back through the parent so migrations and the
  preflight can run from this VM.

**Also needed from the user before creating services:** confirmation
of the Railway billing/plan for the new project. The staging project
will run ~9 services (API + sidecar + 6 workers + Postgres + Redis)
and **will incur Railway usage costs**. Nothing is bought or upgraded
without the user's word. (Context: the live project previously ran
under a 1 GB trial cap; the new project's plan is unverified.)

**Do NOT proceed past this section until access + billing are
confirmed.** Do not reuse the live project's tokens/credentials for
the new project; staging gets fresh secrets (Phase 2).

## 1. Target architecture (new project only)

New Railway project (suggested name: `maturidi-academy-rust-staging`).
Nothing here touches the live project (`maturidi-academy`), its
domains, its DNS, or its database. Services span **two GitHub repos**:

| Service | Repo / root | Config / start | Notes |
|---|---|---|---|
| `api` (Rust) | `nasnih123-web/maturidi-academy-rust`, root | `railway.toml` (DOCKERFILE) / `./maturidi-api-rs` | First Railway build from this Dockerfile (blocker #11) |
| `sidecar` (Python) | `nasnih123-web/maturidi-academy`, `apps/api` | `apps/api/railway.toml` / `sh start.sh` | Serves exactly the 8 sidecar-contract routes + in-process dispatcher (ADR-125) |
| `worker-critical` … `worker-analytics` (6) | original repo, `apps/api` | `apps/api/railway.worker-<queue>.toml` / `python -m app.worker <queue>` | Same image as `sidecar`; no HTTP port, no healthcheck |
| `postgres` | Railway plugin | — | Must provide `vector` + `pg_trgm` (blocker #5) |
| `redis` | Railway plugin | — | Auth rate-limiting fails closed without it |

Web/CRM stay on the live API until the user explicitly orders
otherwise (cutover-README §8). No DNS changes in PR-4 at all.

## 2. Ordered phases

### Phase 1 — Project + data services (blocker #5)

1. Create the new project from the Rust repo, branch `main`
   (dashboard or `railway init` + link).
2. Add PostgreSQL + Redis plugins; record their connection
   variables (never commit them).
3. Prove blocker #5: run `CREATE EXTENSION IF NOT EXISTS vector;`
   and `CREATE EXTENSION IF NOT EXISTS pg_trgm;` against the new
   Postgres. If Railway's managed Postgres refuses (no superuser /
   extension unavailable), the fallback is an external Postgres
   with the `pgvector/pgvector:pg16` image — report it, do not
   silently proceed without the extensions.
4. **Verifiable locally:** `psql` SELECT 1 + extension query
   against the new DB (from this VM, with the staging URL).
   **Railway-only:** the plugins themselves.

### Phase 2 — Schema + seed (fresh staging secrets)

1. DB strategy for staging: **A — empty + alembic + seed**
   (cutover-README §4). Strategy B (restore of the live backup)
   is out for staging unless the user asks: staging needs no live
   users/content, and a restore would copy live secrets and live
   data into a test project.
2. From the original repo's `rust-base` checkout (local branch,
   HEAD `5d1cb02`, alembic head `f2a3b4c5d6e7`, 50 revisions):
   `alembic upgrade head` against the **new** DB only, then verify
   `alembic_version = f2a3b4c5d6e7` and the ~30 core tables.
   Run it from this VM if the Python env is available, else via
   `railway run --service api alembic upgrade head`, else a one-off
   Railway service deleted after exit 0.
3. Seed the first admin: `ADMIN_EMAIL` / `ADMIN_PASSWORD`
   (staging-only values, from the user) `python -m app.seed`.
4. Secrets for staging are **freshly generated** (≥ 32 chars):
   `JWT_SECRET`, `ENCRYPTION_KEY`, `STORAGE_SIGNING_SECRET`
   (all different from each other). No live secret is copied —
   staging has no live sessions to preserve.
5. **Proves:** schema at the expected head, admin login works.
   **Locally verifiable:** `scripts/alembic-check.sh` against the
   new DB.

### Phase 3 — S3 bucket (blocker #4)

1. **Decision needed (user):** the S3 endpoint. Natural choice is
   **Cloudflare R2** (no egress fees; the project already uses
   Cloudflare) — needs an R2 API token from the user. Alternative:
   self-hosted MinIO. Do not provision until the user picks.
2. Create the bucket (suggested name `maturidi-media-staging`,
   separate from any future production bucket).
3. Set `STORAGE_PROVIDER=s3` + `S3_ENDPOINT` /
   `S3_ENDPOINT_PUBLIC` / `S3_ACCESS_KEY` / `S3_SECRET_KEY` /
   `S3_BUCKET` / `S3_REGION` on the Rust API service.
4. Prove the live round-trip from the Rust binary: put →
   presigned GET → delete (evidence: the binary's own logs /
   a scripted check, not a mock).
5. Migration: `rust/app-cases/wave9/storage-migration.md`
   (`mc mirror` + SHA-256 sampling) against the real file set.
   Note: most live `./storage` bytes were already lost on
   2026-11-19 (local ephemeral disk); the migration covers
   whatever file set actually exists, and the report must say
   what that set was.
6. **Proves blocker #4.** Staging-only bucket; production bucket
   is a separate later decision.

### Phase 4 — Python sidecar service (blocker #2)

1. Create the `sidecar` service from the original repo
   (`apps/api`, `railway.toml`, `sh start.sh`).
2. Same `DATABASE_URL` + `REDIS_URL` as the new project (never
   the live ones). `SIDECAR_URL` on the Rust API service points
   at the sidecar's internal Railway URL, never at
   `api.matoridi.ir`.
3. Verify: `GET <sidecar>/health` → 200; dispatcher running
   inside the sidecar process (log line / `domain_events`
   draining).
4. **Proves:** sidecar up. Route-level proof is Phase 8 (#2).

### Phase 5 — Six worker services (blocker #3)

1. Create the six worker services from the original repo
   (`apps/api`, each with its `railway.worker-<queue>.toml` as
   the config file path, or `railway.toml` + start-command
   override). Same env as the sidecar.
2. Verify each shows `Running` in the dashboard and its logs show
   the ARQ worker starting on its queue.
3. **Proves:** workers exist and start. Job-level proof is
   Phase 8 (#3): one real job per queue enqueued and observed
   completing; cron jobs firing on schedule; dispatcher marking
   `domain_events` rows processed.

### Phase 6 — Rust API service deploy (blocker #11)

1. Create the `api` service from the Rust repo (`railway.toml`,
   DOCKERFILE builder). This is the first Railway build of the
   Dockerfile — CI's `docker` job proves the image builds; only
   Railway proves the project deploys from it.
2. Env vars per §3 below (staging values; secrets from Phase 2).
   `APP_ENV=production`, `APP_BASE_URL` = the service's
   `*.up.railway.app` URL (never a live domain).
3. Verify: build succeeds; `GET /health` → 200
   `{"status":"ok","env":"production"}`; `GET /ready` → 200 with
   `db: ok, redis: ok`.
4. **Proves blocker #11.** If the build fails, the Dockerfile /
   `railway.toml` fix lands in this PR with the CI log as
   evidence — no silent workaround.

### Phase 7 — Cutover preflight + verification checklist

1. Run `CUTOVER_ACK_NEW_PROJECT=yes bash scripts/cutover.sh`
   (with the staging env file; never print secrets). Must return
   `GO` (exit 0) or `DEGRADED` (exit 2) with the degradation
   explicitly accepted — never `NO-GO` (exit 1).
2. Run the cutover-README §7 checklist against the staging API
   URL: `/health`, `/ready`, the read-only native smoke routes
   (`/api/v1/themes/active`, `/settings/public`,
   `/home/sections`, `/search`, `/quran/surahs`,
   `/articles`, `/fatwa/categories`, `/videos`,
   `/library/items`, `/adhan/times`, `/widgets/ayah-of-day`),
   auth with a **test account** (register → login → refresh),
   `/ws/events` with a real WS client + `ws-ticket`, and the
   sidecar 503 behaviour with `SIDECAR_URL` unset vs set.
3. **Proves:** the deployed staging stack answers as specified.

### Phase 8 — Blocker-by-blocker proofs

| Blocker | Proof (staging) | Needs from user |
|---|---|---|
| #1 live mail/SMS keys + real delivery | Real Resend key + Kavenegar key set on staging; one verification email received in the inbox + one phone-code SMS received on the handset, sent end-to-end by the Rust binary; honest-failure path also shown (unset key → logged error, flow continues, resend works) | Resend + Kavenegar keys (same live keys or separate test keys — user decides) |
| #2 8 sidecar routes vs real sidecar | Each of the 8 routes called against the real sidecar returns the documented shape; SSE stream arrives event-by-event; voice quotas consumed before processing; stopping the sidecar yields the documented 503 codes | — |
| #3 real ARQ workers, all six queues | One real job per queue enqueued and observed completing in worker logs; six `railway.worker-*.toml` services running; cron jobs fire; dispatcher marks rows processed | — |
| #4 S3 (Phase 3) | Live round-trip + migration run | R2 token (Phase 3 decision) |
| #5 Railway Postgres extensions (Phase 1) | Alembic migration creating both extensions runs on staging Postgres | — |
| #6 widget CORS wildcard | Staging deploy config sets the wildcard; a widget loads cross-origin against it | Deploy-layer approach (reverse proxy / Railway config — to be specified in the phase) |
| #9 certificate PDF trigger | Trigger specified + implemented; a certificate issued in staging renders its PDF end-to-end | Spec decision (poll vs queue) if not already recorded |
| #10 subtitle trigger | Trigger wired; a video's subtitles generate end-to-end in staging | — |
| #7 sync `seq` MAX+1 race | Atomic sequence (Postgres sequence or advisory lock) in both implementations + concurrent-hammer test | Scope decision: PR-4 or a follow-up PR (RELEASE_BLOCKERS says "PR-4 or later") |
| #8 admin rate limits | Python limits ported + test proving the 429 at the documented threshold | Scope decision: PR-4 or a follow-up PR (same) |

### Phase 9 — E2E tests + load test (blocker #13)

1. End-to-end tests for all major modules against staging
   (auth, fatwa, articles, videos, library, LMS, hifz, quran,
   calculators, finance, users, admin) — scripted where possible,
   with the evidence (commands + outputs) recorded, not asserted.
2. Load test on staging (representative endpoints, sustained
   concurrency) + a FastAPI-vs-Rust comparison report (same
   endpoints, same load, both stacks).
3. **Proves blocker #13** and the Wave 9 completion criterion
   "benchmark + security report delivered" (security report:
   `cargo audit` clean is already true; the staging surface —
   headers, CORS, rate limits — is reported with it).

### Phase 10 — Backup / restore + rollback (blocker #12)

1. Take a staging backup; restore it to a **fresh** database;
   verify the restored DB serves (preflight + smoke routes).
2. Execute one rollback (Rust → Python sidecar, or previous
   image) and verify the traffic path works again.
3. **Proves blocker #12.** Note the cutover-README §9 limit:
   rollback returns traffic, not data written on the new DB
   after cutover — the report must state this.

### Phase 11 — The PR-4 PR itself

Branch `wave9/pr-4-staging-deployment` → main, via the browser;
merge when CI is all green (merge commit, never squash/rebase,
never delete branch). Contents: this plan's implemented steps,
the staging evidence (logs, preflight outputs, test reports),
doc fixes (§4), and any code/config changes the deploy forced
(plus tests for them). Nothing is reported complete until its
phase's evidence exists.

## 3. Environment variables — Rust API service (staging)

Names only; values live in the Railway dashboard, never in the
repo. Source of truth: `rust/app/src/lib.rs` `Config::from_env`
+ `scripts/cutover.sh` + `scripts/cutover-README.md` §5.

**Required:** `DATABASE_URL` (new Postgres), `REDIS_URL` (new
Redis), `JWT_SECRET` (fresh, ≥ 32 chars), `ENCRYPTION_KEY`
(fresh, ≥ 32 chars), `ENCRYPTION_KEY_VERSION` (`1`),
`STORAGE_SIGNING_SECRET` (fresh, ≥ 32 chars, ≠ `JWT_SECRET`),
`APP_ENV=production`, `APP_BASE_URL` (staging `*.up.railway.app`
URL), `SIDECAR_URL` (new sidecar service URL; optional — unset
means the 8 sidecar routes honestly 503), `PORT` (Railway
injects), `STORAGE_PROVIDER` (`s3` after Phase 3; `local` before
it, with a Railway Volume if local is ever used for staging —
prefer `s3`), `STORAGE_LOCAL_DIR` (only if `local`).

**Conditional:** `TURNSTILE_SECRET_KEY` (+ `TURNSTILE_SITE_KEY`)
if `CAPTCHA_ENABLED` stays true — **decision needed:** use the
real Turnstile keys or set `CAPTCHA_ENABLED=false` for staging
(deliberate, recorded); `GITHUB_DISPATCH_TOKEN` + `GITHUB_REPO`
only if CRM build dispatch is tested; `BUILDS_SERVICE_TOKEN`
only for the build-release callback; `S3_ENDPOINT` /
`S3_ENDPOINT_PUBLIC` / `S3_ACCESS_KEY` / `S3_SECRET_KEY` /
`S3_BUCKET` / `S3_REGION` (Phase 3); `RESEND_API_KEY` /
`SMTP_*` / `SMS_API_KEY` / `SMS_SENDER` (blocker #1, user keys);
`CORS_ALLOW_ORIGINS` (read — only for the `/ws/events` Origin
check; the widget wildcard is deploy-layer, blocker #6);
`TRUSTED_PROXIES`, `ACCESS_TOKEN_EXPIRE_MINUTES`,
`ENCRYPTION_KEYS`, `NISAB_PRICE_URL`, `SIDECAR_TIMEOUT_SECS`
(optional ops knob).

**Sidecar + workers (original repo):** same `DATABASE_URL` /
`REDIS_URL` / secrets as the Rust service, plus the Python-side
vars from `docs/ops/railway-deployment.md` (SMTP/SMS for the
sidecar's own sends, `SENTRY_DSN`, `OTEL_EXPORTER_OTLP_ENDPOINT`,
`LOG_FORMAT=json`, Telegram bot token in settings for the
telegram worker). Values from the staging secret store.

## 4. Doc fixes that belong in PR-4 (stale after PR-3)

`scripts/cutover-README.md` §5.3 is stale: it says mail/SMS are a
stub and `S3_*` are not read — PR-3 landed real Resend/SMTP/
Kavenegar transport (ADR-158) and the S3 provider (ADR-162);
both are now read by the binary. §3's "`STORAGE_PROVIDER` only
`local`" is stale for the same reason, and the Dockerfile
comment "NOT yet built anywhere" is stale since PR-2's CI
`docker` job builds it. PR-4 corrects these while implementing
the deploy; no step may quote them as current.

## 5. Guardrails (restated — they bind every phase)

- Never touch the live Railway project, its domains, its DNS, or
  its database. New project only; staging URLs are
  `*.up.railway.app`, never a live domain.
- Never change the original repo except through its own PR flow;
  the sidecar/workers deploy from the original repo's `main`
  (the live code) unless the user says otherwise. The alembic
  migration runs from the `rust-base` checkout per cutover-README
  §4 (head `f2a3b4c5d6e7` was verified there).
- Secrets are never committed, never printed, never pasted in
  chat. Values live in the Railway dashboard / secure flow only.
- No purchase, plan upgrade, or paid service without the user's
  explicit word.
- Web/CRM stay on the live API until the user explicitly orders
  the switch. No DNS change in PR-4, ever.
- A phase is done only when its evidence exists (logs, command
  outputs, preflight results). "Deployed" without a healthcheck
  is not deployed.
