# maturidi-academy-rust

Rust rewrite of the Maturidi Academy API server.

- **Original:** `nasnih123-web/maturidi-academy` — FastAPI (Python) + Next.js + CRM + mobile + desktop.
- **This repo:** backend API only, in Rust (Axum + Tokio + SQLx + Postgres). Web / CRM / mobile stay as they are for now and keep calling the same API.
- **Base (locked, re-locked 2026-12-02 by ADR-185):** original `main` at `6a2edbd28dac5236a9666baadd240dd884e3ef9d` (merge of PR #205 — Quran children section), tree `282020a9bfb6f3bc60aff73b07cfc8c18c773846`, Alembic single head `0f64b32a1eae` (54 revisions; 125 public tables = 124 app + `alembic_version`). This is a pushed commit, so CI checks it out by SHA directly. It replaces the earlier lock (main `9154d17` + PRs #193/#194, never-pushed merge `5d1cb02`, head `f2a3b4c5d6e7`); the original API deltas in between (PRs #195/#196/#197/#205) are ported — see `rust/MAP.md` "Original-main sync". The base moves only by a new ADR.
- **Method:** [rust-anything](https://github.com/erkamyaman/rust-anything) 3.1.0 — record the original's behaviour, port one piece at a time, prove each piece with `app record` / `app replay` and `gate`. See `rust/MAP.md` and `rust/DECISIONS.md`.
- **Status:** Wave 8 (lift) done — the full API is pure Rust (487 route+method combos served since the original-main sync: 478 native + 9 sidecar-contract routes — the 8 HTTP ones plus the hifz live-stream WebSocket, now relayed to the sidecar, ADR-183), the catch-all proxy is gone, and the whole app-cases replay passes locally. Nothing is deployed yet. The live project is untouched, and any future deploy would be on a new Railway server, fully separate (see `scripts/cutover.sh` + `scripts/cutover-README.md`).
- **Wave 9 (Production Readiness, in progress):** PR-1 architecture + cutover reconciliation (merged as PR #1), PR-2 CI + build verification (merged as PR #2), PR-3 production blockers (in progress), PR-4 staging deploy on a NEW Railway project. Standing rules for Wave 9: **UIs (web, CRM, mobile, desktop) stay TypeScript — no Rust UI rewrite**; the live project, its domains/DNS and its database are never touched; every change goes in an independent PR with tests and docs; a PR is never declared complete on SQLite tests alone. What still blocks cutover is registered in **`rust/RELEASE_BLOCKERS.md`** (ADR-163) — an entry leaves that list only when its unblock condition is proven.

## CI

`.github/workflows/ci.yml` has four jobs, all merge gates (a failing
run blocks the PR — branch protection requires the checks `rust`,
`redis`, `docker` and `alembic` on `main`; set 2026-11-23, see
`rust/MAP.md`, Wave 9 PR-2):

- **`rust`** — fmt, clippy, `cargo build --release --locked`,
  `cargo test` (SQLite), the PostgreSQL smokes run sequentially (one
  binary at a time, `WAVE2_PG_URL` set only there), and `cargo audit` (fails on any RUSTSEC advisory — the two ADR-152 exceptions were closed by PR-3, ADR-157: sqlx 0.9.1 + libsqlite3-sys 0.40.0, audit clean with no ignores). Service:
  `pgvector/pgvector:pg16`. No Redis service here, on purpose
  (ADR-154): a live Redis at localhost:6379 is the test configs'
  default `redis_url`, and every binary would share the auth
  rate-limit counter and 429 itself.
- **`redis`** — `cargo test --test wave9_pr2` against the real Redis
  service (`redis:7-alpine`, `REDIS_URL` set only in this job).
- **`docker`** — first-ever build of the repo `Dockerfile` (no push),
  then a syft SBOM (SPDX JSON) uploaded as artifact `sbom`.
- **`alembic`** — checks out the original repo directly at the locked
  base SHA `6a2edbd` (read-only; no PR merge steps since ADR-185), runs `scripts/alembic-check.sh`: single Alembic head,
  `alembic upgrade head` on a real pgvector Postgres, schema
  verification (head `0f64b32a1eae`, 125 tables), and the Rust binary's `/ready` against the migrated
  schema. The same script runs locally.

Local verification mirrors CI: `cargo fmt --all -- --check`,
`cargo clippy --all-targets -- -D warnings`, then the test suite one
binary at a time with `WAVE2_PG_URL` set (the smokes share one
database), plus `bash scripts/alembic-check.sh` for the migration
check. There is no Docker daemon in the dev VM, so the `docker` job
can only be verified by CI.

## Important finding

`rust-anything analyze` says FastAPI / Starlette have **no Rust equivalent** and 25 of 30 API units are Blocked for that reason. The PyO3 bridge cannot turn a FastAPI server into a pure Rust server — so this port is an Axum rewrite. Waves 1–7 kept a Rust front door that proxied unported routes to the original; **Wave 8 removed that proxy entirely** (ADR-133): there are no unported routes left — every route is native, an explicit sidecar-contract route (ADR-134), or dev-only. See ADR-005 in `rust/DECISIONS.md`.
