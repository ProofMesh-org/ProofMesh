import os
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from contextvars import copy_context
from dataclasses import asdict

import pytest

from proofmesh import verifier as verifier_module

from proofmesh.db import ProofMeshDB
from proofmesh.service import ProofMeshService, authenticated_as
from proofmesh.verifier import VerificationCancelled, VerifyResult, Verifier, compile_lease, run_compiler
from proofmesh.verifier_pool import JobAdmissionRejected, RemoteVerifier
from proofmesh.worker import VerifierWorker
from test_v02_ops import team_server


SIGNATURE = "theorem proofMeshCheck : True"
SOURCE = SIGNATURE + " := by trivial\n"


@pytest.fixture
def db(tmp_path):
    with closing(ProofMeshDB(tmp_path / "board.db")) as board:
        yield board


def insert_jobs(db, count):
    with db.transaction() as conn:
        conn.executemany(
            """INSERT INTO verification_jobs(job_id,kind,backend,source,expected_signature,created_at)
               VALUES(?,'L1','mock',?,?,?)""",
            ((str(index), SOURCE, SIGNATURE, time.time()) for index in range(count)),
        )


def test_claim_retry_reuses_the_claimed_job(db):
    pool = RemoteVerifier(db, "mock")
    pool.record_heartbeat("worker", trusted=True, backend="mock")
    insert_jobs(db, 2)

    first = pool.claim_job("worker", trusted=True, backend="mock", claim_id="request-1")["job"]
    retry = pool.claim_job("worker", trusted=True, backend="mock", claim_id="request-1")["job"]
    pool.record_heartbeat("worker", trusted=True, backend="mock", max_concurrency=2)
    second = pool.claim_job("worker", trusted=True, backend="mock", claim_id="request-2")["job"]

    assert retry["job_id"] == first["job_id"]
    assert retry["lease_epoch"] == first["lease_epoch"]
    assert first["attempts"] == retry["attempts"] == 1
    assert second["job_id"] != first["job_id"]


def test_worker_recovers_lost_claim_and_completion_responses(db, monkeypatch):
    pool = RemoteVerifier(db, "mock", job_lease_ttl=1)
    insert_jobs(db, 2)
    with team_server(ProofMeshService(db, pool)) as base:
        worker = VerifierWorker(base, worker_id="worker", backend="mock")
        worker._heartbeat()
        post = worker._post
        dropped = set()

        def drop_once(path, *args, **kwargs):
            reply = post(path, *args, **kwargs)
            if path.endswith(("/claim", "/complete")) and path not in dropped:
                dropped.add(path)
                raise ConnectionResetError("response lost")
            return reply

        monkeypatch.setattr(worker, "_post", drop_once)
        with pytest.raises(ConnectionResetError):
            worker.run_once()
        assert worker.run_once()
    with db.transaction(write=False) as conn:
        assert [tuple(row) for row in conn.execute("SELECT status,attempts FROM verification_jobs ORDER BY job_id")] == [
            ("DONE", 1), ("QUEUED", 0)]
        assert conn.execute("SELECT jobs_completed FROM verifier_workers").fetchone()[0] == 1


def test_expired_worker_job_is_cancelled_before_the_slot_claims_again(db, monkeypatch):
    pool = RemoteVerifier(db, "mock", job_lease_ttl=1)
    service = ProofMeshService(db, pool)
    insert_jobs(db, 2)
    calls = []
    started = threading.Event()

    def execute(job):
        calls.append(job["job_id"])
        if len(calls) == 1:
            with tempfile.TemporaryFile() as output:
                run_compiler([sys.executable, "-c", "import time; time.sleep(8)"], output=output,
                             cwd=None, timeout=8, local=False, on_invoke=lambda _: started.set())
        # B spans a full one-second lease, requiring at least one renewal.
        time.sleep(1.15)
        return Verifier("mock").verify(job["source"], job["expected_signature"])

    with team_server(service) as base:
        worker = VerifierWorker(base, worker_id="worker", backend="mock", heartbeat_interval=0.05)
        worker._heartbeat()
        monkeypatch.setattr(worker, "_execute", execute)
        with ThreadPoolExecutor(1) as clients:
            first = clients.submit(worker.run_once)
            assert started.wait(2)
            with db.transaction() as conn:
                conn.execute("UPDATE verification_jobs SET status='EXPIRED' WHERE job_id=?", (calls[0],))
            assert first.result(timeout=4) is False
        assert worker.run_once() is True
        assert calls == ["0", "1"]


@pytest.mark.skipif(os.name == "nt", reason="the cancellation assertion uses POSIX process groups")
def test_compiler_cancellation_terminates_the_process_group(tmp_path):
    cancelled = threading.Event()
    with tempfile.TemporaryFile() as output, compile_lease(cancelled), pytest.raises(VerificationCancelled):
        run_compiler(
            [sys.executable, "-c", "import time; time.sleep(30)"],
            output=output,
            cwd=tmp_path,
            timeout=30,
            local=False,
            on_invoke=lambda _: cancelled.set(),
        )


def test_worker_compiler_uses_remaining_host_budget(db, tmp_path):
    pool = RemoteVerifier(db, "mock")
    pool.record_heartbeat("worker", trusted=True, backend="mock")
    insert_jobs(db, 1)
    with db.transaction() as conn:
        conn.execute("UPDATE verification_jobs SET expires_at=?", (time.time() + 60.25,))
    job = pool.claim_job("worker", trusted=True, backend="mock")["job"]
    assert 0 <= job["remaining_seconds"] <= 0.25
    with compile_lease(threading.Event(), job["remaining_seconds"]), tempfile.TemporaryFile() as output:
        with pytest.raises(subprocess.TimeoutExpired):
            run_compiler([sys.executable, "-c", "import time; time.sleep(3)"], output=output,
                         cwd=tmp_path, local=False, timeout=10)


def test_admission_rejection_refunds_only_the_reserved_draft_attempt(db):
    pool = RemoteVerifier(db, "mock", max_in_flight_jobs_per_member=1, l1_timeout=10)
    service = ProofMeshService(db, Verifier("mock"))
    pool.record_heartbeat("worker", trusted=True, backend="mock")
    service.create_task("Conjectures.Demo.Credits", "True", task_id="credits", root_node_id="root")
    service.claim_node("root", "alice", max_verify_attempts=3, model_id="gpt-5.4")
    service.verifier = pool

    with ThreadPoolExecutor(1) as clients, authenticated_as("prover", "alice"):
        first = clients.submit(copy_context().run, service.verify_draft, "root", "alice", "by trivial")
        with pool.db.verification_changed:
            assert pool.db.verification_changed.wait_for(lambda: pool.pool_status()["jobs"]["QUEUED"] == 1, 2)
        with pytest.raises(JobAdmissionRejected):
            service.verify_draft("root", "alice", "by trivial")
        with db.transaction(write=False) as conn:
            assert conn.execute("SELECT verify_attempts_used FROM nodes WHERE node_id='root'").fetchone()[0] == 1

        job = pool.claim_job("worker", trusted=True, backend="mock")["job"]
        result = VerifyResult.failure("mock", "compile failed")
        pool.complete_job(job["job_id"], "worker", job["lease_epoch"], asdict(result), trusted=True)
        assert first.result(timeout=2)["budget"]["verify_attempts_used"] == 1


def test_rejected_old_reservation_leaves_reclaimed_node_budget_intact(db, monkeypatch):
    verifier = Verifier("mock")
    service = ProofMeshService(db, verifier)
    service.create_task("Conjectures.Demo.Credits", "True", task_id="credits", root_node_id="root")
    service.claim_node("root", "alice", max_verify_attempts=3, model_id="gpt-5.4")
    entered, release = threading.Event(), threading.Event()
    verify = verifier.verify

    def reject_old(*args, **kwargs):
        if not entered.is_set():
            entered.set()
            assert release.wait(5)
            raise JobAdmissionRejected("in-flight limit")
        return verify(*args, **kwargs)

    monkeypatch.setattr(verifier, "verify", reject_old)
    with ThreadPoolExecutor(1) as clients:
        first = clients.submit(service.verify_draft, "root", "alice", "by trivial")
        try:
            assert entered.wait(2)
            service.force_release_node("root")
            service.claim_node("root", "alice", max_verify_attempts=3, model_id="gpt-5.4")
            assert service.verify_draft("root", "alice", "by trivial")["budget"]["verify_attempts_used"] == 1
        finally:
            release.set()
        with pytest.raises(JobAdmissionRejected):
            first.result(timeout=2)
    with db.transaction(write=False) as conn:
        assert conn.execute("SELECT verify_attempts_used FROM nodes WHERE node_id='root'").fetchone()[0] == 1


@pytest.mark.parametrize(("guard_seconds", "expected_compile_budgets"), [(1.5, [0.5]), (2, []), (2.5, [])])
def test_local_l2_toolkit_and_compile_share_a_deadline(monkeypatch, tmp_path, guard_seconds, expected_compile_budgets):
    verifier = Verifier("mock", l2_image="pinned", l2_timeout=2, toolkit_dir=tmp_path, goldbach_repo=tmp_path)
    now = 10.0
    compile_budgets = []

    def guard(cmd, *, timeout, **kwargs):
        nonlocal now
        assert timeout == 2 and "check_guards.py" in cmd[1]
        now += guard_seconds

    def compile_in_container(cmd, *, timeout, deadline, output, **kwargs):
        assert cmd[:3] == ["lake", "env", "lean"]
        assert deadline == 12 and kwargs["local"] is True
        compile_budgets.append(timeout)
        output.write(b"'proofMeshCheck' does not depend on any axioms\n")
        return 0, None

    monkeypatch.setattr(verifier_module.time, "monotonic", lambda: now)
    monkeypatch.setattr(verifier_module.subprocess, "run", guard)
    monkeypatch.setattr(verifier_module, "run_compiler", compile_in_container)
    result = verifier.preflight(SOURCE, SIGNATURE, target_module="proofMeshCheck")
    assert compile_budgets == expected_compile_budgets
    assert result.ok == bool(expected_compile_budgets)
    if not expected_compile_budgets:
        assert not result.compiler_checked and "time budget exhausted" in result.diagnostic
