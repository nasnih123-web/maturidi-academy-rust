#!/usr/bin/env bash
# cutover.sh — Wave 9 cutover preflight for the Maturidi Academy Rust API.
#
# What this is:
#   A READ-ONLY preflight check for deploying the Rust binary
#   (maturidi-api-rs) on a NEW Railway project. It verifies env vars,
#   Postgres + schema, Redis, bundled Quran data, and every declared
#   Python sidecar / external provider, then prints a GO / DEGRADED /
#   NO-GO summary. It never starts the server, never runs migrations,
#   never writes to the database, and never deletes anything — it is
#   safe to run repeatedly.
#
# What this is NOT:
#   - It does NOT deploy anything. Creating the Railway project,
#     services, volumes, domains and env vars is a dashboard job;
#     see scripts/cutover-README.md for the exact runbook.
#   - It does NOT apply the schema. The Rust binary has NO migrations
#     (no sqlx migrate, no alembic in this repo). The production schema
#     comes from the ORIGINAL repo's alembic history at the locked
#     commit (apps/api/alembic; the expected head is ALEMBIC_HEAD in
#     scripts/locked-base.env — never hardcoded here, ADR-169), applied
#     to the NEW database as one explicit release step
#     (scripts/release-migrate.sh, ADR-171), or from a restore of a
#     backup of the live database. This script only CHECKS that the
#     schema is there and fails loudly if it is not.
#   - It does NOT touch the live project. Step 0 refuses to run when
#     any live-project marker is present (live domains in APP_BASE_URL /
#     SIDECAR_URL / DATABASE_URL, or a matching RAILWAY_PROJECT_ID).
#     It also refuses to run until the operator sets
#     CUTOVER_ACK_NEW_PROJECT=yes, confirming the target is the NEW
#     Railway project.
#
# Usage:
#   scripts/cutover.sh [--dry-run] [--env-only] [--env-file FILE]
#   scripts/cutover.sh --help
#
#   --dry-run    Print what would be checked, contact nothing
#                (no DB, no Redis, no HTTP, no local file reads).
#   --env-only   Run only Step 0 (guard) + Step 1 (env preflight): no
#                DB, Redis or HTTP is contacted. Use it to validate an
#                env file before the services exist. Exit codes as below.
#   --env-file   Load env vars from FILE first (shell `VAR=value`
#                lines). The file is never printed. Prefer this over
#                exporting secrets in your shell history.
#
# Exit codes:
#   0  GO       — every hard check passed; no known degradation.
#   2  DEGRADED — hard checks passed, but at least one sidecar /
#                provider is DOWN. The Rust API can still start: the
#                affected features answer honestly per their ADRs
#                (503 with a route-specific sidecar code, or
#                enqueued:false) instead of faking success. Read the
#                table, decide whether the degraded features are
#                acceptable, then start the service deliberately —
#                not by accident.
#   1  NO-GO    — a hard blocker: live-project guard tripped, required
#                env var missing / placeholder secret, Postgres down,
#                schema missing, or a required tool missing.
#
# Safety rules baked in:
#   - Secret VALUES are never printed. Presence is reported as
#     set / missing / placeholder only; secret length is reported
#     only as ">= 32 chars" or "too short", never as a number.
#   - DATABASE_URL / REDIS_URL are printed only with the password
#     masked (user:***@host).
#   - Every check is read-only: SELECT 1 / information_schema /
#     pg_extension / counts, Redis PING, GET /health and public
#     reachability probes. Nothing is INSERTed, UPDATEd or DELETEd.
#
# Sources (all verified from the code, 2026-11-22):
#   - Env vars + defaults: rust/app/src/lib.rs (Config::from_env),
#     rust/app/src/routes_admin.rs (GITHUB_*, BUILDS_*, S3_*_PUBLIC,
#     SMTP_HOST/SMS_* status reads), rust/app/src/captcha.rs
#     (TURNSTILE_SECRET_KEY fail-closed), rust/app/src/routes_finance.rs
#     (ZarinPal/IDPay/Wallex/CoinGecko URLs), rust/app/src/quran_providers.rs
#     (AlQuran Cloud base URL), rust/app/src/routes_calculators.rs +
#     routes_widgets.rs (NISAB_PRICE_URL).
#   - ADRs: rust/DECISIONS.md — ADR-004 (new Railway only), ADR-013
#     (old proxy — historical; the proxy is gone since ADR-133),
#     ADR-019 (hash embeddings), ADR-158 (real mail/SMS: Resend /
#     SMTP / Kavenegar — supersedes the ADR-015 stub), ADR-162 (S3
#     required in production; the binary exits on local storage —
#     supersedes ADR-015's local-only storage), ADR-169 (this
#     script's storage/mail/head reconciliation),
#     ADR-026/031/046/076 (superseded by ADR-134: sidecar contract),
#     ADR-045 (subtitles sidecar), ADR-051 (scanner), ADR-053
#     (library media sidecar), ADR-061 (certificate PDF sidecar),
#     ADR-078 (ZarinPal/IDPay live), ADR-114/115/116 (telegram),
#     ADR-125 (ARQ stays Python — narrowed by ADR-190: the Rust
#     `worker` is the sole dispatcher and serves notifications/analytics),
#     ADR-133 (proxy removed;
#     ORIGIN_URL deleted), ADR-134 (sidecar contract, SIDECAR_URL),
#     ADR-135 (/ws/events native), ADR-136 (/metrics native),
#     ADR-137 (/api/v1/health native), ADR-148 (Wave 9 PR-1
#     reconciliation corrections).
#   - Bundled data: rust/app/src/{adhan,hifz_logic,quran_providers,
#     routes_quran}.rs `include_str!("../data/quran/...")` — the files
#     are compiled INTO the binary, so this step validates the source
#     tree the binary was built from.
#   - Schema: original repo apps/api/alembic at LOCKED_COMMIT (one
#     linear chain; head = ALEMBIC_HEAD in scripts/locked-base.env);
#     extensions `vector` + `pg_trgm` from
#     alembic/versions/e2b3c4d5f6a7_audit_b03_pgvector.py.
#   - Storage boot validation mirrored in Step 1:
#     rust/app/src/storage.rs validate_storage_config (main.rs exits 1
#     on any problem when APP_ENV=production).
#
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
DATA_DIR="${BUNDLED_DATA_DIR:-$REPO_ROOT/rust/app/data/quran}"
# Single source of truth for the locked base / expected Alembic head
# (ADR-169). LOCKED_BASE_FILE exists only so tests can point at a copy.
LOCKED_BASE_FILE="${LOCKED_BASE_FILE:-$SCRIPT_DIR/locked-base.env}"
EXPECTED_ALEMBIC_HEAD=""
if [ -f "$LOCKED_BASE_FILE" ]; then
    EXPECTED_ALEMBIC_HEAD="$(sed -n 's/^ALEMBIC_HEAD=\([0-9a-f]\{12\}\)[[:space:]]*$/\1/p' "$LOCKED_BASE_FILE" | head -n 1)"
fi

DRY_RUN=0
ENV_ONLY=0
ENV_FILE=""

# ---------------------------------------------------------------- helpers
HARD_FAILS=0
DEGRADED_COUNT=0
WARN_COUNT=0
declare -a DEGRADED_ITEMS=()
declare -a WARN_ITEMS=()

say()    { printf '%s\n' "$*"; }
ok()     { printf '  [OK]   %s\n' "$*"; }
info()   { printf '  [info] %s\n' "$*"; }
warn()   { printf '  [WARN] %s\n' "$*"; WARN_COUNT=$((WARN_COUNT + 1)); WARN_ITEMS+=("$*"); }
hard()   { printf '  [FAIL] %s\n' "$*"; HARD_FAILS=$((HARD_FAILS + 1)); }
degraded() { printf '  [DOWN] %s\n' "$*"; DEGRADED_COUNT=$((DEGRADED_COUNT + 1)); DEGRADED_ITEMS+=("$*"); }

# Mask the password in a URL for display: postgres://user:pass@host -> user:***@host
redact_url() {
    printf '%s' "$1" | sed -E 's#://([^:/@]+):[^@]*@#://\1:***@#'
}

# True if $1 is unset or empty/whitespace-only.
is_unset() { [ -z "${1:-}" ] || [ -z "$(printf '%s' "$1" | tr -d '[:space:]')" ]; }

# Secret strength gate, mirroring Python's assert_production_secrets_ok
# (apps/api/app/core/config.py): placeholder / empty / <32 chars / known
# weak value is a failure in production. Never prints the value or its length.
secret_check() { # $1=name $2=value
    local name="$1" value="${2:-}"
    if is_unset "$value"; then hard "$name is not set"; return; fi
    case "$value" in
        CHANGE_ME|CHANGE_ME*) hard "$name is a placeholder (CHANGE_ME)"; return ;;
    esac
    local lower
    lower="$(printf '%s' "$value" | tr '[:upper:]' '[:lower:]')"
    case "$lower" in
        password|secret|changeme|12345678|qwerty|letmein|admin|minioadmin|test|dev|development)
            hard "$name is a known weak/default value"; return ;;
    esac
    if [ "${#value}" -lt 32 ]; then hard "$name is too short (< 32 chars)"; return; fi
    ok "$name is set (>= 32 chars)"
}

usage() {
    sed -n '2,60p' "$0" | sed 's/^# \{0,1\}//'
}

# Host part of an endpoint URL (scheme, path and port stripped), like
# storage.rs endpoint_host.
endpoint_host() {
    local rest="${1#*://}"
    rest="${rest%%/*}"
    printf '%s' "${rest%%:*}"
}

# Same rules as storage.rs is_internal_host: localhost, loopback,
# RFC-1918 ranges, Docker's host alias, and single-label hosts are not
# reachable from a browser or another Railway service.
is_internal_host() {
    local h
    h="$(printf '%s' "$1" | tr '[:upper:]' '[:lower:]')"
    case "$h" in
        localhost|host.docker.internal|::1|"[::1]") return 0 ;;
        127.*|10.*|192.168.*|172.16.*|172.17.*|172.18.*|172.19.*|172.2*|172.30.*|172.31.*) return 0 ;;
    esac
    case "$h" in
        *.*) return 1 ;;
        *) return 0 ;;
    esac
}

# Same rules as storage.rs is_weak_secret: empty, shorter than $2, or
# containing a known placeholder. Never prints the value.
is_weak_s3_secret() { # $1=value $2=min_len
    local v lower
    v="$(printf '%s' "${1:-}" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')"
    [ -n "$v" ] || return 0
    [ "${#v}" -ge "$2" ] || return 0
    lower="$(printf '%s' "$v" | tr '[:upper:]' '[:lower:]')"
    case "$lower" in
        *minioadmin*|*change_me*|*changeme*|*placeholder*) return 0 ;;
    esac
    return 1
}

# Same rules as storage.rs is_valid_bucket.
is_valid_bucket() {
    local b="${1:-}"
    if [ "${#b}" -lt 3 ] || [ "${#b}" -gt 63 ]; then return 1; fi
    case "$b" in
        *[!a-z0-9.-]*) return 1 ;;
        .*|-*|*.|*-) return 1 ;;
        *..*) return 1 ;;
    esac
    return 0
}

# Step 1 storage rules (ADR-162). Defaults are the binary's own defaults
# (lib.rs Config::from_env), so an unset variable is judged exactly as
# the binary would judge it.
check_storage() {
    local provider="${STORAGE_PROVIDER:-local}"
    local endpoint="${S3_ENDPOINT:-http://localhost:9000}"
    local endpoint_public="${S3_ENDPOINT_PUBLIC:-}"
    local access_key="${S3_ACCESS_KEY:-minioadmin}"
    local secret_key="${S3_SECRET_KEY:-minioadmin}"
    local bucket="${S3_BUCKET:-maturidi-media}"
    case "$provider" in
        local)
            hard "STORAGE_PROVIDER is 'local' (the default when unset) — with APP_ENV=production the binary refuses to boot (storage.rs validate_storage_config, ADR-162). Set STORAGE_PROVIDER=s3 and the S3_* variables."
            return ;;
        s3|minio) ok "STORAGE_PROVIDER=$provider (S3-compatible, required in production — ADR-162)" ;;
        *)
            hard "STORAGE_PROVIDER is '$provider' — unknown; the binary accepts only s3 / minio in production (local is dev/test only)"
            return ;;
    esac
    if is_unset "$endpoint"; then
        hard "S3_ENDPOINT is empty"
    elif is_internal_host "$(endpoint_host "$endpoint")"; then
        hard "S3_ENDPOINT uses an internal host (or is unset — the default is localhost): the bucket would not be reachable from the deployment"
    else
        ok "S3_ENDPOINT is set to a reachable-looking host ($(endpoint_host "$endpoint"))"
    fi
    if is_unset "$endpoint_public"; then
        hard "S3_ENDPOINT_PUBLIC is empty: presigned URLs would expose the internal S3_ENDPOINT host to browsers"
    elif is_internal_host "$(endpoint_host "$endpoint_public")"; then
        hard "S3_ENDPOINT_PUBLIC uses an internal host: presigned URLs would not be browser-reachable"
    else
        ok "S3_ENDPOINT_PUBLIC is set to a public-looking host ($(endpoint_host "$endpoint_public"))"
    fi
    if is_weak_s3_secret "$access_key" 16; then
        hard "S3_ACCESS_KEY is empty, a placeholder, or too short (min 16 characters)"
    else
        ok "S3_ACCESS_KEY is set (>= 16 chars, not a placeholder)"
    fi
    if is_weak_s3_secret "$secret_key" 32; then
        hard "S3_SECRET_KEY is empty, a placeholder, or too short (min 32 characters)"
    else
        ok "S3_SECRET_KEY is set (>= 32 chars, not a placeholder)"
    fi
    if is_valid_bucket "$bucket"; then
        ok "S3_BUCKET is a valid bucket name"
    else
        hard "S3_BUCKET is empty or invalid (3-63 chars: lowercase letters, digits, dots, hyphens)"
    fi
    if [ -n "${STORAGE_SIGNING_SECRET:-}" ] && [ "${STORAGE_SIGNING_SECRET:-}" = "${ENCRYPTION_KEY:-}" ]; then
        hard "STORAGE_SIGNING_SECRET must not equal ENCRYPTION_KEY (secret reuse, ADR-162)"
    fi
    info "S3_REGION=${S3_REGION:-us-east-1} (Cloudflare R2 uses 'auto'; check it matches the provider)"
    info "Uploads go to the bucket, so no Railway Volume is needed (ADR-162 rejected one)."
}

# Step 1 mail/SMS rules (ADR-158). The transports are real: an unset
# transport is not a stub success, it is an honest delivery error that
# the auth flows log and continue past. So it is DEGRADED, not NO-GO —
# but registration / reset / phone verification cannot complete.
check_mail_sms() {
    if ! is_unset "${RESEND_API_KEY:-}"; then
        ok "RESEND_API_KEY is set — email goes through the Resend HTTPS API (preferred; Railway blocks SMTP ports)"
        if ! is_unset "${SMTP_HOST:-}"; then
            info "SMTP_HOST is also set — Resend wins (mail.rs order); SMTP is not used"
        fi
    elif ! is_unset "${SMTP_HOST:-}"; then
        ok "SMTP_HOST is set — email goes through SMTP STARTTLS on port ${SMTP_PORT:-587}"
        warn "Email uses SMTP: Railway blocks outbound SMTP on many plans — prefer RESEND_API_KEY and prove delivery on staging (blocker #1)"
        if is_unset "${SMTP_USER:-}"; then
            info "SMTP_USER is unset — SMTP sends without login"
        fi
    else
        warn "Neither RESEND_API_KEY nor SMTP_HOST is set — every email send returns an honest error (ADR-158): verification and password-reset emails are NOT delivered"
        DEGRADED_COUNT=$((DEGRADED_COUNT + 1)); DEGRADED_ITEMS+=("Email transport unset — verification / password-reset emails fail honestly (ADR-158)")
    fi
    if { ! is_unset "${RESEND_API_KEY:-}" || ! is_unset "${SMTP_HOST:-}"; } \
        && [ "${SMTP_FROM:-noreply@example.com}" = "noreply@example.com" ]; then
        warn "SMTP_FROM is the default noreply@example.com — set a sender on a domain verified with the mail provider (Resend rejects unverified senders)"
    fi
    if is_unset "${SMS_API_KEY:-}"; then
        warn "SMS_API_KEY is not set — phone-code SMS sends return an honest error (ADR-158)"
        DEGRADED_COUNT=$((DEGRADED_COUNT + 1)); DEGRADED_ITEMS+=("SMS transport unset — phone verification codes fail honestly (ADR-158)")
    else
        ok "SMS_API_KEY is set (provider ${SMS_PROVIDER:-kavenegar})"
        if is_unset "${SMS_SENDER:-}"; then
            info "SMS_SENDER is unset — Kavenegar uses the account's default line"
        fi
    fi
}

while [ $# -gt 0 ]; do
    case "$1" in
        --dry-run) DRY_RUN=1; shift ;;
        --env-only) ENV_ONLY=1; shift ;;
        --env-file) ENV_FILE="${2:-}"; [ -n "$ENV_FILE" ] || { say "ERROR: --env-file needs a path"; exit 1; }; shift 2 ;;
        --env-file=*) ENV_FILE="${1#--env-file=}"; shift ;;
        --help|-h) usage; exit 0 ;;
        *) say "ERROR: unknown argument: $1 (see --help)"; exit 1 ;;
    esac
done

if [ -n "$ENV_FILE" ]; then
    if [ ! -f "$ENV_FILE" ]; then say "ERROR: env file not found: $ENV_FILE"; exit 1; fi
    # shellcheck disable=SC1090
    set -a; . "$ENV_FILE"; set +a
    say "Loaded env from $ENV_FILE (values not printed)."
fi

say "=================================================================="
say "Maturidi Academy (Rust) — Wave 9 cutover preflight"
say "Repo: $REPO_ROOT"
if [ "$DRY_RUN" -eq 1 ]; then
    say "Mode: --dry-run (prints the plan only; contacts nothing)"
fi
say "=================================================================="

# ============================================================ Step 0: guard
say ""
say "Step 0 — Live-project guard (refuses to run against the live project)"
if [ "$DRY_RUN" -eq 1 ]; then
    say "  [dry-run] Would check: CUTOVER_ACK_NEW_PROJECT=yes is set;"
    say "  [dry-run] Would refuse if APP_BASE_URL / SIDECAR_URL / DATABASE_URL"
    say "            contain a live domain (api.matoridi.ir, academy.matoridi.ir,"
    say "            academy.hosseinnasanih.ir), or if RAILWAY_PROJECT_ID matches"
    say "            LIVE_RAILWAY_PROJECT_ID, or RAILWAY_ENVIRONMENT matches"
    say "            LIVE_RAILWAY_ENVIRONMENT (when those markers are set)."
else
    # The operator must positively confirm the target is the NEW project.
    if [ "${CUTOVER_ACK_NEW_PROJECT:-}" != "yes" ]; then
        hard "CUTOVER_ACK_NEW_PROJECT is not 'yes'. Set CUTOVER_ACK_NEW_PROJECT=yes only after verifying in the Railway dashboard that the target project is the NEW Rust project, not the live one. Refusing to run."
    else
        ok "CUTOVER_ACK_NEW_PROJECT=yes (operator confirmed the NEW project)"
    fi
    # Live domains (MEMORY.md, verified 2026-11-20): api.matoridi.ir is the
    # live API; academy.matoridi.ir is the live web. academy.hosseinnasanih.ir
    # was REMOVED at the user's order but is still a live-project marker.
    LIVE_DOMAINS="api.matoridi.ir academy.matoridi.ir academy.hosseinnasanih.ir"
    for var in APP_BASE_URL SIDECAR_URL DATABASE_URL REDIS_URL; do
        val="${!var:-}"
        [ -n "$val" ] || continue
        for dom in $LIVE_DOMAINS; do
            case "$val" in
                *"$dom"*) hard "$var points at live domain $dom — this looks like the LIVE project, not the new one. Refusing to run." ;;
            esac
        done
    done
    if [ -n "${LIVE_RAILWAY_PROJECT_ID:-}" ] && [ -n "${RAILWAY_PROJECT_ID:-}" ] \
        && [ "$LIVE_RAILWAY_PROJECT_ID" = "$RAILWAY_PROJECT_ID" ]; then
        hard "RAILWAY_PROJECT_ID matches LIVE_RAILWAY_PROJECT_ID — this is the live project. Refusing to run."
    elif [ -z "${LIVE_RAILWAY_PROJECT_ID:-}" ]; then
        warn "LIVE_RAILWAY_PROJECT_ID is not set, so the Railway project-ID check was skipped; the live-domain check above is the only guard. Set LIVE_RAILWAY_PROJECT_ID to the live project's ID for a second guard."
    else
        ok "RAILWAY_PROJECT_ID does not match the live project ID"
    fi
    if [ -n "${LIVE_RAILWAY_ENVIRONMENT:-}" ] && [ -n "${RAILWAY_ENVIRONMENT:-}" ] \
        && [ "$LIVE_RAILWAY_ENVIRONMENT" = "$RAILWAY_ENVIRONMENT" ]; then
        hard "RAILWAY_ENVIRONMENT matches LIVE_RAILWAY_ENVIRONMENT — this is the live environment. Refusing to run."
    fi
    if [ -n "${LIVE_DATABASE_HOST:-}" ]; then
        case "${DATABASE_URL:-}" in
            *"$LIVE_DATABASE_HOST"*) hard "DATABASE_URL host matches LIVE_DATABASE_HOST — this is the LIVE database. Refusing to run." ;;
        esac
    fi
fi

if [ "$HARD_FAILS" -gt 0 ]; then
    say ""
    say "NO-GO: live-project guard failed. Fix the target and re-run. Nothing was checked or changed."
    exit 1
fi

# ==================================================== Step 1: env preflight
say ""
say "Step 1 — Environment preflight (values are NEVER printed)"
say "  Source of truth: rust/app/src/lib.rs Config::from_env (+ direct env reads"
say "  in routes_admin.rs / captcha.rs / routes_calculators.rs / routes_widgets.rs)."

if [ "$DRY_RUN" -eq 1 ]; then
    say "  [dry-run] Would check presence/format (never values) of:"
    say "  [dry-run]   REQUIRED: DATABASE_URL, JWT_SECRET, ENCRYPTION_KEY,"
    say "  [dry-run]     STORAGE_SIGNING_SECRET, APP_ENV=production, APP_BASE_URL"
    say "  [dry-run]     (new public API origin), REDIS_URL (new Redis), SIDECAR_URL"
    say "  [dry-run]     (NEW Python sidecar service, never the live API; optional —"
    say "  [dry-run]     unset means the 8 sidecar routes answer 503, ADR-134), PORT,"
    say "  [dry-run]     STORAGE_PROVIDER=s3 (or its alias minio) — the binary exits 1"
    say "  [dry-run]     on 'local' when APP_ENV=production (ADR-162), plus S3_ENDPOINT,"
    say "  [dry-run]     S3_ENDPOINT_PUBLIC (public, not internal hosts), S3_ACCESS_KEY"
    say "  [dry-run]     (>= 16 chars), S3_SECRET_KEY (>= 32 chars), S3_BUCKET (valid name),"
    say "  [dry-run]     S3_REGION — mirrored from storage.rs validate_storage_config."
    say "  [dry-run]   MAIL/SMS (ADR-158, real transports): RESEND_API_KEY (preferred) or"
    say "  [dry-run]     SMTP_HOST (+ SMTP_PORT/USER/PASSWORD/FROM); SMS_API_KEY (+ SMS_SENDER)."
    say "  [dry-run]     Unset = DEGRADED: verification/reset mail or phone codes fail honestly."
    say "  [dry-run]   CORS: CORS_ALLOW_ORIGINS (web/CRM origins; /ws/events Origin check)."
    say "  [dry-run]   CONDITIONAL: TURNSTILE_SECRET_KEY (if CAPTCHA_ENABLED != false),"
    say "  [dry-run]     GITHUB_DISPATCH_TOKEN + GITHUB_REPO (only for /admin/builds/rebuild),"
    say "  [dry-run]     BUILDS_SERVICE_TOKEN (only for the build-release callback)."
    say "  [dry-run]   OPTIONAL: RUST_API_URL (probe a running Rust binary in Step 7;"
    say "  [dry-run]     when unset, Step 7 is skipped), NISAB_PRICE_URL, ENCRYPTION_KEYS,"
    say "  [dry-run]     TRUSTED_PROXIES,"
    say "  [dry-run]     TURNSTILE_SITE_KEY, ACCESS_TOKEN_EXPIRE_MINUTES, ENCRYPTION_KEY_VERSION."
    say "  [dry-run]   Would also warn: SENTRY_DSN / OTEL_EXPORTER_OTLP_ENDPOINT /"
    say "  [dry-run]     LOG_FORMAT / CLAMAV_HOST / CLAMAV_PORT are NOT read by the Rust"
    say "  [dry-run]     binary (see README §5.3). CORS_ALLOW_ORIGINS IS read — but only"
    say "  [dry-run]     for the /ws/events Origin check (ADR-135); the widget CORS"
    say "  [dry-run]     wildcard is still deploy-layer (ADR-121)."
else
    # --- hard requirements (no usable default in the Rust binary) ---
    if is_unset "${DATABASE_URL:-}"; then
        hard "DATABASE_URL is not set (the Rust binary has no default; without it every native route answers 500)"
    else
        case "$DATABASE_URL" in
            postgres://*|postgresql://*) ok "DATABASE_URL is set (postgres, $(redact_url "$DATABASE_URL"))" ;;
            sqlite://*|sqlite+aiosqlite://*) hard "DATABASE_URL is sqlite — test-only. Production cutover needs postgres://." ;;
            *) hard "DATABASE_URL has an unsupported scheme (Rust accepts only postgres:// / postgresql:// / sqlite://)" ;;
        esac
    fi
    secret_check "JWT_SECRET" "${JWT_SECRET:-}"
    secret_check "ENCRYPTION_KEY" "${ENCRYPTION_KEY:-}"
    if is_unset "${STORAGE_SIGNING_SECRET:-}"; then
        hard "STORAGE_SIGNING_SECRET is not set (production must set it; empty means signed download URLs fall back to JWT_SECRET in dev only)"
    else
        if [ "${STORAGE_SIGNING_SECRET:-}" = "${JWT_SECRET:-}" ]; then
            hard "STORAGE_SIGNING_SECRET must not equal JWT_SECRET (secret reuse)"
        elif [ "${#STORAGE_SIGNING_SECRET}" -lt 32 ]; then
            hard "STORAGE_SIGNING_SECRET is too short (< 32 chars)"
        else
            ok "STORAGE_SIGNING_SECRET is set (>= 32 chars, differs from JWT_SECRET)"
        fi
    fi
    if [ "${APP_ENV:-dev}" != "production" ]; then
        hard "APP_ENV is '${APP_ENV:-dev}' (default dev) — cutover requires APP_ENV=production"
    else
        ok "APP_ENV=production"
    fi
    if is_unset "${APP_BASE_URL:-}"; then
        hard "APP_BASE_URL is not set (default is http://localhost:8000, which is wrong for production)"
    else
        case "$APP_BASE_URL" in
            http://localhost*|http://127.0.0.1*) hard "APP_BASE_URL is a localhost URL ($APP_BASE_URL) — must be the NEW public API origin" ;;
            https://*) ok "APP_BASE_URL is set to a public https origin" ;;
            *) warn "APP_BASE_URL is set but is not https ($APP_BASE_URL) — check it is the new public API origin" ;;
        esac
    fi
    if is_unset "${REDIS_URL:-}"; then
        hard "REDIS_URL is not set (default redis://localhost:6379/0 is wrong for production; auth rate-limiting fails closed without Redis)"
    else
        ok "REDIS_URL is set ($(redact_url "$REDIS_URL"))"
    fi
    # SIDECAR_URL is OPTIONAL (no default in the Rust binary): unset means
    # the 8 sidecar-contract routes answer honest 503s with route-specific
    # codes (ADR-134) — the API still starts. Set it to the NEW Python
    # sidecar service URL, never the live API.
    if is_unset "${SIDECAR_URL:-}"; then
        warn "SIDECAR_URL is not set. The 8 sidecar routes (fatwa/ask, hifz ASR grade/grade-word/voice-search/test-answer, voice transcribe/ask, receipt PDF) answer 503 with their route-specific codes until the NEW Python sidecar service is set. Set SIDECAR_URL to the new sidecar service, never the live API."
        DEGRADED_COUNT=$((DEGRADED_COUNT + 1)); DEGRADED_ITEMS+=("SIDECAR_URL unset — the 8 sidecar routes answer 503 (ADR-134)")
    else
        case "$SIDECAR_URL" in
            http://127.0.0.1*|http://localhost*) warn "SIDECAR_URL is localhost ($SIDECAR_URL) — correct only if the Python sidecar runs on the same host; on Railway it must be the sidecar service URL" ;;
            *) ok "SIDECAR_URL is set (Python sidecar service)" ;;
        esac
    fi
    # --- values with defaults that must still be right ---
    # --- durable storage (ADR-162) — mirrors storage.rs validate_storage_config ---
    # main.rs calls validate_storage_config and exits 1 on any problem when
    # APP_ENV=production, so every rule below is a hard failure: a config
    # that fails here is a binary that never boots.
    check_storage
    if [ -n "${PORT:-}" ]; then ok "PORT is set (Railway injects it; default 8000)"; else info "PORT is unset — the binary defaults to 8000 (Railway normally injects PORT)"; fi
    # --- conditional requirements ---
    if [ "${CAPTCHA_ENABLED:-true}" != "false" ]; then
        if is_unset "${TURNSTILE_SECRET_KEY:-}"; then
            hard "CAPTCHA_ENABLED is true but TURNSTILE_SECRET_KEY is not set — registration fails closed with 503 captcha_not_configured (captcha.rs)"
        else
            ok "TURNSTILE_SECRET_KEY is set (captcha enabled)"
        fi
    else
        warn "CAPTCHA_ENABLED=false — registration has no captcha. Only acceptable if that is a deliberate decision."
    fi
    if [ "${CLAMAV_ALLOW_INSECURE_DEV_BYPASS:-false}" = "true" ]; then
        hard "CLAMAV_ALLOW_INSECURE_DEV_BYPASS=true in a production cutover — the insecure dev bypass must never be on in production (uploads use the ADR-051 hash+EICAR gate instead)"
    fi
    if [ -n "${GITHUB_DISPATCH_TOKEN:-}" ] || [ -n "${GITHUB_REPO:-}" ]; then
        if [ -z "${GITHUB_DISPATCH_TOKEN:-}" ] || [ -z "${GITHUB_REPO:-}" ]; then
            warn "Only one of GITHUB_DISPATCH_TOKEN / GITHUB_REPO is set — /admin/builds/rebuild answers 503 build_provider_not_configured until both are set (ADR-087)"
        else
            ok "GITHUB_DISPATCH_TOKEN + GITHUB_REPO are set (build rebuild dispatch, ADR-087)"
        fi
    else
        info "GITHUB_DISPATCH_TOKEN / GITHUB_REPO are unset — /admin/builds/rebuild will honestly 503 (ADR-087). Fine unless CRM rebuilds are needed."
    fi
    if [ -n "${BUILDS_SERVICE_TOKEN:-}" ]; then ok "BUILDS_SERVICE_TOKEN is set (build-release callback auth)"; else info "BUILDS_SERVICE_TOKEN is unset — the CI build-release callback is inactive (only the admin user path works)"; fi
    if [ -n "${NISAB_PRICE_URL:-}" ]; then info "NISAB_PRICE_URL override is set"; fi
    if [ -n "${ENCRYPTION_KEYS:-}" ]; then
        if [ -z "${ENCRYPTION_KEY_VERSION:-}" ]; then warn "ENCRYPTION_KEYS is set but ENCRYPTION_KEY_VERSION is empty (default 1) — verify the current key version is inside ENCRYPTION_KEYS"; else ok "ENCRYPTION_KEYS rotation map is set (version ${ENCRYPTION_KEY_VERSION:-1})"; fi
    fi
    if [ -n "${TRUSTED_PROXIES:-}" ]; then info "TRUSTED_PROXIES is set — verify it lists only the Railway proxy"; fi
    if is_unset "${CORS_ALLOW_ORIGINS:-}"; then
        warn "CORS_ALLOW_ORIGINS is unset — the /ws/events Origin check then accepts ANY browser origin (routes_lift.rs origin_allowed, ADR-135). Set it to the web + CRM origins (comma-separated). General HTTP CORS is not in the binary yet (blocker #16)."
    else
        ok "CORS_ALLOW_ORIGINS is set (read for the /ws/events Origin check, ADR-135)"
    fi
    # --- mail / SMS (ADR-158: real transports, honest failure) ---
    check_mail_sms
    # --- vars operators expect to matter but the Rust binary does NOT read ---
    # (CORS_ALLOW_ORIGINS, RESEND_*, SMTP_*, SMS_* and S3_* ARE read — ADR-135,
    # ADR-158, ADR-162 — so they are not in this list.)
    for v in SENTRY_DSN OTEL_EXPORTER_OTLP_ENDPOINT LOG_FORMAT CLAMAV_HOST CLAMAV_PORT; do
        if [ -n "${!v:-}" ]; then
            warn "$v is set but the Rust binary does NOT read it (see README §5.3). Do not assume it takes effect."
        fi
    done
fi

if [ "$ENV_ONLY" -eq 1 ] && [ "$DRY_RUN" -eq 0 ]; then
    say ""
    say "=================================================================="
    say "--env-only: Steps 2–7 skipped (no DB, Redis or HTTP was contacted)."
    say "  Hard failures : $HARD_FAILS"
    say "  Warnings      : $WARN_COUNT"
    say "  Degraded items: $DEGRADED_COUNT"
    if [ "$DEGRADED_COUNT" -gt 0 ]; then
        for d in "${DEGRADED_ITEMS[@]}"; do say "    - $d"; done
    fi
    say "=================================================================="
    if [ "$HARD_FAILS" -gt 0 ]; then say "Result: NO-GO (env only, exit 1)."; exit 1; fi
    if [ "$DEGRADED_COUNT" -gt 0 ]; then say "Result: DEGRADED (env only, exit 2)."; exit 2; fi
    say "Result: ENV OK (exit 0). Run without --env-only for the full preflight."
    exit 0
fi

# ================================================== Step 2: Postgres + Redis
say ""
say "Step 2 — Postgres connectivity (read-only probes)"
if [ "$DRY_RUN" -eq 1 ]; then
    say "  [dry-run] Would run (read-only): psql SELECT 1; SELECT version();"
    say "            pg_extension check for vector + pg_trgm;"
    say "            alembic_version check (expect ${EXPECTED_ALEMBIC_HEAD:-<missing>},"
    say "            read from scripts/locked-base.env — ADR-169);"
    say "            information_schema check for ~30 core tables;"
    say "            domain_events outbox counts (pending / dead-letter)."
    say "  [dry-run] Would also PING Redis (redis-cli, or a python3 RESP PING"
    say "            fallback) — Redis DOWN is a NO-GO for production cutover"
    say "            because auth rate-limiting fails closed without it."
else
    if is_unset "${DATABASE_URL:-}"; then
        hard "Skipping Postgres checks — DATABASE_URL is not set (see Step 1)"
    elif ! command -v psql >/dev/null 2>&1; then
        hard "psql is not installed on this machine — install PostgreSQL client 16 (or run this script where psql exists) to check the database"
    else
        if psql "$DATABASE_URL" -tA -c "SELECT 1" >/dev/null 2>&1; then
            ok "Postgres: SELECT 1 succeeded ($(redact_url "$DATABASE_URL"))"
        else
            hard "Postgres: cannot connect / SELECT 1 failed for $(redact_url "$DATABASE_URL") — check the URL, network, and that the Railway Postgres service is running"
        fi
        if [ "$HARD_FAILS" -eq 0 ]; then
            PG_VERSION="$(psql "$DATABASE_URL" -tA -c "SELECT version()" 2>/dev/null | head -n 1 || true)"
            info "Postgres version: ${PG_VERSION:-unknown}"
        fi
    fi
fi

say ""
say "Step 3 — Redis connectivity (read-only PING)"
if [ "$DRY_RUN" -eq 1 ]; then
    say "  [dry-run] Would PING the Redis from REDIS_URL (password masked)."
else
    if is_unset "${REDIS_URL:-}"; then
        hard "Skipping Redis check — REDIS_URL is not set (see Step 1)"
    elif command -v redis-cli >/dev/null 2>&1; then
        # redis-cli -u understands redis:// URLs (password stays out of the log).
        if redis-cli -u "$REDIS_URL" ping 2>/dev/null | grep -q "PONG"; then
            ok "Redis: PING returned PONG"
        else
            hard "Redis: PING failed for $(redact_url "$REDIS_URL") — auth rate-limiting fails closed without Redis in production"
        fi
    elif command -v python3 >/dev/null 2>&1; then
        if python3 - "$REDIS_URL" <<'PYEOF' 2>/dev/null
import socket, sys
from urllib.parse import urlparse
u = urlparse(sys.argv[1])
host, port, pw = u.hostname or "localhost", u.port or 6379, u.password
s = socket.create_connection((host, port), timeout=5)
if pw:
    pw_b = pw.encode()
    s.sendall(b"*2\r\n$4\r\nAUTH\r\n$" + str(len(pw_b)).encode() + b"\r\n" + pw_b + b"\r\n")
    if not s.recv(64).startswith(b"+OK"):
        sys.exit(1)
s.sendall(b"*1\r\n$4\r\nPING\r\n")
sys.exit(0 if b"PONG" in s.recv(64) else 1)
PYEOF
        then
            ok "Redis: PING returned PONG (python3 RESP probe; redis-cli not installed)"
        else
            hard "Redis: PING failed for $(redact_url "$REDIS_URL") — auth rate-limiting fails closed without Redis in production"
        fi
    else
        hard "Neither redis-cli nor python3 is available to PING Redis — install redis-cli to check it"
    fi
fi

say ""
say "Step 3b — Rust worker liveness (ADR-190, read-only GET of the arq health-check keys)"
if [ "$DRY_RUN" -eq 1 ]; then
    say "  [dry-run] Would GET notifications:health-check and analytics:health-check from"
    say "  [dry-run]   REDIS_URL. The Rust \`maturidi-api-rs worker\` writes them in arq's format"
    say "  [dry-run]   (TTL ~1 h). Missing = the worker is not running (DEGRADED): the"
    say "  [dry-run]   domain-event dispatcher and the notifications/analytics crons live there."
elif is_unset "${REDIS_URL:-}"; then
    info "Skipping worker liveness — REDIS_URL is not set (see Step 1)"
else
    for Q in notifications analytics; do
        HC=""
        if command -v redis-cli >/dev/null 2>&1; then
            HC="$(redis-cli -u "$REDIS_URL" --raw GET "${Q}:health-check" 2>/dev/null || true)"
        elif command -v python3 >/dev/null 2>&1; then
            HC="$(python3 - "$REDIS_URL" "${Q}:health-check" <<'PYEOF' 2>/dev/null || true
import socket, sys
from urllib.parse import urlparse
u = urlparse(sys.argv[1]); key = sys.argv[2].encode()
s = socket.create_connection((u.hostname or "localhost", u.port or 6379), timeout=5)
f = s.makefile("rb")
def cmd(*parts):
    s.sendall(b"*%d\r\n" % len(parts) + b"".join(b"$%d\r\n%s\r\n" % (len(p), p) for p in parts))
    line = f.readline()
    if line.startswith(b"$"):
        n = int(line[1:])
        return None if n < 0 else f.read(n + 2)[:-2]
    if line.startswith(b"-"):
        sys.exit(1)
    return line
if u.password:
    cmd(b"AUTH", u.password.encode())
db = (u.path or "/0").lstrip("/") or "0"
if db != "0":
    cmd(b"SELECT", db.encode())
v = cmd(b"GET", key)
if v:
    sys.stdout.write(v.decode("utf-8", "replace"))
PYEOF
)"
        fi
        case "$HC" in
            *j_complete=*) ok "Rust worker health-check for queue ${Q}: ${HC}" ;;
            *) degraded "No ${Q}:health-check key in Redis — the Rust worker (\`maturidi-api-rs worker\`, ADR-190) is not running or not serving ${Q}. The domain-event dispatcher and the ${Q} crons live there; start the \`worker\` service (README §6)." ;;
        esac
    done
fi

# ==================================================== Step 4: schema check
say ""
say "Step 4 — Schema check (the Rust binary has NO migrations)"
say "  Expected: original-repo alembic history at the locked commit applied"
say "  to the NEW database (head ${EXPECTED_ALEMBIC_HEAD:-<missing>} from"
say "  scripts/locked-base.env). TEST_SCHEMA in rust/app/src/db.rs is"
say "  TEST-ONLY and is never applied to production."
if [ "$DRY_RUN" -eq 1 ]; then
    say "  [dry-run] Would check alembic_version.version_num = ${EXPECTED_ALEMBIC_HEAD:-<missing>} and the"
    say "            presence of the core tables listed below (information_schema)."
else
    if is_unset "${DATABASE_URL:-}" || ! command -v psql >/dev/null 2>&1; then
        hard "Skipping schema checks — DATABASE_URL / psql missing (see Steps 1–2)"
    elif ! psql "$DATABASE_URL" -tA -c "SELECT 1" >/dev/null 2>&1; then
        hard "Skipping schema checks — Postgres is unreachable (see Step 2)"
    else
        # Extensions required by the schema (alembic e2b3c4d5f6a7).
        # The Rust binary itself never uses pgvector (ADR-019: hash-only
        # embeddings, embedding_vec always NULL) — but the production
        # schema contains the vector column, so the extension must exist.
        EXT="$(psql "$DATABASE_URL" -tA -c "SELECT string_agg(extname, ',' ORDER BY extname) FROM pg_extension WHERE extname IN ('vector','pg_trgm')" 2>/dev/null || true)"
        case ",${EXT}," in
            *,vector,*) ok "Extension 'vector' is installed" ;;
            *) hard "Extension 'vector' is NOT installed — run CREATE EXTENSION IF NOT EXISTS vector (alembic e2b3c4d5f6a7; Railway Postgres needs the pgvector image or a superuser CREATE EXTENSION)" ;;
        esac
        case ",${EXT}," in
            *,pg_trgm,*) ok "Extension 'pg_trgm' is installed" ;;
            *) hard "Extension 'pg_trgm' is NOT installed — run CREATE EXTENSION IF NOT EXISTS pg_trgm" ;;
        esac
        # Alembic head.
        ALEM_VERSION="$(psql "$DATABASE_URL" -tA -c "SELECT version_num FROM alembic_version" 2>/dev/null || true)"
        if [ -z "$EXPECTED_ALEMBIC_HEAD" ]; then
            hard "Cannot read ALEMBIC_HEAD (12 hex chars) from $LOCKED_BASE_FILE — the expected head has a single source (ADR-169); restore that file"
        elif [ -z "$ALEM_VERSION" ]; then
            hard "alembic_version table is missing or unreadable — the schema has NOT been applied. Apply it first with the explicit release step: scripts/release-migrate.sh (original repo at LOCKED_COMMIT, NEW database only), or restore a backup of the live database. See README §4."
        elif [ "$ALEM_VERSION" = "$EXPECTED_ALEMBIC_HEAD" ]; then
            ok "alembic_version = $EXPECTED_ALEMBIC_HEAD (expected head, scripts/locked-base.env)"
        else
            hard "alembic_version = $ALEM_VERSION, expected $EXPECTED_ALEMBIC_HEAD (scripts/locked-base.env) — the schema is at a different revision. A restore of the live DB lands at the live head; re-lock the Rust port to it first (blocker #14), never downgrade the DB. A fresh DB: run scripts/release-migrate.sh."
        fi
        # Core tables the Rust binary reads/writes (subset of TEST_SCHEMA's
        # 124 tables — one per module family, enough to catch a missing/partial
        # schema; a full 124-table diff belongs in CI, not in this script).
        # hifz_dispute_feedback + children_progress prove the two newest
        # migrations (0bbafe04a61a, 0f64b32a1eae) are applied.
        CORE_TABLES="users sessions refresh_tokens platform_settings domain_events audit_logs roles permissions api_keys home_sections articles article_categories fiqh_topics fiqh_knowledge_chunks ingestion_runs library_items item_subtitles courses lessons certificates payment_intents donations hifz_attempts hifz_tests social_posts sync_changelog telegram_published religious_places user_devices notifications hifz_dispute_feedback children_progress"
        MISSING=""
        for t in $CORE_TABLES; do
            EXISTS="$(psql "$DATABASE_URL" -tA -c "SELECT to_regclass('public.$t')" 2>/dev/null || true)"
            if [ "$EXISTS" != "$t" ]; then MISSING="$MISSING $t"; fi
        done
        if [ -n "$MISSING" ]; then
            hard "Missing core tables:${MISSING} — schema is partial. Apply the full alembic history (see README §4)."
        else
            ok "All ${CORE_TABLES} core tables exist (counted: $(printf '%s' "$CORE_TABLES" | wc -w) tables)"
        fi
        # Outbox drain state — the dispatcher (the Rust `worker`, ADR-190)
        # is the only consumer. Pending rows with an old age mean the dispatcher is not
        # draining; failed rows are the dead-letter pile.
        PENDING="$(psql "$DATABASE_URL" -tA -c "SELECT count(*) FROM domain_events WHERE processed_at IS NULL AND failed_at IS NULL" 2>/dev/null || echo "?")"
        OLDEST="$(psql "$DATABASE_URL" -tA -c "SELECT COALESCE(EXTRACT(EPOCH FROM (now() - min(created_at)))::bigint, 0) FROM domain_events WHERE processed_at IS NULL AND failed_at IS NULL" 2>/dev/null || echo "?")"
        DEAD="$(psql "$DATABASE_URL" -tA -c "SELECT count(*) FROM domain_events WHERE failed_at IS NOT NULL" 2>/dev/null || echo "?")"
        info "Outbox: $PENDING pending events, oldest pending ${OLDEST}s, $DEAD dead-lettered"
        if [ "$PENDING" != "?" ] && [ "$PENDING" -gt 0 ] 2>/dev/null; then
            if [ "$OLDEST" != "?" ] && [ "$OLDEST" -gt 300 ] 2>/dev/null; then
                warn "Outbox has $PENDING pending events, oldest ${OLDEST}s old — the dispatcher in the Rust \`worker\` service may not be draining (ADR-190). Check that service (and that the sidecar runs with its dispatcher parked) before cutover."
            else
                info "Outbox pending events are fresh (< 300s old) — dispatcher looks alive."
            fi
        fi
        if [ "$DEAD" != "?" ] && [ "$DEAD" -gt 0 ] 2>/dev/null; then
            warn "Outbox has $DEAD dead-lettered events — review them in the admin dead-letter list before cutover (they will not retry on their own)."
        fi
        # Sidecar work queues visible in the DB (verified columns only).
        INGEST_QUEUED="$(psql "$DATABASE_URL" -tA -c "SELECT count(*) FROM ingestion_runs WHERE status='queued'" 2>/dev/null || echo "?")"
        SUB_PENDING="$(psql "$DATABASE_URL" -tA -c "SELECT count(*) FROM item_subtitles WHERE status='pending'" 2>/dev/null || echo "?")"
        CERT_PENDING="$(psql "$DATABASE_URL" -tA -c "SELECT count(*) FROM certificates WHERE pdf_storage_ref IS NULL" 2>/dev/null || echo "?")"
        MEDIA_PENDING="$(psql "$DATABASE_URL" -tA -c "SELECT count(*) FROM library_items WHERE transcript_status='pending' OR ocr_status='pending'" 2>/dev/null || echo "?")"
        info "Sidecar queues in DB: ingestion_runs queued=$INGEST_QUEUED, subtitles pending=$SUB_PENDING, certificates without PDF=$CERT_PENDING, library items with pending transcript/OCR=$MEDIA_PENDING"
        info "(These counts are only meaningful if the DB already holds live data — e.g. after a restore. On a fresh empty DB they are all 0.)"
    fi
fi

# ==================================================== Step 5: bundled data
say ""
say "Step 5 — Bundled Quran data (compiled into the binary via include_str!)"
say "  Files: rust/app/data/quran/ — if any is missing from the checkout the"
say "  binary was built from, the corresponding endpoint serves wrong/empty data."
if [ "$DRY_RUN" -eq 1 ]; then
    say "  [dry-run] Would check these files exist and are non-empty (JSON files"
    say "            also parsed) under $DATA_DIR:"
    for f in tanzil_uthmani.txt fa_rowwad.json fa_taji.json tafsir/fa.mokhtasar.json tafsir/fa.saadi.json torbat_jam_table.json mushaf-lines.json timings/manifest.json timings/ar.husary/001.json timings/ar.husary/067.json; do
        say "  [dry-run]   $f"
    done
else
    if [ ! -d "$DATA_DIR" ]; then
        hard "Bundled data directory is missing: $DATA_DIR (expected rust/app/data/quran/ under the repo root $REPO_ROOT)"
    else
        for f in tanzil_uthmani.txt fa_rowwad.json fa_taji.json tafsir/fa.mokhtasar.json tafsir/fa.saadi.json torbat_jam_table.json mushaf-lines.json timings/manifest.json timings/ar.husary/001.json timings/ar.husary/067.json; do
            p="$DATA_DIR/$f"
            if [ ! -f "$p" ]; then
                hard "Bundled data file is missing: $f"
            elif [ ! -s "$p" ]; then
                hard "Bundled data file is empty: $f"
            else
                case "$f" in
                    *.json)
                        if command -v python3 >/dev/null 2>&1; then
                            if python3 -c "import json,sys; json.load(open(sys.argv[1]))" "$p" 2>/dev/null; then
                                ok "Bundled data: $f (valid JSON)"
                            else
                                hard "Bundled data file is not valid JSON: $f"
                            fi
                        else
                            ok "Bundled data: $f (exists, non-empty; python3 missing so JSON was not validated)"
                        fi
                        ;;
                    *) ok "Bundled data: $f (exists, non-empty)" ;;
                esac
            fi
        done
        info "Note: these files are compiled INTO the binary (include_str!). This step validates the checkout, not a running binary — rebuild after any data change."
    fi
fi

# ==================================================== Step 6: sidecars
say ""
say "Step 6 — Sidecars and external providers (UP/DOWN table)"
say "  A DOWN row does NOT stop the Rust API from starting — the feature"
say "  answers honestly per its ADR (503 with a route-specific sidecar"
say "  code, or enqueued:false). It DOES decide whether cutover with"
say "  that feature degraded is acceptable."
say ""
printf '  %-18s %-42s %-6s %s\n' "SIDECAR" "SERVES" "STATE" "NOTE"
printf '  %-18s %-42s %-6s %s\n' "------------------" "------------------------------------------" "------" "----"

# http_probe <url> <expect_code|any>: prints UP/DOWN, sets PROBE_CODE.
http_probe() { # $1=url $2=expect (200 or "any")
    local url="$1" expect="$2" code=""
    if ! command -v curl >/dev/null 2>&1; then PROBE_STATE="UNKNOWN (curl missing)"; return 1; fi
    # curl -w prints "000" itself on connection failure, so capture it
    # directly; do NOT append a fallback "000" (that would make "000000").
    code="$(curl --max-time 10 -s -o /dev/null -w '%{http_code}' "$url" 2>/dev/null || true)"
    [ -n "$code" ] || code="000"
    PROBE_CODE="$code"
    if [ "$code" = "000" ]; then PROBE_STATE="DOWN"; return 1; fi
    if [ "$expect" = "any" ]; then PROBE_STATE="UP"; return 0; fi
    if [ "$code" = "$expect" ]; then PROBE_STATE="UP"; return 0; fi
    PROBE_STATE="DOWN"; return 1
}

sidecar_row() { # $1=name $2=serves $3=state $4=note
    printf '  %-18s %-42s %-6s %s\n' "$1" "$2" "$3" "$4"
    case "$3" in
        DOWN*) degraded "$1 is DOWN — $4" ;;
    esac
}

if [ "$DRY_RUN" -eq 1 ]; then
    say "  [dry-run] Would probe (HTTP GET, 10s timeout, no auth):"
    say "  [dry-run]   python-sidecar: GET \$SIDECAR_URL/health (expect 200) — the sidecar"
    say "  [dry-run]                   serves exactly the 8 sidecar-contract routes:"
    say "  [dry-run]                   fatwa/ask, hifz ASR grade/grade-word/voice-search/"
    say "  [dry-run]                   test-answer, voice transcribe/ask, receipt PDF"
    say "  [dry-run]                   (ADR-134; unset/unreachable sidecar -> honest 503s)."
    say "  [dry-run]                   /api/v1/health and /metrics are NATIVE on the Rust"
    say "  [dry-run]                   binary now (ADR-136/137) and are probed in Step 7."
    say "  [dry-run]   alquran-cloud:  GET https://api.alquran.cloud/v1/surah/1 (expect 200)."
    say "  [dry-run]   zarinpal:       https://api.zarinpal.com (any HTTP response = reachable)."
    say "  [dry-run]   idpay:          https://api.idpay.ir (any HTTP response = reachable)."
    say "  [dry-run]   wallex:         https://api.wallex.ir/v1/markets (any HTTP response)."
    say "  [dry-run]   coingecko:      https://api.coingecko.com/api/v3/ping (expect 200)."
    say "  [dry-run]   youtube-oembed: https://www.youtube.com/oembed (any HTTP response)."
    say "  [dry-run]   github-api:     https://api.github.com (any HTTP response)."
    say "  [dry-run]   telegram-api:   https://api.telegram.org (any HTTP response; informational —"
    say "  [dry-run]                   sends still degrade to failed without a bot token, ADR-115)."
    say "  [dry-run]   resend-api:     https://api.resend.com (any HTTP response; DOWN counts"
    say "  [dry-run]                   only when RESEND_API_KEY is set, ADR-158)."
    say "  [dry-run]   ARQ workers (Python: ai/media/telegram; Rust \`worker\`: notifications/analytics),"
    say "  [dry-run]   the subtitle worker, certificate renderer and media pipeline"
    say "  [dry-run]   have NO HTTP endpoint: they are checked via the DB queue counts"
    say "  [dry-run]   in Step 4 + the Railway dashboard/services list (see README §6)."
    say "  [dry-run]   The dispatcher runs in the Rust \`worker\` service (ADR-190); the"
    say "  [dry-run]   sidecar must run with its own dispatcher parked (scripts/sidecar-park.py)."
    say "  [dry-run]   /ws/events is native on the Rust binary (ADR-135) and cannot be"
    say "  [dry-run]   probed with curl — manual check with a real WS client (README §7)."
else
    # --- Python sidecar (serves exactly the 8 sidecar-contract routes) ---
    if is_unset "${SIDECAR_URL:-}"; then
        sidecar_row "python-sidecar" "8 sidecar routes only (ADR-134)" "DOWN" "SIDECAR_URL unset — the 8 sidecar routes answer 503 with route-specific codes (ADR-134)"
    elif http_probe "${SIDECAR_URL%/}/health" "200"; then
        sidecar_row "python-sidecar" "8 sidecar routes only (ADR-134)" "UP" "GET /health -> 200 (fatwa/ask, hifz ASR, voice STT, receipt PDF served by the sidecar)"
    else
        sidecar_row "python-sidecar" "8 sidecar routes only (ADR-134)" "DOWN" "GET /health -> ${PROBE_CODE:-000} (ADR-134 degraded: the 8 sidecar routes answer 503)"
    fi
    # --- External providers (reachability only; no auth, no payment) ---
    if http_probe "https://api.alquran.cloud/v1/surah/1" "200"; then
        sidecar_row "alquran-cloud" "Quran translation/tafsir/audio (default provider)" "UP" "surah 1 -> 200 (ADR-041: default editions need the network)"
    else
        sidecar_row "alquran-cloud" "Quran translation/tafsir/audio (default provider)" "DOWN" "unreachable (${PROBE_CODE:-000}); default-edition surah/ayah calls answer 503 quran_provider_unavailable — bundled editions (fa.rowwad/fa.mokhtasar) still work"
    fi
    if http_probe "https://api.zarinpal.com/pg/v4/payment/request.json" "any"; then
        sidecar_row "zarinpal" "Online donations (ADR-078)" "UP" "reachable (HTTP ${PROBE_CODE}); gateway key still comes from settings"
    else
        sidecar_row "zarinpal" "Online donations (ADR-078)" "DOWN" "unreachable; ZarinPal donations answer 503 gateway_unconfigured / gateway error"
    fi
    if http_probe "https://api.idpay.ir/v1.1/payment" "any"; then
        sidecar_row "idpay" "Online donations (ADR-078)" "UP" "reachable (HTTP ${PROBE_CODE}); gateway key still comes from settings"
    else
        sidecar_row "idpay" "Online donations (ADR-078)" "DOWN" "unreachable; IDPay donations answer 503 gateway_unconfigured / gateway error"
    fi
    if http_probe "https://api.wallex.ir/v1/markets" "any"; then
        sidecar_row "wallex" "FX rates for donations (ADR-079)" "UP" "reachable (HTTP ${PROBE_CODE})"
    else
        sidecar_row "wallex" "FX rates for donations (ADR-079)" "DOWN" "unreachable; FX conversion falls back to CoinGecko, then honest error (never a stale invented rate)"
    fi
    if http_probe "https://api.coingecko.com/api/v3/ping" "200"; then
        sidecar_row "coingecko" "FX fallback + nisab prices (ADR-079)" "UP" "ping -> 200"
    else
        sidecar_row "coingecko" "FX fallback + nisab prices (ADR-079)" "DOWN" "unreachable; FX/nisab price fetches fail honestly"
    fi
    if http_probe "https://www.youtube.com/oembed?url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3DdQw4w9WgXcQ&format=json" "any"; then
        sidecar_row "youtube-oembed" "External video titles (ADR-052)" "UP" "reachable (HTTP ${PROBE_CODE}); a title failure still yields honest 422 title_required, never a fabricated title"
    else
        sidecar_row "youtube-oembed" "External video titles (ADR-052)" "DOWN" "unreachable; external-video creates without a manual title fail 422 title_required"
    fi
    if http_probe "https://api.github.com" "any"; then
        sidecar_row "github-api" "Build rebuild dispatch (ADR-087)" "UP" "reachable (HTTP ${PROBE_CODE})"
    else
        sidecar_row "github-api" "Build rebuild dispatch (ADR-087)" "DOWN" "unreachable; /admin/builds/rebuild cannot dispatch (503)"
    fi
    if http_probe "https://api.telegram.org" "any"; then
        sidecar_row "telegram-api" "Telegram Bot API reachability ONLY (ADR-115)" "UP" "reachable (HTTP ${PROBE_CODE}) — informational: sends still degrade to failed without a bot token in settings"
    else
        sidecar_row "telegram-api" "Telegram Bot API reachability ONLY (ADR-115)" "DOWN" "unreachable — Telegram sends/distribution cannot work at all"
    fi
    if http_probe "https://api.resend.com" "any"; then
        sidecar_row "resend-api" "Email delivery via Resend (ADR-158)" "UP" "reachable (HTTP ${PROBE_CODE}); delivery itself is proven only by a real send (blocker #1)"
    elif is_unset "${RESEND_API_KEY:-}"; then
        sidecar_row "resend-api" "Email delivery via Resend (ADR-158)" "n/a" "unreachable, but RESEND_API_KEY is unset so Resend is not the transport"
    else
        sidecar_row "resend-api" "Email delivery via Resend (ADR-158)" "DOWN" "unreachable — every email send fails honestly until Resend is reachable"
    fi
    # --- Workers with no HTTP endpoint: report what the DB + dashboard say ---
    say ""
    say "  Workers with NO HTTP endpoint (verify in the Railway dashboard / service logs —"
    say "  see README §6). DB queue counts from Step 4 are the only in-script signal:"
    say "    - dispatcher (ADR-190): runs in the Rust \`worker\` service (./maturidi-api-rs"
    say "      worker); it consumes domain_events outbox rows. Step 3b reads its arq"
    say "      health-check keys and Step 4 the pending count. The sidecar must run"
    say "      through scripts/sidecar-park.py (its log says 'sidecar-park: parked"
    say "      app.core.dispatcher.run_dispatcher') — never two dispatchers."
    say "      (The Rust binary's own WS poller only READS domain_events for its"
    say "      native /ws/events clients; it never marks rows processed.)"
    say "    - worker-ai (ADR-022/103): consumes ingestion_runs queued rows."
    say "    - worker-media (ADR-045/053): consumes item_subtitles pending + library"
    say "      transcript/OCR pending rows (faster-whisper + ffmpeg + tesseract)."
    say "    - certificate renderer (ADR-061): consumes certificates with"
    say "      pdf_storage_ref IS NULL (reportlab + Arabic fonts)."
    say "    - worker-telegram (ADR-116/125): consumes its ARQ queue; nothing in the"
    say "      DB proves it is running — check Railway service status + logs."
    say "    - notifications / analytics: served by the Rust \`worker\` (ADR-190), not"
    say "      by Python workers — do not run worker-notifications / worker-analytics."
    say "    - /ws/events (ADR-135, native on the Rust binary) cannot be probed with"
    say "      curl: open a real WS client against RUST_API_URL with a ws-ticket"
    say "      (POST /api/v1/auth/ws-ticket) — see README §7."
fi

# ==================================================== Step 7: Rust API live endpoints
# Probes the RUNNING Rust binary — only when RUST_API_URL is set (e.g.
# a local build, or the new Railway service URL after deploy). When it
# is unset this step is skipped with an info line: the preflight is
# still meaningful (env/DB/Redis/schema/sidecars), it just cannot prove
# the binary answers. Every failure here is a HARD failure: if the
# binary is up and answers wrong, the deploy is broken, not degraded.
say ""
say "Step 7 — Rust API live endpoints (only when RUST_API_URL is set)"
if [ "$DRY_RUN" -eq 1 ]; then
    say "  [dry-run] Would probe, when RUST_API_URL is set (else skip):"
    say "  [dry-run]   GET \$RUST_API_URL/health -> 200 {status: ok}"
    say "  [dry-run]   GET \$RUST_API_URL/ready -> 200 {status: ready, db: ok}"
    say "  [dry-run]   GET \$RUST_API_URL/api/v1/health -> 200, media_tools.ready false"
    say "  [dry-run]   GET \$RUST_API_URL/metrics -> 200 text/plain, has http_requests_total"
    say "  [dry-run]   GET \$RUST_API_URL/openapi.json -> 200, has 487 route+method combos"
    say "  [dry-run]   GET \$RUST_API_URL/static/__cutover_probe__ -> 404"
    say "  [dry-run]   GET \$RUST_API_URL/docs -> 404 (dev-only in Python too)"
    say "  [dry-run]   GET \$RUST_API_URL/__cutover_unknown_path__ -> 404 http_error envelope"
    say "  [dry-run]   /ws/events cannot be probed with curl — manual WS check (README §7)."
elif is_unset "${RUST_API_URL:-}"; then
    info "RUST_API_URL is not set — skipping the live-endpoint probe. Set it to a running Rust binary (local build or the new service URL) to prove the binary answers."
else
    if ! command -v curl >/dev/null 2>&1; then
        hard "curl is not installed — cannot probe RUST_API_URL"
    else
        API="${RUST_API_URL%/}"
        # --- /health ---
        if [ "$(curl --max-time 10 -s -o /dev/null -w '%{http_code}' "$API/health" 2>/dev/null || echo 000)" = "200" ]; then
            if curl --max-time 10 -s "$API/health" 2>/dev/null | grep -q '"status"[[:space:]]*:[[:space:]]*"ok"'; then
                ok "GET /health -> 200 {status: ok}"
            else
                hard "GET /health -> 200 but the body is not {status: ok}"
            fi
        else
            hard "GET /health did not answer 200 — is the Rust binary running at $API ?"
        fi
        # --- /ready ---
        READY_BODY="$(curl --max-time 10 -s "$API/ready" 2>/dev/null || true)"
        READY_CODE="$(curl --max-time 10 -s -o /dev/null -w '%{http_code}' "$API/ready" 2>/dev/null || echo 000)"
        if [ "$READY_CODE" = "200" ] && printf '%s' "$READY_BODY" | grep -q '"status"[[:space:]]*:[[:space:]]*"ready"'; then
            ok "GET /ready -> 200 {status: ready}"
        else
            hard "GET /ready -> ${READY_CODE:-000} (expected 200 {status: ready}) — check the DB the binary points at"
        fi
        # --- /api/v1/health (native, media_tools honestly all-unavailable) ---
        HEALTH1_BODY="$(curl --max-time 10 -s "$API/api/v1/health" 2>/dev/null || true)"
        HEALTH1_CODE="$(curl --max-time 10 -s -o /dev/null -w '%{http_code}' "$API/api/v1/health" 2>/dev/null || echo 000)"
        if [ "$HEALTH1_CODE" = "200" ] && printf '%s' "$HEALTH1_BODY" | grep -q '"ready"[[:space:]]*:[[:space:]]*false'; then
            ok "GET /api/v1/health -> 200, media_tools.ready false (ADR-137)"
        else
            hard "GET /api/v1/health -> ${HEALTH1_CODE:-000} (expected 200 with media_tools.ready false)"
        fi
        # --- /metrics (native Prometheus exposition) ---
        METRICS_BODY="$(curl --max-time 10 -s "$API/metrics" 2>/dev/null || true)"
        METRICS_CODE="$(curl --max-time 10 -s -o /dev/null -w '%{http_code}' "$API/metrics" 2>/dev/null || echo 000)"
        if [ "$METRICS_CODE" = "200" ] && printf '%s' "$METRICS_BODY" | grep -q "http_requests_total"; then
            ok "GET /metrics -> 200, Prometheus exposition present (ADR-136)"
        else
            hard "GET /metrics -> ${METRICS_CODE:-000} (expected 200 with http_requests_total)"
        fi
        # --- /openapi.json (generated from the live router: 487 combos) ---
        OPENAPI_BODY="$(curl --max-time 10 -s "$API/openapi.json" 2>/dev/null || true)"
        OPENAPI_CODE="$(curl --max-time 10 -s -o /dev/null -w '%{http_code}' "$API/openapi.json" 2>/dev/null || echo 000)"
        if [ "$OPENAPI_CODE" = "200" ] && printf '%s' "$OPENAPI_BODY" | grep -q '"/api/v1/fatwa/ask"'; then
            ok "GET /openapi.json -> 200, lists the registered routes incl. /api/v1/fatwa/ask (ADR-139)"
        else
            hard "GET /openapi.json -> ${OPENAPI_CODE:-000} (expected 200 with the registered routes)"
        fi
        # --- /static missing file -> 404 ---
        if [ "$(curl --max-time 10 -s -o /dev/null -w '%{http_code}' "$API/static/__cutover_probe__.woff2" 2>/dev/null || echo 000)" = "404" ]; then
            ok "GET /static/__cutover_probe__.woff2 -> 404 (ADR-140)"
        else
            hard "GET /static/__cutover_probe__.woff2 did not answer 404"
        fi
        # --- /docs -> 404 (dev-only, like production Python) ---
        if [ "$(curl --max-time 10 -s -o /dev/null -w '%{http_code}' "$API/docs" 2>/dev/null || echo 000)" = "404" ]; then
            ok "GET /docs -> 404 (dev-only, ADR-139)"
        else
            hard "GET /docs did not answer 404"
        fi
        # --- unknown path -> 404 in Python's http_error envelope ---
        UNKNOWN_BODY="$(curl --max-time 10 -s "$API/__cutover_unknown_path__" 2>/dev/null || true)"
        UNKNOWN_CODE="$(curl --max-time 10 -s -o /dev/null -w '%{http_code}' "$API/__cutover_unknown_path__" 2>/dev/null || echo 000)"
        if [ "$UNKNOWN_CODE" = "404" ] && printf '%s' "$UNKNOWN_BODY" | grep -q '"code"[[:space:]]*:[[:space:]]*"http_error"'; then
            ok "GET /__cutover_unknown_path__ -> 404 http_error envelope (ADR-133)"
        else
            hard "GET /__cutover_unknown_path__ -> ${UNKNOWN_CODE:-000} (expected 404 http_error envelope)"
        fi
    fi
fi

# ==================================================== Final summary
say ""
say "=================================================================="
say "Cutover preflight — summary"
say "  Hard failures : $HARD_FAILS"
say "  Warnings      : $WARN_COUNT"
say "  Degraded items: $DEGRADED_COUNT"
if [ "$WARN_COUNT" -gt 0 ]; then
    say "  Warnings:"
    for w in "${WARN_ITEMS[@]}"; do say "    - $w"; done
fi
if [ "$DEGRADED_COUNT" -gt 0 ]; then
    say "  Degraded (API can still start; these features answer honestly degraded):"
    for d in "${DEGRADED_ITEMS[@]}"; do say "    - $d"; done
fi
say "=================================================================="
if [ "$DRY_RUN" -eq 1 ]; then
    say "DRY-RUN complete — nothing was contacted or changed."
    say "Run without --dry-run (with the real env) for the actual preflight."
    exit 0
fi
if [ "$HARD_FAILS" -gt 0 ]; then
    say "Result: NO-GO (exit 1). Fix the [FAIL] items above and re-run."
    say "Do NOT start traffic to the Rust service until this script says GO or DEGRADED."
    exit 1
fi
if [ "$DEGRADED_COUNT" -gt 0 ]; then
    say "Result: DEGRADED (exit 2). Hard checks passed, but the items above are down."
    say "The Rust API can start — degraded features answer 503 with their"
    say "route-specific sidecar codes, or enqueued:false, per their ADRs —"
    say "but confirm with the user that the degradation is acceptable"
    say "before pointing any traffic at it. See README §7–§8."
    exit 2
fi
say "Result: GO (exit 0). All hard checks passed and no sidecar is down."
say "Next: deploy the binary, run the README §7 verification checklist"
say "(health/ready + smoke routes), and only then consider DNS (README §8)."
exit 0
