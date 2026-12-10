"""PostgreSQL 16 partial-index contract and EXPLAIN verification for #347."""

from __future__ import annotations

from contextlib import closing
import json

from proofmesh import migrations
from proofmesh.db import ProofMeshDB

EXPECTED_PARTIAL_INDEXES = {
    "vjobs_queued_claim": ("verification_jobs", "status = 'QUEUED'"),
    "vjobs_queued_expires": ("verification_jobs", "status = 'QUEUED'"),
    "certificate_jobs_queued_claim": ("certificate_jobs", "status = 'QUEUED'"),
    "certificate_jobs_claimed_lease": ("certificate_jobs", "status = 'CLAIMED'"),
    "module_build_jobs_queued_claim": ("module_build_jobs", "status = 'QUEUED'"),
    "module_build_jobs_claimed_lease": ("module_build_jobs", "status = 'CLAIMED'"),
}


def _collect_index_names(plan_node: dict) -> set[str]:
    names: set[str] = set()
    index_name = plan_node.get("Index Name")
    if isinstance(index_name, str):
        names.add(index_name)
    for child in plan_node.get("Plans") or ():
        if isinstance(child, dict):
            names.update(_collect_index_names(child))
    return names


def _explain_indexes(conn, sql: str, params: tuple = ()) -> set[str]:
    raw = conn.execute(f"EXPLAIN (FORMAT JSON) {sql}", params).fetchone()[0]
    parsed = json.loads(raw) if isinstance(raw, str) else raw
    return _collect_index_names(parsed[0]["Plan"])


def test_partial_indexes_exist_and_upgrade_existing_schema(tmp_path):
    """Fresh schemas and pre-migration schemas converge to the exact 6 partial indexes."""
    path = tmp_path / "hot_indexes.db"
    with closing(ProofMeshDB(path)) as db:
        with db.transaction(write=False) as conn:
            rows = {
                row[0]: (row[1], row[2])
                for row in conn.execute(
                    "SELECT indexname, tablename, indexdef FROM pg_indexes "
                    "WHERE schemaname = current_schema()"
                )
            }
            for name, (table, predicate_fragment) in EXPECTED_PARTIAL_INDEXES.items():
                assert name in rows, f"missing partial index {name}"
                actual_table, indexdef = rows[name]
                assert actual_table == table
                assert "WHERE" in indexdef and predicate_fragment in indexdef

        # Simulate an older schema upgraded from baseline (0) without migration 1.
        with db.transaction() as conn:
            for name in EXPECTED_PARTIAL_INDEXES:
                conn.execute(f"DROP INDEX IF EXISTS {name}")
            conn.execute(f"DELETE FROM {migrations.MIGRATION_TABLE} WHERE version = 1")

    with closing(ProofMeshDB(path)) as db:
        with db.transaction(write=False) as conn:
            assert 1 in migrations.applied_versions(conn)
            present = {
                row[0]
                for row in conn.execute(
                    "SELECT indexname FROM pg_indexes WHERE schemaname = current_schema()"
                )
            }
            assert set(EXPECTED_PARTIAL_INDEXES).issubset(present)


def test_explain_hits_verifier_hot_partial_indexes(tmp_path):
    """PG 16 planner selects our partial indexes for SKIP LOCKED claim and reclaim queries."""
    path = tmp_path / "explain_hot_indexes.db"
    now = 1_700_000_000.0
    with closing(ProofMeshDB(path)) as db:
        with db.transaction() as conn:
            # Seed historical completed rows so partial QUEUED/CLAIMED indexes clearly beat seqscans.
            for idx in range(400):
                task_id = f"task_done_{idx}"
                conn.execute(
                    "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend) "
                    "VALUES (%s, %s, 'True', '[]', 'lean')",
                    (task_id, f"Bench.Done{idx}"),
                )
                conn.execute(
                    "INSERT INTO verification_jobs("
                    "job_id, kind, backend, status, source, created_at, priority, expires_at) "
                    "VALUES (%s, 'L1', 'lean', 'DONE', '', %s, %s, NULL)",
                    (f"vj_done_{idx}", now - 1000.0 + idx, idx % 5),
                )
                conn.execute(
                    "INSERT INTO certificate_jobs("
                    "task_id, merge_version, source_sha256, baseline_id, baseline_json, status, created_at) "
                    "VALUES (%s, 1, 'abc', 'base-1', '{}', 'READY', %s)",
                    (task_id, now - 1000.0 + idx),
                )
                conn.execute(
                    "INSERT INTO module_build_jobs("
                    "build_key, module, backend, status, baseline_id, created_at, updated_at) "
                    "VALUES (%s, %s, 'lean', 'DONE', 'base-1', %s, %s)",
                    (f"mb_done_{idx}", f"Mod.Done{idx}", now - 1000.0 + idx, now),
                )

            # Seed a small active working set of QUEUED & CLAIMED rows.
            for idx in range(4):
                task_id = f"task_live_{idx}"
                conn.execute(
                    "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend) "
                    "VALUES (%s, %s, 'True', '[]', 'lean')",
                    (task_id, f"Bench.Live{idx}"),
                )
                conn.execute(
                    "INSERT INTO verification_jobs("
                    "job_id, kind, backend, status, source, created_at, priority, expires_at) "
                    "VALUES (%s, 'L1', 'lean', 'QUEUED', 'trivial', %s, %s, %s)",
                    (f"vj_q_{idx}", now + idx, idx, now + 60.0 + idx),
                )
                conn.execute(
                    "INSERT INTO certificate_jobs("
                    "task_id, merge_version, source_sha256, baseline_id, baseline_json, status, created_at) "
                    "VALUES (%s, 1, 'def', 'base-1', '{}', 'QUEUED', %s)",
                    (task_id, now + idx),
                )
                conn.execute(
                    "INSERT INTO module_build_jobs("
                    "build_key, module, backend, status, baseline_id, created_at, updated_at) "
                    "VALUES (%s, %s, 'lean', 'QUEUED', 'base-1', %s, %s)",
                    (f"mb_q_{idx}", f"Mod.Live{idx}", now + idx, now),
                )

            for idx in range(2):
                task_id = f"task_claimed_{idx}"
                conn.execute(
                    "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend) "
                    "VALUES (%s, %s, 'True', '[]', 'lean')",
                    (task_id, f"Bench.Claimed{idx}"),
                )
                conn.execute(
                    "INSERT INTO certificate_jobs("
                    "task_id, merge_version, source_sha256, baseline_id, baseline_json, "
                    "status, created_at, worker_id, lease_expires_at) "
                    "VALUES (%s, 1, 'ghi', 'base-1', '{}', 'CLAIMED', %s, 'w1', %s)",
                    (task_id, now, now - 10.0 - idx),
                )
                conn.execute(
                    "INSERT INTO module_build_jobs("
                    "build_key, module, backend, status, baseline_id, worker_id, "
                    "lease_expires_at, created_at, updated_at) "
                    "VALUES (%s, %s, 'lean', 'CLAIMED', 'base-1', 'w1', %s, %s, %s)",
                    (f"mb_c_{idx}", f"Mod.Claimed{idx}", now - 10.0 - idx, now, now),
                )

            conn.execute("ANALYZE verification_jobs")
            conn.execute("ANALYZE certificate_jobs")
            conn.execute("ANALYZE module_build_jobs")

        with db.transaction(write=False) as conn:
            vj_claim_indexes = _explain_indexes(
                conn,
                "SELECT job_id FROM verification_jobs "
                "WHERE status = 'QUEUED' AND backend = %s "
                "ORDER BY priority DESC, created_at ASC, seq ASC "
                "FOR UPDATE SKIP LOCKED LIMIT 1",
                ("lean",),
            )
            assert "vjobs_queued_claim" in vj_claim_indexes, vj_claim_indexes

            vj_exp_indexes = _explain_indexes(
                conn,
                "SELECT job_id FROM verification_jobs "
                "WHERE status = 'QUEUED' AND expires_at IS NOT NULL AND expires_at <= %s",
                (now + 100.0,),
            )
            assert "vjobs_queued_expires" in vj_exp_indexes, vj_exp_indexes

            cert_claim_indexes = _explain_indexes(
                conn,
                "SELECT task_id FROM certificate_jobs "
                "WHERE status = 'QUEUED' AND baseline_id = %s "
                "ORDER BY created_at ASC, task_id ASC "
                "FOR UPDATE SKIP LOCKED LIMIT 1",
                ("base-1",),
            )
            assert "certificate_jobs_queued_claim" in cert_claim_indexes, cert_claim_indexes

            cert_reclaim_indexes = _explain_indexes(
                conn,
                "SELECT task_id FROM certificate_jobs "
                "WHERE status = 'CLAIMED' AND lease_expires_at <= %s",
                (now,),
            )
            assert "certificate_jobs_claimed_lease" in cert_reclaim_indexes, cert_reclaim_indexes

            mb_claim_indexes = _explain_indexes(
                conn,
                "SELECT build_key FROM module_build_jobs "
                "WHERE status = 'QUEUED' AND backend = %s "
                "ORDER BY created_at ASC, seq ASC "
                "FOR UPDATE SKIP LOCKED LIMIT 1",
                ("lean",),
            )
            assert "module_build_jobs_queued_claim" in mb_claim_indexes, mb_claim_indexes

            mb_reclaim_indexes = _explain_indexes(
                conn,
                "SELECT build_key FROM module_build_jobs "
                "WHERE status = 'CLAIMED' AND lease_expires_at <= %s",
                (now,),
            )
            assert "module_build_jobs_claimed_lease" in mb_reclaim_indexes, mb_reclaim_indexes
