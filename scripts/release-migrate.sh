#!/usr/bin/env bash
# release-migrate.sh — the ONE explicit migration step of a release (ADR-171).
#
# The Rust binary has no migrations, and it never runs any on boot. The
# Python sidecar's start.sh (original repo) runs `alembic upgrade head`
# on every boot — on the new Railway project that must be switched off
# (RAILWAY.md §4), so the schema only ever moves here, deliberately,
# from the locked commit in scripts/locked-base.env.
#
# What it does:
#   1. Refuses to run unless CUTOVER_ACK_NEW_PROJECT=yes, and refuses a
#      DATABASE_URL that contains a live-project host (same guard as
#      cutover.sh Step 0).
#   2. Proves ORIGINAL_DIR (a checkout of nasnih123-web/maturidi-academy)
#      is exactly LOCKED_TREE — never a moving target.
#   3. Builds a throwaway venv with the original's own pins for the
#      migration-only packages (read from its apps/api/requirements.txt).
#   4. Checks the chain has the single head ALEMBIC_HEAD, prints the
#      current revision, runs `alembic upgrade head`, and verifies
#      alembic_version = ALEMBIC_HEAD afterwards.
# It never seeds, never downgrades, never touches any other database.
# The first admin is a separate one-shot (RAILWAY.md §5).
#
# Usage:
#   CUTOVER_ACK_NEW_PROJECT=yes DATABASE_URL=postgres://... \
#     ORIGINAL_DIR=/path/to/maturidi-academy bash scripts/release-migrate.sh
#
#   DATABASE_URL  postgres:// or postgresql:// (or +asyncpg) of the NEW database
#   ORIGINAL_DIR  original-repo checkout at LOCKED_COMMIT
#                 (git -C DIR checkout <LOCKED_COMMIT>; default ./original)
#   PYTHON        interpreter for the venv (default python3; the original
#                 targets Python 3.14)
#
# Exit code 0 only when the database ends at ALEMBIC_HEAD.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
LOCKED_BASE_FILE="${LOCKED_BASE_FILE:-$REPO_ROOT/scripts/locked-base.env}"
[ -f "$LOCKED_BASE_FILE" ] || { echo "release-migrate: $LOCKED_BASE_FILE not found" >&2; exit 1; }
# shellcheck disable=SC1090
. "$LOCKED_BASE_FILE"
: "${LOCKED_COMMIT:?missing in locked-base.env}" "${LOCKED_TREE:?missing in locked-base.env}" "${ALEMBIC_HEAD:?missing in locked-base.env}"

ORIGINAL_DIR="${ORIGINAL_DIR:-$REPO_ROOT/original}"
PYTHON="${PYTHON:-python3}"

mask() { printf '%s' "$1" | sed -E 's#://([^:/@]+):[^@]*@#://\1:***@#'; }

# 1. Guards.
if [ "${CUTOVER_ACK_NEW_PROJECT:-}" != "yes" ]; then
    echo "release-migrate: CUTOVER_ACK_NEW_PROJECT is not 'yes' — confirm the target is the NEW project's database first. Refusing." >&2
    exit 1
fi
if [ -z "${DATABASE_URL:-}" ]; then
    echo "release-migrate: DATABASE_URL is not set" >&2
    exit 1
fi
for dom in api.matoridi.ir academy.matoridi.ir academy.hosseinnasanih.ir ${LIVE_DATABASE_HOST:-}; do
    case "$DATABASE_URL" in
        *"$dom"*) echo "release-migrate: DATABASE_URL matches live marker $dom — this is the LIVE database. Refusing." >&2; exit 1 ;;
    esac
done
case "$DATABASE_URL" in
    postgres://*) ASYNC_URL="postgresql+asyncpg://${DATABASE_URL#postgres://}" ;;
    postgresql+asyncpg://*) ASYNC_URL="$DATABASE_URL" ;;
    postgresql://*) ASYNC_URL="postgresql+asyncpg://${DATABASE_URL#postgresql://}" ;;
    *) echo "release-migrate: DATABASE_URL must be postgres:// / postgresql://" >&2; exit 1 ;;
esac
echo "release-migrate: target $(mask "$DATABASE_URL")"

# 2. The checkout is exactly the locked base.
[ -d "$ORIGINAL_DIR/apps/api/alembic" ] || { echo "release-migrate: no original checkout at $ORIGINAL_DIR" >&2; exit 1; }
tree="$(git -C "$ORIGINAL_DIR" rev-parse "HEAD^{tree}")"
if [ "$tree" != "$LOCKED_TREE" ]; then
    echo "release-migrate: $ORIGINAL_DIR tree $tree != LOCKED_TREE $LOCKED_TREE (check out $LOCKED_COMMIT)" >&2
    exit 1
fi
echo "release-migrate: original checkout is the locked base (commit $LOCKED_COMMIT, tree $tree)"

# 3. Migration-only venv, pins taken from the locked commit itself.
REQ="$ORIGINAL_DIR/apps/api/requirements.txt"
PINS=()
for pkg in alembic 'sqlalchemy\[asyncio\]' greenlet asyncpg pydantic pydantic-settings pgvector; do
    line="$(grep -E "^${pkg}==" "$REQ" | head -n 1 || true)"
    [ -n "$line" ] || { echo "release-migrate: no pin for ${pkg//\\/} in $REQ" >&2; exit 1; }
    PINS+=("$line")
done
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
"$PYTHON" -m venv "$WORK/venv"
"$WORK/venv/bin/pip" install -q --upgrade pip
"$WORK/venv/bin/pip" install -q "${PINS[@]}"
echo "release-migrate: venv pins: ${PINS[*]}"

# 4. Single head, current, upgrade, verify.
cd "$ORIGINAL_DIR/apps/api"
export DATABASE_URL="$ASYNC_URL"
heads="$("$WORK/venv/bin/alembic" heads)"
if [ "$heads" != "$ALEMBIC_HEAD (head)" ]; then
    echo "release-migrate: expected single head '$ALEMBIC_HEAD (head)', got: $heads" >&2
    exit 1
fi
echo "release-migrate: current revision before upgrade:"
"$WORK/venv/bin/alembic" current
"$WORK/venv/bin/alembic" upgrade head
after="$("$WORK/venv/bin/python" - <<'PYEOF'
import asyncio, os
import asyncpg
async def main():
    conn = await asyncpg.connect(os.environ["DATABASE_URL"].replace("+asyncpg", ""))
    try:
        print(await conn.fetchval("SELECT version_num FROM alembic_version"))
    finally:
        await conn.close()
asyncio.run(main())
PYEOF
)"
if [ "$after" != "$ALEMBIC_HEAD" ]; then
    echo "release-migrate: alembic_version is '$after' after upgrade, expected $ALEMBIC_HEAD" >&2
    exit 1
fi
echo "release-migrate: PASS — database at $ALEMBIC_HEAD"
