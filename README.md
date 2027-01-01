# Maturidi Academy — Rust API

**English | [فارسی](README.fa.md)**

[![CI: 4 gate jobs](https://img.shields.io/badge/CI-4%20gate%20jobs-blue)](https://github.com/nasnih123-web/maturidi-academy-rust/actions)

A Rust rewrite of the Maturidi Academy backend API: **471 served route+method combinations** (463 implemented natively in Rust, 8 delegated to a Python sidecar by design), behavior-compatible with the original FastAPI service it replaces. The web, CRM, and other user interfaces stay TypeScript; this repository is the API only.

> **Status in one line:** the rewrite is complete (Waves 1–8) and production-readiness work is in progress (Wave 9, PR-4), but this is **not yet a production deployment**: 12 of 13 release blockers are still open, and Python remains a permanent part of the system (sidecar, workers, schema migrations, seeding). See [Current status and honest limitations](#current-status-and-honest-limitations).

## Why this exists

Maturidi Academy is an Islamic educational platform (Hanafi–Maturidi scholarship): fatwa, Quran reading and memorization (hifz), library, video and audio lessons, an LMS, calculators, donations, and community features, administered through a CRM. Its original backend is Python/FastAPI.

This repository re-implements that API in Rust, route by route, against a locked baseline of the original (`9154d17` plus PRs #193/#194; locked SHA `5d1cb02…`, with tree-hash proof of the reconstructed base in CI — ADR-155). The goal is exact behavioral parity — same routes, same error envelope, same arithmetic — not a redesign. The port was done incrementally with rust-anything 3.1.0; Axum was chosen over a PyO3 bridge (ADR-005), the generic proxy was removed in Wave 8, and only the 8 routes listed below still call the Python sidecar (ADR-133/134). The live project and its DNS are untouched; any deployment of this code is a separate, new Railway project (ADR-004).

There is no benchmark in this repository, and this README makes no speed claim. A load test and a measured comparison against FastAPI are themselves an open release blocker.

## Features

Route counts below are served route+method combinations counted from the router: **471 total** (GET 221, POST 165, DELETE 38, PATCH 26, PUT 21) across 391 route registrations — **463 native + 8 sidecar**. The 166 admin combinations are distributed across the domains below. Where a feature is partial, stubbed, or honest-but-empty, it is marked ⚠️ rather than hidden.

### Identity and users

- Full authentication (22 routes): web registration with email/phone verification, login, rotating refresh tokens, logout, password reset, TOTP two-factor authentication, WebSocket tickets, fail-closed Turnstile captcha, Argon2id password hashing compatible with the Python hashes, HS256 JWT, and role-based access control.
- Profiles, avatars, sessions, consent records, GDPR data export, devices, and Web Push subscriptions.
- Admin user management.
- API keys (7 combinations) stored as SHA-256 hashes, with the raw key shown exactly once.
- Activity events, capped at 240/minute.
- Meta endpoints: theme, public settings, language.

### Home page and content

- Home-page sections with admin editing, and global search.
- CMS and content control center with a strict workflow — `draft → in_review → approved → published`, no skipping states — plus navigation, banners, announcements, pages, events, quotes, calendar, a unified admin inbox, and bulk operations.
- ⚠️ `GET /content/items` always returns `[]`. This is deliberate parity with the Python original, not a bug being concealed.
- Articles with a complete WordPress-style model.

### Fatwa

- Topics and categories, comparison, sharing, saving, quizzes, authenticity checking, submissions with a full lifecycle, and clusters.
- Admin tooling for chunks, ingestion, trusted sources, and audit.
- Hybrid retrieval using deterministic hash-based embeddings. ⚠️ These are not semantic embeddings.
- ⚠️ `POST /fatwa/ask` is served by the Python sidecar; ingest/reindex return `enqueued: false` instead of pretending work was queued.

### Quran, hifz (memorization), and adhan

- Quran reader with three providers: online `alquran_cloud`, `self_hosted` bundled Tanzil text, and bundled Persian translations; reciters and timings, notes, and reading state.
- Hifz: full attempt lifecycle, spaced repetition (SRS), study plans, tests, mutashabihat (similar verses) computed from the Tanzil text, tasmiʿ (recitation checking), statistics, and dashboard data.
- ⚠️ Four ASR scoring routes are sidecar routes, and the live hifz stream returns 503.
- Tasbih counter and adhan (prayer times) with a hand-written PrayTimes implementation, Jalali and Umm al-Qura Hijri calendars, and the Torbat-e Jam Ramadan table.

### Library, video, and audio

- Library with signed streaming/download URLs, multipart upload, version history with revert, and Telegram import.
- ⚠️ Reprocess / index-ai only record a pending state and return `enqueued: false`.
- Video as library items, with playlists, watch progress, VTT subtitles, and YouTube/Aparat links. ⚠️ Subtitle generation returns 202 with `enqueued: false`; generation itself stays in Python.
- Audio: settings and usage reporting, signed TTS downloads; with no TTS provider configured the API honestly reports `none`. ⚠️ `voice/transcribe` and `voice/ask` are sidecar routes.

### LMS and certificates

- Courses, lessons, progress, quizzes, cohorts, enrollment, certificates, and public certificate verification by code.
- ⚠️ Certificate PDF download returns 404 until the Python sidecar has rendered it, and the render trigger is not yet defined (release blocker #9).

### Calculators

- Zakat (including an extended variant) with online nisab rates, inheritance with two engines, and Arabic verb morphology (sarf).
- Exact decimal/fraction arithmetic, behavior-compatible with the Python implementation.
- ⚠️ Fiqh gate: without an approved `rule_config`, responses are 422 `rules_not_approved`. No fiqh table is hard-coded; rules stay pending scholarly review.

### Finance

- Donations via ZarinPal and IDPay with HTTPS verification and signed, deduplicated webhooks; manual donations with admin approval and receipt images; campaigns; recurring donations; admin ledger and reconciliation.
- ⚠️ Receipt PDF generation is a sidecar route. Live connection to a real payment-gateway account is unverified.

### Social, places, and widgets

- Groups, feed/posts/comments/likes/follows, admin moderation, and social notifications.
- Religious places with geographic filtering and anonymous submission.
- Four embeddable widgets gated by API key. ⚠️ The widget CORS wildcard must come from the deployment layer (release blocker #6).

### Sync, Telegram, and notifications

- Idempotent offline sync with a sequence cursor and conflict resolution. ⚠️ Sequence allocation uses `MAX+1` and has a known race (release blocker #7).
- Telegram with a secret-protected webhook, connect-by-code, import, and distribution policy. ⚠️ Without a bot token and workers, sends fail honestly rather than silently.
- Admin notifications with broadcast and delivery statistics.

### Admin and projects

- Fernet-encrypted settings, dead-letter handling with retry, custom fonts, builds and releases, connection tests, and roles.
- ⚠️ Rate limits on some admin routes are not enforced (release blocker #8).
- Projects and a Kanban task board with transition guards, staff assignment, and near-due tracking.

### Runtime platform

- `/health` and `/ready` probes, an honest report when media tools are absent, Prometheus `/metrics`, minimal OpenAPI (no `/docs` UI), uploaded-font serving, and a native WebSocket implementation with heartbeat, resume, and an outbox poller.
- Email via Resend/SMTP and SMS via Kavenegar, with honest failure reporting. ⚠️ No live message has been sent yet (release blocker #1).
- Local storage plus S3 with a hand-written SigV4 signer. ⚠️ No bucket has been created yet (release blocker #4).
- Upload scanning by SHA-256 blocklist plus EICAR test-file detection and manual admin review. There is no ClamAV.
- Redis-backed rate limiting (auth fails closed in production), audit log, outbox, and an error envelope shaped identically to the Python service.

### The 8 sidecar routes

Without `SIDECAR_URL` set, these return 503 with a dedicated error code instead of a fake success:

| Route | Purpose |
|---|---|
| `POST /api/v1/fatwa/ask` | AI fatwa answering |
| finance receipts route | Donation receipt PDF |
| 4 hifz routes | ASR scoring / audio search for memorization |
| `voice/transcribe` | Speech transcription |
| `voice/ask` | Voice question answering |

## Architecture

- **Language/runtime:** Rust (edition 2021; CI toolchain 1.100.0) on Tokio, with Axum 0.8, Tower-HTTP, and Serde.
- **Database:** SQLx 0.9.1 — PostgreSQL in production, SQLite in tests. Queries are written once with `?` placeholders and rewritten to `$1..$n` for Postgres; IDs and timestamps are generated in Rust.
- **Schema ownership:** there are no migrations in this repository. The schema (120 tables) belongs to Alembic in the original repository, and seeding is Python. This repository alone does not boot from zero.
- **Cache/rate limiting:** Redis 0.32, used only for rate limiting and probing.
- **Other dependencies:** reqwest 0.12 (rustls), lettre 0.11, jsonwebtoken 9, argon2 0.5; Fernet and TOTP are hand-written. 298 packages in `Cargo.lock`; package version 0.1.0.
- **Layout:** a single-package workspace. `lib.rs` holds the router, `Config`, and `AppState`; each domain is one `routes_*.rs` file. In total: 64 Rust files under `src/` (26 route files, 69,484 lines) and 19 integration-test files (31,213 lines) — 100,697 lines altogether.
- **Bundled data:** 18 MB across 10 files, embedded into the binary with `include_str!`: Tanzil Quran text, the Rowad and Taji Persian translations, Mukhtasar and Saadi commentaries, mushaf fonts, the Torbat-e Jam adhan table, and Husary timings for surahs 1 and 67.
- **Decisions:** 174 ADRs record the design decisions (for example ADR-003: UIs stay TypeScript; ADR-004: separate deployment; ADR-005: Axum over PyO3; ADR-133/134: sidecar contract). `MAP` (802 lines), `PLAN-API` (535 lines), and `RELEASE_BLOCKERS.md` (186 lines) document the route map, the API plan, and the open blockers; there are also a Persian cutover document with scripts and 186 replay-case files (documentation/fixtures, not an executable suite).
- **Deployment artifacts:** a multi-stage, non-root `Dockerfile`, `railway.toml`, and a cutover preflight script reporting GO / DEGRADED / NO-GO.

Python is a permanent, designed dependency of this system — the sidecar for the 8 routes above, six ARQ workers, Alembic migrations and seeding, PDF rendering, subtitle generation, and transcription/OCR. This project does not claim Python was eliminated.

## Getting started

### Prerequisites

- Rust toolchain (CI uses 1.100.0; no MSRV is declared).
- PostgreSQL with the `vector` and `pg_trgm` extensions.
- Redis (rate limiting).
- **The original Maturidi Academy repository**, for the Alembic schema and the Python seed. This repository contains no migrations and cannot create its database from zero on its own.

### Build and run

```bash
cargo build --release -p maturidi-api-rs --locked
```

or build the container image from the included `Dockerfile`. The service listens on `0.0.0.0:$PORT` (default 8000).

### Configuration

Configuration is read from environment variables in `Config::from_env`. There is no `.env.example` file. The variables include:

`APP_ENV`, `DATABASE_URL`, `REDIS_URL`, `SIDECAR_URL`, `PORT`, `CORS_ALLOW_ORIGINS`, `JWT_SECRET`, `ENCRYPTION_KEY` (and its related family), `STORAGE_SIGNING_SECRET`, `APP_BASE_URL`, captcha/Turnstile settings, `TRUSTED_PROXIES`, `STORAGE_PROVIDER` and the S3 settings, Resend/SMTP email settings, Kavenegar SMS settings, `SIDECAR_TIMEOUT_SECS`, and the WebSocket realtime settings.

⚠️ The code contains insecure development defaults. In production, every secret must be set explicitly.

## Usage

With the schema applied, the database seeded, and the environment configured, the API serves the same surface as the original FastAPI service, so existing TypeScript clients (web, CRM) can point at it unchanged. Operational endpoints:

- `GET /health` — liveness.
- `GET /ready` — readiness (also used by the alembic CI job to verify the Rust binary against a freshly migrated database).
- `GET /metrics` — Prometheus metrics.

Behavior to expect when optional services are absent is deliberately honest rather than simulated: sidecar routes return 503 without `SIDECAR_URL`, queued-work triggers return `enqueued: false` when nothing is enqueued, TTS reports `none` with no provider, and unapproved calculator rules return 422 `rules_not_approved`.

## Testing and CI

- **373 test functions** in total: 334 integration tests across 19 files plus 39 unit tests. 24 of them are PostgreSQL smoke tests spread over 18 files.
- **Four merge-gate CI jobs:**
  - `rust` — `cargo fmt`, clippy with `-D warnings`, locked build, `cargo test` on SQLite, the PostgreSQL smoke tests run sequentially against `pgvector/pgvector:pg16`, and `cargo audit` with no ignores. Deliberately run without Redis.
  - `redis` — the 6 `wave9_pr2` tests against a real Redis.
  - `docker` — image build plus an SPDX SBOM.
  - `alembic` — reconstructs the locked baseline, proves identity by tree hash, runs the Alembic upgrade on a real PostgreSQL, and checks the Rust binary's `/ready`.
- Documented evidence in the repository: the full suite at 373/373 locally, the Redis mirror at 6/6, the alembic check passing, and a full-stack battery of 59 pass / 4 fail / 6 info out of 69 (the 4 failures are parity differences against Python). These results are quoted from the repository documents; they were not re-run for this README, and the current greenness of CI on GitHub is **unverified** — the badge above links to the runs rather than claiming a state.

⚠️ **Dependency advisories (reported, unverified from outside the repository):** `Cargo.lock` pins lettre 0.11.24 and the audit gate runs with no ignores. Five RustSec advisories (RUSTSEC-2026-0665 to -0669, fixed in lettre 0.11.26) have been reported against that version; if they apply, the next push would turn the `rust` job red until lettre is upgraded. There is no ADR or patch for this in the repository yet, and `cargo audit` was not run while preparing this README, so treat this as reported-but-unverified. chrono also carries an unmaintained warning.

## Current status and honest limitations

The rewrite is finished; production is not. Waves 1–8 are complete and Wave 9 (production readiness) is at PR-4. The staging environment on Railway, as documented in the repository (its status today is **unverified**): PostgreSQL and Redis are up, schema and seed are applied, `vector` + `pg_trgm` are proven on the Railway Postgres (closing blocker #5), and the Python sidecar is healthy — but the free plan's five-service cap, with the Hobby upgrade declined, means the Rust API service itself was never created there and its `Dockerfile` has never been built on Railway (blocker #11). Worker rotation tests showed four of six queues starting; the `ai` and `critical` workers crash due to two defects in the original repository, and all six workers running together is unproven.

**12 of 13 release blockers remain open:**

1. Live email/SMS keys and a real delivery test.
2. The 8 sidecar routes proven against a real sidecar.
3. Real workers running together.
4. S3 bucket creation and file migration.
5. ~~pgvector/pg_trgm on staging Postgres~~ — proven, closed.
6. Widget CORS wildcard from the deployment layer.
7. The sync sequence-allocation race (`MAX+1`).
8. Rate limits on some admin routes.
9. Certificate PDF render trigger.
10. Subtitle-generation trigger.
11. First Railway build of the Rust service.
12. Backup and rollback.
13. Load testing and a measured comparison against FastAPI.

Known in-code incompleteness, stated plainly: the live hifz stream returns 503; media tools may be absent and are reported as such; several enqueue paths return `enqueued: false`; the content control center list is always empty (Python parity); fatwa embeddings are hash-based, not semantic; TTS has no provider by default; SMS supports only Kavenegar; OpenAPI output is minimal with no docs UI; and 512 MB uploads are buffered in memory.

Unverified today: current CI greenness, today's staging status, branch protection, the lettre advisories above, and live behavior against a real payment gateway, Telegram, Resend, Kavenegar, and S3.

## Roadmap

Only what the repository's own blocker list supports: close the 12 open release blockers above — live mail/SMS delivery, sidecar and worker proof against the real Python services, S3 bucket and file migration, widget CORS, the sync race, admin rate limits, certificate/subtitle triggers, the first Railway build of this service, backup/rollback, and finally load testing with a measured FastAPI comparison — before any production cutover. Anything beyond that is not planned in the repository documents and is not promised here.

## Contributing and support

There is no `CONTRIBUTING.md`, `SECURITY.md`, or `CHANGELOG` in the repository yet. Issues and questions belong in the GitHub issue tracker of `nasnih123-web/maturidi-academy-rust`. Contributions should preserve the project's core contract: behavioral parity with the locked Python baseline, honest failure instead of simulated success, and a recorded ADR for design decisions.

## License

There is **no `LICENSE` file** in this repository. The only license declaration is `license = "MIT"` in `Cargo.toml`, which for a public repository is not a complete or unambiguous grant — treat the licensing of the code as not yet formally settled, and do not assume redistribution rights beyond what that declaration states.

Bundled data has its own situation: the Tanzil Quran text carries CC BY 3.0 attribution. For the bundled translations, commentaries, Husary timings, and the Torbat-e Jam table, the repository contains no license or attribution document, so redistribution of those data files is unverified.
