# PR-4 Phase 5 rotation — remaining workers tested one at a time: DONE

Status: **All five remaining queues tested in the single freed slot;
worker-critical restored at the end, so the project is exactly as it
started (Postgres + Redis + sidecar + worker-critical).** Date:
2026-11-24 ~15:53–16:42 Tehran (12:2x–13:12 UTC). Account:
bhkgyhiky@gmail.com («حسین علی»), project
`maturidi-academy-rust-staging`
(`dea59f4d-d3b3-4d63-9253-e42691449231`), environment `production`
(`fed7e323-24a2-402a-8775-6f3e4661db0c`). User-approved plan: delete
only worker-critical, test the other five workers one by one in the
freed slot, restore worker-critical at the end. No live project,
domain, DNS, or database touched; `victorious-rebirth` untouched
(read-only project query only, to confirm the workspace count). No
secret value appears in this note.

## Starting point (verified first)

Workspace total was 5 services (staging: Postgres, Redis, sidecar,
worker-critical; `victorious-rebirth`: 1 service) — the free-plan
cap. `worker-critical` (`fc059ba1-23b8-43a0-aaac-ea2906fcacda`) was
deleted (`serviceDelete` → true) and verified gone before any
create; staging then held exactly Postgres + Redis + sidecar.

## Method (same for every queue)

Create `worker-<queue>` (original repo
`nasnih123-web/maturidi-academy`, branch `main`, source repo) →
`serviceInstanceUpdate` (`rootDirectory: apps/api`, start command,
`restartPolicyType: ON_FAILURE`, max retries 10) → service-level
env via `variableUpsert` (`skipDeploys: true`; `DATABASE_URL`
rewritten in-script to `postgresql+asyncpg://`, `REDIS_URL` as the
`${{Redis.REDIS_URL}}` reference, `JWT_SECRET` /
`ENCRYPTION_KEY` / `STORAGE_SIGNING_SECRET` copied from project
level, `APP_ENV=production`, `LOG_FORMAT=json`,
`ENCRYPTION_KEY_VERSION=1`, `APP_BASE_URL` = the sidecar's public
URL) → `serviceInstanceDeploy` → watch the newest deployment's
logs for the ARQ verdict → delete the service and verify it is
gone before the next create.

Start command for the five probes was the Phase 5 logging wrapper
(probe-only, the services were deleted afterwards):
`python -u -c "from app.core.logging import setup_logging;
setup_logging(); from app.worker import main; main()" <queue>`
— the declared command `python -m app.worker <queue>` is what
the services would run in production; the wrapper only adds
logging setup + unbuffered output, the worker code path is
identical. The restored worker-critical uses the declared command.

## Results

| Queue | Service id | Deployment watched | Verdict | Evidence (exact log line) | Deleted |
|---|---|---|---|---|---|
| `ai` | `3c089c6e-66fc-4579-ac27-6bef0544d444` | `8acf8a5c-ec68-4884-80ef-c7fdd225ffe3` | **CRASHED** (expected) | `RuntimeError: at least one function or cron_job must be registered` | yes |
| `media` | `a7005110-b3b4-4be1-b267-12b25d4844b5` | `7fcf0b75-d453-4e57-8f9f-de262df54aac` | **STARTED** | `Starting worker for 3 functions: transcribe_media, ocr_pdf, generate_subtitles`; `redis_version=8.2.11`; `media tools ready: {'ffmpeg': True, 'ffprobe': True, 'tesseract': True, 'pdftoppm': True} (STT faster-whisper model=small)` | yes |
| `telegram` | `dbb168b0-c037-42ce-b997-43f1ccb0117d` | `4a4c22ee-f6df-4412-9bbb-96a756dd5c78` | **STARTED** | `Starting worker for 2 functions: telegram_import_channel, telegram_publish_message`; `redis_version=8.2.11` | yes |
| `notifications` | `983c9f8f-9c25-4bb9-a09b-a51334cceac2` | `4a76ae0b-b91b-41fc-ac15-ae33388a13d0` | **STARTED** | `Starting worker for 2 functions: islamic-calendar-daily, task-due-soon`; `redis_version=8.2.11` | yes |
| `analytics` | `9520eca5-773f-4529-9aa9-21ccdfb8b055` | `86ebeea3-8866-4f45-ae85-0c08a2a6fe95` (redeploy; see below) | **STARTED** | `Starting worker for 1 functions: build-status-sync`; `redis_version=8.2.11` | yes |

- `ai` crashed exactly as predicted by the Phase 5 registration
  map: `ingest_knowledge_run` is not imported by `app/worker.py`,
  so the queue is empty. No fix was attempted (no permission for
  original-repo changes).
- `media` starting here as its own service confirms the Phase 5
  probe (which had repointed worker-critical at the media queue).
- `telegram`, `notifications`, `analytics` starting is new proof:
  Phase 5 had only predicted they should start.
- Every queue's verdict came from the newest deployment's logs.
  Each service also produced the expected throwaway first deploy
  (`serviceCreate` deploys before `rootDirectory` can be set) plus
  a second auto-triggered deploy from the `serviceInstanceUpdate`
  call; the verdict was always read from the newest deployment.

## Analytics anomaly — first deploy stuck, redeploy fixed it

The first analytics deployment `4aa70de1-b209-4557-bb20-5b72716449a4`
sat in `DEPLOYING` for ~10 minutes with **zero log lines** (checked
directly several times; the service instance confirmed it as the
active deployment with the correct wrapper start command). The
other four queues produced their verdict within ~2–3 minutes of
`DEPLOYING`. One `serviceInstanceRedeploy` produced deployment
`86ebeea3-8866-4f45-ae85-0c08a2a6fe95`, which reached the `STARTED`
verdict within ~1 minute. Conclusion: the first deployment itself
was stuck (platform-side), not the worker — the analytics worker
starts fine. Worth noting for later phases: a deployment stuck in
`DEPLOYING` with no logs is recoverable with a redeploy; do not
conclude the worker is broken from that state alone.

## Restore — worker-critical back in its declared state

Recreated as `worker-critical`, id
`ba483443-36d8-4fb2-8db6-e8169e1cdd4f` (new id is unavoidable after
a delete + recreate; name, config, and state match the original).
Instance verified: `startCommand: python -m app.worker critical`
(declared, no wrapper), `rootDirectory: apps/api`,
`restartPolicyType: ON_FAILURE`, `healthcheckPath: null`, same
service-level env as before. Latest deployment
`857830bf-612d-48a1-932f-58926dee0a22` is `CRASHED` with the exact
expected log line —
`RuntimeError: at least one function or cron_job must be registered`
— the empty-queue defect, unchanged. It is left in place, as
approved.

## Final project state (verified)

Staging holds exactly four services, as at the start:
`Postgres` (`97cbcab1`), `Redis` (`fdf01d33`), `sidecar`
(`70da6d1f`), `worker-critical` (`ba483443`, new id, CRASHED as
expected). Workspace total is back to 5 (staging 4 +
`victorious-rebirth` 1). The five rotation services are all
deleted (verified gone after each delete).

## What this proves — and what it does not

- Proves: four of the six queues start on the Railway-built image
  with the staging env (`media`, `telegram`, `notifications`,
  `analytics`); two queues cannot start until the original repo
  is fixed (`critical` empty, `ai` unimported). The worker image,
  env wiring, and per-queue start commands are all proven.
- Does NOT prove: the workers running together, or any real job
  completing — that needs all six services alive at once (Phase 8
  #3), which still needs the plan upgrade the user declined for
  now. Blocker #3 stays open.
- Still open (unchanged): original-repo fixes — register/remove
  `critical`'s jobs, import `fatwa.ingestion` in `worker.py`,
  `setup_logging()` in `worker.py`, `-u` in the worker tomls —
  through the original repo's own PR flow, user permission
  required.

## Tooling

`/tmp/rw_rot.py` (ephemeral; recreate after a VM replacement):
`services`, `delete`, `create`, `configure`,
`configure-declared`, `env`, `deploy`, `deployments`, `status`,
`logs`, `watch`. Uses `/tmp/rw_gql.py` (same credential mechanism
as the Railway helper). No secret value is printed by any of them.
