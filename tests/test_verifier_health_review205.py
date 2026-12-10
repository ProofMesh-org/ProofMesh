"""Regression cases from the independent review of Verifier health and mixed-version dispatch."""

import io
import json
import os
import shutil
import subprocess
import sys
import threading
import time
import zipfile
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from dataclasses import asdict
from pathlib import Path
from types import SimpleNamespace

import pytest

from proofmesh import toolchain, verifier
from proofmesh.db import ProofMeshDB
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier, VerifyResult
from proofmesh.verifier_health import HealthPolicy
from proofmesh.verifier_pool import LeaseConflict, RemoteVerifier
from test_mcp_and_merger import http
from test_v02_ops import team_server
from test_v20a_multi_planner_dispatch import roster
from test_v20b_decoupled_verifier_pool import rejected
from test_v30_module_build import build_pool, take_build, verify as verify_module
from test_verifier_health import (ENV_FAULT, OK, SIGNATURE, SOURCE, WORKER, complete, db, enqueue, measurement,
                                  report, state, submit_probe)

ROOT = Path(__file__).resolve().parents[1]
LEAN_HEARTBEAT = dict(backend="lean", trusted=True, worker_version="2.12.0",
                      capabilities={"modules": ["Lib.Fixture"], "toolchain": toolchain.TOOLCHAIN})


@pytest.fixture
def clock(monkeypatch):
    wall = SimpleNamespace(now=time.time())
    monkeypatch.setattr("proofmesh.verifier_pool.time", SimpleNamespace(time=lambda: wall.now, monotonic=time.monotonic))
    return wall


def test_missing_compiler_and_legacy_uncompiled_results_are_operational(db, tmp_path, monkeypatch):
    monkeypatch.setenv("PATH", str(tmp_path))
    compiler = Verifier("lean", project_dir=tmp_path, l1_sandbox="none", unsafe_host_l1=True)
    result = compiler.verify(SOURCE, SIGNATURE)
    assert "lake" in result.diagnostic.lower() and not result.compiler_checked
    assert (result.execution_class, result.retryable, result.counts_toward_job_outcome) == ("ENV_FAULT", True, False)
    pool = RemoteVerifier(db, "lean")
    pool.record_heartbeat("legacy", **LEAN_HEARTBEAT)
    with db.transaction() as conn:
        conn.execute("""INSERT INTO verification_jobs(job_id,kind,backend,source,created_at,max_attempts)
            VALUES('old-result','L1','lean',?,?,1)""", (SOURCE, time.time()))
    job = pool.claim_job("legacy", backend="lean", trusted=True)["job"]
    # v2.12.0 could omit phase evidence and label an uncompiled negative as a proof failure.
    payload = asdict(result) | {"execution_class": "LEAN_DIAG", "counts_toward_job_outcome": True, "retryable": False}
    for field in verifier.RESULT_TIMING_FIELDS:
        payload.pop(field)
    complete(pool, "legacy", job, payload)
    with db.transaction(write=False) as conn:
        assert tuple(conn.execute("SELECT execution_class, counts_toward_job_outcome FROM verification_attempts").fetchone()) == ("ENV_FAULT", 0)
        assert tuple(conn.execute("SELECT status,execution_class FROM verification_jobs").fetchone()) == ("QUEUED", "ENV_FAULT")


@pytest.mark.parametrize(("exit_code", "output", "checked", "classification"), [
    (125, "docker: No such image: fixture\n", False, "ENV_FAULT"),
    (1, "{source}:1:0: error: object file '/project/.lake/build/lib/lean/Batteries.olean' of module Batteries does not exist\n", False, "ENV_FAULT"),
    (1, "lake failed to launch Lean\n", False, "ENV_FAULT"),
    (0, "", False, "ENV_FAULT"),
    (1, "{source}:3:0: error: unknown declaration in audit\n", False, "ENV_FAULT"),
    (1, "{source}:1:0: error: type mismatch\n", True, "LEAN_DIAG"),
])
def test_compiler_requires_lean_and_complete_axiom_report(tmp_path, monkeypatch, exit_code, output, checked, classification):
    def execute(cmd, *, output, **kwargs):
        output.write(diagnostic.format(source=cmd[-1]).encode())
        return exit_code, None

    diagnostic = output
    monkeypatch.setattr(verifier, "run_compiler", execute)
    compiler = Verifier("lean", project_dir=tmp_path, l1_sandbox="none", unsafe_host_l1=True)
    source = "import Batteries\n" + SOURCE if "object file" in output else SOURCE
    result = compiler.verify(source, SIGNATURE, allowed_imports={"Batteries"})
    assert result.compiler_checked is checked
    assert result.execution_class == classification
    assert result.counts_toward_job_outcome is (classification == "LEAN_DIAG")


@pytest.mark.parametrize("diagnostic", ["docker: No such image: fixture", "toolkit preflight did not complete"])
def test_l2_operational_failure_keeps_merged_version_and_diagnostic(db, diagnostic):
    pool = RemoteVerifier(db, "mock", l2_enabled=True, l2_timeout=2)
    service = ProofMeshService(db, pool)
    module = "Conjectures.Demo.EvenSumBound"
    service.create_task(task_id="demo", root_node_id="root", module_name=module, frozen_statement="True")
    source = f"theorem {module} : True := by trivial\n"
    with db.transaction() as conn:
        conn.execute("UPDATE tasks SET status='MERGED',merged_source=?,merge_version=1 WHERE task_id='demo'", (source,))
    pool.record_heartbeat("worker", capabilities={"kinds": ["L1", "L2"]}, **WORKER)
    with ThreadPoolExecutor(1) as executor:
        answer = executor.submit(service.run_preflight, "demo")
        job = pool.claim_job("worker", kinds=["L2"], wait_seconds=1, **WORKER)["job"]
        with db.transaction() as conn:
            conn.execute("UPDATE verification_jobs SET max_attempts=1 WHERE job_id=?", (job["job_id"],))
        complete(pool, "worker", job, asdict(VerifyResult.failure("docker", diagnostic)))
        result = answer.result(timeout=3)
    assert result["execution_class"] == "ENV_FAULT" and not result["counts_toward_job_outcome"]
    with db.transaction(write=False) as conn:
        assert tuple(conn.execute("SELECT status,merged_source,merge_version,merge_error FROM tasks").fetchone()) == (
            "MERGED", source, 1, diagnostic)
        assert tuple(conn.execute("SELECT tier,compiler_checked,lean_error_digest FROM verifications WHERE tier='L2'").fetchone()) == (
            "L2", 0, diagnostic)


@pytest.mark.parametrize("sandbox", ["none", "bwrap"])
def test_real_lean_probe_without_mathlib(tmp_path, sandbox):
    if sandbox == "bwrap" and (os.name != "posix" or not shutil.which("bwrap")):
        pytest.skip("bwrap required")
    installed = toolchain.pinned_bin_dir(Path.home())
    if not (installed / "lake").is_file():
        pytest.skip(f"pinned Lean {toolchain.TOOLCHAIN} is required; {installed} has no lake")
    (tmp_path / "lakefile.toml").write_text('name = "probe_fixture"\n')
    (tmp_path / "lean-toolchain").write_text(toolchain.TOOLCHAIN + "\n")
    compiler = Verifier("lean", project_dir=tmp_path, lean_bin=str(installed), l1_sandbox=sandbox,
                        unsafe_host_l1=sandbox == "none", l1_timeout=20)
    subprocess.run([installed / "lake", "build"], cwd=tmp_path, check=True, timeout=30)
    result = compiler.verify(SOURCE, SIGNATURE)
    assert result.ok, result.errors
    assert compiler.check_environment() == ([], True, toolchain.VERSION)


def test_l2_probe_confirmation_and_failure_keep_l1_available(db, clock):
    pool = RemoteVerifier(db, "mock", l2_enabled=True)
    # A real Worker reports the local workspace, never an image digest: the plan and
    # the measurement have to agree on that identity or the whole round is rejected.
    identity = "sha256:" + "b" * 64
    caps = {"kinds": ["L1", "AXIOMS", "L2"], "local_environment_id": identity}
    submit_probe(pool, True, capabilities=caps, extra={"L2": measurement(True, identity)})
    submit_probe(pool, True, capabilities=caps, extra={"L2": measurement(False)})
    assert state(pool)["capability_health"] == {"L1": "HEALTHY", "L2": "HEALTHY"}
    clock.now += 15
    submit_probe(pool, True, capabilities=caps, extra={"L2": measurement(False)})
    assert state(pool)["capability_health"] == {"L1": "HEALTHY", "L2": "SELFCHECK_FAILED"}
    pool_status = pool.pool_status()
    assert pool_status["capacity"]["L1"]["free_slots"] == 1
    assert pool_status["capacity"]["L2"]["free_slots"] == 0
    enqueue(db, "l1-available")
    assert pool.claim_job("broken", kinds=["L1", "L2"], **WORKER)["job"]["job_id"] == "l1-available"
    assert pool.claim_job("broken", kinds=["L2"], **WORKER)["health_status"] == "SELFCHECK_FAILED"


def test_a_measurement_from_another_workspace_is_rejected(db):
    """The identity is the whole point: a probe from a different local tree is not evidence."""
    pool = RemoteVerifier(db, "mock", l2_enabled=True)
    identity, other = "sha256:" + "b" * 64, "sha256:" + "c" * 64
    caps = {"kinds": ["L1", "AXIOMS", "L2"], "local_environment_id": identity}
    challenge = pool.record_heartbeat("broken", capabilities={**caps, **report(None)}, **WORKER)["selfcheck_challenge"]
    assert challenge["environments"]["L2"]["environment_id"] == identity
    swapped = report(True, nonce=challenge["id"], extra={"L2": measurement(True, other)}, environment_id=other)
    assert "selfcheck_accepted" not in pool.record_heartbeat("broken", capabilities={**caps, **swapped}, **WORKER)
    # The same check stamped with the planned identity is accepted.
    accepted = report(True, nonce=challenge["id"], extra={"L2": measurement(True, identity)}, environment_id=identity)
    assert pool.record_heartbeat("broken", capabilities={**caps, **accepted}, **WORKER)["selfcheck_accepted"] == challenge["id"]


def test_mathlib_jobs_require_a_probe_on_selfchecking_workers(db):
    pool = RemoteVerifier(db, "lean")
    caps = LEAN_HEARTBEAT["capabilities"]
    registration = {key: value for key, value in LEAN_HEARTBEAT.items() if key != "capabilities"}
    submit_probe(pool, True, name="minimal", capabilities=caps, **registration)
    submit_probe(pool, True, name="mathlib", capabilities=dict(caps, mathlib_available=True),
                 extra={"L1_MATHLIB": measurement(True)}, **registration)
    with ThreadPoolExecutor(1) as executor:
        answer = executor.submit(pool.verify, "import Mathlib\n" + SOURCE, SIGNATURE, allowed_imports={"Mathlib"})
        try:
            assert pool.claim_job("minimal", backend="lean", trusted=True, wait_seconds=.2)["job"] is None
            job = pool.claim_job("mathlib", backend="lean", trusted=True, wait_seconds=1)["job"]
            complete(pool, "mathlib", job, dict(OK, backend="lean", compiler_checked=True))
            assert answer.result(timeout=2).ok
        finally:
            pool.close()


def test_approved_baseline_selects_imports_per_environment(build_pool):
    pool = build_pool
    policy = pool.policy()
    caps = dict(LEAN_HEARTBEAT["capabilities"], modules_baseline_id=policy.baseline_id,
                local_environment_id="sha256:" + "d" * 64, selfcheck_sandbox="bwrap",
                selfcheck=report(None)["selfcheck"], kinds=["L1", "L2"])
    greeting = dict(LEAN_HEARTBEAT, capabilities=caps)
    challenge = pool.record_heartbeat("probe", **greeting)["selfcheck_challenge"]
    paths = challenge["environments"]
    assert paths["L1"]["imports"] == ["Lean"]
    # An approved baseline means the self-check compiles the policy probes too;
    # the image whitelist that used to gate this is gone.
    assert paths["L1_MATHLIB"]["imports"] == ["Lean", "Mathlib", "Std"]
    assert paths["L2"]["imports"] == ["Lean"]
    # The L2 probe runs in the Worker's own sandbox. Hard-coding "docker" here made
    # every heavy self-check unmatchable even when the probe itself passed.
    assert {paths[name]["sandbox"] for name in paths} == {"bwrap"}
    assert paths["L2"]["environment_id"] == caps["local_environment_id"]


@pytest.mark.parametrize("backup", [False, True])
def test_environment_handoff_prefers_backup_and_allows_bounded_legacy_retry(db, clock, backup):
    pool = RemoteVerifier(db, "mock")
    pool.record_heartbeat("legacy", member_id="original", worker_version="2.12.0", **WORKER)
    enqueue(db, "requeue")
    first = pool.claim_job("legacy", member_id="original", **WORKER)["job"]
    complete(pool, "legacy", first, ENV_FAULT, member_id="original")
    assert pool.claim_job("legacy", member_id="original", **WORKER)["job"] is None
    clock.now += 6
    identity = "legacy"
    member = "original"
    if backup:
        identity, member = "backup", "alternative"
        pool.record_heartbeat(identity, member_id=member, **WORKER)
        assert pool.claim_job("legacy", member_id="original", **WORKER)["job"] is None
    retry = pool.claim_job(identity, member_id=member, **WORKER)["job"]
    assert (retry["job_id"], retry["lease_epoch"]) == ("requeue", 2)
    complete(pool, identity, retry, OK, member_id=member)


def test_online_without_capacity_reports_lane_exhaustion(db):
    pool = RemoteVerifier(db, "mock")
    for worker in range(10):
        name = f"worker-{worker}"
        pool.record_heartbeat(name, **WORKER)
        pool.set_worker_cooldown(name, 60, "maintenance", actor="admin")
    enqueue(db, "pending")
    snapshot = pool.pool_status()
    assert snapshot["online_workers"] == 10
    assert snapshot["capacity"]["L1"] == {"workers": 0, "free_slots": 0, "queued": 1}
    assert snapshot["capacity_alerts"] == [{"capability": "L1", "queued": 1, "reason": "NO_DISPATCH_CAPACITY"}]
    assert pool.claim_job("worker-0", **WORKER)["job"] is None
    assert pool.pool_status()["jobs"]["QUEUED"] == 1


def test_probe_nonce_replay_and_environment_binding_preserve_cooldown_and_isolation(db, clock):
    pool = RemoteVerifier(db, "mock", health_policy=HealthPolicy(env_streak=1, cooldown_min_seconds=2))
    a = submit_probe(pool, True)
    enqueue(db, "fault")
    complete(pool, "broken", pool.claim_job("broken", **WORKER)["job"], ENV_FAULT)
    cooldown = state(pool)["cooldown_until"]
    b = submit_probe(pool, True)
    replay = pool.record_heartbeat("broken", capabilities=a, **WORKER)
    assert "selfcheck_accepted" not in replay
    assert state(pool)["cooldown_until"] == cooldown
    clock.now += 3
    assert pool.claim_job("broken", **WORKER)["job"] is None
    # A new sandbox requires a new round, even with a fresh challenge from the previous environment.
    fresh = replay["selfcheck_challenge"]["id"]
    changed = pool.record_heartbeat("broken", capabilities={**report(True, nonce=fresh), "selfcheck_sandbox": "bwrap"}, **WORKER)
    assert "selfcheck_accepted" not in changed
    assert changed["selfcheck_challenge"]["id"] != fresh
    assert state(pool)["health_status"] == "SELFCHECK_PENDING"
    invalid = report(True, nonce=changed["selfcheck_challenge"]["id"])
    invalid["selfcheck"]["result"]["checks"]["L1"]["lean_version"] = None
    assert "selfcheck_accepted" not in pool.record_heartbeat(
        "broken", capabilities={**invalid, "selfcheck_sandbox": "bwrap"}, **WORKER)
    assert "selfcheck_accepted" not in pool.record_heartbeat(
        "broken", capabilities={**b, "selfcheck_sandbox": "bwrap"}, **WORKER)


def test_same_authenticated_member_cannot_switch_worker_ids(db):
    pool = RemoteVerifier(db, "mock", health_policy=HealthPolicy(env_streak=1))
    keys, tokens = roster(alice="verifier", bob="verifier")
    enqueue(db, "fault")
    with team_server(ProofMeshService(db, pool), tokens) as base:
        def claim(member, worker_id):
            body = {"worker_id": worker_id, "backend": "mock"}
            return json.loads(http(base, "/api/verifiers/jobs/claim", body, keys[member])[1])["job"]

        first = claim("alice", "original")
        complete(pool, "original", first, ENV_FAULT, member_id="alice")
        http(base, "/api/verifiers/heartbeat", {"worker_id": "new-id", "backend": "mock"}, keys["alice"])
        assert claim("alice", "new-id") is None
        assert claim("bob", "other-member")["lease_epoch"] == 2


def test_repeated_new_faulting_ids_trigger_member_cooldown(db):
    pool = RemoteVerifier(db, "mock", health_policy=HealthPolicy(env_streak=2))
    ids = ["first-id", "second-id", "third-id"]
    for worker_id in ids:
        enqueue(db, worker_id)
        job = pool.claim_job(worker_id, member_id="member", **WORKER)["job"]
        complete(pool, worker_id, job, ENV_FAULT, member_id="member")
        if worker_id != ids[-1]:
            assert pool.worker_health_events() == []
    event, = pool.worker_health_events()
    assert (event["reason"], event["scope"], event["worker_ids"]) == ("WORKER_ID_CHURN", "member", ids)
    pool.record_heartbeat("fourth-id", member_id="member", **WORKER)
    assert state(pool, "fourth-id")["health_status"] == "COOLDOWN"


def test_admin_legacy_fallback_is_audited_and_keeps_isolation(db, legacy_worker_code):
    pool = RemoteVerifier(db, "mock")
    submit_probe(pool, False, member_id="verifier", **WORKER)
    pool.set_worker_cooldown("broken", 60, "manual maintenance", actor="lead")
    keys, tokens = roster(lead="admin", planner="planner", verifier="verifier")
    with team_server(ProofMeshService(db, pool), tokens) as base:
        route = "/api/admin/verifiers/selfcheck-legacy"
        body = dict(worker_id="broken", reason="rolling back the installed Worker")
        rejected(401, http, base, route, body, None)
        for role in ("planner", "verifier"):
            rejected(403, http, base, route, body, keys[role])
        rejected(404, http, base, route, dict(body, worker_id="absent"), keys["lead"])
        receipt = json.loads(http(base, route, body, keys["lead"])[1])
        assert receipt["actor"] == "lead" and receipt["event"] == "SELFCHECK_LEGACY_ALLOWED"
        assert state(pool)["health_status"] == "COOLDOWN"
        pool.set_worker_cooldown("broken", None, "maintenance finished", actor="lead")
        enqueue(db, "rolled-back-worker")
        run_historical(legacy_worker_code, """
import sys
from proofmesh.worker import VerifierWorker
worker = VerifierWorker(sys.argv[1], token=sys.argv[2], worker_id="broken", backend="mock")
worker._heartbeat()
assert worker.run_once()
""", base, keys["verifier"])
        assert state(pool)["health_status"] == "LEGACY"
        assert pool.pool_status()["jobs"]["DONE"] == 1
        submit_probe(pool, True, member_id="verifier", **WORKER)
        assert state(pool)["health_status"] == "HEALTHY"


def test_pinned_dependency_build_moves_to_eligible_backup(build_pool):
    pool = build_pool
    with ThreadPoolExecutor(1) as executor:
        try:
            answer = executor.submit(verify_module, pool, "alice")
            first = take_build(pool)
            ident = dict(backend="lean", member_id="backup", trusted=True)
            capabilities = {"modules": [], "build": True, "toolchain": "leanprover/lean4:v4.36.0",
                            "modules_image": first["image"], "modules_baseline_id": first["baseline_id"]}
            pool.record_heartbeat("backup", worker_version="2.12.0", capabilities=capabilities, **ident)
            pool.set_worker_cooldown("builder", 60, "maintenance", actor="admin")
            pool.complete_module_build(first["build_key"], worker_id="builder", member_id="owner",
                                       lease_epoch=first["lease_epoch"], trusted=True, ok=False, diagnostic="No such image")
            next_build = pool.claim_module_build("backup", **ident)["build"]
            assert (next_build["build_key"], next_build["lease_epoch"], next_build["diagnostic"]) == (
                first["build_key"], first["lease_epoch"] + 1, "No such image")
            with pytest.raises(LeaseConflict):
                pool.heartbeat_module_build(first["build_key"], worker_id="builder", member_id="owner",
                                            lease_epoch=first["lease_epoch"], trusted=True)
            capabilities["modules"] = ["Lib.Example"]
            pool.record_heartbeat("backup", worker_version="2.12.0", capabilities=capabilities, **ident)
            pool.complete_module_build(next_build["build_key"], worker_id="backup", member_id="backup",
                                       lease_epoch=next_build["lease_epoch"], trusted=True, ok=True)
            job = pool.claim_job("backup", wait_seconds=1, **ident)["job"]
            complete(pool, "backup", job, dict(OK, backend="lean", compiler_checked=True), member_id="backup")
            assert answer.result(timeout=3).ok
        finally:
            pool.close()


@pytest.mark.parametrize("failures", [("env", "lease", "lease"), ("lease", "lease", "env")])
def test_replica_retry_budget_retains_vote_while_waiting_for_capacity(db, failures):
    pool = RemoteVerifier(db, "mock", authoritative_replicas=2)
    enqueue(db, "quorum", replicas=2)
    first = pool.claim_job("first", member_id="first", **WORKER)["job"]
    complete(pool, "first", first, OK, member_id="first")
    for attempt, fault in enumerate(failures, 2):
        worker = f"worker-{attempt}"
        job = pool.claim_job(worker, member_id=worker, **WORKER)["job"]
        assert job["lease_epoch"] == attempt
        if fault == "env":
            complete(pool, worker, job, ENV_FAULT, member_id=worker)
        else:
            db.reclaim_expired_verification_jobs(now=job["lease_expires_at"] + .001)
    with db.transaction(write=False) as conn:
        assert tuple(conn.execute("SELECT status,attempts,execution_class,replica_members FROM verification_jobs").fetchone()) == (
            "QUEUED", 4, "ENV_FAULT", '["first"]')
    assert pool.claim_job("first", member_id="first", **WORKER)["job"] is None
    fresh = pool.claim_job("fresh", member_id="fresh", **WORKER)["job"]
    assert fresh["lease_epoch"] == 5
    complete(pool, "fresh", fresh, ENV_FAULT, member_id="fresh")
    recovered = pool.claim_job("recovered", member_id="recovered", **WORKER)["job"]
    assert recovered["lease_epoch"] == 6
    complete(pool, "recovered", recovered, OK, member_id="recovered")
    with db.transaction(write=False) as conn:
        assert conn.execute("SELECT status FROM verification_jobs").fetchone()[0] == "DONE"


def test_background_queue_expiry_keeps_last_operational_result(db):
    pool = RemoteVerifier(db, "mock")
    enqueue(db, "waiting")
    complete(pool, "legacy", pool.claim_job("legacy", **WORKER)["job"], ENV_FAULT)
    with db.transaction() as conn:
        conn.execute("UPDATE verification_jobs SET expires_at=? WHERE job_id='waiting'", (time.time() - 1,))
    db.reclaim_expired_verification_jobs()
    with db.transaction(write=False) as conn:
        row = conn.execute("SELECT status,execution_class,result_json FROM verification_jobs").fetchone()
        assert tuple(row)[:2] == ("QUEUED", "ENV_FAULT")
        assert json.loads(row["result_json"])["diagnostic"] == ENV_FAULT["diagnostic"]


def archive_package(tmp_path, revision):
    if not (ROOT / ".git").exists():
        pytest.skip("requires a Git checkout with release history")
    source = ROOT
    if subprocess.run(["git", "cat-file", "-e", f"{revision}^{{commit}}"], cwd=ROOT,
                      stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode:
        if os.environ.get("GITHUB_ACTIONS") != "true":
            pytest.skip(f"local Git history lacks {revision}")
        # Actions checks out only the PR head. Fetch historical code into the test directory.
        source = tmp_path / "history"
        subprocess.run(["git", "init", "--quiet", str(source)], check=True)
        remote = subprocess.check_output(["git", "remote", "get-url", "origin"], cwd=ROOT, text=True).strip()
        ref = f"refs/tags/{revision}" if revision.startswith("v") else revision
        subprocess.run(["git", "fetch", "--quiet", "--depth=1", remote, ref], cwd=source, check=True, timeout=60)
        revision = "FETCH_HEAD"
    archive = subprocess.check_output(["git", "archive", "--format=zip", revision, "proofmesh"], cwd=source)
    with zipfile.ZipFile(io.BytesIO(archive)) as package:
        package.extractall(tmp_path)
    return tmp_path


@pytest.fixture(scope="module")
def legacy_worker_code(tmp_path_factory):
    return archive_package(tmp_path_factory.mktemp("published-worker"), "v2.12.0")


def run_historical(code, source, *args):
    subprocess.run([sys.executable, "-c", source, *map(str, args)], cwd=code,
                   env=dict(os.environ, PYTHONPATH=str(code)), timeout=20, check=True)


def test_real_v212_worker_poll_rates_healthy_cooled_and_recovered(db, legacy_worker_code):
    pool = RemoteVerifier(db, "mock")
    keys, tokens = roster(legacy="verifier")
    calls = []
    changed = threading.Condition()
    original = pool.claim_job

    def observed(worker_id, **kwargs):
        with changed:
            calls.append(worker_id)
            changed.notify_all()
        return original(worker_id, **kwargs)

    def sample():
        with changed:
            before = len(calls)
            # Count requests in a fixed window across all four released workers.
            changed.wait_for(lambda: False, timeout=2.15)
            return len(calls) - before

    pool.claim_job = observed
    child = """
import os, sys
from proofmesh import __version__
from proofmesh.worker import VerifierWorker
assert __version__ == "2.12.0"
workers = [VerifierWorker(sys.argv[1], token=os.environ["PROOFMESH_TEST_TOKEN"],
          worker_id=f"legacy-{slot}", backend="mock", poll_wait=1).start() for slot in range(4)]
sys.stdin.read(1)
for worker in workers:
    worker.stop_event.set()
for worker in workers:
    worker.stop()
"""
    with team_server(ProofMeshService(db, pool), tokens) as base:
        with subprocess.Popen([sys.executable, "-c", child, base], stdin=subprocess.PIPE, cwd=legacy_worker_code,
                              env=dict(os.environ, PYTHONPATH=str(legacy_worker_code),
                                       PROOFMESH_TEST_TOKEN=keys["legacy"])) as process:
            try:
                with changed:
                    assert changed.wait_for(lambda: len(set(calls)) == 4, timeout=8)
                healthy = sample()
                pool.set_worker_cooldown("legacy-0", 30, "legacy poll fixture", actor="lead")
                cooled = sample()
                pool.set_worker_cooldown("legacy-0", None, "legacy poll recovery", actor="lead")
                recovered = sample()
            finally:
                process.communicate(input=b"x", timeout=5)
        enqueue(db, "legacy-wire")
        run_historical(legacy_worker_code, """
import sys
from proofmesh.worker import VerifierWorker
worker = VerifierWorker(sys.argv[1], token=sys.argv[2], worker_id="legacy-0", backend="mock")
assert worker.run_once()
""", base, keys["legacy"])
    assert process.returncode == 0
    print(f"v2.12.0 claims per 2.15 seconds: {healthy=}, {cooled=}, {recovered=}")
    assert healthy >= 4 and cooled >= 4 and recovered >= 4
    assert cooled <= healthy + 4 and recovered <= healthy + 4, (healthy, cooled, recovered)
    assert pool.pool_status()["jobs"]["DONE"] == 1


def test_cooldown_waits_without_a_write_transaction_and_wakes_on_release_or_drain(db, monkeypatch):
    pool = RemoteVerifier(db, "mock")
    pool.record_heartbeat("legacy", **WORKER)
    pool.set_worker_cooldown("legacy", 60, "maintenance", actor="lead")
    waiting, draining = threading.Event(), threading.Event()
    wait = pool._cond.wait

    def observed(delay):
        assert not db.conn.in_transaction
        waiting.set()
        return wait(delay)

    monkeypatch.setattr(pool._cond, "wait", observed)
    with ThreadPoolExecutor(1) as executor:
        for drain in (True, False):
            waiting.clear()
            poll = executor.submit(pool.claim_job, "legacy", wait_seconds=4 if drain else 0,
                                   stop_waiting=lambda: False, stop_cooldown_waiting=draining.is_set, **WORKER)
            assert waiting.wait(1)
            enqueue(db, "queued-during-drain" if drain else "queued-after-drain")
            if drain:
                draining.set()
                with pool._cond:
                    pool._cond.notify_all()
                assert poll.result(timeout=1)["job"] is None
                draining.clear()
            else:
                pool.set_worker_cooldown("legacy", None, "recovered", actor="lead")
                assert poll.result(timeout=1)["job"]


def test_cold_http_short_poll_has_a_floor_and_live_claim_is_idempotent(db):
    pool = RemoteVerifier(db, "mock")
    enqueue(db, "leased")
    original = pool.claim_job("legacy", claim_id="live", **WORKER)["job"]
    pool.set_worker_cooldown("legacy", 30, "maintenance", actor="lead")
    repeated = pool.claim_job("legacy", claim_id="live", **WORKER)["job"]
    assert (repeated["job_id"], repeated["lease_epoch"]) == (original["job_id"], original["lease_epoch"])
    enqueue(db, "waiting")
    start = time.monotonic()
    blocked = pool.claim_job("legacy", claim_id="new", stop_waiting=lambda: False, **WORKER)
    assert blocked["job"] is None
    assert time.monotonic() - start >= .95
    complete(pool, "legacy", original, OK)
    assert state(pool, "legacy")["health_status"] == "COOLDOWN"
