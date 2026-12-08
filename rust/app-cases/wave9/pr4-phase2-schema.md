# PR-4 Phase 2 — schema + seed on the staging Postgres: DONE

Status: **Schema migrated to the locked head and the staging admin
seeded, both proven in-network. The temporary runner service is
deleted; the project again holds exactly Postgres + Redis.**
Date: 2026-11-24 ~13:1x–13:2x Tehran. Account: bhkgyhiky@gmail.com
(«حسین علی»), project `maturidi-academy-rust-staging`
(`dea59f4d-d3b3-4d63-9253-e42691449231`), environment `production`
(`fed7e323-24a2-402a-8775-6f3e4661db0c`).
No TCP proxy was used (that path is abandoned); everything ran from
inside the project network. No live project, domain, DNS, or database
touched; `victorious-rebirth` untouched. No secret value appears in
this note.

## Method

A temporary one-off service `migrate-runner`
(`ceb59df1-9779-45a2-b6f9-9a77fceb182f`, image `python:3.14-slim`,
`restartPolicyType: NEVER`) ran inside the project network with
`DATABASE_URL=${{Postgres.DATABASE_URL}}` (a reference, never a
pasted value). Its start command installed git, cloned the original
repo, recreated the locked base, installed a minimal venv, ran
`alembic upgrade head`, then `python -m app.seed`, then a verification
query — all asserted, ending with the `MIGRATE-RUNNER-DONE` marker.
The service was deleted afterwards (`serviceDelete` → true).

Two Railway API behaviours found while building the runner (record
for later phases):

- `variableUpsert`, `serviceInstanceUpdate` and
  `serviceInstanceRedeploy` all return `Boolean!` — a selection set
  on them fails GraphQL validation. `serviceDelete` returns a
  boolean the same way.
- A service's `startCommand` is **executed directly, not via a
  shell**: a multi-line shell script failed with
  `exec: "set": executable file not found in $PATH`. The working
  shape is `sh -c "echo <base64> | base64 -d > /tmp/run.sh &&
  sh /tmp/run.sh"` — the base64 alphabet contains no characters
  that break Railway's command splitting.
- A one-off deployment's status flips: it reads `SUCCESS` while the
  container is still running and ends `CRASHED` once the command
  exits (with `restartPolicyType: NEVER` it stays down). `CRASHED`
  here is the expected terminal state for a finished one-off; the
  evidence is the log marker, not the status string.

## Locked-base recreation — main has moved

GitHub `main` of the original repo has moved past the lock: it is
now `6a2edbd`, no longer `9154d17`. The first runner attempt merged
PR #193 + #194 onto current main and the tree check failed
(`282020a9…` ≠ locked `73422149…`). The fix, used in the successful
run: check out the exact locked base commit
`9154d17b9adb4f97a3ed0f956b69c1c133757a74` first, then merge
`pr-193` (`658fcfc`) and `pr-194` (`e22b71d`) sequentially
`--no-ff` — the tree check then passed (`TREE OK`). PR heads are
unchanged from the lock.

**Consequence for CI:** the Rust repo's `alembic` job recreates the
locked base the same way this runner first tried (checkout of
current main + merge the two PRs). Since main moved, that job's
tree check will now fail on its next run. The fix belongs to a
follow-up: pin the base commit (`9154d17…`) instead of main, or
re-lock the base. This phase did not change CI.

## Evidence (deployment `c3f73e79-1259-4883-9829-496e527b1b86`, 217 log lines)

From the runner's own log lines (09:48:08–09:48:11Z):

- `TREE OK` — checkout matches the locked base tree
  `73422149c202d8b4e0a4a1c0bcc8dba3f79239f0`.
- `HEADS: f2a3b4c5d6e7 (head)` — single Alembic head, as expected.
- `ALEMBIC UPGRADE DONE` — `alembic upgrade head` ran clean
  (50 revisions).
- `SEED DONE` — `python -m app.seed` exit 0 (full seed: roles,
  permissions, platform settings, fatwa, calculators, LMS, social,
  PMS). The seed's own dependency gap found on the way: the seed
  path lazily imports `app.modules.quran.providers`, which imports
  `httpx` at module level — the runner's venv needed
  `httpx==0.28.1` added to the minimal set. The full venv set is
  recorded in the runner script (`/tmp/rw_migrate_setup.py`, not
  committed): alembic 1.20.0, sqlalchemy[asyncio] 2.1.5, asyncpg
  0.32.0, pydantic 2.14.1, pydantic-settings 2.16.1, pgvector
  0.5.1, cryptography 50.0.2, pyjwt 2.15.1, pyotp 2.10.0,
  argon2-cffi 25.1.0, fastapi 0.156.4, uvicorn[standard] 0.54.0,
  hijri-converter 2.3.2.post1, httpx 0.28.1. The set was proven
  locally first (full seed exit 0, rerun idempotent exit 0).
- Verification query (asserted in-run, all passed):
  - `VERIFY alembic_version=f2a3b4c5d6e7`
  - `VERIFY tables_total=120 app_tables=119` — 119 app tables
    (reconciles with PR-1's TEST_SCHEMA count of 119) +
    `alembic_version`.
  - `VERIFY extensions=['pg_trgm', 'vector']`
  - `VERIFY super_admin email=admin@staging.local active=True verified=True`
- `MIGRATE-RUNNER-DONE`.

Earlier attempts (same service, deleted with it): `e54273bb`
(CRASHED — the image default command before any start command was
set), `331c33da` (FAILED — the shell-script start command),
`b568db10` (CRASHED — tree mismatch on current main, exited before
touching the database), `6cd28c9e` (CRASHED — seed failed on the
missing `httpx`; the schema was already migrated and the admin row
had been created, so the final run found the admin existing and
completed idempotently).

## Staging admin

- Email: `admin@staging.local` (role `super_admin`, active,
  verified).
- Password: fresh random staging-only value, written ONLY to
  `~/workspace/pr4-staging-secrets.md` (outside the repo — never
  pushed to GitHub). It appears nowhere else: not in this note,
  not in any Railway log (the runner only referenced the
  `ADMIN_PASSWORD` variable), not in any report.

## Staging secrets (project variables, environment `production`)

Freshly generated, all ≥ 32 chars, all different from each other,
set via `variableUpsert` (`skipDeploys: true`) and confirmed present
by key name only: `JWT_SECRET`, `ENCRYPTION_KEY` (a real Fernet
key — the seed encrypts platform settings with it),
`STORAGE_SIGNING_SECRET`. Their values are recorded nowhere on
disk or in any report; they live only as Railway variables.
`ADMIN_EMAIL` / `ADMIN_PASSWORD` / `ENCRYPTION_KEY` were also set
as variables on the (now deleted) runner service only.

## What remains for PR-4

Phase 3 (S3), Phase 4 (sidecar), Phase 5 (six workers), Phase 6
(Rust API deploy), Phase 7 (cutover preflight), blocker proofs,
E2E + load test, backup/restore + rollback, the PR-4 PR. The
staging database is ready for them: schema at the locked head,
admin login available.
