"""Verifier self-check, routing and cooldown regressions."""

import json
import logging
import threading
import time
import uuid
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from dataclasses import asdict
from pathlib import Path
from types import SimpleNamespace

import pytest

from proofmesh import toolchain as toolchain_module
from proofmesh import verifier, worker as worker_module
from proofmesh.capacity import MemorySample
from proofmesh.db import ProofMeshDB
from proofmesh.service import ProofMeshService
from proofmesh.verifier import VerifyResult
from proofmesh.verifier_health import HealthPolicy, dispatch_health
from proofmesh.verifier_pool import LeaseConflict, RemoteVerifier, matching_workers
from proofmesh.worker import VerifierWorker
from test_mcp_and_merger import http
from test_v02_ops import team_server
from test_v20a_multi_planner_dispatch import roster
from test_v20b_decoupled_verifier_pool import rejected


SOURCE = "theorem proofMeshHealthTest : True := by trivial\n"
SIGNATURE = "theorem proofMeshHealthTest : True"
IMAGE_ID = "sha256:" + "a" * 64
ENV_FAULT = asdict(VerifyResult.failure("mock", "docker: No such image: fixture"))
OK = asdict(VerifyResult(True, True, [], "", "", 0, None, "mock", False))
WORKER = {"trusted": True, "backend": "mock"}


@pytest.fixture
def db(tmp_path):
    with closing(ProofMeshDB(tmp_path / "board.db")) as board:
        yield board


def enqueue(db, name, *, replicas=1):
    with db.transaction() as conn:
        conn.execute("""INSERT INTO verification_jobs(job_id,kind,backend,source,expected_signature,created_at,required_replicas)
            VALUES(?,'L1','mock',?,?,?,?)""", (name, SOURCE, SIGNATURE, time.time(), replicas))


def complete(pool, name, job, payload, *, member_id=None):
    return pool.complete_job(job["job_id"], name, job["lease_epoch"], payload, trusted=True, member_id=member_id)


def state(pool, name="broken"):
    return next(row for row in pool.pool_status()["workers"] if row["worker_id"] == name)


def measurement(ok, environment_id=None, *, toolchain=None):
    """One probe measurement, in the shape a real Worker reports.

    The Worker no longer reports an image digest: the Host compares the local
    workspace identity and the resolved Lean version instead.
    """
    return dict(ok=ok, duration_ms=17, local_environment_id=environment_id,
                lean_version="4.36.0" if ok else None, reported_toolchain=toolchain,
                execution_class=None if ok else "ENV_FAULT")


def report(ok, *, interval=10, nonce=None, extra=None, environment_id=None):
    return {"selfcheck": {"interval_seconds": interval, "result": None if ok is None else {
        "id": nonce or uuid.uuid4().hex,
        "checks": {"L1": measurement(ok, environment_id), **(extra or {})}}}}


def submit_probe(pool, ok, *, name="broken", interval=10, extra=None, capabilities=None, **worker):
    identity = worker or WORKER
    caps = dict(capabilities or {})
    # Every probe in a round is stamped with the same environment identity the
    # heartbeat advertised; the Host rejects a mix of planned and unplanned trees.
    environment = caps.get("local_environment_id")
    send = lambda payload: pool.record_heartbeat(name, capabilities={**caps, **payload}, **identity)
    challenge = send(report(None, interval=interval, environment_id=environment))["selfcheck_challenge"]
    payload = report(ok, interval=interval, nonce=challenge["id"], extra=extra, environment_id=environment)
    assert send(payload)["selfcheck_accepted"] == challenge["id"]
    return payload


def test_streak_requeues_other_workers_and_late_results_keep_cooldown(db, caplog):
    pool = RemoteVerifier(db, "mock")
    pool.record_heartbeat("broken", max_concurrency=5, **WORKER)
    assert state(pool)["health_status"] == "LEGACY"
    with caplog.at_level(logging.INFO, logger="proofmesh.verifier_health"):
        leases = []
        for index in range(5):
            enqueue(db, f"job-{index}")
            leases.append(pool.claim_job("broken", **WORKER)["job"])
        for job in leases[:3]:
            complete(pool, "broken", job, ENV_FAULT)
        cooldown = state(pool)
        assert cooldown["health_status"] == "COOLDOWN"
        assert cooldown["cooldown_reason"] == "ENV_FAULT_STREAK"
        assert '"event": "AUTO_COOLDOWN"' in caplog.text
        assert pool.claim_job("broken", **WORKER)["job"] is None
        complete(pool, "broken", leases[3], OK)
        complete(pool, "broken", leases[4], ENV_FAULT)
        assert state(pool)["cooldown_until"] == cooldown["cooldown_until"]
        assert len(pool.worker_health_events()) == 1

    replacement = pool.claim_job("replacement", **WORKER)["job"]
    assert replacement["job_id"] == leases[0]["job_id"]
    assert replacement["lease_epoch"] > leases[0]["lease_epoch"]
    assert replacement["source"] == SOURCE
    assert complete(pool, "broken", leases[0], ENV_FAULT) == {"ok": True}
    with pytest.raises(LeaseConflict):
        complete(pool, "broken", leases[0], OK)
    complete(pool, "replacement", replacement, OK)
    with db.transaction(write=False) as conn:
        rows = conn.execute("""SELECT execution_class,counts_toward_job_outcome,env_result_json
            FROM verification_attempts WHERE job_id=? ORDER BY epoch""", (replacement["job_id"],)).fetchall()
    assert rows[0][:2] == ("ENV_FAULT", 0)
    assert json.loads(rows[0][2])["retryable"]
    assert rows[1][:] == (None, 1, None)


def test_ratio_uses_recent_samples_and_backoff_caps(db, monkeypatch):
    clock = SimpleNamespace(now=1000)
    monkeypatch.setattr("proofmesh.verifier_pool.time", SimpleNamespace(time=lambda: clock.now, monotonic=time.monotonic))
    policy = HealthPolicy(env_streak=3, env_window_seconds=30, env_min_samples=4, env_fault_ratio=0.49,
                          cooldown_min_seconds=5, cooldown_max_seconds=9)
    pool = RemoteVerifier(db, "mock", health_policy=policy)
    for index, payload in enumerate((OK, ENV_FAULT, OK, ENV_FAULT)):
        enqueue(db, f"ratio-{index}")
        complete(pool, "broken", pool.claim_job("broken", **WORKER)["job"], payload)
        clock.now += 1
    event, = pool.worker_health_events()
    assert (event["reason"], event["samples"], event["env_faults"]) == ("ENV_FAULT_RATIO", 4, 2)
    assert event["cooldown_until"] == clock.now - 1 + 5
    clock.now += 40
    # The fault that triggered the ratio cooldown also started the current streak.
    for index in range(2):
        enqueue(db, f"new-{index}")
        complete(pool, "broken", pool.claim_job("broken", **WORKER)["job"], ENV_FAULT)
        assert (state(pool)["health_status"] == "COOLDOWN") is (index == 1)
    assert state(pool)["cooldown_until"] == clock.now + 9


def test_environment_fault_never_fills_quorum_slot(db):
    pool = RemoteVerifier(db, "mock", authoritative_replicas=2)
    enqueue(db, "quorum", replicas=2)
    first = pool.claim_job("one", member_id="alice", **WORKER)["job"]
    complete(pool, "one", first, OK, member_id="alice")
    faulty = pool.claim_job("broken", member_id="bob", **WORKER)["job"]
    complete(pool, "broken", faulty, ENV_FAULT, member_id="bob")
    assert pool.claim_job("broken", member_id="bob", **WORKER)["job"] is None
    with db.transaction(write=False) as conn:
        row = conn.execute("SELECT status,replica_members FROM verification_jobs").fetchone()
    assert row[:] == ("QUEUED", '["alice"]')
    third = pool.claim_job("replacement", member_id="carol", **WORKER)["job"]
    complete(pool, "replacement", third, OK, member_id="carol")
    assert pool.pool_status()["jobs"]["DONE"] == 1


def test_selfcheck_freshness_dispatch_and_recovery(db, monkeypatch):
    clock = SimpleNamespace(now=1000)
    monkeypatch.setattr("proofmesh.verifier_pool.time", SimpleNamespace(time=lambda: clock.now, monotonic=time.monotonic))
    pool = RemoteVerifier(db, "mock", health_policy=HealthPolicy(selfcheck_grace_seconds=5, env_streak=1))
    pool.record_heartbeat("broken", capabilities=report(None), **WORKER)
    assert pool.claim_job("broken", **WORKER) == {"job": None, "health_status": "SELFCHECK_PENDING"}
    submit_probe(pool, False)
    assert pool.claim_job("broken", **WORKER) == {"job": None, "health_status": "SELFCHECK_FAILED"}
    with db.transaction(write=False) as conn:
        assert not pool._can_take_long(conn, "broken", clock.now)
        assert not list(matching_workers(conn, backend="mock", kind="L1", required="[]", requester=None,
                                         now=clock.now, stale_seconds=90, policy=None))

    passing = submit_probe(pool, True)
    assert state(pool)["health_status"] == "HEALTHY"
    assert state(pool)["selfcheck_due_at"] == clock.now + 15
    clock.now += 15
    pool.record_heartbeat("broken", capabilities=passing, **WORKER)
    pool.record_heartbeat("broken", **WORKER)
    assert pool.claim_job("broken", **WORKER)["health_status"] == "SELFCHECK_STALE"
    assert state(pool)["last_selfcheck"]["at"] == clock.now - 15
    submit_probe(pool, True)
    assert state(pool)["health_status"] == "HEALTHY"


@pytest.mark.parametrize("unknown_memory", [False, True], ids=["known-memory", "windows-unknown-memory"])
def test_worker_keeps_other_slots_available_and_backs_off(monkeypatch, unknown_memory):
    if unknown_memory:
        monkeypatch.setattr("proofmesh.capacity.sample_memory", lambda: MemorySample(None, None))
    clock = SimpleNamespace(now=1000)
    monkeypatch.setattr(worker_module, "time", SimpleNamespace(monotonic=lambda: clock.now))
    monkeypatch.setattr(verifier.Verifier, "resolve_compile_sandbox", lambda self: "docker")
    monkeypatch.setattr(worker_module, "local_environment_id", lambda *args, **kwargs: IMAGE_ID)
    monkeypatch.setattr(worker_module, "local_inventory", lambda *args, **kwargs: {"modules": []})
    worker = VerifierWorker("http://localhost", backend="lean", tier="heavy",
                            selfcheck_interval=30, max_concurrency=2)
    checks, claims = [], []
    probing, release = threading.Event(), threading.Event()

    def compiler(*, l2, image_id, imports):
        checks.append((l2, image_id))
        if l2:
            if len(checks) > 2:
                probing.set()
                assert release.wait(3)
            return ["verifier dependency missing: Batteries.olean"], False, None
        return [], True, "4.36.0"

    def post(path, payload, timeout=10):
        if path == "heartbeat":
            return {}  # Exercise fallback against a Host without the challenge protocol.
        claims.append(payload["kinds"])
        return {"job": None}

    worker.verifier.check_environment = compiler
    worker._post = post
    assert not worker.run_once() and len(checks) == 2
    assert not worker.run_once() and len(checks) == 2
    assert claims == [["L1", "AXIOMS"], ["L1", "AXIOMS"]]
    clock.now += 15
    with ThreadPoolExecutor(1) as slots:
        check = slots.submit(worker.run_once)
        try:
            assert probing.wait(2)
            assert not worker.run_once()
            assert len(claims) == 3 and "L2" not in claims[-1]
        finally:
            release.set()
        assert not check.result(2)
    assert len(checks) == 4
    assert worker._selfcheck_due == clock.now + 30


def test_probe_reuses_compiler_arguments_and_reads_lean_version(monkeypatch):
    monkeypatch.setattr(verifier.Verifier, "resolve_compile_sandbox", lambda self: "docker")
    compiler = verifier.Verifier("lean", l1_image="l1", l2_image="l2", l1_cpus=3)
    commands = []

    def run(command, *, output, **kwargs):
        commands.append(command)
        assert kwargs["local"] is True
        assert kwargs["timeout"] <= 20 and kwargs["deadline"] is not None
        source = Path(command[-1]).read_text()
        assert source.startswith("import Lean\nimport Batteries\n") and "theorem proofMeshSelfcheck" in source
        output.write(b"ProofMeshSelfcheckLean:4.36.0\n'proofMeshSelfcheck' does not depend on any axioms\n")
        return 0, None

    monkeypatch.setattr(verifier, "run_compiler", run)
    for l2 in (False, True):
        assert compiler.check_environment(l2=l2, image_id=IMAGE_ID, imports=("Lean", "Batteries")) == ([], True, "4.36.0")
    assert commands[0][commands[0].index("-M") + 1] == str(compiler.slot_limits(False)["memory_mb"])
    assert commands[1][commands[1].index("-M") + 1] == str(compiler.slot_limits(True)["memory_mb"])
    assert all(set(verifier.LEAN_OPTIONS) <= set(cmd) for cmd in commands)


def test_admin_api_audits_and_manual_cooldown_overrides_healthy_probe(db):
    pool = RemoteVerifier(db, "mock")
    service = ProofMeshService(db, pool)
    keys, tokens = roster(lead="admin", peer="verifier")
    submit_probe(pool, False)
    with team_server(service, tokens) as base:
        route = "/api/admin/verifiers/cooldown"
        events = "/api/admin/verifiers/health-events"
        request = dict(worker_id="broken", duration_seconds=60, reason="image maintenance")
        rejected(403, http, base, route, request, keys["peer"])
        rejected(403, http, base, events, None, keys["peer"])
        payload = json.loads(http(base, route, request, keys["lead"])[1])
        submit_probe(pool, True)
        overview = json.loads(http(base, "/api/admin/overview", token=keys["lead"])[1])
        worker, = overview["live"]["workers"]
        assert worker["health_status"] == "COOLDOWN" and worker["last_selfcheck"]["checks"]["L1"]["ok"]
        assert worker["cooldown_note"] == "image maintenance"
        assert worker["cooldown_until"] == payload["cooldown_until"]
        json.loads(http(base, route, dict(request, duration_seconds=None), keys["lead"])[1])
        rows = json.loads(http(base, events + "?after=0", token=keys["lead"])[1])["events"]
        assert [(event["event"], event["actor"]) for event in rows if event["actor"]] == [
            ("MANUAL_COOLDOWN", "lead"), ("MANUAL_RELEASE", "lead")]
    assert state(pool)["health_status"] == "HEALTHY"


def test_additive_health_migration_replays_without_rewriting_worker_rows(tmp_path):
    path = tmp_path / "pre-health.db"
    with closing(ProofMeshDB(path)) as seed, seed.transaction() as conn:
        conn.execute("""INSERT INTO verifier_workers(worker_id,member_id,backend,last_heartbeat_at,jobs_completed,cooldown_until)
            VALUES('previous','alice','mock',100,27,9999999999)""")
    for boot in range(2):
        with closing(ProofMeshDB(path)) as db:
            pool = RemoteVerifier(db, "mock")
            previous = state(pool, "previous")
            assert (previous["jobs_completed"], previous["cooldown_until"], previous["last_selfcheck"]) == (27, 9999999999, None)
            if boot == 0:
                submit_probe(pool, False)
            assert state(pool)["health_status"] == "SELFCHECK_FAILED"
            event, = pool.worker_health_events()
            assert event["event"] == "SELFCHECK_FAILED"


def test_real_heavy_worker_heartbeat_and_selfcheck_dispatch_l1_and_l2(db, tmp_path, monkeypatch):
    """P1-A: a heavy Worker that reports what it really has must reach L1 *and* L2.

    The regression this pins: the Host planned the L2 probe with
    ``sandbox="docker"`` and demanded an image digest that an in-place Worker no
    longer reports. ``matches_challenge()`` was therefore always false, the whole
    round (L1 included) was dropped, nothing was accepted into ``selfcheck_state``
    and ``dispatch_health()`` was false for both kinds -- a silent stall.
    """
    (tmp_path / "lean-toolchain").write_text(toolchain_module.TOOLCHAIN + "\n", encoding="utf-8")
    inventory = {"toolchain": toolchain_module.TOOLCHAIN, "modules": ["Std"], "module_builds": [],
                 "mathlib_rev": "a" * 40, "mathlib_available": True}
    identity = "sha256:" + "b" * 64
    monkeypatch.setattr(worker_module, "local_inventory", lambda *a, **kw: dict(inventory))
    monkeypatch.setattr(worker_module, "local_environment_id", lambda *a, **kw: identity)
    monkeypatch.setattr(verifier.Verifier, "resolve_compile_sandbox", lambda self: "bwrap")
    pool = RemoteVerifier(db, "lean", l2_enabled=True)
    worker = VerifierWorker("http://localhost", worker_id="heavy-box", backend="lean", tier="heavy",
                            project_dir=tmp_path, selfcheck_interval=30, compile_lock_path=tmp_path / "lock")
    # The only stub: compiling the probe is the Host's business, not this test's.
    worker.verifier.check_environment = lambda *, l2, image_id, imports: ([], True, "4.36.0")
    heartbeats, responses = [], []

    def post(path, payload, timeout=10):
        heartbeats.append(path)
        if path != "heartbeat":
            return {"job": None, "build": None}
        responses.append(pool.record_heartbeat(
            payload["worker_id"], trusted=True, backend=payload["backend"],
            max_concurrency=payload["max_concurrency"], active_jobs=payload["active_jobs"],
            capabilities=payload["capabilities"], worker_version=payload["worker_version"],
            memory_tier=payload["memory_tier"], available_memory_bytes=payload["available_memory_bytes"]))
        return responses[-1]

    monkeypatch.setattr(worker, "_post", post)
    assert worker.run_once() is False  # the due selfcheck round runs to completion

    challenge = responses[0]["selfcheck_challenge"]
    planned = challenge["environments"]
    assert set(planned) == {"L1", "L1_MATHLIB", "L2"}
    # In place the sandbox is bwrap/none, never the removed docker mode, and the
    # environment is identified by the local workspace instead of an image digest.
    assert {entry["sandbox"] for entry in planned.values()} == {"bwrap"}
    assert planned["L2"]["environment_id"] == identity and "image_id" not in planned["L2"]
    assert any("selfcheck_accepted" in response for response in responses), "the round was rejected"

    health = {row["worker_id"]: row["capability_health"] for row in pool.pool_status()["workers"]}["heavy-box"]
    assert health == {"L1": "HEALTHY", "L1_MATHLIB": "HEALTHY", "L2": "HEALTHY"}
    with db.transaction(write=False) as conn:
        for kind in ("L1", "L2"):
            assert conn.execute(
                f"SELECT 1 FROM verifier_workers AS worker WHERE worker_id=:worker AND {dispatch_health(kind=repr(kind))}",
                {"worker": "heavy-box", "now": time.time()}).fetchone(), f"dispatch_health is false for {kind}"
        stored = json.loads(conn.execute("SELECT capabilities FROM verifier_workers WHERE worker_id='heavy-box'")
                            .fetchone()[0])
    # Nothing was smuggled in: no image id, no removed authority flag.
    assert stored["local_environment_id"] == identity
    assert "trusted_module_profiles" not in stored
    assert not {"l1_image_id", "l2_image_id", "selfcheck_certificate_image_id"} & stored.keys()
