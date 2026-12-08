# PR-4 Phase 4 — Python sidecar service: DONE

Status: **Sidecar up and serving. `GET /health` → 200,
`GET /ready` → 200 (`db: ok, redis: ok`), in-process dispatcher
started.** Date: 2026-11-24 ~13:3x–13:5x Tehran (10:0x–10:1x UTC).
Account: bhkgyhiky@gmail.com («حسین علی»), project
`maturidi-academy-rust-staging`
(`dea59f4d-d3b3-4d63-9253-e42691449231`), environment `production`
(`fed7e323-24a2-402a-8775-6f3e4661db0c`). No live project, domain,
DNS, or database touched; `victorious-rebirth` untouched. No secret
value appears in this note.

## Service

- Service `sidecar`, id `70da6d1f-3e05-429f-8c38-e081c38a39d1`.
- Source: original repo `nasnih123-web/maturidi-academy`, branch
  `main`, root directory `apps/api`. Deployed commit
  `6a2edbd28dac5236a9666baadd240dd884e3ef9d` (current main — the
  live code, per the plan; main has moved past the locked base,
  which does not matter here because the sidecar deploys the live
  code, not the locked base).
- Start command confirmed from the repo before use:
  `apps/api/railway.toml` → `sh start.sh` (alembic upgrade head,
  bounded seed, hifz-assets guard, in-process media worker unless
  `MEDIA_WORKER=off`, then `exec uvicorn app.main:app` on
  `${PORT:-8000}`), healthcheck `/health`, timeout 300,
  restart `ON_FAILURE` (max 10).
- Public domain (created for the health check):
  `sidecar-production-bee1b539.up.railway.app`
  (domain id `f5bcbf46-97f0-4c27-9d7a-d01f91d34674`,
  **targetPort 8000** — see issue #4 below).
- **Internal URL for Phase 6:** `http://sidecar.railway.internal:8000`
  (`RAILWAY_PRIVATE_DOMAIN` is `sidecar.railway.internal`; the app
  listens on 8000). The Rust API's `SIDECAR_URL` must point here,
  never at `api.matoridi.ir`. No Rust API service exists yet and
  `SIDECAR_URL` was not set anywhere in this phase.

## Variables (names only)

Service-level variables on `sidecar` (all set via `variableUpsert`,
`skipDeploys: true`):

- `DATABASE_URL` — explicit value (see issue #2 below), scheme
  `postgresql+asyncpg://`, host `postgres.railway.internal:5432`,
  db `railway`. NOT the `${{Postgres.DATABASE_URL}}` reference.
- `REDIS_URL` — reference `${{Redis.REDIS_URL}}` (resolves to the
  staging Redis on `redis.railway.internal:6379`).
- `APP_ENV=production`, `LOG_FORMAT=json`,
  `ENCRYPTION_KEY_VERSION=1`.
- `APP_BASE_URL=https://sidecar-production-bee1b539.up.railway.app`
  (set after the domain was created).
- `JWT_SECRET`, `ENCRYPTION_KEY`, `STORAGE_SIGNING_SECRET` — copied
  from the project level to service level (see issue #3 below).
  Verified in-script only: each ≥ 32 chars, all three distinct,
  no `CHANGE_ME` pattern. Values appear nowhere in any log, note,
  or report.

Project-level variables `JWT_SECRET`, `ENCRYPTION_KEY`,
`STORAGE_SIGNING_SECRET` (set in Phase 2) still exist at project
level; they are the source the copies above were taken from.

## Deployments

| Deployment | Status | What happened |
|---|---|---|
| `8c7a288b-f7d2-41f1-8b6a-6585374259df` | FAILED | Created by `serviceCreate` before `rootDirectory` was set; Railpack built from the repo root: "Script start.sh not found / No start command detected". |
| `9dec82fa-6c8e-4c5d-9fb5-fd24a461bd73` | CRASHED | Correct root directory; Docker build completed all 11 steps (`COPY app`, `alembic.ini`, `alembic`, `start.sh` — the `apps/api/Dockerfile` was used). Runtime crashed in a restart loop: `ModuleNotFoundError: No module named 'psycopg'` (issue #2). |
| `c52e115b-56e7-4339-b2b8-a42d87878b22` | SUCCESS (misleading) | After the `DATABASE_URL` fix. Build OK, but the app failed fast in production: `RuntimeError: Refusing to start in env=production: insecure setting(s): jwt_secret / encryption_key / storage_signing_secret: placeholder/empty` (issue #3). `GET /health` → 502. Status SUCCESS does not mean the app answers. |
| `1f147314-3569-41a0-ad11-68727b9f698d` | **SUCCESS, serving** | After the secrets fix. Startup clean; see evidence below. |

## Health evidence (public domain, from this VM)

- `GET https://sidecar-production-bee1b539.up.railway.app/health`
  → **HTTP 200 in ~1 s: `{"status":"ok","env":"production"}`**
  (re-checked a second time: 200 again).
- `GET https://sidecar-production-bee1b539.up.railway.app/ready`
  → **HTTP 200: `{"status":"ready","env":"production","db":"ok","redis":"ok"}`**.

## Dispatcher evidence (deployment `1f147314` logs)

- `2026-11-24T10:03:20Z | event dispatcher started (poll_interval=1.0s)`
- Same minute: `Application startup complete.` +
  `Uvicorn running on http://0.0.0.0:8000`.
- No `Error` lines in this deployment's logs. The dispatcher is
  the in-process one from `app.main` lifespan (ADR-125). Row-level
  draining proof (a `domain_events` row marked processed) was not
  taken here — no events were pending and no test event was
  injected; Phase 8 (#3) proves draining end-to-end with the
  workers.

## Railway API behaviours found (record for later phases)

1. **`serviceCreate` triggers a deployment immediately**, before
   `rootDirectory` can be set. The first deployment therefore
   builds from the repo root and fails. Fix used: create, then
   immediately `serviceInstanceUpdate` (`rootDirectory:
   "apps/api"` → `true`), then redeploy. Later phases should
   expect one throwaway failed deployment per repo-backed service.
2. **Railway's Postgres `DATABASE_URL` reference is a plain
   `postgresql://` URL, but the Python app passes it verbatim to
   SQLAlchemy `create_async_engine`, which then demands the
   `psycopg` driver (not installed; the image has `asyncpg`).**
   This is the documented gotcha in
   `docs/ops/railway-deployment.md`. Fix used: fetch the Postgres
   service's `DATABASE_URL` via the API, rewrite the scheme to
   `postgresql+asyncpg://`, upsert as a service-level variable —
   all inside a script, the value never printed. Phase 5 workers
   need the same treatment.
3. **Project-level ("shared") variables do NOT reach this
   API-created service's container.** The `variables` query with a
   `serviceId` lists only service-level variables, and at runtime
   the app saw the three secrets as placeholder/empty even though
   they exist at project level. Fix used: copy the three values
   project-level → service-level silently via script (verified
   ≥ 32 chars, distinct). Phase 5 workers will need the same
   copies; Phase 6 (Rust API) should set its secrets at service
   level too, not rely on inheritance.
4. **`serviceDomainCreate` leaves `targetPort` null, and with a
   null target port the public domain 502s** ("Application failed
   to respond") even while the app is up and the deployment is
   SUCCESS. Fix used: `serviceDomainUpdate` with `targetPort:
   8000` → health returned 200 within seconds. Phase 6 must set
   the target port on the Rust API's domain the same way.
5. `serviceInstanceDeploy`, `serviceInstanceRedeploy`,
   `serviceDomainUpdate` all return `Boolean!` — same rule as
   Phase 2: no selection set on them.
6. Instance-level fields keep showing `builder: RAILPACK`,
   `startCommand: null`, `healthcheckPath: null` even though the
   build demonstrably used `apps/api/Dockerfile` +
   `apps/api/railway.toml` (11 Docker steps in the build log).
   The effective config comes from the repo's `railway.toml`;
   do not trust the instance-level defaults.
7. A VM replacement happened mid-phase (`/tmp` wiped). The
   GraphQL debug scripts were recreated at `/tmp/rw_gql.py`,
   `/tmp/rw_logs.py`, `/tmp/rw_logfilter.py` (ephemeral, not
   committed). The Railway deployment itself was unaffected.

## Observations (not blockers for this phase)

- The app logs its full Redis URL (including password) at startup
  (`event bus: redis (...)`). That line exists only in the Railway
  log stream; the password is not reproduced anywhere in this
  note or any report.
- Startup warning: `hifz phoneme map file missing or empty:
  /code/app/modules/quran/data/phoneme/ordered_quran_phonemes.json`
  — non-fatal; may matter for the hifz ASR routes in Phase 8 (#2).
- `semantic search disabled: hash provider is dev/test only` at
  startup — expected on the sidecar (ADR-019: embeddings are
  hash-only in the Rust port; the sidecar's semantic search is
  out of scope here).
- `start.sh` spawns an in-process `media` ARQ worker inside the
  sidecar. Phase 5 will additionally create a separate
  `worker-media` service; ARQ claims jobs atomically from Redis,
  so the two workers share the queue rather than double-processing
  — but the duplication is worth noting when Phase 5 lands.

## What remains for PR-4

Phase 5 (six worker services — each needs the `DATABASE_URL`
asyncpg value and the three secrets at service level, per issues
#2/#3 above), Phase 6 (Rust API deploy; `SIDECAR_URL` =
`http://sidecar.railway.internal:8000`; set the domain target port
per issue #4), Phase 7 (cutover preflight), blocker proofs, E2E +
load test, backup/restore + rollback, the PR-4 PR.
