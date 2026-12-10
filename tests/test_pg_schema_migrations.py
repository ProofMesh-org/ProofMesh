"""Canonical PostgreSQL 16 schema, migrations, triggers, and hot partial-index contract."""

from __future__ import annotations

from contextlib import closing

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


def test_db_reclaim_runs_cleanly_without_legacy_host(pg_db):
    assert pg_db.reclaim_expired_leases() == 0
