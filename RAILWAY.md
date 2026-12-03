# RAILWAY.md — deploying the Rust API on a NEW Railway project

> **وضعیت:** آماده، **مستقر نشده**. هیچ پروژهٔ Railway برای سرور راست ساخته نشده
> (Release Blockers #11). پروژهٔ زنده، دامنه‌ها و دیتابیسش هرگز لمس نمی‌شوند.
> Runbook کامل (فارسی): `scripts/cutover-README.md`. فهرست متغیرها: `.env.example`.
>
> **Status:** prepared, **not deployed**. Everything here targets a NEW project only.

## 1. railway.toml is not load-bearing / ‏railway.toml تکیه‌گاه نیست

Railway has deprecated Config as Code (checked 2026-12-02,
https://docs.railway.com/config-as-code): existing `railway.toml` files keep
working only for services that already use them, until the **2027-01-01**
hard cutoff, and **new services cannot opt in**. The Rust service will be a
new service, so `railway.toml` must be assumed **ignored**. Every setting
below is set **by hand in the dashboard**; the image's own `CMD` carries the
start command. `railway.toml` stays in the repo only as a mirror of §2
(ADR-172). Moving to Railway IaC (`.railway/railway.ts`) is a follow-up for
whoever creates the project (blocker #20).

Config as Code در Railway منسوخ شده: سرویس جدید نمی‌تواند از آن استفاده کند و
از ۲۰۲۷-۰۱-۰۱ کلاً خوانده نمی‌شود. پس همهٔ تنظیمات §۲ را **دستی در داشبورد**
بگذارید؛ فایل `railway.toml` فقط آینهٔ همین جدول است.

## 2. Dashboard settings — service `api` (Rust) / تنظیمات داشبورد

| Setting (Service → Settings) | Value |
|---|---|
| Source | GitHub `nasnih123-web/maturidi-academy-rust`, branch `main`, root directory `/` |
| Builder | Dockerfile, path `Dockerfile` |
| Custom start command | **leave empty** — the image `CMD ["./maturidi-api-rs"]` is the start command (no shell wrapper) |
| Pre-deploy command | **leave empty** — no migrations on deploy (§4) |
| Healthcheck path | **`/ready`** (200 only when Postgres answers `SELECT 1`; 503 otherwise) — not `/health` |
| Healthcheck timeout | `300` s |
| Restart policy | On failure, max retries `10` |
| Replicas | exactly **1** (per-process quotas/caches, cutover-README §3) |
| Networking | private networking on; public domain = Railway-generated `*.up.railway.app` only. **No custom domain / DNS change** without the user's explicit go-ahead |
| Port | nothing to set — Railway injects `PORT`, the binary binds `0.0.0.0:$PORT` |
| Volume | none — storage is S3-compatible in production (ADR-162); the binary exits 1 at boot on `STORAGE_PROVIDER=local` with `APP_ENV=production` |

CI proves the image boots on `$PORT` and answers `/health`, and that
`APP_ENV=production` + local storage exits 1 (`docker` job, ADR-171).

## 3. Variables / متغیرها

Set every variable in `.env.example` that applies, as **service variables**
(never committed). Minimum for production: `APP_ENV=production`,
`APP_BASE_URL`, `DATABASE_URL` (`${{Postgres.DATABASE_URL}}` of the NEW
Postgres), `REDIS_URL`, `JWT_SECRET`, `ENCRYPTION_KEY`,
`STORAGE_SIGNING_SECRET` (each ≥ 32 chars, all different), `STORAGE_PROVIDER=s3`
+ `S3_*`, mail/SMS keys, `TURNSTILE_SECRET_KEY` (or a deliberate
`CAPTCHA_ENABLED=false`), `CORS_ALLOW_ORIGINS`, `TRUSTED_PROXIES` /
`TRUSTED_PROXY_HOPS` for the Railway edge, `SIDECAR_URL` (internal URL of the
NEW sidecar). Pool/realtime/Argon2 tuning (`DB_POOL_MAX`,
`DB_POOL_ACQUIRE_TIMEOUT_SECS`, `REALTIME_POLL_OVERLAP_SECS`,
`ARGON2_MAX_CONCURRENCY`) is optional. Validate before the first deploy:

```bash
CUTOVER_ACK_NEW_PROJECT=yes bash scripts/cutover.sh --env-only --env-file new-project.env
```

The sidecar and the Rust API must share `JWT_SECRET`, `ENCRYPTION_KEY`
(+ version/keys) and `STORAGE_SIGNING_SECRET`.

## 4. Migration policy / سیاست مایگریشن (ADR-171)

- The Rust binary has **no migrations** and never runs any on boot. The
  production schema is the ORIGINAL repo's Alembic history at `LOCKED_COMMIT`
  (`scripts/locked-base.env` — the only place the commit/tree/head live).
- The schema moves **only** through one explicit release step, run by a
  person, before deploying a build that needs it:

  ```bash
  git -C original checkout "$(. scripts/locked-base.env; echo $LOCKED_COMMIT)"
  CUTOVER_ACK_NEW_PROJECT=yes DATABASE_URL='<NEW db url>' ORIGINAL_DIR=original \
    bash scripts/release-migrate.sh
  ```

  It refuses without the ack or on a live-host URL, proves the checkout tree,
  checks the single head, upgrades, and verifies `alembic_version`. Never
  downgrade. A restore of the live DB lands at the live head — re-lock first
  (blocker #14).
- Then `scripts/cutover.sh` (full run) must say GO (0) or DEGRADED (2).

مایگریشن فقط یک قدم صریح انتشار است (`release-migrate.sh`)؛ نه در بوت راست، نه در
بوت سایدکار، نه با pre-deploy command.

## 5. First admin — once / ادمین اول — فقط یک بار

Empty-database path only. From the original checkout at `LOCKED_COMMIT`
(same Python env as `release-migrate.sh`, plus the original's full
`apps/api/requirements.txt`), pointed at the NEW database and with the same
secrets as the services:

```bash
cd original/apps/api
DATABASE_URL='postgresql+asyncpg://<NEW db>' APP_ENV=production \
JWT_SECRET=... ENCRYPTION_KEY=... STORAGE_SIGNING_SECRET=... \
ADMIN_EMAIL='<email>' ADMIN_PASSWORD='<strong password>' \
python -m app.seed
```

(`ADMIN_PHONE` instead of `ADMIN_EMAIL` is accepted.) Run it **once**, after
the migration, then remove `ADMIN_*` from wherever you set them. The seed checks
for existing rows before inserting, but a re-run is still never part of a
deploy. The Rust binary has no seed command. Railway one-off:
`railway run --service sidecar python -m app.seed`.

## 6. Sidecar service — start command override / سایدکار بدون مایگریشن

The Python sidecar uses the original `apps/api` image. Its `start.sh` runs
`alembic upgrade head` and `python -m app.seed` on **every boot** — that must
not happen on the new project (blocker #21). Set the sidecar's **Custom start
command** in the dashboard to run uvicorn only:

```
sh -c 'exec uvicorn app.main:app --host 0.0.0.0 --port ${PORT:-8000} --proxy-headers --timeout-graceful-shutdown 30'
```

- Root directory `apps/api`, Dockerfile builder, healthcheck `/health`,
  restart on failure, 1 replica, **no** pre-deploy command.
- The media-worker loop lives only in `start.sh`, which no longer runs, so
  `MEDIA_WORKER` has no effect; run the media worker as its own service.
- ARQ workers (`critical`, `ai`, `media`, `telegram`, `notifications`,
  `analytics`): same image, start command `python -m app.worker <queue>`,
  no healthcheck, same variables.
- Point the Rust service's `SIDECAR_URL` at the sidecar's **private** URL
  (`http://<sidecar>.railway.internal:<port>`), never the live API.

‏`start.sh` اصل در هر بوت alembic و seed را اجرا می‌کند؛ روی سایدکار جدید start
command را دستی به همان دستور uvicorn بالا تغییر دهید.

## 7. Order / ترتیب

1. New project → Postgres (with `vector` + `pg_trgm`, blocker #5) + Redis.
2. `release-migrate.sh` (§4) → first admin (§5, empty DB only).
3. Sidecar + workers (§6).
4. Rust `api` service (§2–§3).
5. `cutover.sh` full run with `RUST_API_URL` set → GO / DEGRADED.
6. DNS: only on the user's explicit instruction.
