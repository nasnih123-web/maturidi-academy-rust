# PR-4 — Local full-stack test battery (2026-11-24)

Local run of the whole staging stack on this VM (no Railway — the free-plan
service cap blocks running everything there), plus the Phase 7/8/9 battery
against it. User instruction: «روی سرور خودت همه رو بالا بیار همه تست ها رو بگیر».

**Headline: the stack runs and most of the battery passes (56/69), but the
battery found three real Rust bugs (one of them breaks every endpoint that
reads an encrypted setting, one breaks every registration, one locks out
every TOTP user). All three are root-caused below with file:line evidence.
Nothing was fixed — the working copy was built and run as-is (main HEAD
76405b0 + unpushed doc/notes changes); no commits, no pushes, no
original-repo changes, no Railway changes.**

## 1. Stack status (left RUNNING, as the user asked)

All on 127.0.0.1. Launchers: `~/workspace/pr4-local/run-stack.sh`
`[sidecar|workers|rust|all]`, `stop-stack.sh [name|all]`. PIDs in
`~/workspace/pr4-local/pids/`, logs in `~/workspace/pr4-local/logs/`.
Env: `~/workspace/pr4-local/local.env` (mode 600, fresh local-only secrets).

| Service | Port / PID (at end of battery) | Status | Evidence |
|---|---|---|---|
| Postgres 16 | 5432, DB `maturidi_local` | UP | alembic head `f2a3b4c5d6e7`, 120 tables, extensions `vector` + `pg_trgm` |
| Redis 7.0.15 | 6379 | UP | `redis-cli ping` → PONG |
| Python sidecar (original repo `apps/api`, main `6a2edbd`) | 8000, pid 15268 | UP | `GET /health` 200 `{"status":"ok","env":"dev"}`, `GET /ready` 200 `{"db":"ok","redis":"ok"}`, dispatcher started (`poll_interval=1.0s`) |
| Rust API (release binary, main HEAD `76405b0`) | 8001, pid 15375 | UP | `GET /health` 200, `GET /ready` 200 `{"db":"ok","redis":"ok"}` |
| worker-telegram | pid 12279 | UP | `Starting worker for 2 functions: telegram_import_channel, telegram_publish_message` |
| worker-notifications | pid 12280 | UP | `Starting worker for 2 functions` (2 crons) |
| worker-analytics | pid 12281 | UP | `Starting worker for 1 function` (1 cron, fires every 2 min) |
| worker-critical | — (crashed) | DOWN, expected | `RuntimeError: at least one function or cron_job must be registered` — empty queue, known original-repo defect |
| worker-ai | — (crashed) | DOWN, expected | same error — `ingest_knowledge_run` unimported by `app/worker.py`, known defect |
| worker-media | — (crashed) | DOWN, blocked-locally | `RuntimeError: media tools missing: faster-whisper` — the `_media_startup` gate; faster-whisper NOT installed per task (too heavy); media worker already proven on Railway; job functions proven by direct invocation (§5) |

Local deviations (deliberate, recorded): both stacks run `APP_ENV=dev` —
Python refuses `APP_BASE_URL` localhost in production, Rust refuses
`STORAGE_PROVIDER=local` in production (both gates verified working by
their refusals). `CAPTCHA_ENABLED=false` (no Turnstile key locally).
No mail keys, no S3 (Phase 3 choice still open).

## 2. Cutover preflight (Phase 7, `scripts/cutover.sh`)

Two runs, logs `logs/cutover.log` + `logs/cutover2.log` (second run with a
Rust-form `DATABASE_URL=postgres://…`, file `cutover.env`).

- Run 2: **exit 1, NO-GO, 1 hard failure, 3 warnings, 1 degraded.**
- The single hard failure is the script's Railway assumption:
  `APP_BASE_URL is a localhost URL — must be the NEW public API origin`.
  Expected locally; not a product defect.
- Everything else OK: secrets ≥32 chars; Postgres `SELECT 1`; Redis PING;
  extensions `vector`/`pg_trgm`; `alembic_version = f2a3b4c5d6e7`; 30 core
  tables; outbox 0 pending; bundled Quran data all OK; Step 6 sidecar UP,
  alquran-cloud UP, zarinpal UP, wallex/coingecko/youtube-oembed/github-api
  UP, telegram-api UP, resend-api UP; Step 7 all 8 live probes OK
  (`/health`, `/ready`, `/api/v1/health`, `/metrics`, `/openapi.json`,
  `/static/…` 404, `/docs` 404, unknown path 404 with `http_error`
  envelope). Degraded: idpay DOWN (unreachable from here).
- Stale text in `cutover.sh` itself (post-PR-3, doc only): it still says
  "the Rust mailer is a STUB" and "STORAGE_PROVIDER=local (only provider
  the Rust binary implements, ADR-015)" — both wrong since PR-3 (ADR-158
  real mail, ADR-162 S3). The plan's §7 adhan example URL is also wrong
  for both stacks: it uses `latitude`/`longitude`; both stacks accept
  `lat`/`lng` (verified in Python `router.py:358` and Rust
  `resolve_location`).

## 3. Battery results — full run (`battery.py all`, `logs/battery-all.json`)

**56 pass / 7 fail / 6 info, 69 checks.** Scripts:
`~/workspace/pr4-local/battery.py`, `battery_media.py`,
`admin_2fa.py`, `admin_full_token.py`. Two of the 7 "fails" are honest
parity (both stacks return the same 422, §3.3); the other 5 are real bugs.

### 3.1 What passed (evidence in `logs/battery-all.json`)

- Auth (Rust): admin login 200, fresh-user login 200, refresh 200.
- Smoke (Rust, 9/11 + 1 info): themes, home/sections, search, surahs,
  articles, fatwa/categories, videos, library, adhan (`lat`/`lng`) all 200.
  Smoke (sidecar, 6/6): same routes 200, **including the two Rust 500s
  below** — same DB, same request, sidecar 200 / Rust 500.
- WS: ticket 200, subscribe `user.*` ack; **live `user.logged_in` frame
  delivered 0.6 s after login** (re-run `logs/battery-ws.json`, 6 pass /
  1 fail). Note: the first full run showed "no frame in 20 s" because the
  test triggered the *admin's* login while connected as the test user —
  `event_visible` (`routes_lift.rs:965`) correctly hides other users'
  `user.*` events. Retriggering as the same user delivered the frame.
- Sidecar 8 (all 8 proven to reach the real sidecar through the Rust
  forwarder): `fatwa/ask` 200 with honest `llm_unavailable` + citations;
  SSE `fatwa/ask?stream=true` 200 `text/event-stream`, 2 data events;
  receipts 404 `donation_not_found`; hifz grade/grade-word/test-answer/
  voice-search 422 validation errors from the sidecar; voice/transcribe
  + voice/ask 503 `antivirus_unavailable` — the **sidecar's own** ClamAV
  gate answering through the forwarder (not the forwarder's 503).
- Dispatcher: `user.logged_in` row got `processed_at` set (~1 s after
  insert); 0 unprocessed rows at end of battery.
- Jobs (worker logs, `logs/worker-*.log`): `islamic-calendar-daily` →
  success `{'date': '2026-11-24', 'hijri': {'month': 6, 'day': 14}, …}`;
  `task-due-soon` → success `{'scanned': 0, 'notified': 0}`;
  `build-status-sync` → success (fires every 2 min on its own too)
  `{'provider_configured': False, 'checked': 0, 'updated': 0}`;
  `telegram_publish_message` (random id) → worker ran it in 0.45 s and
  failed honestly `APIError: رکورد انتشار یافت نشد`. (The battery's
  `job.result()` calls returned `ResultNotFound`/`DeserializationError`
  for these — an arq result-retrieval artifact; the log lines are the
  evidence.)
- E2E (both stacks, 200): users/me, fatwa/categories, articles, videos,
  library items, LMS courses (seeded course present), hifz stats,
  quran/surahs, finance campaigns.
- Load (100 requests, 20 concurrent, each endpoint, both stacks):
  Rust surahs 36.5 rps mean 382 ms p95 573 ms max 656 ms;
  Rust fatwa/categories 36.3 rps mean 372 ms p95 548 ms;
  Rust articles 36.3 rps mean 380 ms p95 557 ms;
  sidecar surahs 34.9 rps mean 409 ms p95 573 ms;
  sidecar fatwa/categories 26.0 rps mean 535 ms p95 800 ms;
  sidecar articles 29.1 rps mean 498 ms p95 683 ms.
  100/100 OK on all six. (Single-VM, cold-cache numbers — modest, not a
  production benchmark.)
- Documented 503s (both conditions verified by hand): sidecar stopped →
  `fatwa/ask` 503 `fatwa_ask_unavailable`; Rust started with `SIDECAR_URL`
  unset → `fatwa/ask` 503 `fatwa_ask_unavailable`, `voice/transcribe`
  503 `voice_stt_unavailable`. Sidecar restarted afterwards; stack
  verified 200/200 again.

### 3.2 Real bugs found (all three need a Rust fix; none was made here)

**Bug 1 — Rust cannot decrypt Python-written Fernet envelopes (breaks
every endpoint that reads an encrypted `platform_settings` row).**
`rust/app/src/crypto.rs:130`: `fernet_decrypt` decodes the token with
`URL_SAFE_NO_PAD`; `fernet_encrypt` (`:123`) also emits NO_PAD. Python's
`cryptography` Fernet emits standard padded tokens. `settings.rs:52`
maps any decrypt failure to `ApiError::internal()` (500, unlogged).
Measured: 42 of 48 seeded rows have padded tokens. Affected endpoints
observed 500 on Rust / 200 on sidecar, same DB, same key (key equality
proven by comparing SHA-256 hashes of the env values, never the values):
- `GET /api/v1/settings/public` — first key read is `particles`
  (token 184 chars, ends `=`).
- `GET /api/v1/quran/surah/{n}` (any params, even none) — first read is
  `resolve_providers_by_type` → `quran.providers_by_type` (228 chars,
  padded); `routes_quran.rs:193`.
- `POST /api/v1/admin/library/items` — `create_upload_item` calls
  `auto_pipeline_enabled` → `get_setting("media.auto_pipeline")`
  (token padded); files ARE written to storage before the 500 (orphan
  files `storage/library/*/*.pdf|wav|mp4` prove the ordering).
- `GET /api/v1/admin/connections/status` — 500 on Rust, 200 on sidecar
  (same token, same permission).
Excluded as cause: all 9 present public-default rows decrypt fine with
the correct derivation and are valid JSON (verified); the key in the
Rust process matches `local.env` (hash comparison). The Rust test suite
never catches this because it only round-trips Rust-encrypted (NO_PAD)
tokens. Fix direction (not applied): accept padded tokens in
`fernet_decrypt` (tolerate `=`), or re-encode on read.

**Bug 2 — Registration always 500s (phantom column).**
`routes_auth.rs` register inserts into `notification_preferences` with
a `created_at` value; the table has no such column (Python model
`NotificationPreference` has id/user_id/channel/notif_type/enabled
only). Server log: `database error: error returned from database:
column "created_at" of relation "notification_preferences" does not
exist at line 1066` (3 occurrences, one per register attempt). The user
row + 2 `user_consent` rows ARE written, then the first
notification-preference insert fails → 500, no verification email, no
`user.registered` event, no audit row. The client sees a 500 even though
the account exists and can log in (verified: login as the new user 200).
Note: `issue_verification_email` is explicitly best-effort (mail failure
never breaks signup) — the mailer is NOT the cause here.

**Bug 3 — Any TOTP-enabled user is locked out of the Rust API.**
`authn.rs:59`: `UserRow.totp_last_step: Option<i64>`; the Postgres
column is `integer` (INT4; Python model `Integer`). Server log:
`error occurred while decoding column "totp_last_step": mismatched
types; Rust type Option<i64> (as SQL type INT8) is not compatible with
SQL type INT4`. `claim_totp_step` sets the column on 2FA enable, so the
very next login 500s — and so does every authenticated endpoint for
that user (`ws-ticket` 500, `admin/connections/status` 500, observed).
Reproduced live: admin enabled 2FA via the API (setup 200, enable 200
with recovery codes), re-login 500. The Rust test schema
(`db.rs:550`) also declares it `INTEGER`, but SQLite integers are
64-bit, so the suite never sees the mismatch. Fix direction (not
applied): `Option<i32>`.
Workaround used for the battery only (local test DB): the seeded admin
still logs in fine on the sidecar (Python reads INT4), so a full-scope
admin token was obtained via sidecar login with `totp_code`; and a
custom local role `battery_media` (`library.manage` + `connections.test`)
was granted to a test user for the upload checks.

### 3.3 Not bugs (parity)

- Zakat calc 422 `rules_not_approved` on BOTH stacks, identical
  message — no approved rule config exists (hard rule: fiqh tables
  pending scholar review). Correct, honest behaviour on both sides.
- `admin/connections/status` 403 `requires_2fa` on both stacks when
  called with the admin's `2fa_setup`-scope token — the admin must
  enroll in 2FA (by design); the endpoint itself works (sidecar 200).
- Widgets `ayah-of-day` 401 `api_key_required` without a key — expected;
  no API key exists locally.

## 4. Media jobs — direct invocation (`battery_media.py`, `logs/battery-media.json`)

Uploads are blocked on both stacks locally (Rust 500 bug 1; sidecar 503
ClamAV fail-closed, no clamd on this VM), so three items were created
directly in the local test DB with their fixture files placed in local
storage, and the job functions were called directly (labelled as such —
this is NOT worker-queue proof; the media worker itself is down locally).

- `ocr_pdf` (real PDF, "Hello OCR world 123"): `{"ok": true, "pages": 1,
  "chars": 19}`, DB `ocr_status=done`. Caveat: the extracted text is
  garbled Arabic-script output (`3 10مننا 008 م[اعنا`) — tesseract ran
  with langs `fas+ara+eng` (DB `media.ocr_langs` or default) and
  misread the Latin fixture; the job executed end-to-end (pdftoppm +
  tesseract), but a Persian fixture would be the fair OCR-quality test.
- `transcribe_media` (WAV): `{"ok": false, "reason": "stt_unavailable:
  پکیج faster-whisper نصب نیست؛ رونویسی انجام نشد (transcript جعلی ساخته
  نشد)"}`, DB `transcript_status=failed` with the reason. Honest, no
  fake transcript.
- `generate_subtitles` (MP4): `{"ok": false, "reason":
  "stt_unavailable: … زیرنویس ساخته نشد (متن جعلی ساخته نشد)"}`; 5
  subtitle rows (fa/ar/en/ur/dari) all `status=failed`. Honest.

## 5. Still unproven (and why)

- **S3 round-trip** (blocker #4): Phase 3 still needs the user's R2-vs-MinIO
  choice; `STORAGE_PROVIDER=local` here.
- **Live mail/SMS delivery** (blocker #1): no real Resend/Kavenegar keys
  locally; register's verification email is best-effort and unobserved.
  (Register 500 is bug 2, independent of mail.)
- **Media worker through the queue**: worker down locally (faster-whisper
  gate); only direct function invocation proven. Already proven on
  Railway (Phase 5 rotation).
- **Voice quotas consumed before processing**: `voice_usage_log` has 0
  rows — voice calls die at the sidecar's ClamAV gate before any quota
  step; no clamd locally.
- **Hifz ASR end-to-end** (grade/grade-word/voice-search with real audio):
  routes forward to the sidecar (422s prove the forward), but real
  grading needs the ASR path + audio; untested beyond validation errors.
- **Certificate PDF trigger** (#9), **subtitle trigger via queue** (#10):
  need the media worker + sidecar renderer; not run.
- **Backup/restore + rollback** (#12): not run locally.
- **Admin endpoints on Rust for the real admin**: blocked by bug 3
  (any TOTP user 500s on authenticate). The sidecar serves them (200).
- **Production-shape load test + FastAPI comparison at scale** (#13):
  only the modest 100×3 run in §3.1; single VM, dev mode.
- **Cutover GO**: the preflight's only hard failure is the localhost
  `APP_BASE_URL` assumption; a real GO needs a public staging URL (Railway)
  plus bugs 1–3 fixed and re-tested.

## 6. Files

- Battery: `~/workspace/pr4-local/battery.py`,
  `battery_media.py`, `admin_2fa.py`, `admin_full_token.py`,
  `run-rust-nosidecar.sh` (one-off 503 test), `run-stack.sh`,
  `stop-stack.sh`, `local.env` (mode 600), `cutover.env`.
- Logs: `~/workspace/pr4-local/logs/battery-all.json` (56/69),
  `logs/battery-ws.json` (WS re-run 6/7), `logs/battery-media.json`,
  `logs/cutover.log`, `logs/cutover2.log`, `logs/rust-api.log`
  (server-side ERROR lines for bugs 2 and 3), `logs/sidecar.log`,
  `logs/worker-*.log`.
- Fixtures: `~/workspace/pr4-local/fixtures/` (test.pdf/wav/mp4).
- Test-only DB rows (local DB `maturidi_local` only, never live):
  battery users `battery-*@local.test`, custom role `battery_media`,
  3 library items `11111111-…`/`22222222-…`/`33333333-…`.
  No secret value is recorded in this note or in any log linked here.

## 7. Fixes + battery re-runs (2026-11-24 evening)

All four bugs below were fixed in the working copy only (no commit, no
push, no Railway change); they ride in the PR-4 PR (Phase 11).

### 7.1 The three bugs from §3.2 — fixed (ADRs 169–172)

- **Bug 1 — Fernet (ADR-169):** `crypto.rs` `fernet_decrypt` now strips
  trailing `=` and decodes NO_PAD (tolerates padded + unpadded);
  `fernet_encrypt` now emits standard padded `URL_SAFE` so Python can
  decrypt Rust tokens. Verified both directions against the local
  venv's `cryptography` lib; regression tests in `crypto.rs` include
  a real Python-generated padded-token fixture. Embed tokens and
  `token_urlsafe` unchanged (NO_PAD is correct there).
- **Bug 2 — registration (ADR-170):** the register insert into
  `notification_preferences` drops `created_at`; TEST_SCHEMA drops
  the phantom `created_at` from `notification_preferences` AND
  `permissions` (found by a mechanical TEST_SCHEMA-vs-alembic diff
  over all 119 tables); the 14 test-helper permission inserts
  updated. Regression test: register 201 + exactly 15 pref rows.
- **Bug 3 — TOTP (ADR-171):** `totp_last_step: Option<i64>` →
  `Option<i32>` (`authn.rs`, `totp.rs`, `auth_service.rs`); full
  int-type audit against the real Postgres schema fixed three more
  INT4-as-i64 reads (`trusted_external_sources.priority`,
  `articles.share_count`, `fiqh_topics.share_count`) and four
  BIGINT-as-i32 reads (`donations.amount` x4), plus TEST_SCHEMA
  drift on `donations.amount`, `media_assets.size_bytes`,
  `sync_tombstones.version`. PG-gated regression tests for TOTP
  login and the 5,000,000,000-donation export.
- **Cutover text (ADR-172):** `cutover.sh` no longer calls the mailer
  a stub and no longer claims local is the only storage provider;
  `STORAGE_PROVIDER` accepts `local`/`s3`; mail check inverted to
  the true state (provider configured → ok).

### 7.2 Verification of the three fixes

- Full suite **373/373 passed, 0 failed** (20 binaries, lib 39 +
  5 new `wave9_pr4` tests + 4 new crypto unit tests), run per binary
  sequentially with `WAVE2_PG_URL=…/maturidi_test`, Redis DOWN
  (ADR-154). Log: `~/workspace/pr4-local/suite.log` (driver
  `~/workspace/pr4-local/run-suite.sh` — resume-capable, skips
  binaries already PASSed).
- Redis-job mirror **6/6** (`REDIS_URL=… cargo test --test wave9_pr2`).
- `scripts/alembic-check.sh` **PASS** (head `f2a3b4c5d6e7`, 120 tables).
- `cargo fmt --all -- --check` ✅, `cargo clippy --all-targets -- -D
  warnings` ✅ (clippy caught 4 `now.clone()` on the `Copy`
  `DateTime<Utc>` in the new test file; fixed), `cargo audit` exit 0
  (only the known chrono RUSTSEC-2026-0543 warning, no fixed upgrade).

### 7.3 VM replacement mid-verification (recovery)

The first suite run was lost to a VM replacement (~18:27+): `/tmp`
was wiped (suite log + driver gone), the apt packages
(postgresql-16, redis-server) were gone, and all stack processes
were dead; `~/workspace` and `~/.cargo` survived. Recovery:
`apt-get install -y postgresql-16 postgresql-16-pgvector redis-server`
(log `~/workspace/pr4-local/reinstall-apt.log`, script
`reinstall-apt.sh` — the replay held the apt lock ~10 min),
`~/workspace/rust-anything-install.sh` (symlinks),
`pg_ctlcluster 16 main start`, postgres password reset, recreated
`maturidi_test` + `alembic_check` + `maturidi_local` with
`vector` + `pg_trgm`. The suite was then re-run from scratch with
the persistent log above. Lesson: keep suite scripts/logs under
`~/workspace`, never `/tmp`.

### 7.4 Battery re-run 2 — 58/5/6 (after ADRs 169–172)

Register 201, `settings/public` 200, library upload 200,
`quran/surahs` 200 — the three bugs' endpoints all green. Remaining
5 fails: `quran/surah/1` on Rust (503 `quran_provider_unavailable`,
provider `alquran_cloud`) + the 4 parity items from §3.3
(zakat 422 x2, admin-connections 403 x2 — identical on both stacks).
Evidence: `~/workspace/pr4-local/logs/battery-all-run2.json`.

### 7.5 Fourth bug, found by re-run 2 — TLS trust (ADR-173)

`quran/surah/1` returned 503 on Rust and 200 on the sidecar for the
same request, and the same combined-editions URL returned 200 via
curl. Root cause, proven with a scratch reqwest binary: this VM's
egress proxy MITMs TLS with a custom CA
(`/usr/local/share/ca-certificates/hatch-egress-ca.crt`, in the OS
store); the binary used `reqwest` with `rustls-tls` only (webpki
Mozilla roots), so every external HTTPS fetch failed with
`InvalidCertificate(UnknownIssuer)`. Direct egress without the proxy
is blocked at the network level, so dropping the proxy is not an
alternative. Fix: `rustls-tls-native-roots` feature on `reqwest`
(`Cargo.lock` gains `rustls-native-certs 0.8.4` + `openssl-probe
0.2.1`; webpki roots stay) — the scratch binary went from
`UnknownIssuer` to HTTP 200, and the live endpoint returned real
Fatiha text after the rebuild. The same fix covers every external
call the binary makes (AlQuran Cloud, Resend, Kavenegar, S3 — all
five `reqwest::Client` builders share the one dependency). Also:
`quran_providers.rs::get` now logs the final fetch error instead
of discarding it (`let _ = last_err` hid this cause). On Railway
there is no MITM proxy, so behaviour there is unchanged. Verified
after the fix: `cargo fmt` ✅, `cargo clippy` ✅, `cargo audit`
exit 0 (298 crates), `cargo test --no-run --all-targets` ✅,
`wave9_pr4` 5/5. (The full 373-test suite was run on the
three-bug tree; the TLS change is a Cargo feature + one warn log +
test-only `.clone()` removals, so compile-all + the `wave9_pr4`
binary is the proportionate re-check; no full-suite re-run was
done after ADR-173.)

### 7.6 Battery re-run 3 — 59/4/6 (after ADR-173) — final numbers

The stack was rebuilt after the VM wipe (fresh `maturidi_local`:
`alembic upgrade head` → 120 tables, head `f2a3b4c5d6e7`; seed
re-run → 48 settings rows, 42 padded, same as run 1) and restarted
with the new release binary. **59 pass / 4 fail / 6 info (69
checks).** The 4 fails are exactly the §3.3 parity items, identical
on both stacks: admin-connections 403 `requires_2fa` (rust + side)
and zakat 422 `rules_not_approved` (rust + side). Every endpoint
the battery's bugs touched is green on Rust: register 201,
`settings/public` 200, library upload 200, `quran/surahs` 200,
`quran/surah/1` 200 (Rust 4 ms cached, side 572 ms). Load: Rust
~37 rps, side ~27–33 rps, both 100/100. Evidence:
`~/workspace/pr4-local/logs/battery-all-run3.json` (and
`battery-all-3.log`).

Stack left RUNNING (sidecar :8000, Rust API :8001 with the fixed
release binary, Redis, telegram/notifications/analytics workers;
critical + ai crashed as expected, media down on faster-whisper).

## 7. Restore after second VM replacement (2026-11-25 ~17:03 Tehran)

Second VM replacement the same day; all 8 stack PIDs dead, Postgres
not installed, system replay still running (apt lock held by its
`apt-get update`). Restore path: waited on the lock via
`reinstall-apt.sh` (apt-get update OK on attempt 6; install exit 0 —
the replay itself had already restored postgresql-16, pgvector 0.6.0
and redis-server 7.0.15, so the install was a no-op). Cluster 16 main
started; postgres password reset; DBs `maturidi_local`,
`maturidi_test`, `alembic_check` recreated with `vector` + `pg_trgm`.
Alembic upgrade head from rust-base (5d1cb02): single head
`f2a3b4c5d6e7`, exit 0, 120 tables — log
`logs/alembic-upgrade-restore2.log`. Seed exit 0, admin@local.test
active + verified — log `logs/seed-restore2.log`. rust-anything
symlink restored (`rust-anything-install.sh`). Fixed release binary
(Nov 24 16:35, ADRs 169–173) survived, no rebuild needed. `run-stack.sh
all` → sidecar :8000 and Rust API :8001 both /health + /ready 200
(db ok, redis ok); dispatcher started; telegram (2 fns),
notifications (2 crons), analytics (1 cron, already ran
build-status-sync OK) alive; critical + ai crashed with the known
`at least one function or cron_job must be registered` defect;
media down on the known `faster-whisper` gate. Stack left RUNNING.
One hiccup: the first multi-statement `psql -c "DROP...; CREATE..."`
failed (CREATE/DROP DATABASE cannot run in a transaction block) —
retried as separate invocations. Sidecar took ~30 s to answer its
first /health after start (slow import, not a failure).
