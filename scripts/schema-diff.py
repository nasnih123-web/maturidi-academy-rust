#!/usr/bin/env python3
"""TEST_SCHEMA vs migrated-schema diff (blocker #19, ADR-170).

Every Rust test, the PG smokes included, runs against the hand-written
`TEST_SCHEMA` in rust/app/src/db.rs. Production runs against the schema
the ORIGINAL repo's Alembic migrations create. This script compares the
two on a real Postgres, column by column, and fails on drift that can
break the Rust binary on the real database.

How: TEST_SCHEMA is extracted from db.rs and applied to a scratch
database (the same statement split `init_test_schema` uses, so it is
exactly what the PG smokes apply). Both databases are then read from
information_schema / pg_catalog and compared.

Findings (one stable line each, so they can be baselined):
  missing_table <t>                      TEST_SCHEMA table absent from the migrated DB
  missing_column <t>.<c>                 TEST_SCHEMA column absent from the migrated DB
  type <t>.<c> test=<x> migrated=<y>     different column type (text/varchar/bpchar
                                         are one family; everything else compares exactly)
  nullability <t>.<c>                    nullable in TEST_SCHEMA, NOT NULL when migrated
                                         (a NULL the tests accept fails on the real DB)
  required_unmapped <t>.<c>              migrated column is NOT NULL with no default and
                                         TEST_SCHEMA does not have it, so no Rust INSERT
                                         can ever fill it
Informational only (printed, never fail): migrated tables TEST_SCHEMA does
not have, and CHECK constraints on shared tables (SQLite tests never
enforce them; the migrated-schema PG smokes do).

Baseline: scripts/schema-drift-baseline.txt holds the known findings —
the blocker #19 work list. The run fails on any finding NOT in the
baseline, and reports baseline lines that are now fixed (remove them).
`--write-baseline` rewrites the baseline from the current findings.

Usage:
  python3 scripts/schema-diff.py --migrated-url postgres://... \
      --scratch-db test_schema_ref [--report FILE] [--write-baseline]
Requires: asyncpg.
"""
from __future__ import annotations

import argparse
import asyncio
import os
import re
import sys
from pathlib import Path
from urllib.parse import urlparse, urlunparse

import asyncpg

REPO = Path(__file__).resolve().parent.parent
DB_RS = REPO / "rust" / "app" / "src" / "db.rs"
BASELINE = REPO / "scripts" / "schema-drift-baseline.txt"

TEXT_FAMILY = {"text", "varchar", "bpchar", "citext", "name"}


def extract_test_schema() -> str:
    src = DB_RS.read_text(encoding="utf-8")
    m = re.search(r'pub const TEST_SCHEMA: &str = r#"(.*?)"#;', src, re.S)
    if not m:
        sys.exit("schema-diff: TEST_SCHEMA not found in rust/app/src/db.rs")
    return m.group(1)


def with_db(url: str, dbname: str) -> str:
    u = urlparse(url)
    return urlunparse(u._replace(path="/" + dbname))


COLUMNS_SQL = """
SELECT c.table_name, c.column_name, c.udt_name, c.is_nullable, c.column_default,
       c.is_identity, c.is_generated
FROM information_schema.columns c
JOIN information_schema.tables t
  ON t.table_schema = c.table_schema AND t.table_name = c.table_name
WHERE c.table_schema = 'public' AND t.table_type = 'BASE TABLE'
"""

CHECKS_SQL = """
SELECT rel.relname AS table_name, con.conname, pg_get_constraintdef(con.oid) AS def
FROM pg_constraint con
JOIN pg_class rel ON rel.oid = con.conrelid
JOIN pg_namespace ns ON ns.oid = rel.relnamespace
WHERE ns.nspname = 'public' AND con.contype = 'c'
ORDER BY 1, 2
"""


async def read_columns(conn) -> dict[str, dict[str, dict]]:
    out: dict[str, dict[str, dict]] = {}
    for r in await conn.fetch(COLUMNS_SQL):
        out.setdefault(r["table_name"], {})[r["column_name"]] = dict(r)
    return out


def norm_type(udt: str) -> str:
    return "text" if udt in TEXT_FAMILY else udt


def has_default(col: dict) -> bool:
    return (
        col["column_default"] is not None
        or col["is_identity"] == "YES"
        or col["is_generated"] == "ALWAYS"
    )


async def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--migrated-url", default=os.environ.get("MIGRATED_DATABASE_URL"))
    ap.add_argument("--scratch-db", default="test_schema_ref")
    ap.add_argument("--report", default=None)
    ap.add_argument("--write-baseline", action="store_true")
    args = ap.parse_args()
    if not args.migrated_url:
        sys.exit("schema-diff: --migrated-url (or MIGRATED_DATABASE_URL) is required")
    migrated_url = args.migrated_url.replace("+asyncpg", "")

    # 1. Fresh scratch DB with TEST_SCHEMA applied, split like init_test_schema.
    admin = await asyncpg.connect(with_db(migrated_url, "postgres"))
    try:
        await admin.execute(f'DROP DATABASE IF EXISTS "{args.scratch_db}"')
        await admin.execute(f'CREATE DATABASE "{args.scratch_db}"')
    finally:
        await admin.close()
    ref = await asyncpg.connect(with_db(migrated_url, args.scratch_db))
    try:
        for stmt in extract_test_schema().split(";"):
            stmt = stmt.strip()
            if stmt:
                await ref.execute(stmt)
        test_cols = await read_columns(ref)
    finally:
        await ref.close()

    mig = await asyncpg.connect(migrated_url)
    try:
        mig_cols = await read_columns(mig)
        checks = await mig.fetch(CHECKS_SQL)
        head = await mig.fetchval("SELECT version_num FROM alembic_version")
    finally:
        await mig.close()

    findings: list[str] = []
    for table in sorted(test_cols):
        if table not in mig_cols:
            findings.append(f"missing_table {table}")
            continue
        tcols, mcols = test_cols[table], mig_cols[table]
        for col in sorted(tcols):
            tc = tcols[col]
            mc = mcols.get(col)
            if mc is None:
                findings.append(f"missing_column {table}.{col}")
                continue
            tt, mt = norm_type(tc["udt_name"]), norm_type(mc["udt_name"])
            if tt != mt:
                findings.append(f"type {table}.{col} test={tc['udt_name']} migrated={mc['udt_name']}")
            if tc["is_nullable"] == "YES" and mc["is_nullable"] == "NO":
                findings.append(f"nullability {table}.{col}")
        for col in sorted(mcols):
            mc = mcols[col]
            if col not in tcols and mc["is_nullable"] == "NO" and not has_default(mc):
                findings.append(f"required_unmapped {table}.{col}")

    extra_tables = sorted(t for t in mig_cols if t not in test_cols and t != "alembic_version")
    shared_checks = [c for c in checks if c["table_name"] in test_cols]

    baseline: set[str] = set()
    if BASELINE.exists():
        for line in BASELINE.read_text(encoding="utf-8").splitlines():
            line = line.strip()
            if line and not line.startswith("#"):
                baseline.add(line)
    current = set(findings)
    new = sorted(current - baseline)
    fixed = sorted(baseline - current)

    lines = [
        f"# schema-diff — migrated head {head}, {len(test_cols)} TEST_SCHEMA tables, "
        f"{len(mig_cols)} migrated tables",
        f"findings: {len(findings)} (baselined {len(current & baseline)}, NEW {len(new)}, "
        f"fixed since baseline {len(fixed)})",
        "",
        "## NEW findings (fail the job)" if new else "## NEW findings: none",
        *new,
        "",
        "## Baseline lines now fixed (remove them from scripts/schema-drift-baseline.txt)"
        if fixed
        else "## Baseline lines now fixed: none",
        *fixed,
        "",
        "## All current findings",
        *sorted(findings),
        "",
        f"## Info: {len(extra_tables)} migrated tables not in TEST_SCHEMA",
        *extra_tables,
        "",
        f"## Info: {len(shared_checks)} CHECK constraints on TEST_SCHEMA tables (not enforced by SQLite tests)",
        *[f"{c['table_name']}.{c['conname']}: {c['def']}" for c in shared_checks],
    ]
    report = "\n".join(lines) + "\n"
    print(report)
    if args.report:
        Path(args.report).write_text(report, encoding="utf-8")
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as fh:
            fh.write("### TEST_SCHEMA vs migrated schema (blocker #19)\n\n```\n")
            fh.write("\n".join(lines[:2 + 2 + len(new) + 2 + len(fixed)]) + "\n```\n")

    if args.write_baseline:
        header = [
            "# Known TEST_SCHEMA vs migrated-schema drift (blocker #19, ADR-170).",
            "# Written by: python3 scripts/schema-diff.py --write-baseline",
            "# Every line is a real difference still to fix — remove a line when",
            "# its drift is fixed (TEST_SCHEMA corrected, or the Rust code adapted).",
            f"# Generated against migrated head {head}.",
        ]
        BASELINE.write_text("\n".join(header + sorted(findings)) + "\n", encoding="utf-8")
        print(f"schema-diff: baseline rewritten ({len(findings)} lines)")
        return 0
    if new:
        print(f"schema-diff: FAIL — {len(new)} finding(s) not in the baseline", file=sys.stderr)
        return 1
    print("schema-diff: PASS — no drift beyond the baseline")
    return 0


if __name__ == "__main__":
    sys.exit(asyncio.run(main()))
