"""Regression coverage for issue #18 operational safeguards."""

import time
from contextlib import closing

import pytest

from proofmesh.db import ProofMeshDB
from proofmesh.demo_task import MODULE
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier


def task(task_id):
    return dict(
        task_id=task_id,
        root_node_id=task_id + "Root",
        module_name=MODULE,
        frozen_statement="True",
    )


def record_worker(db, backend, heartbeat_at):
    with db.transaction() as conn:
        conn.execute(
            """INSERT INTO verifier_workers(worker_id,backend,last_heartbeat_at)
               VALUES(?,?,?)""",
            (backend + "-worker", backend, heartbeat_at),
        )


def record_host(db, backend="lean", stale_seconds=90):
    with db.transaction() as conn:
        conn.execute(
            """INSERT INTO verifier_host(singleton,mode,backend,worker_stale_seconds)
               VALUES(1,'remote',?,?)""",
            (backend, stale_seconds),
        )


def test_mock_create_task_rejects_an_active_lean_pool(tmp_path):
    with closing(ProofMeshDB(tmp_path / "active.db")) as db:
        record_host(db)
        record_worker(db, "lean", time.time())
        service = ProofMeshService(db, Verifier("mock"))

        with pytest.raises(ValueError, match="active verifier backend 'lean'"):
            service.create_task(**task("blocked"))

        assert service.list_tasks() == []


def test_stale_host_and_worker_records_do_not_block_offline_mock_creation(tmp_path):
    with closing(ProofMeshDB(tmp_path / "stale.db")) as db:
        record_host(db, stale_seconds=10)
        record_worker(db, "lean", time.time() - 11)
        service = ProofMeshService(db, Verifier("mock"))

        created = service.create_task(**task("offline"))

        assert created["task_id"] == "offline"
        assert created["backend"] == "mock"


def test_backend_guard_uses_worker_records_without_a_host_row(tmp_path):
    with closing(ProofMeshDB(tmp_path / "worker-only.db")) as db:
        record_worker(db, "lean", time.time())
        service = ProofMeshService(db, Verifier("mock"))

        with pytest.raises(ValueError, match="active verifier backend 'lean'"):
            service.create_task(**task("blocked"))
