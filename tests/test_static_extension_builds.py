"""Pin the static Lean artifacts used for an overlay audit, including during worker selection."""

import json
import os
import subprocess
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack

import pytest

from proofmesh import __version__
from proofmesh.overlays import overlay_plan, overlay_profile
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier, VerifyResult
from proofmesh.verifier_inventory import LAKE_SCAN, _scanned_modules
from proofmesh.verifier_modules import worker_supports_imports
from proofmesh.verifier_pool import RemoteVerifier
from proofmesh.worker import VerifierWorker
from test_v20b_decoupled_verifier_pool import SIG, SOURCE, db
from test_v30_module_build import IMAGE, build_pool, finish, lean_result, take_build

MODULE = "Lib.Example"
PUBLISHED = "Conjectures.Demo.Static"
TOOLCHAIN = "leanprover/lean4:v4.36.0"
PROFILE = overlay_profile(TOOLCHAIN, None)
AUDITED = MODULE + "@" + "a" * 64
DIFFERENT = MODULE + "@" + "b" * 64


def heartbeat(pool, worker, builds, **extra):
    capabilities = dict(toolchain=TOOLCHAIN, modules=[MODULE], module_builds=builds,
                        overlay_profiles=dict(L1=PROFILE, L2=PROFILE, AXIOMS=PROFILE))
    capabilities.update(extra)
    pool.record_heartbeat(worker, backend="lean", trusted=True, worker_version=__version__,
                          capabilities=capabilities, member_id="owner")


def claim(pool, worker, kind):
    return pool.claim_job(worker, member_id="owner", backend="lean", trusted=True, kinds=[kind])["job"]


def wait_for_job(pool):
    with pool._cond:
        assert pool._cond.wait_for(lambda: pool.pool_status()["jobs"]["QUEUED"] == 1, timeout=3)


def complete(pool, job, worker):
    pool.complete_job(job["job_id"], worker, job["lease_epoch"], lean_result(), trusted=True, member_id="owner")


def test_publication_and_downstream_checks_use_the_same_static_build(db, monkeypatch):
    pool = RemoteVerifier(db, "lean", l1_timeout=6)
    svc = ProofMeshService(db, pool)
    svc.create_task(PUBLISHED, "True", allowed_imports=[MODULE], task_id="up")
    with db.transaction() as conn:
        conn.execute("UPDATE tasks SET status='MERGED',merge_version=1,merged_source=? WHERE task_id='up'",
                     (f"import {MODULE}\ntheorem {PUBLISHED} : True := by trivial\n",))
    heartbeat(pool, "old", [])
    with pytest.raises(ValueError, match="build identities"):
        pool.publish_module("up", toolchain=TOOLCHAIN)
    heartbeat(pool, "auditor", [AUDITED])
    with ThreadPoolExecutor(1) as executor:
        publishing = executor.submit(pool.publish_module, "up", toolchain=TOOLCHAIN)
        wait_for_job(pool)
        heartbeat(pool, "other", [DIFFERENT])
        assert claim(pool, "old", "AXIOMS") is None
        assert claim(pool, "other", "AXIOMS") is None
        audit = claim(pool, "auditor", "AXIOMS")
        assert audit["required_imports"] == [AUDITED]
        complete(pool, audit, "auditor")
        ref = publishing.result()["module_ref"]
        assert pool.module_source(ref)["static_imports"] == {MODULE: "a" * 64}

        source = f"import {PUBLISHED}\n" + SOURCE
        request = executor.submit(pool.verify, source, SIG, allowed_imports=[PUBLISHED])
        wait_for_job(pool)
        assert claim(pool, "other", "L1") is None and claim(pool, "old", "L1") is None
        job = claim(pool, "auditor", "L1")
        assert job["required_imports"] == [AUDITED] and job["overlay_modules"] == [ref]
        complete(pool, job, "auditor")
        assert request.result().ok

    # Local image selection can change between the last heartbeat and actual execution.
    monkeypatch.setattr(Verifier, "resolve_compile_sandbox", lambda self: "docker")
    monkeypatch.setattr("proofmesh.worker.local_environment_id", lambda *args, **kwargs: "sha256:" + "d" * 64)
    monkeypatch.setattr("proofmesh.worker.local_inventory",
                        lambda *args, **kwargs: dict(toolchain=TOOLCHAIN, modules=[MODULE], module_builds=[DIFFERENT]))
    monkeypatch.setattr("proofmesh.worker.project_inventory",
                        lambda *args, **kwargs: dict(toolchain=TOOLCHAIN, modules=[MODULE], module_builds=[DIFFERENT]))
    worker = VerifierWorker("http://127.0.0.1", backend="lean", l1_sandbox="docker", l1_image="test")
    with ExitStack() as stack, pytest.raises(ValueError, match="differs from the audited build"):
        worker._job_overlays(job, stack)


@pytest.mark.parametrize("produced", [AUDITED, DIFFERENT])
def test_missing_pinned_static_artifact_builds_by_module_name(build_pool, produced):
    pool = build_pool
    baseline = dict(build=True, modules_image=IMAGE, modules_baseline_id=pool.policy().baseline_id)
    heartbeat(pool, "builder", [], modules=[], **baseline)
    with ThreadPoolExecutor(1) as executor:
        result = executor.submit(pool._check, SOURCE, SIG, False, None, [], False,
                                 overlay=([], [AUDITED], PROFILE))
        build = take_build(pool)
        assert build["module"] == MODULE
        heartbeat(pool, "builder", [produced], **baseline)
        finish(pool, build, True)
        job = claim(pool, "builder", "L1")
        if produced == AUDITED:
            assert job["required_imports"] == [AUDITED]
            complete(pool, job, "builder")
            assert result.result(timeout=2).ok
        else:
            assert job is None and "differs from its audited static build" in result.result(timeout=2).errors[0]


def test_certificate_and_l2_match_their_own_installed_static_builds(db):
    pool = RemoteVerifier(db, "lean")
    heartbeat(pool, "node", [AUDITED], l2_modules=[MODULE], l2_module_builds=[DIFFERENT],
              certificate_modules=[MODULE], certificate_module_builds=[DIFFERENT])
    with db.transaction(write=False) as conn:
        for kind, certificate, expected in (("L1", False, AUDITED), ("L2", False, DIFFERENT), ("L1", True, DIFFERENT)):
            match = worker_supports_imports(":kind", ":required", certificate=certificate)
            for ref in (AUDITED, DIFFERENT):
                row = conn.execute(f"SELECT {match} FROM verifier_workers AS worker",
                                   dict(kind=kind, required=json.dumps([ref]))).fetchone()
                assert bool(row[0]) == (ref == expected)


@pytest.mark.skipif(os.name != "posix", reason="Docker and bwrap inventory scans run a POSIX shell")
def test_scan_hashes_selected_library_and_companion_artifacts(tmp_path):
    first, second = (tmp_path / name for name in ("first library", "second library"))
    for directory, contents in ((first, b"first"), (second, b"shadowed")):
        (directory / "Lib").mkdir(parents=True)
        (directory / "Lib/Example.olean").write_bytes(contents)

    def scan(*libraries, stems=()):
        env = dict(os.environ, LEAN_PATH=os.pathsep.join(map(str, libraries)), LEAN_SYSROOT="")
        data = subprocess.check_output(["sh", "-c", LAKE_SCAN, "sh", *stems], env=env)
        result = _scanned_modules(data.decode())
        assert result["modules"] == [MODULE]
        return result["module_builds"]

    original = scan(first, second)
    assert len(original) == 1 and original[0].startswith(MODULE + "@")
    assert original == scan(first) == scan(first, second, stems=["Lib/Example"])
    assert scan(second, first) != original
    (first / "Lib/Example.olean.private").write_bytes(b"private declarations")
    assert scan(first, second) != original


def test_old_registered_name_only_static_build_requires_new_audit(db, monkeypatch):
    pool = RemoteVerifier(db, "lean")
    service = ProofMeshService(db, pool)
    service.create_task(PUBLISHED, "True", task_id="up")
    with db.transaction() as conn:
        conn.execute("UPDATE tasks SET status='MERGED',merge_version=1,merged_source=? WHERE task_id='up'",
                     (f"theorem {PUBLISHED} : True := by trivial\n",))
    monkeypatch.setattr(pool, "_check", lambda *args, **kwargs: VerifyResult(**lean_result()))
    ref = pool.publish_module("up", toolchain=TOOLCHAIN)["module_ref"]
    with db.transaction() as conn:
        conn.execute("UPDATE verifier_modules SET static_imports=? WHERE module_name=?", (json.dumps([MODULE]), PUBLISHED))
        with pytest.raises(ValueError, match="re-audit"):
            overlay_plan(conn, [PUBLISHED], {PUBLISHED: ref.partition("@")[2]})
