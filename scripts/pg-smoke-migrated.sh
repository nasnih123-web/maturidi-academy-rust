#!/usr/bin/env bash
# pg-smoke-migrated.sh — run the Rust Postgres smokes against the schema
# the ORIGINAL repo's Alembic migrations created (blocker #19, ADR-170).
#
# The normal `rust` CI job runs every pg_smoke on the hand-written
# TEST_SCHEMA. Here PG_SMOKE_SCHEMA=migrated makes init_test_schema a
# no-op and turns each smoke's `DROP TABLE IF EXISTS <t> CASCADE` reset
# into a TRUNCATE (db.rs, debug builds only), so the very same smokes run
# on the real production schema.
#
# Inputs: WAVE2_PG_URL — postgres:// URL of a database already migrated
# to ALEMBIC_HEAD (scripts/release-migrate.sh). It is truncated table by
# table: never point it at anything but a throwaway CI database.
#
# Baseline: scripts/pg-smoke-migrated-baseline.txt lists the test binaries
# whose smokes are KNOWN to fail on the migrated schema (each one is real
# drift to fix). A failure outside the baseline fails the run; a baseline
# entry that now passes is reported so it can be removed.
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"
: "${WAVE2_PG_URL:?set WAVE2_PG_URL to the migrated throwaway database}"
export WAVE2_PG_URL
export PG_SMOKE_SCHEMA=migrated

# Same binaries, same order as the `rust` job's sequential PG step.
BINARIES="wave2 wave3 wave4 wave5 wave6 wave7_admin wave7_admin_content wave7_finance wave7_places_widgets wave7_social wave7_sync_telegram wave8 wave8_lift wave8_projects wave9_pr1 wave9_pr2 wave9_pr3"
BASELINE_FILE="$REPO_ROOT/scripts/pg-smoke-migrated-baseline.txt"
BASELINE=""
if [ -f "$BASELINE_FILE" ]; then
    BASELINE="$(grep -vE '^[[:space:]]*(#|$)' "$BASELINE_FILE" | tr -s '[:space:]' ' ')"
fi
in_baseline() { case " $BASELINE " in *" $1 "*) return 0 ;; esac; return 1; }

LOG_DIR="${PG_SMOKE_LOG_DIR:-$REPO_ROOT/target/pg-smoke-migrated}"
mkdir -p "$LOG_DIR"
passed=(); failed_new=(); failed_known=(); fixed=()
for t in $BINARIES; do
    echo "=== $t (migrated schema) ==="
    if cargo test --test "$t" -- --test-threads=1 pg_smoke >"$LOG_DIR/$t.log" 2>&1; then
        passed+=("$t")
        if in_baseline "$t"; then fixed+=("$t"); fi
        echo "    PASS"
    else
        if in_baseline "$t"; then failed_known+=("$t"); echo "    FAIL (baselined)"; else failed_new+=("$t"); echo "    FAIL (NEW)"; fi
        # The panic / DB error lines are the drift evidence.
        grep -E "panicked|error|Error|assert" "$LOG_DIR/$t.log" | head -n 15 | sed 's/^/      /'
    fi
done

{
    echo "### PG smokes on the migrated schema (blocker #19)"
    echo ""
    echo "- passed: ${passed[*]:-none}"
    echo "- failed, baselined: ${failed_known[*]:-none}"
    echo "- failed, NEW: ${failed_new[*]:-none}"
    echo "- baselined but now passing (remove from baseline): ${fixed[*]:-none}"
} | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"

if [ "${#failed_new[@]}" -gt 0 ]; then
    echo "pg-smoke-migrated: FAIL — new failures: ${failed_new[*]} (logs in $LOG_DIR)" >&2
    exit 1
fi
echo "pg-smoke-migrated: PASS — no failures beyond the baseline"
