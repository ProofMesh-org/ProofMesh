"""Ordered, idempotent schema migrations for the PostgreSQL blackboard.

``ProofMeshDB`` bootstraps a schema in this order:

1. the base DDL in :mod:`proofmesh.schema` plus ``broadcasts.SCHEMA`` — every
   statement is ``CREATE ... IF NOT EXISTS`` / ``CREATE OR REPLACE``;
2. the trigger definitions in ``db.TRIGGERS``;
3. :func:`apply_pending` — the entries in :data:`MIGRATIONS` that this schema has
   not recorded yet.

The base DDL always describes the *current* shape. That is what makes a fresh
database correct without replaying history: it is created straight into the final
shape and only has to adopt the recorded version numbers. An older database keeps
its old shape, so the ordered list below is the only way to move it forward.

Writing a migration
-------------------

Because a fresh schema already has the current base DDL, **every migration must
be re-runnable against the current shape**. PostgreSQL makes that cheap::

    Migration(1, "drop-legacy-github-requests", sql='''
        DROP TABLE IF EXISTS github_requests;
    '''),
    Migration(2, "drop-legacy-github-columns", sql='''
        ALTER TABLE IF EXISTS github_policy DROP COLUMN IF EXISTS legacy_deadline;
        ALTER TABLE IF EXISTS github_members DROP COLUMN IF EXISTS legacy_blocked;
    '''),
    Migration(3, "verifier-hardware", sql='''
        ALTER TABLE IF EXISTS verifier_workers ADD COLUMN IF NOT EXISTS hardware JSONB;
        ALTER TABLE IF EXISTS verifier_workers ADD COLUMN IF NOT EXISTS hardware_at DOUBLE PRECISION;
    '''),

The same statements are harmless on a freshly created schema (nothing to drop,
column already present) and are the actual change on an old one. Prefer plain DDL;
use ``apply=`` only when the change needs Python (for example a data backfill that
must read and rewrite rows inside the same transaction).

Concurrency and failure semantics
---------------------------------

``apply_pending`` runs inside the caller's write transaction, and the bootstrap
transaction already holds the schema-scoped advisory lock
(``pg_advisory_xact_lock(hashtext(current_schema()))``). Two Hosts that start at
the same time therefore serialize, and the second one sees the first one's rows.

Failure is all-or-nothing. PostgreSQL DDL is transactional, so a migration that
raises aborts the surrounding transaction: the version rows written by this run
roll back with it, nothing is recorded as applied, and the schema is exactly as it
was before the attempt. The caller may retry after fixing the migration. The trade
off is that one long-running migration holds the schema lock for its whole
duration; split very large data rewrites into several ordered migrations instead.

Rolling back to an older build is tolerated: versions recorded above the highest
entry of this build are skipped, never reverted, so a downgrade starts up and
leaves the database for the newer build to finish.
"""

from __future__ import annotations

from dataclasses import dataclass
import time
from typing import Any, Callable

from .schema.metadata import DDL as _METADATA_DDL, MIGRATION_TABLE

#: Version recorded when the base DDL is in place. Migrations start at 1.
BASELINE_VERSION = 0
BASELINE_NAME = "base-ddl"

#: Idempotent DDL for the version table itself, taken from the bootstrap schema so
#: ``schema.SCHEMA`` stays the single description of every table this build creates.
MIGRATION_TABLE_SQL = _METADATA_DDL[0]


@dataclass(frozen=True)
class Migration:
    """One ordered schema change.

    ``version`` is the ordering key and must be a positive integer, strictly
    increasing across :data:`MIGRATIONS`. ``sql`` is executed as a script (``;``
    separated, no parameters — use ``apply`` when you need to bind values).
    ``apply`` is called with the connection after the ``sql`` script, so a single
    entry can both reshape tables and backfill data.
    """

    version: int
    name: str
    sql: str = ""
    apply: Callable[[Any], None] | None = None

    def run(self, conn) -> None:
        if self.sql.strip():
            conn.executescript(self.sql)
        if self.apply is not None:
            self.apply(conn)


#: Ordered list of migrations this build knows about.
#:
#: This batch introduces the framework only, so the list is intentionally empty:
#: the next batches (legacy table/column drops, verifier hardware columns) append
#: entries here instead of editing the bootstrap.
MIGRATIONS: tuple[Migration, ...] = ()


def validate_migrations(migrations) -> tuple[Migration, ...]:
    """Return ``migrations`` as a tuple, rejecting malformed or unordered lists."""
    ordered = tuple(migrations)
    previous = BASELINE_VERSION
    seen: set[int] = set()
    for migration in ordered:
        if not isinstance(migration, Migration):
            raise TypeError(f"expected Migration, got {type(migration).__name__}")
        if isinstance(migration.version, bool) or not isinstance(migration.version, int):
            raise TypeError(f"migration version must be an int, got {migration.version!r}")
        if migration.version <= previous:
            raise ValueError(
                f"migration versions must be strictly increasing after {previous}: "
                f"got {migration.version} ({migration.name!r})")
        if migration.version in seen:
            raise ValueError(f"duplicate migration version {migration.version}")
        if not isinstance(migration.name, str) or not migration.name.strip():
            raise ValueError(f"migration {migration.version} needs a non-empty name")
        if not migration.sql.strip() and migration.apply is None:
            raise ValueError(f"migration {migration.version} ({migration.name!r}) does nothing")
        previous = migration.version
        seen.add(migration.version)
    return ordered


def applied_versions(conn) -> tuple[int, ...]:
    """Return the recorded versions of this schema in ascending order."""
    rows = conn.execute(
        f"SELECT version FROM {MIGRATION_TABLE} ORDER BY version").fetchall()
    return tuple(int(row[0]) for row in rows)


def current_version(conn) -> int:
    """Return the highest recorded version (``BASELINE_VERSION`` when untracked)."""
    versions = applied_versions(conn)
    return max(versions) if versions else BASELINE_VERSION


def _record(conn, version: int, name: str, stamp: float) -> None:
    conn.execute(
        f"INSERT INTO {MIGRATION_TABLE}(version,name,applied_at) VALUES(%s,%s,%s) "
        "ON CONFLICT(version) DO NOTHING",
        (version, name, stamp))


def apply_pending(conn, *, migrations=None, now=None) -> tuple[Migration, ...]:
    """Apply every migration this schema has not recorded yet.

    Returns the migrations applied by this call (empty when the schema is already
    up to date). The caller owns the transaction and its locks: nothing here
    commits, and a raising migration leaves the whole run rolled back.

    ``migrations`` defaults to :data:`MIGRATIONS` and is read at call time, which
    lets tests inject a temporary list.
    """
    ordered = validate_migrations(MIGRATIONS if migrations is None else migrations)
    stamp = time.time() if now is None else float(now)
    conn.executescript(MIGRATION_TABLE_SQL)
    recorded = set(applied_versions(conn))
    if BASELINE_VERSION not in recorded:
        # The base DDL of this build is in place by the time bootstrap calls us,
        # so recording the baseline is factual even for a pre-framework database.
        _record(conn, BASELINE_VERSION, BASELINE_NAME, stamp)
        recorded.add(BASELINE_VERSION)
    applied: list[Migration] = []
    for migration in ordered:
        if migration.version in recorded:
            continue
        migration.run(conn)
        _record(conn, migration.version, migration.name, stamp)
        recorded.add(migration.version)
        applied.append(migration)
    return tuple(applied)
