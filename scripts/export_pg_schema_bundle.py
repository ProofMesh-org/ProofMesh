#!/usr/bin/env python3
"""Export the canonical PostgreSQL schema/migrations into the Rust pm-data bundle.

The Python package is the single source of truth for the PostgreSQL schema:

* ``proofmesh.schema.SCHEMA``
* ``proofmesh.broadcasts.SCHEMA``
* ``proofmesh.pg.PG_HELPER_FUNCTIONS``
* ``proofmesh.db.TRIGGERS``
* ``proofmesh.migrations`` (table DDL, baseline and ordered migrations)

``pm-data`` embeds this JSON at compile time so the Rust Host can bootstrap a
fresh schema and apply the same ordered migrations without a Python runtime.

``proofmesh.db`` and ``proofmesh.pg`` import ``psycopg``, which is not a build
dependency of the Rust workspace.  Their two DDL constants are therefore
extracted from the module source with :mod:`ast` instead of imported.  The
migration module is imported normally and every migration must be pure SQL;
``apply=`` callables cannot be represented in a portable bundle and are
rejected.

Usage::

    python3 scripts/export_pg_schema_bundle.py           # rewrite bundle
    python3 scripts/export_pg_schema_bundle.py --check   # fail if stale

Exit codes: 0 success, 1 stale/invalid bundle or export error.
"""

from __future__ import annotations

import argparse
import ast
import hashlib
import json
import sys
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

BUNDLE_PATH = ROOT / "rust" / "crates" / "pm-data" / "src" / "schema_bundle.json"
BUNDLE_FORMAT = 1


def _module_constant(path: Path, name: str) -> str:
    """Return a top-level string constant without importing the module."""
    source = path.read_text(encoding="utf-8")
    tree = ast.parse(source, filename=str(path))
    for node in tree.body:
        if isinstance(node, ast.Assign):
            targets = [target.id for target in node.targets if isinstance(target, ast.Name)]
            if name in targets:
                value = node.value
                if isinstance(value, ast.Constant) and isinstance(value.value, str):
                    return value.value
                raise SystemExit(
                    f"{path}: top-level {name} must be a plain string literal, "
                    f"got {type(value).__name__}"
                )
        elif isinstance(node, ast.AnnAssign) and isinstance(node.target, ast.Name):
            if node.target.id == name:
                value = node.value
                if isinstance(value, ast.Constant) and isinstance(value.value, str):
                    return value.value
                raise SystemExit(
                    f"{path}: top-level {name} must be a plain string literal"
                )
    raise SystemExit(f"{path}: top-level constant {name} not found")


def checksum_for(name: str, sql: str) -> str:
    """Mirror proofmesh.migrations.checksum_for byte for byte."""
    return hashlib.sha256((name + "\0" + sql).encode("utf-8")).hexdigest()


def build_bundle() -> dict[str, Any]:
    from proofmesh import broadcasts, schema
    from proofmesh.migrations import (
        BASELINE_CHECKSUM,
        BASELINE_NAME,
        BASELINE_VERSION,
        MIGRATION_TABLE_SQL,
        MIGRATION_TABLE_UPGRADE_SQL,
        MIGRATIONS,
    )

    triggers = _module_constant(ROOT / "proofmesh" / "db.py", "TRIGGERS")
    pg_helper_functions = _module_constant(
        ROOT / "proofmesh" / "pg.py", "PG_HELPER_FUNCTIONS"
    )

    base_schema = pg_helper_functions + schema.SCHEMA + broadcasts.SCHEMA + triggers

    migrations: list[dict[str, Any]] = []
    for migration in MIGRATIONS:
        if migration.apply is not None:
            raise SystemExit(
                f"migration {migration.version} ({migration.name!r}) uses apply=; "
                "only pure-SQL migrations can be exported to the Rust bundle"
            )
        sql = migration.sql or ""
        if not sql.strip():
            raise SystemExit(
                f"migration {migration.version} ({migration.name!r}) has no SQL"
            )
        migrations.append(
            {
                "version": int(migration.version),
                "name": migration.name,
                "sql": sql,
                "checksum": checksum_for(migration.name, sql),
            }
        )

    return {
        "format": BUNDLE_FORMAT,
        "base_schema": base_schema,
        "triggers": triggers,
        "migration_table_sql": MIGRATION_TABLE_SQL,
        "migration_table_upgrade_sql": MIGRATION_TABLE_UPGRADE_SQL,
        "baseline": {
            "version": int(BASELINE_VERSION),
            "name": BASELINE_NAME,
            "checksum": BASELINE_CHECKSUM,
        },
        "migrations": migrations,
    }


def render(bundle: dict[str, Any]) -> bytes:
    return (json.dumps(bundle, ensure_ascii=False, indent=2) + "\n").encode("utf-8")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--check",
        action="store_true",
        help="verify the committed bundle is up to date instead of writing it",
    )
    args = parser.parse_args(argv)

    bundle = build_bundle()
    rendered = render(bundle)
    if args.check:
        if not BUNDLE_PATH.exists():
            print(f"missing schema bundle: {BUNDLE_PATH}", file=sys.stderr)
            return 1
        # Read as text so a Windows checkout with core.autocrlf=true still
        # compares equal to the LF-only generated bundle.
        current = BUNDLE_PATH.read_text(encoding="utf-8")
        if current != rendered.decode("utf-8"):
            print(
                f"schema bundle is stale: {BUNDLE_PATH}\n"
                "run python3 scripts/export_pg_schema_bundle.py and commit the result",
                file=sys.stderr,
            )
            return 1
        print(f"schema bundle is up to date ({len(bundle['migrations'])} migrations)")
        return 0

    BUNDLE_PATH.parent.mkdir(parents=True, exist_ok=True)
    BUNDLE_PATH.write_bytes(rendered)
    print(
        f"wrote {BUNDLE_PATH.relative_to(ROOT)} "
        f"({len(bundle['migrations'])} migrations, {len(rendered)} bytes)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
