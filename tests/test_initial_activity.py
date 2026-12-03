import threading
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing

import pytest

from proofmesh.db import ProofMeshDB
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier


@pytest.fixture
def board(tmp_path, monkeypatch):
    path = tmp_path / "lease.db"
    with closing(ProofMeshDB(path, lease_ttl=120, initial_activity_ttl=10)) as db:
        svc = ProofMeshService(db, Verifier("mock"))
        svc.create_task("Conjectures.Demo.Lease", "True", task_id="toy", root_node_id="root")
        with closing(ProofMeshDB(path)) as observer:
            yield svc, observer


def outcomes(db):
    return [r[0] for r in db.conn.execute("SELECT outcome FROM contribution_sessions ORDER BY session_id")]


@pytest.mark.parametrize("activity", ["idle", "renew", "empty", "invalid"])
def test_initial_deadline_is_binding_before_sweep(board, monkeypatch, activity):
    service, db = board
    now = 1000
    monkeypatch.setattr("time.time", lambda: now)
    assert service.claim_node("root", "member")["lease_expires_at"] == 1010
    now = 1009
    if activity == "renew":
        assert service.renew_lease("root", "member")["lease_expires_at"] == 1010
    elif activity == "empty":
        service.save_checkpoint("root", "member", note=" ")
    elif activity == "invalid":
        with pytest.raises(ValueError):
            service.submit_refinement("root", "member", [], "by trivial")
    assert db.reclaim_expired_leases() == 0
    now = 1010
    with pytest.raises(ValueError, match="active lease required"):
        service.save_checkpoint("root", "member", note="late")
    assert db.reclaim_expired_leases() == 1
    assert outcomes(db) == ["EXPIRED_INITIAL_INACTIVITY"]
    assert service.claim_node("root", "member")["lease_epoch"] == 2


def test_checkpoint_and_replay_across_epochs(board, monkeypatch):
    service, db = board
    now = 1000
    monkeypatch.setattr("time.time", lambda: now)
    service.claim_node("root", "member")
    now += 9
    service.save_checkpoint("root", "member", note="use induction")
    now += 1
    assert db.reclaim_expired_leases() == 0
    assert service.renew_lease("root", "member")["lease_expires_at"] == now + 120
    now += 120
    assert db.reclaim_expired_leases() == 1
    assert service.claim_node("root", "member")["draft_checkpoint"]
    request = dict(note="handoff", release=True, lease_epoch=2, submission_id="handoff")
    response = service.save_checkpoint("root", "member", **request)
    assert service.claim_node("root", "member")["lease_epoch"] == 3
    assert service.save_checkpoint("root", "member", **request) == response
    now += 10
    assert db.reclaim_expired_leases() == 1
    assert outcomes(db) == ["EXPIRED", "CHECKPOINT", "EXPIRED_INITIAL_INACTIVITY"]


def test_earlier_budget_or_rolling_deadline(board, monkeypatch):
    service, db = board
    now = 1000
    monkeypatch.setattr("time.time", lambda: now)
    service.db.initial_activity_ttl = 300
    for limits, duration in [({"available_minutes": 1}, 60), ({}, 120)]:
        assert service.claim_node("root", "member", **limits)["lease_expires_at"] == now + duration
        now += duration
        assert db.reclaim_expired_leases() == 1
    assert outcomes(db) == ["EXPIRED", "EXPIRED"]


@pytest.mark.parametrize("expire_during_compile", [False, True])
def test_wal_compile_crosses_initial_deadline(board, monkeypatch, expire_during_compile):
    service, db = board
    assert db.conn.execute("PRAGMA journal_mode").fetchone()[0] == "wal"
    now = 1000
    monkeypatch.setattr("time.time", lambda: now)
    service.claim_node("root", "member")
    started, finish = threading.Event(), threading.Event()
    verify = service.verifier.verify

    def paused_verify(*args, **kwargs):
        started.set()
        assert finish.wait(5)
        return verify(*args, **kwargs)

    monkeypatch.setattr(service.verifier, "verify", paused_verify)
    now += 9
    with ThreadPoolExecutor() as pool:
        result = pool.submit(service.verify_draft, "root", "member", "by fail")
        try:
            assert started.wait(5)
            now += 1
            assert db.reclaim_expired_leases() == 0
            if expire_during_compile:
                now += 120
                assert db.reclaim_expired_leases() == 1
                assert service.claim_node("root", "member")["lease_epoch"] == 2
        finally:
            finish.set()
        if expire_during_compile:
            with pytest.raises(ValueError, match="active lease required"):
                result.result()
            assert outcomes(db) == ["EXPIRED", "ACTIVE"]
            assert db.conn.execute("SELECT count(*) FROM verifications").fetchone()[0] == 0
        else:
            assert not result.result()["ok"]
            assert outcomes(db) == ["ACTIVE"]
            assert db.conn.execute("SELECT verify_calls FROM contribution_sessions").fetchone()[0] == 1


def test_wal_reaper_wins_before_first_checkpoint(board, monkeypatch):
    service, db = board
    now = 1000
    monkeypatch.setattr("time.time", lambda: now)
    service.claim_node("root", "member")
    reaping, saving = threading.Event(), threading.Event()

    def trace_reaper(statement):
        if "SELECT node_id, lease_epoch" in statement:
            reaping.set()
            saving.wait(5)

    def trace_save(statement):
        if statement == "BEGIN IMMEDIATE":
            saving.set()

    db.conn.set_trace_callback(trace_reaper)
    service.db.conn.set_trace_callback(trace_save)
    now += 10
    with ThreadPoolExecutor() as pool:
        sweep = pool.submit(db.reclaim_expired_leases)
        assert reaping.wait(5)
        save = pool.submit(service.save_checkpoint, "root", "member", note="in progress")
        assert saving.wait(5)
        assert sweep.result() == 1
        with pytest.raises(ValueError, match="active lease required"):
            save.result()
    assert outcomes(db) == ["EXPIRED_INITIAL_INACTIVITY"]
    assert db.conn.execute("SELECT status, draft_checkpoint FROM nodes").fetchone()[:] == ("OPEN", None)


def test_serve_lease_settings_override_environment(tmp_path, monkeypatch):
    from proofmesh import cli, server

    monkeypatch.setenv("PROOFMESH_INITIAL_ACTIVITY_TTL", "12")
    monkeypatch.setenv("PROOFMESH_MAX_ACTIVE_LEASES_PER_MEMBER", "3")
    observed = []

    def inspect(host):
        observed.append((host.service.db.initial_activity_ttl, host.service.max_active_leases_per_member))

    monkeypatch.setattr(server.ProofMeshHTTPServer, "serve_forever", inspect)
    args = ["serve", "--port", "0", "--verifier-backend", "mock", "--db", str(tmp_path / "settings.db")]
    cli.main(args)
    cli.main([*args, "--initial-activity-ttl", "15", "--max-active-leases-per-member", "2"])
    assert observed == [(12, 3), (15, 2)]
