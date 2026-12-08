# PR-4 phase 2 (retry) — project + Postgres/Redis on the new account: DONE, blocker #5 PROVEN

Status: **Postgres + Redis both deployed SUCCESS; blocker #5 PROVEN
(`vector` + `pg_trgm` both present on Railway Postgres 18.7). Nothing
else created; the temporary probe service was deleted.**
Date: 2026-11-24 ~10:44–10:55 Tehran. Account: bhkgyhiky@gmail.com
(«حسین علی»), workspace "حسین علی's Projects"
(`d5d09171-fd34-4abb-95d7-329483c35ab0`). This account is confirmed by
the user as the staging account and is dedicated to the Rust project.
The pre-existing project `victorious-rebirth` (`5d4376a0`) in the same
workspace was NOT touched.

## What was created

- **Project `maturidi-academy-rust-staging`** — id
  `dea59f4d-d3b3-4d63-9253-e42691449231`, environment `production`
  (`fed7e323-24a2-402a-8775-6f3e4661db0c`). Created with the helper's
  `project-create --workspace-id` (the `teamId` bug is fixed).
- **Postgres service `Postgres`** — id
  `97cbcab1-bb8d-4f73-a945-3e8a5e6fa198`, from the official Railway
  PostgreSQL template (`b55da7dc-09be-4140-bc65-1284d15d349c`, code
  `postgres`, image `ghcr.io/railwayapp-templates/postgres-ssl:18`).
  Deployment `cf057025-0d30-4cf2-a1d2-896a26951001`: **SUCCESS**
  (created 2026-11-24T07:12:18Z, finished 07:12:26Z).
- **Redis service `Redis`** — id
  `fdf01d33-295a-4ba2-95c1-52e757dccc46`, from the official Railway
  Redis template (`895cb7c9-8ea9-4407-b4b6-b5013a65145e`, code `redis`,
  image `redis:8.2`). Deployment
  `030db508-9952-4fe7-8665-5459abbc04e1`: **SUCCESS** (created
  2026-11-24T07:12:22Z, finished 07:12:27Z).

Both services were deployed with `templateDeployV2` (template id +
project id + environment id + the template's own `serializedConfig`,
fetched first via the `template(code:)` query). No limit error
anywhere: this workspace is NOT limited, unlike the nasnih1234
workspace in the first phase-2 attempt (see `pr4-phase2.md`).

## Blocker #5 — PROVEN

`CREATE EXTENSION IF NOT EXISTS vector;` and `CREATE EXTENSION IF
NOT EXISTS pg_trgm;` both returned `CREATE EXTENSION` against the new
Postgres, and `pg_extension` lists exactly three extensions:
`pg_trgm`, `plpgsql`, `vector`.

- Postgres version: **PostgreSQL 18.7 (Debian 18.7-1.pgdg13+5)**.
- Correction to the phase-2 expectation: the official template image
  **does bundle pgvector** — no `pgvector/pgvector:pg16` image
  fallback is needed.

How it was proven: direct `psql` from this VM is NOT possible —
`DATABASE_URL` is `postgres.railway.internal`, reachable only inside
Railway's private network. A temporary service `pg-probe`
(`0ac863ee-c086-450b-a6d5-5e8a824efadf`, image `postgres:18`, variable
`DATABASE_URL=${{Postgres.DATABASE_URL}}`, start command running
`psql` with the version + `CREATE EXTENSION` + extension-list
queries) ran inside the project network; deployment
`4269cf45-54d3-4b88-80f1-8e6385b6155f` finished SUCCESS in ~7 s and
its `deploymentLogs` (15 lines, no errors) carry the proof. The
probe service was deleted afterwards (`serviceDelete` → true); the
project now holds exactly Postgres + Redis.

TCP-proxy note for later phases: the live GraphQL schema has NO
`tcpProxyCreate` mutation (255 mutations; only `tcpProxyDelete`
exists), although the `TCPProxyCreateInput` type is present. A
`serviceDomainCreate` call was tried and deleted again — it creates
an HTTP `*.up.railway.app` domain, not a TCP proxy. External tools
(migration runs, `psql` from this VM) will need either an in-network
probe/one-off service or the dashboard's TCP proxy; the API alone
cannot create one today.

## Usage / cost

Not resolved in this phase (the `workspaceUsageTotals` query shape
was already unresolved in the first phase-2 attempt; not re-tried).
No service is running a workload yet, so usage so far is the two
idle database deployments only.

## What remains for PR-4

Phase 2 of the plan (schema + seed), Phase 3 (S3), Phase 4
(sidecar), Phase 5 (six workers), Phase 6 (Rust API deploy),
Phase 7 (cutover preflight), then blocker proofs, E2E + load test,
backup/restore + rollback, and the PR-4 PR. Nothing else was
touched: no API/sidecar/worker services created, no live project,
domain, DNS, or database touched, no secrets set. No connection
string, password, or token appears in this note.
