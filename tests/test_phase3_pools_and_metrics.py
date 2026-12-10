"""Memory-tier queue claims, bounded OOM escalation, backend seams and metrics."""

import json
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from dataclasses import asdict
from hashlib import sha256
from queue import Queue
from urllib.error import HTTPError
from urllib.request import Request, urlopen

import pytest

from proofmesh import broadcasts, metrics, worker
from proofmesh.admission import fingerprint
from proofmesh.db import ProofMeshDB, finish_verification_failure
from proofmesh.queue_backend import ConditionQueueNotifier, SqliteQueueStore
from proofmesh.server import ProofMeshHTTPServer
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier, VerifyResult
from proofmesh.verifier_pool import (ENV_RETRY_DELAY, RemoteVerifier, confirmed_oom, default_memory_tier,
                                     verification_memory_tier)

SOURCE = "theorem proofMeshCheck : True := by trivial\n"
SIGNATURE = "theorem proofMeshCheck : True"
SUCCESS = VerifyResult(True, True, [], "", "", 4, None, "mock", True)
OOM = VerifyResult(False, True, ["compiler cgroup reported an OOM kill"],
                   "compiler cgroup reported an OOM kill", "", 4, None, "mock", False,
                   resource_limits={"compile_cgroup_oom_kill": 1})


@pytest.fixture
def db(tmp_path):
    with closing(ProofMeshDB(tmp_path / "phase3.db")) as board:
        yield board


def ready(pool, worker="worker", tier="8g", *, paused=False, classes=None):
    pool.record_heartbeat(worker, trusted=True, backend="mock", memory_tier=tier, max_concurrency=4,
                          available_memory_bytes=int(tier[:-1]) * 1024**3,
                          capabilities={"kinds": ["L1", "AXIOMS"],
                                        "classes": classes or ["SHORT", "LONG"],
                                        "memory_pressure": {"paused": paused}})


def queued(db, job_id="job", *, tier="8g", attempts=5, kind="L1", job_class="SHORT"):
    with db.transaction() as conn:
        conn.execute("""INSERT INTO verification_jobs(job_id,kind,backend,source,expected_signature,
            required_profile,created_at,max_attempts,memory_tier,cache_options,source_sha256,job_class)
            VALUES(?,?,'mock',?,?,'basic',?,?,?,?,?,?)""",
                     (job_id, kind, SOURCE, SIGNATURE, time.time(), attempts, tier, "{}", "a" * 64, job_class))


def claim(pool, worker="worker"):
    result = pool.claim_job(worker, trusted=True, backend="mock")
    assert result["job"], result
    return result["job"]


def complete_oom(pool, db, job):
    pool.complete_job(job["job_id"], job["worker_id"], job["lease_epoch"], asdict(OOM), trusted=True)
    with db.transaction(write=False) as conn:
        return dict(conn.execute("SELECT status,memory_tier,attempts,max_attempts FROM verification_jobs WHERE job_id=?",
                                 (job["job_id"],)).fetchone())


def test_memory_tier_defaults_and_oom_evidence():
    assert default_memory_tier("basic") == "8g"
    assert default_memory_tier("heavy") == "16g"
    assert confirmed_oom(OOM)
    assert not confirmed_oom(VerifyResult.failure("mock", "exceeded its sandbox time budget"))
    assert metrics.escape_label('a"b\\c\nd') == 'a\\"b\\\\c\\nd'


def test_memory_tiers_claim_downward_only(db):
    pool = RemoteVerifier(db, "mock")
    for index, tier in enumerate(("8g", "16g", "32g")):
        ready(pool, "w-" + tier, tier)
        queued(db, "job-" + tier, tier=tier)
    assert claim(pool, "w-8g")["memory_tier"] == "8g"
    assert pool.claim_job("w-8g", trusted=True, backend="mock")["job"] is None
    assert claim(pool, "w-16g")["memory_tier"] == "16g"
    assert claim(pool, "w-32g")["memory_tier"] == "32g"
    queued(db, "low", tier="8g")
    assert claim(pool, "w-32g")["memory_tier"] == "8g"
    with db.transaction(write=False) as conn:
        assert pool.has_online_coverage(conn, kind="L1", baseline_id=None, profile="basic", modules=[],
                                        memory_tier="32g")
        assert pool.has_online_coverage(conn, kind="L1", baseline_id=None, profile="basic", modules=[])
    with pytest.raises(ValueError):
        pool.record_heartbeat("bad", trusted=True, backend="mock", memory_tier="64g")


def test_default_tiers_follow_profile(db):
    pool = RemoteVerifier(db, "mock")
    ready(pool)
    with ThreadPoolExecutor(2) as clients:
        with verification_memory_tier(None):
            pending = [clients.submit(pool.verify, SOURCE, SIGNATURE) for _ in range(2)]
            with db.verification_changed:
                assert db.verification_changed.wait_for(lambda: db.conn.execute(
                    "SELECT count(*) FROM verification_jobs").fetchone()[0] == 2, 2)
                for _ in range(2):
                    job = claim(pool)
                    pool.complete_job(job["job_id"], "worker", job["lease_epoch"], asdict(SUCCESS), trusted=True)
        assert all(future.result(2).ok for future in pending)
    ready(pool, tier="32g")
    def explicit_tier():
        with verification_memory_tier("32g"):
            return pool.verify(SOURCE.replace("proofMeshCheck", "proofMeshOther"),
                               SIGNATURE.replace("proofMeshCheck", "proofMeshOther"))
    with ThreadPoolExecutor(1) as clients:
        pending = clients.submit(explicit_tier)
        with db.verification_changed:
            assert db.verification_changed.wait_for(lambda: db.conn.execute(
                "SELECT count(*) FROM verification_jobs").fetchone()[0] == 3, 2)
            job = claim(pool)
            assert job["memory_tier"] == "32g"
            pool.complete_job(job["job_id"], "worker", job["lease_epoch"], asdict(SUCCESS), trusted=True)
        assert pending.result(2).ok
    with db.transaction(write=False) as conn:
        assert {row[0] for row in conn.execute("SELECT memory_tier FROM verification_jobs")} == {"8g", "32g"}


def test_broadcast_pause_keeps_heavy_job_queued(db):
    pool = RemoteVerifier(db, "mock")
    ready(pool, tier="16g")
    with db.transaction() as conn:
        broadcasts.publish(conn, "test", "pause-heavy", "pause", action="pause")

    def enqueue():
        with verification_memory_tier("16g"):
            return pool.verify(SOURCE, SIGNATURE)

    with ThreadPoolExecutor(1) as clients:
        pending = clients.submit(enqueue)
        deadline = time.monotonic() + 2
        while True:
            with db.transaction(write=False) as conn:
                row = conn.execute("SELECT status,memory_tier FROM verification_jobs").fetchone()
            if row is not None:
                break
            assert time.monotonic() < deadline
            time.sleep(0.01)
        assert tuple(row) == ("QUEUED", "16g")
        assert not pending.done()
        with db.transaction() as conn:
            broadcasts.publish(conn, "test", "resume-heavy", "resume", action="normal")
        job = claim(pool)
        assert job["memory_tier"] == "16g"
        pool.complete_job(job["job_id"], "worker", job["lease_epoch"], asdict(SUCCESS), trusted=True)
        assert pending.result(2).ok


def test_oom_escalates_one_step_then_stops_at_max_tier(db):
    pool = RemoteVerifier(db, "mock")
    ready(pool, tier="32g")
    queued(db)
    first = claim(pool)
    assert complete_oom(pool, db, first) == dict(status="QUEUED", memory_tier="16g", attempts=1, max_attempts=5)
    second = claim(pool)
    assert second["memory_tier"] == "16g"
    assert complete_oom(pool, db, second) == dict(status="QUEUED", memory_tier="32g", attempts=2, max_attempts=5)
    for attempt in (3, 4, 5):
        current = claim(pool)
        assert current["memory_tier"] == "32g"
        row = complete_oom(pool, db, current)
        assert row["memory_tier"] == "32g" and row["attempts"] == attempt
        if attempt < 5:
            assert row["status"] == "QUEUED"
    assert row["status"] == "FAILED"


def test_oom_escalation_obeys_retry_budget_and_coverage(db):
    pool = RemoteVerifier(db, "mock")
    ready(pool, tier="32g")
    queued(db, "budget", attempts=1)
    assert complete_oom(pool, db, claim(pool))["status"] == "FAILED"
    with db.transaction() as conn:
        conn.execute("DELETE FROM verifier_workers WHERE worker_id='worker'")
    ready(pool, "small", "8g")
    queued(db, "coverage")
    row = complete_oom(pool, db, claim(pool, "small"))
    assert row["status"] == "FAILED" and row["memory_tier"] == "8g"
    with db.transaction(write=False) as conn:
        diagnostic = conn.execute("SELECT result_json FROM verification_jobs WHERE job_id='coverage'").fetchone()[0]
    assert "RESOURCE_LIMIT" in diagnostic and "no online trusted coverage" in diagnostic


def test_oom_escalation_counts_recovered_worker(db):
    pool = RemoteVerifier(db, "mock")
    ready(pool, tier="16g")
    queued(db)
    first = claim(pool)
    fault = VerifyResult(False, True, ["missing verifier executable"], "", "", 4, None, "mock", False)
    pool.complete_job(first["job_id"], "worker", first["lease_epoch"], asdict(fault), trusted=True)
    assert pool.claim_job("worker", trusted=True, backend="mock")["job"] is None
    with db.transaction() as conn:
        attempt = conn.execute("""UPDATE verification_attempts SET finished_at=?
            WHERE job_id=? AND epoch=? RETURNING execution_class""",
                               (time.time() - ENV_RETRY_DELAY - 1, first["job_id"], first["lease_epoch"])).fetchone()
        assert attempt["execution_class"] == "ENV_FAULT"

    ready(pool, tier="16g")
    second = claim(pool)
    assert second["job_id"] == first["job_id"] and second["memory_tier"] == "8g"
    assert complete_oom(pool, db, second) == dict(status="QUEUED", memory_tier="16g", attempts=2, max_attempts=5)
    escalated = claim(pool)
    assert escalated["job_id"] == first["job_id"] and escalated["memory_tier"] == "16g"


def test_default_tier_reuses_legacy_deferred_job(db):
    pool = RemoteVerifier(db, "mock", l1_timeout=1, result_cache_entries=0)
    legacy_fields = [
        SOURCE, SIGNATURE, "L1", "mock", False, False, None, [], "[]", None, None, None,
        [], None, 1, None, None, None,
    ]
    legacy_key = sha256(json.dumps(legacy_fields, sort_keys=True).encode()).hexdigest()
    with db.transaction() as conn:
        conn.execute("""INSERT INTO verification_jobs(job_id,kind,backend,status,source,created_at,
            capacity_request_key,result_json) VALUES('legacy','L1','mock','DONE','',?,?,?)""",
                     (time.time(), legacy_key, json.dumps(SUCCESS.receipt())))
    assert pool.verify(SOURCE, SIGNATURE).ok
    with db.transaction(write=False) as conn:
        assert conn.execute("SELECT count(*) FROM verification_jobs").fetchone()[0] == 1


def test_oom_escalation_requires_full_lane_compatibility(db):
    pool = RemoteVerifier(db, "mock")
    ready(pool, "small", "8g")
    ready(pool, "short-only", "16g", classes=["SHORT"])
    queued(db, "long", job_class="LONG")
    row = complete_oom(pool, db, claim(pool, "small"))
    assert row["status"] == "FAILED" and row["memory_tier"] == "8g"

    # Initial elevated-tier enqueue uses the same full predicate, including LONG lanes.
    enqueue_pool = RemoteVerifier(db, "mock", long_source_bytes=1)
    with verification_memory_tier("16g"):
        result = enqueue_pool.verify(SOURCE, SIGNATURE)
    assert not result.ok and result.environment_unavailable
    with db.transaction(write=False) as conn:
        assert conn.execute("SELECT count(*) FROM verification_jobs").fetchone()[0] == 1


def test_coverage_ignores_busy_slots_for_enqueue_and_escalation(db):
    pool = RemoteVerifier(db, "mock")
    ready(pool, "small", "8g")
    ready(pool, "big", "16g")
    pool.record_heartbeat("big", trusted=True, backend="mock", memory_tier="16g", max_concurrency=1,
                          capabilities={"kinds": ["L1", "AXIOMS"], "classes": ["SHORT", "LONG"]})
    queued(db, "blocker", tier="16g")
    blocker = claim(pool, "big")

    def enqueue_busy_tier():
        with verification_memory_tier("16g"):
            return pool.verify(SOURCE.replace("proofMeshCheck", "proofMeshBusy"),
                               SIGNATURE.replace("proofMeshCheck", "proofMeshBusy"))

    with ThreadPoolExecutor(1) as clients:
        pending = clients.submit(enqueue_busy_tier)
        deadline = time.monotonic() + 2
        while True:
            with db.transaction(write=False) as conn:
                if conn.execute("SELECT count(*) FROM verification_jobs").fetchone()[0] == 2:
                    break
            assert time.monotonic() < deadline
            time.sleep(0.01)
        with db.transaction(write=False) as conn:
            assert conn.execute("SELECT status FROM verification_jobs WHERE job_id!='blocker'").fetchone()[0] == "QUEUED"
        pool.complete_job(blocker["job_id"], "big", blocker["lease_epoch"], asdict(SUCCESS), trusted=True)
        job = claim(pool, "big")
        pool.complete_job(job["job_id"], "big", job["lease_epoch"], asdict(SUCCESS), trusted=True)
        assert pending.result(2).ok

    # The only 16g worker is busy again while an 8g worker reports OOM.
    queued(db, "blocker-2", tier="16g")
    claim(pool, "big")
    queued(db, "oom-busy")
    row = complete_oom(pool, db, claim(pool, "small"))
    assert row["status"] == "QUEUED" and row["memory_tier"] == "16g"


def test_heavy_l2_uses_baseline_tier_and_can_be_claimed(db, tmp_path, monkeypatch):
    monkeypatch.delenv("PROOFMESH_L1_MEMORY_LIMIT", raising=False)
    l2_worker = worker.VerifierWorker(
        "http://localhost", worker_id="heavy-l2", backend="lean", tier="heavy",
        l1_sandbox="none", unsafe_host_l1=True, selfcheck_interval=0,
        compile_lock_path=tmp_path / "compile.lock",
    )
    assert l2_worker.verifier.l1_memory_limit == l2_worker.memory_tier == "8g"

    baseline = dict(project_revision="b" * 40, lean_toolchain="leanprover/lean4:v4.36.0",
                    lake_manifest_sha256="c" * 64)
    module = "Review.Fixture"
    ref = module + "@" + "d" * 64
    environment = "sha256:" + "e" * 64
    policy = tmp_path / "admission.json"
    policy.write_text(json.dumps(dict(baseline=baseline, probes={"mathlib": ["Mathlib"]})), encoding="utf-8")
    pool = RemoteVerifier(db, "lean", l2_enabled=True, l2_timeout=3, admission_policy=policy)
    baseline_id = pool.policy().baseline_id
    monkeypatch.setattr(pool, "trusted_requirements", lambda conn, imports: (baseline_id, "heavy", [ref]))
    # What a real heavy Worker sends: tier, local inventory, environment identity.
    # ``trusted_module_profiles`` is gone, so the inventory itself has to authorize.
    pool.record_heartbeat(
        l2_worker.worker_id, member_id="operator", trusted=True, backend="lean", worker_version="2.12.0",
        memory_tier=l2_worker.memory_tier, capabilities=dict(
            image_tier="heavy", kinds=l2_worker.kinds, toolchain=baseline["lean_toolchain"],
            modules=[module], module_builds=[ref], modules_baseline_id=baseline_id,
            l2_modules=[module], l2_module_builds=[ref], l2_modules_baseline_id=baseline_id,
            local_environment_id=environment,
        ),
    )
    with db.transaction(write=False) as conn:
        stored = json.loads(conn.execute("SELECT capabilities FROM verifier_workers WHERE worker_id=?",
                                         (l2_worker.worker_id,)).fetchone()[0])
    # The stamp is derived from the reported inventory, not from a Worker-asserted flag.
    assert stored.get("profile_inventory_at") and "trusted_module_profiles" not in stored
    with ThreadPoolExecutor(1) as clients:
        pending = clients.submit(pool.preflight, f"import {module}\n{SOURCE}", SIGNATURE, allowed_imports=[module])
        job = pool.claim_job(l2_worker.worker_id, member_id="operator", trusted=True, backend="lean",
                             kinds=["L2"], wait_seconds=1)["job"]
        assert job is not None, pending.result(3).errors
        assert (job["kind"], job["required_profile"], job["memory_tier"]) == ("L2", "heavy", "8g")
        pool.complete_job(job["job_id"], l2_worker.worker_id, job["lease_epoch"],
                          dict(asdict(SUCCESS), backend="docker"), member_id="operator", trusted=True)
        assert pending.result(2).ok


def test_worker_tier_cannot_exceed_sandbox_and_l2_does_not_escalate(db, tmp_path):
    with pytest.raises(ValueError, match="exceeds"):
        worker.VerifierWorker("http://localhost", backend="lean", unsafe_host_l1=True,
                              l1_sandbox="none", l1_memory_limit="8g", memory_tier="32g",
                              selfcheck_interval=0, compile_lock_path=tmp_path / "compile.lock")
    small = worker.VerifierWorker("http://localhost", backend="lean", unsafe_host_l1=True,
                                  l1_sandbox="none", l1_memory_limit="6g", selfcheck_interval=0,
                                  compile_lock_path=tmp_path / "compile.lock")
    assert small.memory_tier == "8g" and small.verifier.l1_memory_limit == "6g"
    pool = RemoteVerifier(db, "mock")
    pool.record_heartbeat("worker", trusted=True, backend="mock", memory_tier="32g", max_concurrency=4,
                          capabilities={"kinds": ["L1", "AXIOMS", "L2"]})
    queued(db, "l2", kind="L2", job_class="LONG")
    job = pool.claim_job("worker", trusted=True, backend="mock", kinds=["L2"])["job"]
    assert job and job["memory_tier"] == "8g"
    l2_oom = VerifyResult(False, True, list(OOM.errors), OOM.lean_error_digest, "", 4, None,
                          "docker", False, resource_limits=OOM.resource_limits)
    pool.complete_job(job["job_id"], "worker", job["lease_epoch"], asdict(l2_oom), trusted=True)
    with db.transaction(write=False) as conn:
        row = conn.execute("SELECT status,memory_tier FROM verification_jobs WHERE job_id='l2'").fetchone()
    assert tuple(row) == ("QUEUED", "8g")


def test_retry_metrics_preserve_each_attempt_and_first_claim_wait(db):
    pool = RemoteVerifier(db, "mock")
    ready(pool, tier="32g")
    queued(db)
    with db.transaction() as conn:
        conn.execute("UPDATE verification_jobs SET created_at=? WHERE job_id='job'", (time.time() - 10,))
    first = claim(pool)
    with db.transaction() as conn:
        conn.execute("UPDATE verification_jobs SET started_at=? WHERE job_id='job'", (time.time() - 2,))
    assert complete_oom(pool, db, first)["status"] == "QUEUED"
    second = claim(pool)
    with db.transaction() as conn:
        conn.execute("UPDATE verification_jobs SET started_at=? WHERE job_id='job'", (time.time() - 3,))
        attempt = conn.execute("SELECT first_claimed_at,created_at FROM verification_jobs WHERE job_id='job'").fetchone()
        assert attempt["first_claimed_at"] - attempt["created_at"] >= 10
    pool.complete_job(second["job_id"], "worker", second["lease_epoch"], asdict(SUCCESS), trusted=True)
    body = metrics.render(db)
    values = {line.split()[0]: float(line.split()[1]) for line in body.splitlines()
              if line and not line.startswith("#")}
    assert values["proofmesh_verification_execution_seconds_count"] == 2
    assert values["proofmesh_verification_execution_seconds_sum"] >= 5
    assert values["proofmesh_verification_wait_seconds_count"] == 1
    assert values["proofmesh_verification_wait_seconds_sum"] >= 10


def test_oom_requeue_syncs_submission_state(db):
    pool = RemoteVerifier(db, "mock")
    ready(pool, tier="32g")
    service = ProofMeshService(db, Verifier("mock"))
    service.create_task("Conjectures.Demo.OomSubmission", "True", task_id="oom", root_node_id="root")
    lease = service.claim_node("root", "alice", model_id="gpt-6-sol")
    service.verifier = pool
    accepted = service.submit_proof(node_id="root", agent_id="alice", proof_body="by trivial",
                                    lease_epoch=lease["lease_epoch"], submission_id="first", wait_seconds=0)
    assert accepted["pending"]
    deadline = time.monotonic() + 2
    while True:
        with db.transaction(write=False) as conn:
            if conn.execute("SELECT count(*) FROM verification_jobs").fetchone()[0]:
                break
        assert time.monotonic() < deadline
        time.sleep(0.01)
    job = claim(pool)
    complete_oom(pool, db, job)
    with db.transaction(write=False) as conn:
        assert conn.execute("SELECT state FROM submission_attempts").fetchone()[0] == "QUEUED"


def test_host_timeout_records_attempt_duration(db):
    pool = RemoteVerifier(db, "mock")
    ready(pool)
    queued(db)
    job = claim(pool)
    with db.transaction() as conn:
        conn.execute("UPDATE verification_jobs SET started_at=? WHERE job_id='job'", (time.time() - 2,))
        finish_verification_failure(conn, job["job_id"], time.time(), "mock", "host timeout")
    body = metrics.render(db)
    values = {line.split()[0]: float(line.split()[1]) for line in body.splitlines()
              if line and not line.startswith("#")}
    assert values["proofmesh_verification_execution_seconds_count"] == 1
    assert values["proofmesh_verification_execution_seconds_sum"] >= 2


def test_sqlite_store_concurrent_claims_and_restart_recovery(tmp_path):
    path = tmp_path / "queue.db"
    store = SqliteQueueStore()
    with closing(ProofMeshDB(path)) as db:
        with db.transaction() as conn:
            for index in range(12):
                store.enqueue(conn, dict(job_id=f"job-{index}", kind="L1", backend="mock", source="",
                                         created_at=time.time(), memory_tier="8g"))
        barrier = threading.Barrier(6)
        claimed = []
        def consume():
            barrier.wait()
            while True:
                with db.transaction() as conn:
                    row = store.claim_next(conn, "SELECT job_id FROM verification_jobs WHERE status='QUEUED' ORDER BY seq", (),
                        "UPDATE verification_jobs SET status='CLAIMED',worker_id=?,attempts=attempts+1,lease_expires_at=? WHERE job_id=? AND status='QUEUED' RETURNING job_id", ("tester", time.time() - 1))
                if row is None:
                    return None
                claimed.append(row[0])
        with ThreadPoolExecutor(6) as clients:
            list(clients.map(lambda _: consume(), range(6)))
        assert len(claimed) == len(set(claimed)) == 12
        notifier = ConditionQueueNotifier(db.verification_changed)
        with db.transaction() as conn:
            job = store.claim_next(conn, "SELECT job_id FROM verification_jobs WHERE status='QUEUED'", (),
                "UPDATE verification_jobs SET status='CLAIMED' WHERE job_id=? AND status='QUEUED' RETURNING job_id", ())
            assert job is None
            conn.execute("UPDATE verification_jobs SET lease_expires_at=? WHERE job_id=?", (time.time() + 60, claimed[0]))
            assert store.renew_lease(conn, claimed[0], 0, "tester", time.time() + 120) is True
            assert store.renew_lease(conn, claimed[0], 0, "other", time.time() + 120) is False
            assert store.renew_lease(conn, claimed[0], 1, "tester", time.time() + 120) is False
            assert store.complete(conn, claimed[0], 0, "other", "DONE", "{}", time.time()) is False
            assert store.complete(conn, claimed[0], 0, "tester", "DONE", "{}", time.time()) is True
            assert store.complete(conn, claimed[0], 0, "tester", "DONE", "{}", time.time()) is False
            conn.execute("UPDATE verification_jobs SET status='CLAIMED',worker_id='tester',lease_expires_at=? WHERE job_id=?",
                         (time.time() - 1, claimed[1]))
            assert store.complete(conn, claimed[1], 0, "tester", "DONE", "{}", time.time()) is False
            assert len(store.reap_expired(conn, time.time() + 1)) == 11
        started = threading.Event()
        original_wait = db.verification_changed.wait
        def waiting(timeout):
            started.set()
            return original_wait(timeout)
        db.verification_changed.wait = waiting
        with ThreadPoolExecutor(1) as clients:
            future = clients.submit(notifier.wait, 2)
            assert started.wait(1)
            notifier.notify("verification")
            assert future.result(1)
    # Reopening preserves queued work and expires stale claims without losing the queue.
    with closing(ProofMeshDB(path)) as reopened:
        reopened.reclaim_expired_verification_jobs()
        with reopened.transaction(write=False) as conn:
            assert conn.execute("SELECT count(*) FROM verification_jobs WHERE status='QUEUED'").fetchone()[0] == 11


def test_injected_backend_and_notifier_are_used(db):
    class SpyStore(SqliteQueueStore):
        def __init__(self):
            self.claims = 0
        def claim_next(self, *args):
            self.claims += 1
            return super().claim_next(*args)
    store = SpyStore()
    notifier = ConditionQueueNotifier(threading.Condition(threading.Lock()))
    pool = RemoteVerifier(db, "mock", queue_store=store, queue_notifier=notifier)
    ready(pool)
    with ThreadPoolExecutor(1) as clients:
        pending = clients.submit(pool.verify, SOURCE, SIGNATURE)
        deadline = time.monotonic() + 2
        while True:
            with db.transaction(write=False) as conn:
                if conn.execute("SELECT count(*) FROM verification_jobs").fetchone()[0] == 1:
                    break
            assert time.monotonic() < deadline
            time.sleep(0.01)
        job = claim(pool)
        pool.complete_job(job["job_id"], "worker", job["lease_epoch"], asdict(SUCCESS), trusted=True)
        assert pending.result(2).ok
    assert store.claims == 1
    pool.record_heartbeat("worker", trusted=True, backend="mock", max_concurrency=4,
                          capabilities={"kinds": ["L1", "AXIOMS"], "build": True})
    started = time.monotonic()
    assert pool.claim_module_build("worker", backend="mock", trusted=True, wait_seconds=0.05) == {"build": None}
    assert time.monotonic() - started < 1


@pytest.fixture
def default_waits(db, monkeypatch):
    condition = db.verification_changed
    scope = threading.local()
    entered, returned = Queue(), Queue()
    enter, exit_ = threading.Condition.__enter__, threading.Condition.__exit__
    wait = condition.wait

    def enter_once(target):
        if target is condition:
            assert not getattr(scope, "held", False), "queue condition acquired twice"
            scope.held = True
        return enter(target)

    def exit_once(target, *args):
        if target is condition:
            scope.held = False
        return exit_(target, *args)

    def observe(timeout):
        assert scope.held
        entered.put(None)
        notified = wait(timeout)
        returned.put(notified)
        return notified

    monkeypatch.setattr(threading.Condition, "__enter__", enter_once)
    monkeypatch.setattr(threading.Condition, "__exit__", exit_once)
    monkeypatch.setattr(condition, "wait", observe)
    return entered, returned


def test_default_verify_waits_through_poll_timeout_and_completion(db, default_waits):
    pool = RemoteVerifier(db, "mock", l1_timeout=10)
    ready(pool)
    entered, returned = default_waits
    with ThreadPoolExecutor(1) as clients:
        pending = clients.submit(pool.verify, SOURCE, SIGNATURE)
        entered.get(timeout=3)
        assert returned.get(timeout=3) is False
        entered.get(timeout=3)
        job = claim(pool)
        pool.complete_job(job["job_id"], "worker", job["lease_epoch"], asdict(SUCCESS), trusted=True)
        assert returned.get(timeout=3) is True
        assert pending.result(timeout=3).ok


def test_default_claim_poll_wakes_for_new_job(db, default_waits):
    pool = RemoteVerifier(db, "mock", l1_timeout=10)
    entered, returned = default_waits
    with ThreadPoolExecutor(2) as clients:
        polling = clients.submit(pool.claim_job, "worker", trusted=True, backend="mock", wait_seconds=5)
        entered.get(timeout=3)
        pending = clients.submit(pool.verify, SOURCE, SIGNATURE)
        assert returned.get(timeout=3) is True
        job = polling.result(timeout=3)["job"]
        pool.complete_job(job["job_id"], "worker", job["lease_epoch"], asdict(SUCCESS), trusted=True)
        assert pending.result(timeout=3).ok


def test_default_module_build_poll_wakes_on_close(db, default_waits):
    pool = RemoteVerifier(db, "mock")
    pool.record_heartbeat("worker", trusted=True, backend="mock", capabilities={"build": True})
    entered, returned = default_waits
    with ThreadPoolExecutor(1) as clients:
        polling = clients.submit(pool.claim_module_build, "worker", backend="mock", trusted=True, wait_seconds=5)
        entered.get(timeout=3)
        pool.close()
        assert returned.get(timeout=3) is True
        assert polling.result(timeout=3) == {"build": None}


def test_default_claim_poll_wakes_when_cooldown_is_released(db, default_waits):
    pool = RemoteVerifier(db, "mock")
    ready(pool)
    queued(db)
    pool.set_worker_cooldown("worker", 60, "test cooldown", actor="test")
    entered, returned = default_waits
    with ThreadPoolExecutor(1) as clients:
        polling = clients.submit(pool.claim_job, "worker", trusted=True, backend="mock", wait_seconds=5)
        entered.get(timeout=3)
        pool.set_worker_cooldown("worker", None, "test release", actor="test")
        assert returned.get(timeout=3) is True
        assert polling.result(timeout=3)["job"]["job_id"] == "job"


def test_metrics_endpoint_real_counts_and_access(db, tmp_path):
    pool = RemoteVerifier(db, "mock")
    ready(pool, paused=True)
    with db.transaction() as conn:
        conn.execute("UPDATE verifier_workers SET memory_tier='32g' WHERE worker_id='worker'")
    ready(pool, paused=False)
    with ThreadPoolExecutor(1) as clients:
        pending = clients.submit(pool.verify, SOURCE, SIGNATURE)
        with db.verification_changed:
            assert db.verification_changed.wait_for(lambda: db.conn.execute(
                "SELECT count(*) FROM verification_jobs").fetchone()[0] == 1, 2)
            job = claim(pool)
            pool.complete_job(job["job_id"], "worker", job["lease_epoch"], asdict(SUCCESS), trusted=True)
        assert pending.result(2).ok
    assert pool.verify(SOURCE, SIGNATURE).cache_hit
    with db.transaction() as conn:
        metrics.increment(conn, "proofmesh_shared_sampling_total", 2)
        metrics.increment(conn, "proofmesh_circuit_breaker_trips_total")
        metrics.increment(conn, "proofmesh_verification_errors_total", error_code="RESOURCE_LIMIT")
    service = ProofMeshService(db, pool)
    with ProofMeshHTTPServer(("127.0.0.1", 0), service,
                             tokens={"owner": {"role": "prover", "member_id": "alice"},
                                     "admin": {"role": "admin", "member_id": "ops"},
                                     "mixed": {"role": "prover", "member_id": "mixed",
                                               "roles": ["prover", "verifier"]},
                                     "verifier": {"role": "verifier", "member_id": "bot", "roles": ["verifier"]}}) as server:
        thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
        thread.start()
        base = f"http://127.0.0.1:{server.server_port}"
        def get(token=None):
            headers = {"Authorization": "Bearer " + token} if token else {}
            try:
                return urlopen(Request(base + "/metrics", headers=headers), timeout=3)
            except HTTPError as exc:
                return exc
        try:
            with get("admin") as reply:
                body = reply.read().decode()
                assert reply.status == 200
                assert reply.headers["Content-Type"].startswith("text/plain; version=0.0.4")
            assert "# HELP proofmesh_verification_jobs" in body and "# TYPE proofmesh_verification_jobs gauge" in body
            assert 'proofmesh_verification_jobs{memory_tier="8g",status="DONE"} 1' in body
            assert 'proofmesh_verification_cache_total{outcome="hit"} 1' in body
            assert 'proofmesh_verification_cache_total{outcome="miss"} 1' in body
            assert 'proofmesh_verification_errors_total{error_code="RESOURCE_LIMIT"} 1' in body
            assert "proofmesh_worker_memory_backoff_total 1" in body
            assert "proofmesh_shared_sampling_total 2" in body
            assert "proofmesh_circuit_breaker_trips_total 1" in body
            assert "proofmesh_verification_wait_seconds_sum" in body
            assert "proofmesh_verification_wait_seconds_count 1" in body
            assert body.count("# HELP proofmesh_verification_wait_seconds ") == 1
            assert body.count("# TYPE proofmesh_verification_wait_seconds summary") == 1
            assert "# HELP proofmesh_verification_wait_seconds_sum" not in body
            assert "# TYPE proofmesh_verification_wait_seconds_count" not in body
            lines = body.splitlines()
            index = lines.index("# TYPE proofmesh_verification_wait_seconds summary")
            assert lines[index + 1].startswith("proofmesh_verification_wait_seconds_sum ")
            assert lines[index + 2].startswith("proofmesh_verification_wait_seconds_count ")
            with get() as denied:
                assert denied.code == 401
            with get("owner") as denied:
                assert denied.code == 403
            with get("mixed") as denied:
                assert denied.code == 403
            with get("verifier") as denied:
                assert denied.code == 403  # Verifier tokens remain limited to worker endpoints.
            with get("admin") as reply:
                assert reply.status == 200
        finally:
            server.shutdown()
            thread.join()


def test_metrics_remote_listener_requires_admin(db):
    service = ProofMeshService(db, Verifier("mock"))
    with ProofMeshHTTPServer(("0.0.0.0", 0), service, public_dashboard=False) as server:
        thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
        thread.start()
        try:
            with pytest.raises(HTTPError) as denied:
                urlopen(f"http://127.0.0.1:{server.server_port}/metrics", timeout=3)
            assert denied.value.code == 401
        finally:
            server.shutdown()
            thread.join()
    with ProofMeshHTTPServer(("0.0.0.0", 0), service, public_dashboard=False,
                             tokens={"admin": {"role": "admin", "member_id": "ops"}}) as server:
        thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
        thread.start()
        base = f"http://127.0.0.1:{server.server_port}/metrics"
        try:
            with pytest.raises(HTTPError) as denied:
                urlopen(base, timeout=3)
            assert denied.value.code == 401
            request = Request(base, headers={"Authorization": "Bearer admin"})
            with urlopen(request, timeout=3) as reply:
                assert reply.status == 200
                assert reply.headers["Content-Type"].startswith("text/plain; version=0.0.4")
        finally:
            server.shutdown()
            thread.join()
