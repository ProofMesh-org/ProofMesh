"""Regression tests for verifier pool review #205, second round."""

import json
import os
import subprocess
import sys
import time
from contextlib import closing
from pathlib import Path

import pytest

from proofmesh import toolchain
from proofmesh.db import ProofMeshDB
from proofmesh.service import ProofMeshService
from proofmesh.verifier import VerifyResult
from proofmesh.verifier_pool import RemoteVerifier
from proofmesh.worker import VerifierWorker
from test_mcp_and_merger import http
from test_v02_ops import team_server
from test_v20a_multi_planner_dispatch import roster
from test_v20b_decoupled_verifier_pool import rejected
from test_verifier_health import (ENV_FAULT, OK, SIGNATURE, SOURCE, WORKER, complete, db, enqueue,
                                  measurement, report, state)
from test_verifier_health_review205 import LEAN_HEARTBEAT, clock, legacy_worker_code


@pytest.fixture
def lean_project(tmp_path):
    # The pinned elan directory is derived from proofmesh.toolchain so a version
    # bump cannot leave this fixture pointing at an old release and skipping.
    bin_dir = toolchain.pinned_bin_dir(Path.home())
    if not (bin_dir / "lake").is_file():
        message = f"pinned Lean {toolchain.TOOLCHAIN} is required; {bin_dir} has no lake"
        if os.environ.get("PROOFMESH_REQUIRE_TEST_LEAN") == "1":
            pytest.fail(message)
        pytest.skip(message)
    project = tmp_path / "project"
    project.mkdir()
    (project / "lean-toolchain").write_text(toolchain.TOOLCHAIN + "\n", encoding="utf-8")
    (project / "lakefile.toml").write_text('name = "fixture"\n', encoding="utf-8")
    return project, bin_dir


def worker_for(url, key, lean_project):
    project, bin_dir = lean_project
    return VerifierWorker(url, token=key, worker_id="machine", backend="lean",
                          l1_sandbox="none", unsafe_host_l1=True, project_dir=project, lean_bin=str(bin_dir))


def enqueue_lean(db, name, module=None):
    with db.transaction() as conn:
        conn.execute("""INSERT INTO verification_jobs(job_id,kind,backend,source,expected_signature,created_at,
                     allowed_imports,required_imports,requires_mathlib)
                     VALUES(?,'L1','lean',?,?,?,?,?,?)""",
                     (name, f"import {module}\n" + SOURCE if module else SOURCE, SIGNATURE, time.time(),
                      json.dumps([module] if module else []),
                      json.dumps([module] if module and module != "Mathlib" else []), int(module == "Mathlib")))


LEGACY_WORKER = """
import sys
from pathlib import Path
from proofmesh import __version__
from proofmesh.worker import VerifierWorker

assert __version__ == "2.12.0"
url, key, project, lean_bin = sys.argv[1:]
worker = VerifierWorker(url, token=key, worker_id="legacy", backend="lean", project_dir=project,
                        lean_bin=lean_bin, l1_sandbox="none", unsafe_host_l1=True)
project = Path(project)
worker._heartbeat()
"""

LEGACY_LAKE_RETRY = LEGACY_WORKER + """
config = project / "lakefile.toml"
saved_config = config.read_bytes()
config.write_bytes(b"name = [")
assert worker.run_once()
config.write_bytes(saved_config)
artifact = project / ".lake/build/lib/lean/Fixture.olean"
saved_artifact = artifact.read_bytes()
artifact.write_bytes(b"")
assert worker.run_once(wait_seconds=8)
artifact.write_bytes(saved_artifact)
# Recovery is exercised separately so the failure history can be inspected before
# the successful receipt is sent.
"""


def test_v212_legacy_lake_and_invalid_header_requeue_until_dependency_repaired(db, lean_project, legacy_worker_code):
    project, lean_bin = lean_project
    (project / "lakefile.toml").write_text('name = "fixture"\n[[lean_lib]]\nname = "Fixture"\n', encoding="utf-8")
    (project / "Fixture.lean").write_text("def fixtureConstant : Nat := 1\n", encoding="utf-8")
    subprocess.run([lean_bin / "lake", "build", "Fixture"], cwd=project, check=True, timeout=30)
    pool = RemoteVerifier(db, "lean")
    keys, tokens = roster(alice="verifier")
    enqueue_lean(db, "same-proof", "Fixture")
    with team_server(ProofMeshService(db, pool), tokens) as url:
        subprocess.run([sys.executable, "-c", LEGACY_LAKE_RETRY, url, keys["alice"], str(project), str(lean_bin)],
                       cwd=legacy_worker_code, env=dict(os.environ, PYTHONPATH=str(legacy_worker_code)),
                       check=True, timeout=35)
        with db.transaction(write=False) as conn:
            attempts = conn.execute("""SELECT epoch,execution_class,counts_toward_job_outcome,env_result_json
                FROM verification_attempts ORDER BY epoch""").fetchall()
            assert [tuple(row)[:3] for row in attempts] == [(1, "ENV_FAULT", 0), (2, "ENV_FAULT", 0)]
            assert tuple(conn.execute("SELECT status,replicas,result_json FROM verification_jobs").fetchone()) == (
                "QUEUED", "[]", None)
        lake, olean = (json.loads(row["env_result_json"]) for row in attempts)
        assert (lake["failure_stage"], lake["failure_source"], lake["compiler_checked"]) == ("launcher", "lake", False)
        assert (olean["failure_stage"], olean["failure_source"], olean["compiler_checked"]) == (
            "dependency_load", "lean_object", True)
        assert "Fixture.olean" in olean["diagnostic"] and "invalid header" in olean["diagnostic"]
        subprocess.run([sys.executable, "-c", LEGACY_WORKER + "assert worker.run_once(wait_seconds=8)",
                        url, keys["alice"], str(project), str(lean_bin)], cwd=legacy_worker_code,
                       env=dict(os.environ, PYTHONPATH=str(legacy_worker_code)), check=True, timeout=15)
    with db.transaction(write=False) as conn:
        assert tuple(conn.execute("SELECT status,lease_epoch,execution_class FROM verification_jobs").fetchone()) == (
            "DONE", 3, None)


@pytest.mark.parametrize("object_type", ["invalid-header", "unreadable"])
def test_real_lean_dependency_object_failure_preserves_stage(lean_project, object_type):
    project, lean_bin = lean_project
    (project / "lakefile.toml").write_text('name = "fixture"\n[[lean_lib]]\nname = "Fixture"\n', encoding="utf-8")
    (project / "Fixture.lean").write_text("def fixtureConstant : Nat := 1\n", encoding="utf-8")
    subprocess.run([lean_bin / "lake", "build", "Fixture"], cwd=project, check=True, timeout=30)
    artifact = project / ".lake/build/lib/lean/Fixture.olean"
    original = artifact.read_bytes()
    if object_type == "unreadable":
        artifact.unlink()
        artifact.mkdir()
    else:
        artifact.write_bytes(b"")
    verifier = worker_for("http://127.0.0.1:1", "local-fixture", lean_project).verifier
    def verify():
        return verifier.verify("import Fixture\n" + SOURCE, SIGNATURE, allowed_imports={"Fixture"})
    result = verify()
    assert result.execution_class == "ENV_FAULT" and not result.counts_toward_job_outcome
    assert (result.failure_stage, result.failure_source) == ("dependency_load", "lean_object")
    assert "Fixture.olean" in result.diagnostic
    if artifact.is_dir():
        artifact.rmdir()
    artifact.write_bytes(original)
    assert verify().ok


def test_old_result_with_only_compiler_checked_can_report_dependency_failure(db):
    pool = RemoteVerifier(db, "lean")
    enqueue_lean(db, "unchecked-provenance", "Fixture")
    pool.record_heartbeat("legacy", **(LEAN_HEARTBEAT | {
        "capabilities": LEAN_HEARTBEAT["capabilities"] | {"modules": ["Fixture"]},
    }))
    job = pool.claim_job("legacy", backend="lean", trusted=True)["job"]
    diagnostic = "Proof.lean:1:0: error: failed to read file 'Fixture.olean', invalid header"
    payload = dict(ok=False, guard_ok=True, errors=[diagnostic], lean_error_digest=diagnostic,
                   verifiable_fact="Lean rejected the generated source", duration_ms=100, peak_rss_mb=None,
                   backend="lean", compiler_checked=True, diagnostic=diagnostic)
    complete(pool, "legacy", job, payload)
    with db.transaction(write=False) as conn:
        classification, counts, receipt = conn.execute("""SELECT execution_class,counts_toward_job_outcome,
            env_result_json FROM verification_attempts""").fetchone()
    assert (classification, counts) == ("ENV_FAULT", 0)
    result = VerifyResult(**json.loads(receipt))
    assert result.compiler_checked and result.failure_source == "lean_object" and result.verifiable_fact == ""


def test_migration_removes_an_active_legacy_vote_from_a_broken_object(db):
    enqueue(db, "old-quorum", replicas=2)
    diagnostic = "Proof.lean:1:0: error: failed to read file 'Fixture.olean', invalid header"
    receipt = OK | dict(ok=False, backend="lean", compiler_checked=True, errors=[diagnostic],
                        diagnostic=diagnostic, execution_class="LEAN_DIAG")
    with db.transaction() as conn:
        path = db.path
        conn.execute("""UPDATE verification_jobs SET source=?,replicas=?,replica_members='["legacy"]',
                        attempts=1,lease_epoch=1 WHERE job_id='old-quorum'""", ("import Fixture\n" + SOURCE, json.dumps([receipt])))
        conn.execute("""INSERT INTO verification_attempts(job_id,epoch,worker_id,member_id,wait_seconds,retry,
                        finished_at,completion_digest,execution_class,counts_toward_job_outcome)
                        VALUES('old-quorum',1,'old-machine','legacy',0,0,?,'old-digest','LEAN_DIAG',1)""", (time.time(),))
    with closing(ProofMeshDB(path)) as migrated, migrated.transaction(write=False) as conn:
        assert tuple(conn.execute("SELECT replicas,replica_members,lease_epoch FROM verification_jobs").fetchone()) == (
            "[]", "[]", 1)
        digest, classification, counts, payload = conn.execute("""SELECT completion_digest,execution_class,
            counts_toward_job_outcome,env_result_json FROM verification_attempts""").fetchone()
        assert (digest, classification, counts) == ("old-digest", "ENV_FAULT", 0)
        assert json.loads(payload)["failure_source"] == "lean_object"


def test_unbuilt_optional_mathlib_leaves_core_l1_available(db, lean_project):
    project, lean_bin = lean_project
    dep = project / "mathlib"
    dep.mkdir()
    (dep / "lakefile.toml").write_text('name = "mathlib"\n[[lean_lib]]\nname = "Mathlib"\n', encoding="utf-8")
    (dep / "Mathlib.lean").write_text("def fixtureMathlib : Nat := 1\n", encoding="utf-8")
    subprocess.run(["git", "init", "-q", str(dep)], check=True)
    subprocess.run(["git", "-C", str(dep), "add", "lakefile.toml", "Mathlib.lean"], check=True)
    subprocess.run(["git", "-C", str(dep), "-c", "commit.gpgsign=false", "-c", "user.name=Fixture",
                    "-c", "user.email=fixture@example.invalid", "commit", "-qm", "synthetic Lake dependency"], check=True)
    rev = subprocess.check_output(["git", "-C", str(dep), "rev-parse", "HEAD"], text=True).strip()
    (project / "lakefile.toml").write_text(
        f'name = "fixture"\n[[require]]\nname = "mathlib"\ngit = "{dep.as_uri()}"\nrev = "{rev}"\n', encoding="utf-8")
    subprocess.run([lean_bin / "lake", "update"], cwd=project, check=True, timeout=30)
    pool = RemoteVerifier(db, "lean")
    keys, tokens = roster(alice="verifier")
    enqueue_lean(db, "mathlib", "Mathlib")
    enqueue_lean(db, "core")
    with team_server(ProofMeshService(db, pool), tokens) as url:
        worker = worker_for(url, keys["alice"], lean_project)
        assert worker.run_once()
        snapshot = state(pool, "machine")
        assert snapshot["capability_health"] == {"L1": "HEALTHY", "L1_MATHLIB": "SELFCHECK_FAILED"}
        with db.transaction(write=False) as conn:
            assert dict(conn.execute("SELECT job_id,status FROM verification_jobs")) == {"core": "DONE", "mathlib": "QUEUED"}
        subprocess.run([lean_bin / "lake", "build", "Mathlib"], cwd=project, check=True, timeout=30)
        worker._run_selfcheck()
        assert worker.run_once()
        assert state(pool, "machine")["capability_health"]["L1_MATHLIB"] == "HEALTHY"
    assert pool.pool_status()["jobs"]["DONE"] == 2


def test_toolchain_alias_uses_the_running_lean_version(db, lean_project):
    project, _ = lean_project
    (project / "lean-toolchain").write_text("leanprover/lean4:stable\n", encoding="utf-8")
    pool = RemoteVerifier(db, "lean")
    keys, tokens = roster(alice="verifier")
    enqueue_lean(db, "core")
    with team_server(ProofMeshService(db, pool), tokens) as url:
        worker = worker_for(url, keys["alice"], lean_project)
        assert worker.run_once()
        assert state(pool, "machine")["last_selfcheck"]["checks"]["L1"]["lean_version"] == toolchain.VERSION


def test_invalid_pinned_version_does_not_consume_probe(db):
    pool = RemoteVerifier(db, "lean")
    def send(probe):
        return pool.record_heartbeat("pinned", trusted=True, backend="lean", capabilities={
            "toolchain": "leanprover/lean4:v4.36.0", **probe})
    nonce = send(report(None))["selfcheck_challenge"]["id"]
    wrong = report(True, nonce=nonce, extra={"L1": measurement(True) | {"lean_version": "4.35.0"}})
    response = send(wrong)
    assert "selfcheck_accepted" not in response
    assert response["selfcheck_challenge"]["id"] == nonce
    assert send(report(True, nonce=nonce))["selfcheck_accepted"] == nonce


def test_retired_heartbeat_cannot_replace_confirmed_health(db, lean_project):
    pool = RemoteVerifier(db, "lean")
    keys, tokens = roster(alice="verifier")
    with team_server(ProofMeshService(db, pool), tokens) as url:
        retiring = worker_for(url, keys["alice"], lean_project)
        replacement = worker_for(url, keys["alice"], lean_project)
        retiring._run_selfcheck()
        replacement._run_selfcheck()
        confirmed = state(pool, "machine")["selfcheck_due_at"]
        retiring._heartbeat()
        replacement._heartbeat()
        assert state(pool, "machine")["selfcheck_due_at"] == confirmed
        assert state(pool, "machine")["health_status"] == "HEALTHY"
        enqueue_lean(db, "only-current-instance")
        assert retiring._claim_and_execute(0) is False
        assert replacement.run_once()


def test_worker_immediately_reprobes_when_host_loses_confirmed_health(db, lean_project):
    pool = RemoteVerifier(db, "lean")
    keys, tokens = roster(alice="verifier")
    with team_server(ProofMeshService(db, pool), tokens) as url:
        worker = worker_for(url, keys["alice"], lean_project)
        worker._run_selfcheck()
        with db.transaction() as conn:
            conn.execute("UPDATE verifier_workers SET selfcheck_state=NULL WHERE worker_id='machine'")
        worker._heartbeat()
        enqueue_lean(db, "after-state-loss")
        assert worker.run_once()
        assert state(pool, "machine")["health_status"] == "HEALTHY"


def test_nearly_expired_nonce_is_refreshed_before_running_probe(db, lean_project, clock, monkeypatch):
    pool = RemoteVerifier(db, "lean")
    keys, tokens = roster(alice="verifier")
    with team_server(ProofMeshService(db, pool), tokens) as url:
        worker = worker_for(url, keys["alice"], lean_project)
        worker._run_selfcheck()
        deadline = worker._selfcheck_challenge["expires_at"]
        clock.now = deadline - 1
        regular_check = worker._check_compiler
        def check(path, environment):
            result = regular_check(path, environment)
            clock.now = deadline + 1
            return result
        monkeypatch.setattr(worker, "_check_compiler", check)
        worker._run_selfcheck()
        assert worker._selfcheck_result["id"] == worker._selfcheck_reported
        assert state(pool, "machine")["health_status"] == "HEALTHY"


def test_bad_machine_cooldown_and_maintenance_leave_healthy_sibling_available(db):
    pool = RemoteVerifier(db, "mock")
    keys, tokens = roster(alice="verifier", bob="verifier")
    with team_server(ProofMeshService(db, pool), tokens) as url:
        def claim(machine, member="alice"):
            return json.loads(http(url, "/api/verifiers/jobs/claim",
                                   dict(worker_id=machine, backend="mock"), keys[member])[1])["job"]
        enqueue(db, "history")
        complete(pool, "healthy", claim("healthy"), OK, member_id="alice")
        for index in range(3):
            enqueue(db, f"fault-{index}", replicas=2)
            job = claim("broken")
            complete(pool, "broken", job, ENV_FAULT, member_id="alice")
            retry = claim("healthy")
            assert retry and retry["job_id"] == job["job_id"] and retry["lease_epoch"] == 2
            complete(pool, "healthy", retry, OK, member_id="alice")
            assert claim("same-member-unproven") is None
            complete(pool, "other", claim("other", "bob"), OK, member_id="bob")
        assert state(pool, "broken")["health_status"] == "COOLDOWN"
        assert state(pool, "healthy")["health_status"] == "LEGACY"
        pool.set_worker_cooldown("broken", 30, "maintain one machine", actor="admin")
        enqueue(db, "during-maintenance")
        complete(pool, "healthy", claim("healthy"), OK, member_id="alice")
        pool.set_worker_cooldown("broken", None, "release repaired machine", actor="admin")
        enqueue(db, "after-release")
        complete(pool, "healthy", claim("healthy"), OK, member_id="alice")
        assert all(event["worker_id"] == "broken" for event in pool.worker_health_events())


def test_success_does_not_trigger_ratio_cooldown(db):
    from proofmesh.verifier_health import HealthPolicy

    pool = RemoteVerifier(db, "mock", health_policy=HealthPolicy(env_min_samples=4, env_fault_ratio=.49))
    for index, result in enumerate((ENV_FAULT, OK, ENV_FAULT, OK)):
        enqueue(db, f"history-{index}")
        complete(pool, "machine", pool.claim_job("machine", **WORKER)["job"], result)
    assert pool.worker_health_events() == []
    assert state(pool, "machine")["health_status"] == "LEGACY"


def test_member_cooldown_requires_explicit_admin_scope(db):
    pool = RemoteVerifier(db, "mock")
    for worker in ("one", "two"):
        pool.record_heartbeat(worker, member_id="alice", **WORKER)
    keys, tokens = roster(lead="admin", alice="verifier")
    body = dict(worker_id="one", scope="member", duration_seconds=30, reason="member-wide maintenance")
    route = "/api/admin/verifiers/cooldown"
    with team_server(ProofMeshService(db, pool), tokens) as url:
        rejected(403, http, url, route, body, keys["alice"])
        event = json.loads(http(url, route, body, keys["lead"])[1])
        assert (event["scope"], event["member_id"], event["actor"]) == ("member", "alice", "lead")
        assert state(pool, "two")["health_status"] == "COOLDOWN"
        enqueue(db, "queued-during-isolation")
        assert pool.claim_job("new-id", member_id="alice", **WORKER)["job"] is None
        http(url, route, body | {"duration_seconds": None}, keys["lead"])
        assert state(pool, "two")["health_status"] == "LEGACY"
        assert pool.claim_job("two", member_id="alice", **WORKER)["job"]["job_id"] == "queued-during-isolation"
