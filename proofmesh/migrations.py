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

Migration SQL is *native PostgreSQL*: it is handed to the server verbatim and does
**not** pass through the service layer's ``translate_sql``. The ``?`` placeholder
that the rest of the code base uses is therefore a syntax error here, while a
literal ``%`` is safe (``executescript`` binds no parameters, so psycopg never
interprets it as a placeholder).

Applied migrations are immutable
--------------------------------

Every applied version is fingerprinted with ``sha256(name + "\\0" + sql)`` and
stored in ``schema_migrations.checksum``. On startup a recorded version whose
fingerprint no longer matches the current definition makes the Host fail fast
(:class:`MigrationDriftError`) instead of silently serving a database that never
received the edited change. Rewriting or renaming an applied migration is
therefore forbidden — append a new, higher version instead.

Two deliberate gaps: the fingerprint covers the version's ``name`` and ``sql``, not
the ``apply`` callable (a Python function cannot be hashed stably across releases),
so put the meaning of an ``apply`` step in the migration name; and the baseline row
keeps an empty fingerprint because it tracks the base DDL, which changes every
release by design. An empty fingerprint is treated as unknown: a schema recorded by
a build without checksums still starts and upgrades its rows in place.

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

A downgrade *starts up*: versions recorded above the highest entry of this build
are skipped, never reverted, so an older binary can still open the database. That
is not a schema rollback. A migration that drops or renames a column makes the
older binary fail at runtime on the statements that still reference it (for
example the admission ``INSERT`` that wrote ``verifier_admissions.image``), and
nothing here detects or reverses that. Treat destructive migrations as one-way:
either keep the old column for one release or require a database restore to roll
back, and note it in the release.
"""

from __future__ import annotations

from dataclasses import dataclass
import hashlib
import time
from typing import Any, Callable

from .schema.metadata import DDL as _METADATA_DDL, MIGRATION_TABLE, SETTINGS_SQL

#: Version recorded when the base DDL is in place. Migrations start at 1.
BASELINE_VERSION = 0
BASELINE_NAME = "base-ddl"
#: The baseline follows the current base DDL, so it has no stable fingerprint.
BASELINE_CHECKSUM = ""

#: Idempotent DDL for the version table itself, taken from the bootstrap schema so
#: ``schema.SCHEMA`` stays the single description of every table this build creates.
MIGRATION_TABLE_SQL = _METADATA_DDL[0]

#: Idempotent in-place upgrade for a version table created before checksums existed.
MIGRATION_TABLE_UPGRADE_SQL = (
    f"ALTER TABLE IF EXISTS {MIGRATION_TABLE} "
    "ADD COLUMN IF NOT EXISTS checksum TEXT NOT NULL DEFAULT '';")

#: Column added by :data:`MIGRATION_TABLE_UPGRADE_SQL`.
CHECKSUM_COLUMN_DEFAULT = ""


class MigrationDriftError(RuntimeError):
    """An already applied migration was rewritten or renamed in this build."""


def checksum_for(name: str, sql: str) -> str:
    """Return the fingerprint recorded for one migration definition."""
    return hashlib.sha256((name + "\0" + sql).encode("utf-8")).hexdigest()


@dataclass(frozen=True)
class Migration:
    """One ordered schema change.

    ``version`` is the ordering key and must be a positive integer, strictly
    increasing across :data:`MIGRATIONS`. ``sql`` is executed as a script (``;``
    separated, no parameters — use ``apply`` when you need to bind values).
    ``apply`` is called with the connection after the ``sql`` script, so a single
    entry can both reshape tables and backfill data. ``name`` and ``sql`` are the
    identity of an applied migration: they are fingerprinted, so once a version has
    been released its ``name`` and ``sql`` must never change.
    """

    version: int
    name: str
    sql: str = ""
    apply: Callable[[Any], None] | None = None

    def checksum(self) -> str:
        """Return the fingerprint that :func:`apply_pending` records and verifies."""
        return checksum_for(self.name, self.sql or "")

    def run(self, conn) -> None:
        if self.sql.strip():
            conn.executescript(self.sql)
        if self.apply is not None:
            self.apply(conn)


#: Ordered list of migrations this build knows about.
#:
#: Every entry must be strictly idempotent against the current base DDL so a fresh
#: schema stays unchanged when replaying the migration list.
MIGRATIONS: tuple[Migration, ...] = (
    Migration(
        1,
        "verifier-hot-partial-indexes",
        sql="""
CREATE INDEX IF NOT EXISTS vjobs_queued_claim
    ON verification_jobs(backend,priority DESC,created_at,seq)
    WHERE status='QUEUED';
CREATE INDEX IF NOT EXISTS vjobs_queued_expires
    ON verification_jobs(expires_at)
    WHERE status='QUEUED' AND expires_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS certificate_jobs_queued_claim
    ON certificate_jobs(baseline_id,created_at,task_id)
    WHERE status='QUEUED';
CREATE INDEX IF NOT EXISTS certificate_jobs_claimed_lease
    ON certificate_jobs(lease_expires_at)
    WHERE status='CLAIMED';
CREATE INDEX IF NOT EXISTS module_build_jobs_queued_claim
    ON module_build_jobs(backend,created_at,seq)
    WHERE status='QUEUED';
CREATE INDEX IF NOT EXISTS module_build_jobs_claimed_lease
    ON module_build_jobs(lease_expires_at)
    WHERE status='CLAIMED';
""",
    ),
#: The admission contract reshaping: the verifier admission tiers became
#: basic/heavy (the image digest column went away with the image whitelist),
#: and admission moved to one-time Host-issued challenges.
    Migration(2, "verifier-admission-tiers", sql="""
        ALTER TABLE IF EXISTS verifier_admissions DROP CONSTRAINT IF EXISTS verifier_admissions_tier_check;
        UPDATE verifier_admissions SET tier='basic' WHERE tier='shared';
        UPDATE verifier_admissions SET tier='heavy' WHERE tier='advanced';
        ALTER TABLE IF EXISTS verifier_admissions DROP COLUMN IF EXISTS image;
        ALTER TABLE IF EXISTS verifier_admissions
            ADD CONSTRAINT verifier_admissions_tier_check CHECK (tier IN ('basic','heavy'));
    """),
    Migration(3, "verifier-admission-challenges", sql="""
        CREATE TABLE IF NOT EXISTS verifier_admission_challenges (
            challenge_id TEXT PRIMARY KEY, nonce TEXT NOT NULL, member_id TEXT NOT NULL,
            worker_id TEXT NOT NULL, baseline_id TEXT NOT NULL,
            tier TEXT NOT NULL CHECK(tier IN ('basic','heavy')), probe TEXT NOT NULL,
            expires_at DOUBLE PRECISION NOT NULL, consumed_at DOUBLE PRECISION
        );
        CREATE INDEX IF NOT EXISTS verifier_admission_challenge_expiry
            ON verifier_admission_challenges(expires_at);
    """),
    Migration(4, "runtime-settings", sql=SETTINGS_SQL),
    Migration(5, "exploration-attribution", sql="""
        ALTER TABLE exploration_events ADD COLUMN IF NOT EXISTS model_id TEXT NOT NULL DEFAULT 'unknown';
        ALTER TABLE exploration_events ADD COLUMN IF NOT EXISTS harness TEXT NOT NULL DEFAULT 'unknown';
        CREATE INDEX IF NOT EXISTS exploration_claim_attribution
            ON exploration_events(work_id,epoch) WHERE kind='claimed';
    """),
    Migration(6, "bootstrap-data-repair", sql="""
        INSERT INTO verifier_worker_owners(worker_id,member_id)
            SELECT worker_id,member_id FROM verifier_workers ON CONFLICT DO NOTHING;
        UPDATE replan_proposals SET status='SUPERSEDED'
            WHERE status='PENDING' AND EXISTS (
                SELECT 1 FROM nodes n WHERE n.node_id=replan_proposals.target_node_id
                AND (n.status='PRUNED' OR n.version!=replan_proposals.target_version)
            );
        INSERT INTO contribution_sessions(task_id,node_id,node_version,lease_epoch,
            agent_id,member_key,model_id,model_family,harness,harness_version,started_at,last_activity_at)
        SELECT n.task_id,n.node_id,n.version,n.lease_epoch,n.claimed_by,
            btrim(split_part(n.claimed_by, ':', 1)),COALESCE(n.model_id,'unknown'),
            COALESCE(NULLIF(n.model_family,''),'unknown'),COALESCE(NULLIF(n.harness,''),'unknown'),
            COALESCE(NULLIF(n.harness_version,''),'unknown'),
            LEAST(EXTRACT(EPOCH FROM clock_timestamp()),n.lease_expires_at),
            LEAST(EXTRACT(EPOCH FROM clock_timestamp()),n.lease_expires_at)
        FROM nodes n
        WHERE n.status='LEASED' AND n.claimed_by IS NOT NULL AND NOT EXISTS (
            SELECT 1 FROM contribution_sessions s WHERE s.node_id=n.node_id
              AND s.lease_epoch=n.lease_epoch AND s.outcome='ACTIVE'
        );
    """),
    Migration(7, "verifier-hardware", sql="""
        ALTER TABLE IF EXISTS verifier_workers ADD COLUMN IF NOT EXISTS hardware JSONB;
        ALTER TABLE IF EXISTS verifier_workers ADD COLUMN IF NOT EXISTS hardware_at DOUBLE PRECISION;
    """),
)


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
        if not isinstance(migration.sql, str):
            raise TypeError(
                f"migration {migration.version} ({migration.name!r}) sql must be a str, "
                f"got {type(migration.sql).__name__}")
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


def recorded_migrations(conn) -> dict[int, tuple[str, str]]:
    """Return ``{version: (name, checksum)}`` for this schema."""
    rows = conn.execute(
        f"SELECT version,name,checksum FROM {MIGRATION_TABLE} ORDER BY version").fetchall()
    return {int(row[0]): (str(row[1]), str(row[2] or CHECKSUM_COLUMN_DEFAULT)) for row in rows}


def current_version(conn) -> int:
    """Return the highest recorded version (``BASELINE_VERSION`` when untracked)."""
    versions = applied_versions(conn)
    return max(versions) if versions else BASELINE_VERSION


def _record(conn, version: int, name: str, checksum: str, stamp: float) -> None:
    conn.execute(
        f"INSERT INTO {MIGRATION_TABLE}(version,name,applied_at,checksum) VALUES(%s,%s,%s,%s) "
        "ON CONFLICT(version) DO NOTHING",
        (version, name, stamp, checksum))


def _verify_recorded(conn, migration: Migration, recorded: tuple[str, str]) -> None:
    """Refuse to continue when an applied version was rewritten or renamed."""
    name, stored = recorded
    current = migration.checksum()
    if not stored:
        # Recorded by a build without checksums: unknown, so adopt this fingerprint
        # without re-running anything.
        conn.execute(
            f"UPDATE {MIGRATION_TABLE} SET checksum=%s WHERE version=%s AND checksum=''",
            (current, migration.version))
        return
    if stored == current:
        return
    raise MigrationDriftError(
        f"schema_migrations version {migration.version} was applied as {name!r} "
        f"(checksum {stored}) but this build defines it as {migration.name!r} "
        f"(checksum {current}). An applied migration must never be edited or renamed: "
        f"the database already has the old change and would never receive the new one. "
        f"Restore version {migration.version} to its released definition and add a new "
        f"migration with a higher version instead.")


def apply_pending(conn, *, migrations=None, now=None) -> tuple[Migration, ...]:
    """Apply every migration this schema has not recorded yet.

    Returns the migrations applied by this call (empty when the schema is already
    up to date). The caller owns the transaction and its locks: nothing here
    commits, and a raising migration leaves the whole run rolled back.

    ``migrations`` defaults to :data:`MIGRATIONS` and is read at call time, which
    lets tests inject a temporary list.

    Raises :class:`MigrationDriftError` when a version recorded by an earlier run
    no longer matches this build's definition of that version.
    """
    ordered = validate_migrations(MIGRATIONS if migrations is None else migrations)
    stamp = time.time() if now is None else float(now)
    conn.executescript(MIGRATION_TABLE_SQL)
    # A version table created by a build without checksums gains the column before
    # the first read below, so an existing schema upgrades in place.
    conn.executescript(MIGRATION_TABLE_UPGRADE_SQL)
    recorded = recorded_migrations(conn)
    if BASELINE_VERSION not in recorded:
        # The base DDL of this build is in place by the time bootstrap calls us,
        # so recording the baseline is factual even for a pre-framework database.
        _record(conn, BASELINE_VERSION, BASELINE_NAME, BASELINE_CHECKSUM, stamp)
        recorded[BASELINE_VERSION] = (BASELINE_NAME, BASELINE_CHECKSUM)
    applied: list[Migration] = []
    for migration in ordered:
        known = recorded.get(migration.version)
        if known is not None:
            _verify_recorded(conn, migration, known)
            continue
        migration.run(conn)
        checksum = migration.checksum()
        _record(conn, migration.version, migration.name, checksum, stamp)
        recorded[migration.version] = (migration.name, checksum)
        applied.append(migration)
    return tuple(applied)
