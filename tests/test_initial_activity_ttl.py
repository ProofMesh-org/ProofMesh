"""An untouched claim expires early even if the agent only renews its lease."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import closing

import pytest

from proofmesh.db import ProofMeshDB
from proofmesh.demo_task import MODULE
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier


def setup_board(path):
    db = ProofMeshDB(path, lease_ttl=100, initial_activity_ttl=10)
    service = ProofMeshService(db, Verifier("mock"))
    service.create_task(MODULE, "True", task_id="toy", root_node_id="root")
    return db, service


def test_renewal_does_not_prevent_early_reclaim_across_wal_connections(tmp_path, monkeypatch):
    clock = [1000.0]
    monkeypatch.setattr("proofmesh.db.time.time", lambda: clock[0])
    path = tmp_path / "board.db"
    db, service = setup_board(path)
    with closing(db), closing(ProofMeshDB(path, lease_ttl=100, initial_activity_ttl=10)) as other:
        claim = service.claim_node("root", "first")
        clock[0] += 5
        assert service.renew_lease("root", "first")["lease_expires_at"] > clock[0] + 10
        clock[0] += 5
        with pytest.raises(ValueError, match="active lease"):
            service.renew_lease("root", "first")  # A late heartbeat cannot rescue an idle claim.
        with ThreadPoolExecutor(max_workers=2) as pool:
            assert sorted(pool.map(lambda board: board.reclaim_expired_leases(clock[0]), (db, other))) == [0, 1]
        session = db.conn.execute("SELECT outcome,first_substantive_at FROM contribution_sessions").fetchone()
        assert tuple(session) == ("INACTIVE_EXPIRED", None)
        with pytest.raises(ValueError, match="active lease"):
            service.renew_lease("root", "first")
        assert service.claim_node("root", "second")["lease_epoch"] == claim["lease_epoch"] + 1


def test_checkpoint_counts_as_substantive_activity(tmp_path, monkeypatch):
    clock = [1000.0]
    monkeypatch.setattr("proofmesh.db.time.time", lambda: clock[0])
    db, service = setup_board(tmp_path / "checkpoint.db")
    with closing(db):
        service.claim_node("root", "first")
        clock[0] += 5
        service.save_checkpoint("root", "first", note="proof sketch")
        clock[0] += 6
        assert db.reclaim_expired_leases(clock[0]) == 0
        session = db.conn.execute("SELECT first_substantive_at,outcome FROM contribution_sessions").fetchone()
        assert tuple(session) == (1005.0, "ACTIVE")


def test_compile_started_before_deadline_survives_initial_window(tmp_path, monkeypatch):
    clock = [1000.0]
    monkeypatch.setattr("proofmesh.db.time.time", lambda: clock[0])
    db, service = setup_board(tmp_path / "compile.db")
    with closing(db):
        service.claim_node("root", "first")
        clock[0] += 5
        verify = service.verifier.verify

        def slow_verify(*args, **kwargs):
            clock[0] += 7
            assert db.reclaim_expired_leases(clock[0]) == 0
            return verify(*args, **kwargs)

        monkeypatch.setattr(service.verifier, "verify", slow_verify)
        assert service.verify_draft("root", "first", "by trivial")["ok"]
        session = db.conn.execute("SELECT first_substantive_at,outcome FROM contribution_sessions").fetchone()
        assert tuple(session) == (1005.0, "ACTIVE")


@pytest.mark.parametrize("value", [0, -1, "none", True])
def test_initial_activity_ttl_rejects_invalid_values(tmp_path, value):
    with pytest.raises(ValueError, match="initial_activity_ttl"):
        ProofMeshDB(tmp_path / "invalid.db", initial_activity_ttl=value)
