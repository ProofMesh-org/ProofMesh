"""Canonical PostgreSQL 16 schema, migrations, triggers, and hot partial-index contract."""

from __future__ import annotations

import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import json
from pathlib import Path

import psycopg
import pytest

from proofmesh import migrations

EXPECTED_PARTIAL_INDEXES = {
    "vjobs_queued_claim": ("verification_jobs", "status = 'QUEUED'"),
    "vjobs_queued_expires": ("verification_jobs", "status = 'QUEUED'"),
    "certificate_jobs_queued_claim": ("certificate_jobs", "status = 'QUEUED'"),
    "certificate_jobs_claimed_lease": ("certificate_jobs", "status = 'CLAIMED'"),
    "module_build_jobs_queued_claim": ("module_build_jobs", "status = 'QUEUED'"),
    "module_build_jobs_claimed_lease": ("module_build_jobs", "status = 'CLAIMED'"),
}

EXPECTED_TRIGGERS = {
    "summary_on_insert",
    "summary_on_update",
    "clear_participant_budget",
    "release_verifier_slot",
}


def test_rust_startup_checks_the_canonical_migration_definitions():
    manifest = Path(__file__).resolve().parents[1] / "rust/crates/pm-data/src/schema_bundle.json"
    assert json.loads(manifest.read_text(encoding="utf-8"))["migrations"] == [
        {"version": item.version, "name": item.name, "sql": item.sql, "checksum": migrations.checksum_for(item.name, item.sql)}
        for item in migrations.MIGRATIONS
    ]


def test_schema_migrations_partial_indexes_and_drift_detection(pg_db):
    with pg_db.transaction(write=False) as conn:
        applied = migrations.applied_versions(conn)
        assert migrations.BASELINE_VERSION in applied
        assert 1 in applied
        indexes = {
            row[0]: (row[1], row[2])
            for row in conn.execute(
                "SELECT indexname, tablename, indexdef FROM pg_indexes WHERE schemaname = current_schema()"
            )
        }
        for name, (table, predicate) in EXPECTED_PARTIAL_INDEXES.items():
            assert name in indexes, f"missing partial index {name}"
            actual_table, indexdef = indexes[name]
            assert actual_table == table and "WHERE" in indexdef and predicate in indexdef

        triggers = {
            row[0]
            for row in conn.execute(
                "SELECT tgname FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid "
                "JOIN pg_namespace n ON n.oid = c.relnamespace "
                "WHERE n.nspname = current_schema() AND NOT t.tgisinternal"
            )
        }
        assert EXPECTED_TRIGGERS <= triggers

    # Re-applying missing migration 1 restores the partial indexes idempotently.
    with pg_db.transaction() as conn:
        for name in EXPECTED_PARTIAL_INDEXES:
            conn.execute(f"DROP INDEX IF EXISTS {name}")
        conn.execute(f"DELETE FROM {migrations.MIGRATION_TABLE} WHERE version = 1")

    from proofmesh.db import ProofMeshDB

    with closing(ProofMeshDB(pg_db.dsn, schema=pg_db.schema)) as reopened:
        with reopened.transaction(write=False) as conn:
            assert 1 in migrations.applied_versions(conn)
            present = {row[0] for row in conn.execute("SELECT indexname FROM pg_indexes WHERE schemaname = current_schema()")}
            assert set(EXPECTED_PARTIAL_INDEXES) <= present

    # Tampering with a recorded checksum must fail fast on startup.
    with pg_db.transaction() as conn:
        conn.execute(f"UPDATE {migrations.MIGRATION_TABLE} SET checksum = 'corrupted' WHERE version = 1")
    with pytest.raises(migrations.MigrationDriftError):
        ProofMeshDB(pg_db.dsn, schema=pg_db.schema)


@pytest.mark.parametrize("failure_first", [False, True], ids=["node-first", "failure-first"])
def test_concurrent_summary_changes_advance_cursor(pg_db, failure_first):
    summary = "SELECT change_id FROM node_summary_changes WHERE node_id='n' AND task_id='t'"
    node = "UPDATE nodes SET version=version+1 WHERE node_id='n'"
    failure = """INSERT INTO negative_cache(node_id, version, failure_class, strategy_fingerprint,
        tried_approach, lean_error_digest, verifiable_fact, recommended_action, model_family,
        compiler_fact, compiler_digest) VALUES ('n',1,'LOCAL_STUCK','','','','','','','','')"""
    with pg_db.transaction() as conn:
        conn.execute("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend) "
                     "VALUES ('t','M','True','[]','lean')")
        conn.execute("INSERT INTO nodes(node_id,task_id,statement,imports) VALUES ('n','t','True','[]')")
        initial = conn.execute(summary).fetchone()[0]

    # Independent writers use the runtime schema without the Python wrapper's advisory lock.
    options = f"-c search_path={pg_db.schema} -c statement_timeout=10000"
    with (
        psycopg.connect(pg_db.dsn, options=options) as first,
        psycopg.connect(pg_db.dsn, options=options, autocommit=True) as second,
    ):
        first_sql, second_sql = (failure, node) if failure_first else (node, failure)
        first.execute(first_sql)
        intermediate = first.execute(summary).fetchone()[0]
        assert intermediate > initial
        with ThreadPoolExecutor(max_workers=1) as executor:
            second_pid = second.info.backend_pid
            pending = executor.submit(second.execute, second_sql)
            try:
                deadline = time.monotonic() + 5
                while not first.execute("SELECT pg_backend_pid() = ANY(pg_blocking_pids(%s))",
                                        (second_pid,)).fetchone()[0]:
                    assert time.monotonic() < deadline, "second writer never waited for first writer"
                    time.sleep(0.01)
            finally:
                first.commit()
            pending.result()
        [(latest,)] = first.execute(summary).fetchall()
        assert latest > intermediate
        assert first.execute("SELECT version FROM nodes WHERE node_id='n'").fetchone() == (2,)
        assert first.execute("SELECT count(*) FROM negative_cache WHERE node_id='n'").fetchone() == (1,)


def test_db_reclaim_runs_cleanly_without_legacy_host(pg_db):
    assert pg_db.reclaim_expired_leases() == 0


# --- the migration 4/5 upgrade path (issue #286) ---------------------------
#
# The two tests below cover a database that a build which only knew migrations 1-3
# left behind.  A fresh schema cannot cover this: the base DDL always describes the
# *current* shape (``migrations.py``), so ``runtime_settings`` and the attribution
# columns exist there without migrations 4 and 5 ever running.  The upgrade path is
# therefore the only place those migrations are load-bearing, and it is the only
# place a rewritten or non-re-runnable migration 4/5 can hide from CI.

SETTINGS_VERSION_CHECK = "CHECK ((version > 0))"


def columns(conn, table):
    """Column names of one table in this schema, in DDL order."""
    return [row[0] for row in conn.execute(
        "SELECT column_name FROM information_schema.columns "
        "WHERE table_schema = current_schema() AND table_name = %s ORDER BY ordinal_position",
        (table,))]


def exists(conn, name):
    """Look the object up in this schema only: an unqualified lookup follows search_path."""
    return conn.execute(
        "SELECT to_regclass(current_schema() || '.' || %s)", (name,)).fetchone()[0] is not None


def recorded_through_version_three(db):
    """Turn a migrated schema into the shape a build that only knew migrations 1-3 left.

    Because the base DDL is always the current shape, recreating the old database
    means removing exactly what migrations 4 and 5 add plus their version rows: that
    is what an older binary's last start left behind before this build upgrades it.
    """
    with db.transaction() as conn:
        conn.execute("DROP TABLE runtime_settings")
        conn.execute("ALTER TABLE verifier_workers DROP COLUMN hardware, DROP COLUMN hardware_at")
        conn.execute("ALTER TABLE exploration_events DROP COLUMN model_id, DROP COLUMN harness")
        conn.execute("DROP INDEX exploration_claim_attribution")
        conn.execute(f"DELETE FROM {migrations.MIGRATION_TABLE} WHERE version > 3")
        assert migrations.applied_versions(conn) == (0, 1, 2, 3)


def test_upgrade_from_migration_three_applies_all_pending_versions(pg_db):
    """A database recorded through migration 3 reaches the current version in one start, objects included."""
    recorded_through_version_three(pg_db)
    with pg_db.transaction() as conn:
        applied = migrations.apply_pending(conn)
        assert [(migration.version, migration.name) for migration in applied] == [
            (4, "runtime-settings"),
            (5, "exploration-attribution"),
            (6, "bootstrap-data-repair"),
            (7, "verifier-hardware"),
        ]
        assert migrations.applied_versions(conn) == (0, 1, 2, 3, 4, 5, 6, 7)

        assert {"hardware", "hardware_at"} <= set(columns(conn, "verifier_workers"))

        # Migration 4 creates runtime_settings (proofmesh/schema/metadata.py SETTINGS_SQL).
        assert exists(conn, "runtime_settings")
        assert columns(conn, "runtime_settings") == ["name", "value", "version"]
        constraints = {
            name: definition for name, definition in conn.execute(
                "SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint "
                "WHERE conrelid = (current_schema() || '.runtime_settings')::regclass")}
        assert constraints["runtime_settings_pkey"] == "PRIMARY KEY (name)"
        assert constraints["runtime_settings_version_check"] == SETTINGS_VERSION_CHECK

        # Migration 5 adds the attribution columns and the claimed-work index.
        attribution = {
            row[0]: (row[1], row[2], row[3]) for row in conn.execute(
                "SELECT column_name, data_type, is_nullable, column_default "
                "FROM information_schema.columns WHERE table_schema = current_schema() "
                "AND table_name = 'exploration_events' "
                "AND column_name IN ('model_id', 'harness')")}
        assert attribution == {
            "model_id": ("text", "NO", "'unknown'::text"),
            "harness": ("text", "NO", "'unknown'::text"),
        }
        indexdef = conn.execute(
            "SELECT indexdef FROM pg_indexes WHERE schemaname = current_schema() "
            "AND indexname = 'exploration_claim_attribution'").fetchone()
        assert indexdef is not None, "migration 5 did not recreate its partial index"
        assert "USING btree (work_id, epoch)" in indexdef[0]
        assert "WHERE (kind = 'claimed'::text)" in indexdef[0]


def test_upgrade_replay_is_idempotent_and_enforces_the_settings_version(pg_db):
    """Restarting after the upgrade re-applies nothing, records nothing twice, and the
    CHECK(version>0) that migration 4 brings bites on the old database too."""
    recorded_through_version_three(pg_db)
    with pg_db.transaction() as conn:
        applied = migrations.apply_pending(conn)
        assert [migration.version for migration in applied] == [4, 5, 6, 7]
        # Replay: apply_pending returns only what it applied, so the second start is a
        # no-op and every version stays recorded exactly once.
        assert migrations.apply_pending(conn) == ()
        records = [tuple(row) for row in conn.execute(
            f"SELECT version, count(*) FROM {migrations.MIGRATION_TABLE} "
            "GROUP BY version ORDER BY version")]
        assert records == [(version, 1) for version in (0, 1, 2, 3, 4, 5, 6, 7)]
        # migrations.py requires every migration to be re-runnable against the current
        # shape: replaying 4/5 by hand must not drop the table or clobber its rows.
        conn.execute(
            "INSERT INTO runtime_settings(name, value, version) VALUES('policy', '{}', 3)")
        for migration in applied:
            migration.run(conn)
        assert conn.execute(
            "SELECT version FROM runtime_settings WHERE name = 'policy'").fetchone()[0] == 3
    with pytest.raises(psycopg.errors.CheckViolation):
        with pg_db.transaction() as conn:
            conn.execute(
                "INSERT INTO runtime_settings(name, value, version) VALUES('zero', '{}', 0)")
    with pg_db.transaction() as conn:
        conn.execute(
            "INSERT INTO runtime_settings(name, value, version) VALUES('one', '{}', 1)")
        assert conn.execute("SELECT count(*) FROM runtime_settings").fetchone()[0] == 2
