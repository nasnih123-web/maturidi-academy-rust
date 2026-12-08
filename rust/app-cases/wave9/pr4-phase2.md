# PR-4 phase 2 — project + Postgres/Redis: BLOCKED by Railway workspace limit

Status: **project created; Postgres service exists but its deployment failed;
Redis was refused. Blocker #5 NOT proven. Nothing is running.**
Date: 2026-11-24 ~02:19–02:25 Tehran. Account: nasnih1234@gmail.com
(«حسین نسنیح»), workspace "حسین نسنیح's Projects"
(`fa8e84de-dec3-4da1-bd90-6d51927f42a5`).

## What was created

- **Project `maturidi-academy-rust-staging`** — id
  `196b8c73-28e9-4d57-a2d3-0decf93fb1f2`, environment `production`
  (`84d15eb9-60e7-4bb5-b93e-eb2d79286d21`).
- **Postgres service `Postgres`** — id
  `35b659c5-1d86-4051-82be-348ec76b7e81`, from the official Railway
  PostgreSQL template (`b55da7dc-09be-4140-bc65-1284d15d349c`, code
  `postgres`, image `ghcr.io/railwayapp-templates/postgres-ssl:18` —
  Postgres 18, plain image, no pgvector bundled).
  Template-deploy workflow `L2byiL`: **Complete**.
- **Redis: NOT created.** No Redis service exists in the project.

## The blocker — workspace limited (trial)

The Redis template deploy was rejected with Railway's explicit error
(workflow `vDXN4y`, status `Error`):

> "We limited this workspace after detecting unusual activity. Upgrade
> to a paid plan to lift this restriction automatically."

The Postgres deployment then failed the same way at the platform level:
deployment `d8f2e72c-3c25-4dcf-b9d0-f467b81cc525`, created
2026-11-23T22:49:34Z, status **FAILED** 0.7 s later
(`statusUpdatedAt` 22:49:35.621Z), **zero logs, diagnosis null** — it
never started. `activeDeployments` is empty.

Reading: the trial workspace ("30 days or $5.00 left", "Limited Trial",
seen in the dashboard) was limited after the first deploys, and the
remedy Railway names is a paid-plan upgrade. No redeploy was retried:
the failure is platform-level, not transient, and further mutations on
a flagged workspace were not attempted.

## Blocker #5 — NOT proven

No reachable Postgres exists, so `CREATE EXTENSION vector / pg_trgm`
could not be run. The open question is no longer "does Railway's
Postgres ship the extensions" but "the workspace must be upgraded
before anything can run". Note for the retry: the official template
image is plain Postgres 18 with no pgvector bundled, so even after the
upgrade, `CREATE EXTENSION vector` may fail and the plan's fallback
(a `pgvector/pgvector:pg16` image service) may be needed. `pg_trgm`
is a contrib extension and is expected to be present in either image.

## Usage / cost

The API's `workspaceUsageTotals` query shape was not resolved in this
phase (400 on the attempted selection); no dollar balance is exposed
there. Dashboard figure (parent-known): trial "30 days or $5.00 left".
No service is running, so no usage has accrued on this project.

## Helper bug found (for the parent, not fixed here)

`railway.py project-create` is broken against the live schema: it sends
`projectCreate(input: { name, teamId })`, but `ProjectCreateInput` no
longer has `teamId` — it has `workspaceId`. The first attempt failed
with "Workspace not found"; the project was created via `raw` with
`workspaceId`. The helper/CONNECTOR.md should be corrected before the
next project-create.

## What unblocks the next step (user decision)

Upgrade the `nasnih1234@gmail.com` workspace to a paid Railway plan
(the billing decision already open from phase 1), then: redeploy
Postgres, provision Redis, and run the extension proof. Nothing else
was touched: no API/sidecar/worker services created, no live project,
domain, DNS, or database touched, no secrets set. No connection
string, password, or token appears in this note.
