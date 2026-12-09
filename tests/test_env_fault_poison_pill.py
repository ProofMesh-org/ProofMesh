"""Regression coverage for missing imports and bounded ENV_FAULT retries."""

import json
import time
from contextlib import closing
from dataclasses import asdict

import pytest

from proofmesh import verifier
from proofmesh.db import ProofMeshDB, env_fault_attempt_limit
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier, VerifyResult
from proofmesh.verifier_pool import RemoteVerifier


SOURCE = "theorem proofMeshCheck : True := by trivial\n"
SIGNATURE = "theorem proofMeshCheck : True"
MODULE = "Mathlib.NumberTheory.PrimeNumberTheorem"
PREFIX = "verifier dependency missing: "


@pytest.fixture(autouse=True)
def default_env_fault_limit(monkeypatch):
    monkeypatch.delenv("PROOFMESH_MAX_ENV_FAULT_ATTEMPTS", raising=False)


@pytest.fixture
def db(tmp_path):
    with closing(ProofMeshDB(tmp_path / "board.db")) as board:
        yield board


def missing_import_result(module=MODULE):
    diagnostic = (
        "Proof.lean:1:0: error: object file "
        f"'/project/.lake/packages/mathlib/.lake/build/lib/lean/{module.replace('.', '/')}.olean' "
        f"of module {module} does not exist\n"
    )
    result = VerifyResult.failure("lean", PREFIX + diagnostic)
    result.execution_class = "ENV_FAULT"
    result.retryable = True
    result.counts_toward_job_outcome = False
    return result


def enqueue_lean(db, job_id="missing-import", *, max_attempts=1):
    source = f"import {MODULE}\n" + SOURCE
    with db.transaction() as conn:
        conn.execute("""INSERT INTO verification_jobs(job_id,kind,backend,source,expected_signature,
            allowed_imports,required_imports,requires_mathlib,created_at,max_attempts)
            VALUES(?,'L1','lean',?,?,?,?,1,?,?)""",
                     (job_id, source, SIGNATURE, json.dumps([MODULE]), "[]", time.time(), max_attempts))
    return source


def heartbeat(pool, worker_id, *, mathlib=False):
    pool.record_heartbeat(
        worker_id, trusted=True, backend="lean", worker_version="2.12.0",
        capabilities={"modules": ["Lib.Fixture"], "toolchain": "leanprover/lean4:v4.36.0",
                      "mathlib_available": mathlib},
    )


def complete(pool, worker_id, job, result):
    return pool.complete_job(job["job_id"], worker_id, job["lease_epoch"], asdict(result), trusted=True)


@pytest.mark.parametrize("built", [False, True], ids=["root-missing", "root-built"])
def test_local_missing_direct_import_checks_root_package(tmp_path, monkeypatch, built):
    library = tmp_path / ".lake/packages/mathlib/.lake/build/lib/lean"
    missing = library / MODULE.replace(".", "/")
    missing = missing.with_suffix(".olean")
    if built:
        root = library / "Mathlib.olean"
        root.parent.mkdir(parents=True)
        root.write_bytes(b"fixture")

    def execute(cmd, *, output, **kwargs):
        output.write(
            f"{cmd[-1]}:1:0: error: object file '{missing}' of module {MODULE} does not exist\n".encode()
        )
        return 1, None

    monkeypatch.setattr(verifier, "run_compiler", execute)
    compiler = verifier.Verifier("lean", project_dir=tmp_path, l1_sandbox="none", unsafe_host_l1=True)
    result = compiler.verify(f"import {MODULE}\n" + SOURCE, SIGNATURE, allowed_imports={MODULE})

    if built:
        assert result.execution_class == "LEAN_DIAG"
        assert result.compiler_checked and result.counts_toward_job_outcome
        assert not result.retryable and not result.diagnostic.startswith(PREFIX)
    else:
        assert result.execution_class == "ENV_FAULT"
        assert not result.compiler_checked and not result.counts_toward_job_outcome
        assert result.retryable and result.diagnostic.startswith(PREFIX)


def test_host_reclassifies_legacy_missing_import_from_worker_inventory(db):
    pool = RemoteVerifier(db, "lean")
    heartbeat(pool, "legacy", mathlib=True)
    enqueue_lean(db)
    job = pool.claim_job("legacy", backend="lean", trusted=True)["job"]

    complete(pool, "legacy", job, missing_import_result())

    with db.transaction(write=False) as conn:
        stored = conn.execute("SELECT status,execution_class,result_json FROM verification_jobs").fetchone()
        attempt = conn.execute("SELECT execution_class,counts_toward_job_outcome,env_result_json FROM verification_attempts").fetchone()
        worker = conn.execute("SELECT env_streak,jobs_failed_env FROM verifier_workers WHERE worker_id='legacy'").fetchone()
    result = json.loads(stored["result_json"])
    assert stored["status"] == "DONE" and stored["execution_class"] == "LEAN_DIAG"
    assert result["compiler_checked"] and result["counts_toward_job_outcome"]
    assert not result["retryable"] and not result["diagnostic"].startswith(PREFIX)
    assert tuple(attempt) == ("LEAN_DIAG", 1, None)
    assert tuple(worker) == (0, 0)
    assert pool.pool_status()["jobs"]["DONE"] == 1
    assert pool.pool_status()["jobs"]["QUEUED"] == 0


def test_host_reclassifies_same_missing_import_reported_by_two_workers(db):
    pool = RemoteVerifier(db, "lean")
    heartbeat(pool, "first")
    heartbeat(pool, "second")
    enqueue_lean(db)
    first = pool.claim_job("first", backend="lean", trusted=True)["job"]
    complete(pool, "first", first, missing_import_result())
    with db.transaction(write=False) as conn:
        assert conn.execute("SELECT status FROM verification_jobs").fetchone()[0] == "QUEUED"

    second = pool.claim_job("second", backend="lean", trusted=True)["job"]
    complete(pool, "second", second, missing_import_result())

    with db.transaction(write=False) as conn:
        assert tuple(conn.execute("SELECT status,execution_class FROM verification_jobs").fetchone()) == ("DONE", "LEAN_DIAG")
        assert [tuple(row) for row in conn.execute(
            "SELECT worker_id,execution_class FROM verification_attempts ORDER BY epoch"
        )] == [("first", "ENV_FAULT"), ("second", "LEAN_DIAG")]
        assert conn.execute("SELECT env_streak FROM verifier_workers WHERE worker_id='second'").fetchone()[0] == 0


def test_env_fault_retries_defer_then_fail_with_async_submission(db, monkeypatch):
    monkeypatch.setenv("PROOFMESH_MAX_ENV_FAULT_ATTEMPTS", "2")
    assert env_fault_attempt_limit(3) == 3
    pool = RemoteVerifier(db, "mock")
    service = ProofMeshService(db, Verifier("mock"))
    service.create_task("Conjectures.Demo.EnvFaultCap", "True", task_id="envcap", root_node_id="root")
    lease = service.claim_node("root", "alice", model_id="gpt-5.4")
    service.verifier = pool
    with db.transaction() as conn:
        conn.execute("""INSERT INTO submission_attempts(operation,member_id,agent_id,node_id,lease_epoch,
            submission_id,request_digest,state,created_at,updated_at)
            VALUES('submit_proof','alice','alice','root',?,'first','digest','RUNNING',?,?)""",
                     (lease["lease_epoch"], time.time(), time.time()))
        conn.execute("""INSERT INTO verification_jobs(job_id,kind,backend,source,expected_signature,created_at,
            max_attempts,submission_operation,submission_member_id,submission_agent_id,node_id,submission_lease_epoch,
            submission_id,submission_request_digest)
            VALUES('capped','L1','mock',?,?,?,1,'submit_proof','alice','alice','root',?,'first','digest')""",
                     (SOURCE, SIGNATURE, time.time(), lease["lease_epoch"]))
    fault = VerifyResult.failure("mock", "docker: Cannot connect to the Docker daemon")

    pool.record_heartbeat("first", trusted=True, backend="mock")
    first = pool.claim_job("first", trusted=True, backend="mock")["job"]
    complete(pool, "first", first, fault)
    with db.transaction(write=False) as conn:
        assert tuple(conn.execute("SELECT status FROM verification_jobs").fetchone()) == ("QUEUED",)
        assert tuple(conn.execute("SELECT state FROM submission_attempts").fetchone()) == ("QUEUED",)

    pool.record_heartbeat("second", trusted=True, backend="mock")
    second = pool.claim_job("second", trusted=True, backend="mock")["job"]
    complete(pool, "second", second, fault)
    with db.transaction(write=False) as conn:
        job = conn.execute("SELECT status,source,completed_at,execution_class,result_json FROM verification_jobs").fetchone()
        submission = conn.execute("SELECT state FROM submission_attempts").fetchone()
        attempts = conn.execute("SELECT execution_class FROM verification_attempts ORDER BY epoch").fetchall()
    assert job["status"] == "FAILED" and job["source"] == "" and job["completed_at"] is not None
    assert job["execution_class"] == "ENV_FAULT"
    assert json.loads(job["result_json"])["execution_class"] == "ENV_FAULT"
    assert submission[0] == "FAILED"
    assert [row[0] for row in attempts] == ["ENV_FAULT", "ENV_FAULT"]
    assert pool.pool_status()["jobs"]["QUEUED"] == 0
