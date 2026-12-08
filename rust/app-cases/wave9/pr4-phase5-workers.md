# PR-4 Phase 5 — six ARQ worker services: BLOCKED (1 of 6 created)

Status: **Phase 5 is NOT complete. One worker service exists
(`worker-critical`) and it CRASHES on a real code defect; the other
five services could not be created at all — the Railway workspace
hit its free-plan resource limit. The worker image, env wiring, and
start command are proven by a temporary media-queue probe (below),
so the remaining work is (a) a workspace plan upgrade (user
decision) and (b) two small fixes in the original repo.**
Date: 2026-11-24 ~13:4x–14:1x Tehran (10:0x–10:3x UTC).
Account: bhkgyhiky@gmail.com («حسین علی»), project
`maturidi-academy-rust-staging`
(`dea59f4d-d3b3-4d63-9253-e42691449231`), environment `production`
(`fed7e323-24a2-402a-8775-6f3e4661db0c`). No live project, domain,
DNS, or database touched; `victorious-rebirth` untouched (read-only
project query only). No secret value appears in this note.

## Services

| Service | Id | State |
|---|---|---|
| `worker-critical` | `fc059ba1-23b8-43a0-aaac-ea2906fcacda` | Exists; latest deployment CRASHED (empty-queue defect, see below) |
| `worker-ai` | — | **NOT created** — free-plan resource limit |
| `worker-media` | — | **NOT created** — free-plan resource limit |
| `worker-telegram` | — | **NOT created** — free-plan resource limit |
| `worker-notifications` | — | **NOT created** — free-plan resource limit |
| `worker-analytics` | — | **NOT created** — free-plan resource limit |

Source for all six (per plan): original repo
`nasnih123-web/maturidi-academy`, branch `main`, root directory
`apps/api`, `python -m app.worker <queue>`. The deployed commit is
current main (same image as the sidecar; the sidecar deployed
`6a2edbd`).

## Blocker 1 — free-plan resource limit (5 services uncreatable)

Creating `worker-ai` (and each of the other four, plus one retry)
failed identically:

> `Free plan resource provision limit exceeded. Please upgrade to
> provision more resources!` (`serviceCreate`, `BAD_USER_INPUT`)

The workspace already holds 5 services (staging: Postgres, Redis,
sidecar, worker-critical; `victorious-rebirth`: 1 service), so the
6th service creation is refused. **No upgrade was made** — plan
changes need the user's explicit word (guardrail). What unblocks
it: upgrade the bhkgyhiky workspace to Hobby ($5/mo, includes $5
usage) or higher; then create the five services with the procedure
in this note. Note Phase 6 (Rust API service) needs one more
service too, so the same limit will block it as well.

## Blocker 2 — `worker-critical` crashes: the queue is empty

Deployment `a73df621` (first real deploy) CRASHED; the runtime log
is a repeated traceback ending in:

> `File "/code/app/worker.py", line 74, in main` →
> `run_worker(_make_settings_class(queue_name))` →
> `arq/worker.py`, line 236, `Worker.__init__` →
> `RuntimeError: at least one function or cron_job must be registered`

Root cause (verified in the repo): **nothing in the codebase
registers a function or a cron on the `critical` queue, and nothing
enqueues to it.** `QUEUES["critical"]` exists in
`app/core/queues.py` ("payment — highest priority") but no module
decorates a task with it. ARQ refuses to start a worker with zero
functions/crons, so the service crash-loops (ON_FAILURE, 10
retries) and ends CRASHED. This is a code gap in the original repo,
not a deployment misconfiguration: the build (11 Docker steps),
the env, and the start command all worked — the process got as far
as `run_worker` before dying.

## What the registry actually holds (verified from the repo)

| Queue | Functions / crons registered | Imported by `app/worker.py`? | Expected start |
|---|---|---|---|
| `critical` | none anywhere | — | **CRASHES** (proven) |
| `ai` | 1 function (`ingest_knowledge_run`, `app/modules/fatwa/ingestion.py`) | **NO** — `ingestion.py` is imported by no worker-path module | **Would CRASH** the same way (not yet deployable to prove) |
| `media` | 3 functions (`transcribe_media`, `ocr_pdf`, `generate_subtitles`) | yes (`library/tasks.py`, `videos/tasks.py`) | **Starts — PROVEN by probe** |
| `telegram` | 2 functions (`telegram/jobs.py`) | yes | Should start (unproven — service uncreatable) |
| `notifications` | 2 crons (`islamic-calendar-daily`, `task-due-soon`) | yes (`content/calendar_tasks.py`, `projects/due_cron.py`) | Should start (unproven) |
| `analytics` | 1 cron (`build-status-sync`, every 2 min) | yes (`admin/builds_tasks.py`) | Should start (unproven) |

Enqueue sites confirm the same picture: fatwa → `ai`,
library → `media`, telegram distribute → `telegram`; nothing
enqueues to `critical`.

## Probe — media worker proven on this image and env

Because only one service exists, it was temporarily pointed at the
`media` queue (same image, same env, only the start command
changed), then reverted. Deployments on `worker-critical`:

| Deployment | Status | What happened |
|---|---|---|
| `26f28d22-6113-4500-beb5-d3cc02fc8b1a` | FAILED | Throwaway deploy from `serviceCreate` before `rootDirectory` was set (Phase 4 issue #1, expected) |
| `a73df621-63eb-4108-8e77-6d86348b36aa` | CRASHED | First real deploy; build OK (11 Docker steps, image pushed in 2m21s); runtime crash = empty `critical` queue (Blocker 2) |
| `920c8b5a-539f-4dff-8167-0ce60215ed22` | SUCCESS | Probe: start command `python -m app.worker media`. Stayed up, but **zero** worker log lines (see defect #3 below) |
| `f6ad866b-6457-428e-b339-74f0462532b6` | SUCCESS | Probe with `python -u -m app.worker media`. Still zero worker log lines |
| `0b13d57e-7890-496d-bb24-72fa33372575` | **SUCCESS, worker proven** | Probe with logging wrapper (see below). Log lines: |
| `172cb010-21b2-4e21-8900-f32150d07534` | CRASHED | **Revert** to the declared `python -m app.worker critical`; crashes again with the same empty-queue error (expected — service left in its declared state) |

Probe evidence (deployment `0b13d57e` logs, 2026-11-24T10:27:19Z):

- `Starting worker for 3 functions: transcribe_media, ocr_pdf, generate_subtitles`
- `redis_version=8.2.11 mem_usage=1.26M clients_connected=4 db_keys=0`
- `media tools ready: {'ffmpeg': True, 'ffprobe': True, 'tesseract': True, 'pdftoppm': True} (STT faster-whisper model=small)`

So the media ARQ worker starts on its queue, connects to the
staging Redis, and passes the media-tools gate (ADR-0027) on the
Railway-built image. The sidecar's in-process media worker (Phase 4
observation) shares the same queue; ARQ claims jobs atomically, so
no double-processing — but note the sidecar's own in-process worker
never produced a visible startup line either (defect #3), so its
running state is still unconfirmed from logs.

The temporary command was
`python -u -c "from app.core.logging import setup_logging;
setup_logging(); from app.worker import main; main()" media`
— a probe-only wrapper, reverted afterwards. The service's current
start command is the declared `python -m app.worker critical`.

## Variables (names only, service level, `skipDeploys: true`)

Set on `worker-critical` via `variableUpsert`, verified by key name
and scheme only (same procedure as Phase 4 issues #2/#3):

- `DATABASE_URL` — explicit value, scheme rewritten in-script from
  `postgresql://` to `postgresql+asyncpg://`, host
  `postgres.railway.internal:5432`, db `railway`. Never printed.
- `REDIS_URL` — reference `${{Redis.REDIS_URL}}` (reads back
  resolved to `redis.railway.internal:6379`; the read-back check
  had to accept the resolved form — see behaviours below).
- `JWT_SECRET`, `ENCRYPTION_KEY`, `STORAGE_SIGNING_SECRET` —
  copied from project level; verified in-script only (each ≥ 32
  chars, all three distinct, no placeholder).
- `APP_ENV=production`, `LOG_FORMAT=json`,
  `ENCRYPTION_KEY_VERSION=1`.
- `APP_BASE_URL=https://sidecar-production-bee1b539.up.railway.app`
  — the workers serve no HTTP, but the app's production gate
  (`assert_production_secrets_ok`, called only from `app/main.py`)
  requires a public URL, and the sidecar's public URL is the Python
  app's public origin on staging (worker-sent mail links point
  there). The gate does not run in the worker path, but the value
  is set anyway for consistency with the sidecar.

## Missing secrets

**None at the environment level.** The Telegram bot token is NOT
an env var: `app/modules/telegram/bot_service.py` reads it only
from DB platform settings (`telegram.bot_token`), at job time, so
`worker-telegram` needs no token variable to start. Whether the
token is actually present in the seeded staging settings was not
checked here — Phase 8 (#3) proves the telegram jobs end-to-end.

## Defects found (original repo — need a follow-up fix, not a deploy fix)

1. **`critical` queue is empty** (Blocker 2). Either register the
   payment jobs on it or remove the queue / give the worker a
   no-op cron. Until then `worker-critical` cannot run.
2. **`ai` worker would crash**: `app/modules/fatwa/ingestion.py`
   (the only `ai` function) is not imported by `app/worker.py`
   or anything it imports. One-line fix: import it in
   `app/worker.py` like the other five job modules.
3. **Workers are log-blind**: `app/worker.py` never calls
   `setup_logging()` (only `app/main.py` does), so the root logger
   stays at the Python default WARNING level and ARQ's INFO
   startup lines (`Starting worker…`, queue, functions) plus the
   media-gate INFO line are all suppressed. Only tracebacks reach
   the logs. Fix: call `setup_logging()` in `worker.py`'s
   `main()`; also add `-u` to the six `railway.worker-*.toml`
   start commands (the tomls currently say plain `python -m
   app.worker <queue>`). This also explains why the sidecar's
   in-process media worker never showed a startup line.

## Railway API behaviours found (record for later phases)

1. **`railwayConfigFile` is NOT settable via the API anymore.**
   `serviceInstanceUpdate` with it fails:
   `Config as Code (railway.json / railway.toml) is deprecated.
   Use Infrastructure as Code (.railway/railway.ts) instead.`
   The repo's `apps/api/railway.toml` is still read at deploy time
   (the sidecar proves it), but the per-queue
   `railway.worker-<queue>.toml` files cannot be selected through
   the API — the instance-level `startCommand` override is the
   working mechanism. (Future cleanup: migrate the worker tomls to
   `.railway/railway.ts` or keep the override; the override is
   what this phase used.)
2. **Free-plan resource limit** (Blocker 1): `serviceCreate`
   refuses the 6th workspace-wide service. Deterministic across
   retries.
3. **Variable references resolve on read**: `REDIS_URL` upserted
   as `${{Redis.REDIS_URL}}` reads back as the real `redis://`
   URL. Verification must accept the resolved form.
4. **`serviceInstanceRedeploy` rebuilds** (status goes BUILDING;
   cached layers make it fast) — it does not simply restart the
   existing image.
5. `deployments(input: DeploymentListInput!)` — the `input` arg is
   non-null; the nullable declaration fails validation.
6. Instance-level fields after configuration: `builder: RAILPACK`,
   `railwayConfigFile: null`, `healthcheckPath: null` (good — no
   healthcheck on a worker), `startCommand` as set,
   `restartPolicyType: ON_FAILURE`. Same "instance shows defaults,
   effective config comes from repo toml + overrides" pattern as
   Phase 4.

## What remains for PR-4

- **User decision:** upgrade the bhkgyhiky workspace plan (Hobby
  or higher) so the five missing worker services + the Phase 6
  Rust API service can be created.
- **Original-repo fixes** (through its own PR flow): register or
  remove the `critical` queue's jobs; import `fatwa.ingestion`
  in `app/worker.py`; call `setup_logging()` in `worker.py`;
  add `-u` to the worker tomls.
- Then: create `worker-ai/media/telegram/notifications/analytics`
  with the procedure in this note (`/tmp/rw_phase5.py`:
  `create` → `configure` → `env` → `deploy`), verify each shows
  SUCCESS + the ARQ startup line in its logs, and prove one real
  job per queue in Phase 8 (#3).
- Blocker #3 stays open: no worker is serving its queue in
  production yet (media is proven only by the reverted probe).

## Tooling

`/tmp/rw_phase5.py` (ephemeral; recreate after a VM replacement):
`create <queue>`, `configure <queue> <svc>`, `env <svc>`,
`deploy <svc>`, `deployments <svc>`, `instance <svc>`. Reuses
`/tmp/rw_gql.py` + `/tmp/rw_logs.py` from Phase 4. No secret value
is printed by any of them.
