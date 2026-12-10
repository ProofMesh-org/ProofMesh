"""Verify audited publication, content addressing and isolated worker overlays."""

import json
import os
import shutil
import subprocess
from concurrent.futures import ThreadPoolExecutor
from dataclasses import asdict
from pathlib import Path

import pytest

from lean_probe import lake_usable
from proofmesh.overlays import OverlayCache, module_manifest, overlay_plan, overlay_profile, sha256
from proofmesh import __version__, verifier as verifier_module
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier, build_l1_bwrap_command
from proofmesh.verifier_pool import RemoteVerifier
from proofmesh.worker import VerifierWorker
from test_mcp_and_merger import http
from test_v02_ops import team_server
from test_v20a_multi_planner_dispatch import roster
from test_v20b_decoupled_verifier_pool import SIG, SOURCE, db, rejected


UPSTREAM = "Conjectures.Demo.OverlayUpstream"
TOOLCHAIN = "leanprover/lean4:v4.36.0"


def test_private_cache_checks_digest_and_uses_exact_versions(tmp_path):
    cache = OverlayCache(tmp_path / "overlays")
    profile = overlay_profile(TOOLCHAIN, None)
    runtime = ["fixture"]
    manifests = {}
    builds = []
    for source in ("first version", "second version"):
        digest = sha256(source.encode())
        manifests[f"{UPSTREAM}@{digest}"] = dict(module_name=UPSTREAM, content_sha256=digest, source=source,
                                                toolchain=TOOLCHAIN, mathlib_rev=None, dependencies=[])

    def compile_module(source, output, relative, dependencies):
        assert not dependencies
        text = (source / relative.with_suffix(".lean")).read_text(encoding="utf-8")
        (output / relative.with_suffix(".olean")).write_text(text, encoding="utf-8")
        builds.append(text)

    first, second = manifests
    first_path, = cache.prepare([first], profile, runtime, manifests.__getitem__, compile_module)
    second_path, = cache.prepare([second], profile, runtime, manifests.__getitem__, compile_module)
    assert first_path != second_path
    assert cache.prepare([first], profile, runtime, manifests.__getitem__, compile_module) == [first_path]
    assert builds == ["first version", "second version"]
    manifests[first]["source"] = "tampered"
    with pytest.raises(ValueError, match="invalid overlay source"):
        cache.prepare([first], profile, runtime, manifests.__getitem__, compile_module)


def test_overlay_injection_uses_bwrap_binds_or_leading_lean_path(tmp_path, monkeypatch):
    selected, excluded = tmp_path / "selected", tmp_path / "excluded"
    source, output = tmp_path / "source", tmp_path / "output"
    relative = Path("Conjectures/Demo/OverlayUpstream")

    # Bare metal without a container: bwrap binds the private cache read-only.
    command = build_l1_bwrap_command(source, lean_bin=None, project_dir=None, memory="8g", pids_limit=64,
                                     use_systemd_scope=False, overlays=[selected])
    assert str(selected.resolve()) in " ".join(command) and str(excluded.resolve()) not in " ".join(command)
    assert "/tmp/proofmesh-overlay-0" in " ".join(command)
    assert command[command.index(str(selected.resolve())) - 1] == "--ro-bind"
    assert "--remount-ro" in command and "--unshare-all" in command
    compiling = build_l1_bwrap_command(source, lean_bin=None, project_dir=None, memory="8g", pids_limit=64,
                                       use_systemd_scope=False, overlay_build=(output, relative))
    assert "/tmp/proofmesh-output/Conjectures/Demo/OverlayUpstream.olean" in compiling
    assert compiling[compiling.index(str(output.resolve())) - 1] == "--bind"

    # In-place execution (the container is the sandbox) prepends LEAN_PATH instead.
    seen = []

    def fake_run(cmd, **kwargs):
        seen.append((cmd, kwargs))
        kwargs["output"].write(b"'goal' does not depend on any axioms\n")
        return 0, None

    monkeypatch.setattr(verifier_module, "run_compiler", fake_run)
    verifier = Verifier("lean", project_dir=tmp_path, l1_sandbox="none", unsafe_host_l1=True)
    with verifier_module.lean_overlays([selected]):
        assert verifier.verify("theorem goal : True := by trivial", "theorem goal : True").ok
    command, options = seen[0]
    assert command[:3] == ["lake", "env", "lean"]
    assert options["lean_path"] == (selected,)
    assert not any("/tmp/proofmesh-overlay" in part for part in command)

    source_dir, output_dir = tmp_path / "module-source", tmp_path / "module-output"
    (source_dir / relative.parent).mkdir(parents=True)
    (source_dir / relative.with_suffix(".lean")).write_text("theorem fixture : True := by trivial\n",
                                                            encoding="utf-8")
    seen.clear()
    verifier.compile_overlay(source_dir, output_dir, relative, [selected])
    command, options = seen[0]
    assert command[:3] == ["lake", "env", "lean"]
    assert command[command.index("-R") + 1] == str(source_dir)
    assert command[command.index("-o") + 1] == str(output_dir / relative.with_suffix(".olean"))
    assert options["lean_path"] == (selected,)
    assert options["local"] is True


def test_overlay_plan_rejects_transitive_version_conflicts(db):
    bridge = "Conjectures.Demo.OverlayBridge"
    first, second, third = (sha256(part.encode()) for part in ("one", "two", "three"))
    with db.transaction() as conn:
        for name, digest, dependencies in ((UPSTREAM, first, []), (UPSTREAM, second, []),
                                           (bridge, third, [f"{UPSTREAM}@{first}"])):
            conn.execute("INSERT INTO verifier_modules VALUES(?,?,?,?,?,?,?)",
                         (name, digest, "fixture", TOOLCHAIN, None, json.dumps(dependencies), json.dumps({"ResearchSupport.GRH": "a" * 64})))
        assert overlay_plan(conn, [bridge], {bridge: third}) == (
            [f"{UPSTREAM}@{first}", f"{bridge}@{third}"], ["ResearchSupport.GRH@" + "a" * 64], overlay_profile(TOOLCHAIN, None))
        with pytest.raises(ValueError, match="conflicting overlay versions"):
            overlay_plan(conn, [UPSTREAM, bridge], {UPSTREAM: second, bridge: third})

    module = "Conjectures.Demo.Goal"
    service = ProofMeshService(db, RemoteVerifier(db, "lean", l2_enabled=True))
    imports = [UPSTREAM, bridge]
    with pytest.raises(ValueError, match="conflicting overlay versions"):
        service.create_task(module, "True", imports=imports, task_id="conflict")
    service.create_task(module, "True", imports=imports, task_id="historical", overlay_pins={UPSTREAM: first})
    with db.transaction(write=False) as conn:
        pins = conn.execute("SELECT overlay_pins FROM tasks WHERE task_id='historical'").fetchone()[0]
        assert json.loads(pins) == {bridge: third, UPSTREAM: first}
    for override in ({UPSTREAM: "0" * 64}, {UPSTREAM: "invalid"}, {"Unknown": first}):
        with pytest.raises(ValueError, match="overlay"):
            service.create_task(module, "True", imports=imports, overlay_pins=override)
    # An offline but independently satisfiable leaf can later acquire sibling imports at merge.
    service.create_task(module, "True", imports=[bridge], allowed_imports=imports, task_id="siblings")
    merged = "".join(f"import {name}\n" for name in imports) + f"theorem {module} : True := by trivial\n"
    with db.transaction() as conn:
        assert not conn.execute("SELECT 1 FROM tasks WHERE task_id='conflict'").fetchone()
        conn.execute("UPDATE nodes SET status='VERIFIED',verified_body='by trivial',imports=? WHERE task_id='siblings'",
                     (json.dumps(imports),))
        assert service._merge_if_ready(conn, {"task_id": "siblings"}) is None
        row = conn.execute("SELECT status,merge_error FROM tasks WHERE task_id='siblings'").fetchone()
        assert row["status"] == "MERGE_FAILED" and "conflicting overlay versions" in row["merge_error"]
        assert not conn.execute("SELECT 1 FROM certificate_jobs WHERE task_id='siblings'").fetchone()
        conn.execute("UPDATE tasks SET status='MERGED', merged_source=?,merge_version=1 WHERE task_id='siblings'", (merged,))
    result = service.run_preflight("siblings")
    assert not result["ok"] and "conflicting overlay versions" in result["lean_error_digest"]
    with db.transaction() as conn:
        assert tuple(conn.execute("SELECT status, merge_error FROM tasks WHERE task_id='siblings'").fetchone()) == (
            "MERGED", result["lean_error_digest"])


def test_audited_version_includes_build_environment(db, monkeypatch):
    pool = RemoteVerifier(db, "lean", l2_enabled=True)
    service = ProofMeshService(db, pool)
    service.create_task(UPSTREAM, "True", task_id="up")
    source = f"theorem {UPSTREAM} : True := by trivial\n"
    with db.transaction() as conn:
        conn.execute("UPDATE tasks SET merged_source=?,merge_version=1,status='MERGED' WHERE task_id='up'", (source,))

    def audit(*args, **kwargs):
        return verifier_module.VerifyResult(True, True, [], "", "", 1, None, "lean", True)

    with monkeypatch.context() as patch:
        patch.setattr(pool, "_check", audit)
        refs = [pool.publish_module("up", toolchain=toolchain)["module_ref"]
                for toolchain in (TOOLCHAIN, TOOLCHAIN + "-other", TOOLCHAIN)]
    assert refs[0] == refs[2] and refs[0] != refs[1]
    with db.transaction(write=False) as conn:
        for ref in refs:
            manifest = module_manifest(conn, ref)
            assert manifest["version_sha256"] == ref.split("@")[1]
            assert manifest["content_sha256"] == sha256(source.encode())
    name = "Conjectures.Demo.Downstream"
    service.create_task(name, "True", task_id="down", imports=[UPSTREAM], overlay_pins={UPSTREAM: refs[0].split("@")[1]})
    with db.transaction() as conn:
        conn.execute("UPDATE tasks SET merged_source=?,merge_version=1,status='MERGED' WHERE task_id='down'",
                     (f"import {UPSTREAM}\ntheorem {name} : True := by trivial\n",))
    failure = service.run_preflight("down")
    assert not failure["ok"] and "overlay" in failure["lean_error_digest"]
    with db.transaction(write=False) as conn:
        assert conn.execute("SELECT status FROM tasks WHERE task_id='down'").fetchone()[0] == "MERGED"
    monkeypatch.setattr(pool, "_check", audit)
    assert pool.publish_module("down", toolchain=TOOLCHAIN)["dependencies"] == [refs[0]]


def test_overlay_routing_checks_profile_at_enqueue_and_claim(db):
    pool = RemoteVerifier(db, "lean", l1_timeout=5)
    digest = sha256(b"fixture")
    with db.transaction() as conn:
        conn.execute("INSERT INTO verifier_modules VALUES(?,?,?,?,?,?,?)",
                     (UPSTREAM, digest, "fixture", TOOLCHAIN, None, "[]", "[]"))

    def heartbeat(worker_id, revision):
        pool.record_heartbeat(worker_id, trusted=True, backend="lean", worker_version=__version__,
                              capabilities={"kinds": ["L1"], "toolchain": TOOLCHAIN,
                                            "modules": [UPSTREAM],
                                            "overlay_profiles": {"L1": overlay_profile(TOOLCHAIN, revision)}})

    def verify():
        return pool.verify(f"import {UPSTREAM}\n{SOURCE}", SIG, target_module="Conjectures.Demo.Goal",
                           allowed_imports=[UPSTREAM])

    heartbeat("other", "a" * 40)
    failure = verify()
    assert not failure.ok and "overlay toolchain and Mathlib revision" in failure.lean_error_digest
    heartbeat("matched", None)
    with ThreadPoolExecutor(1) as clients:
        pending = clients.submit(verify)
        with pool._cond:
            assert pool._cond.wait_for(lambda: pool.pool_status()["jobs"]["QUEUED"] == 1, timeout=2)
        assert pool.claim_job("other", trusted=True, backend="lean")["job"] is None
        job = pool.claim_job("matched", trusted=True, backend="lean")["job"]
        assert job["overlay_modules"] == [f"{UPSTREAM}@{digest}"]
        result = verifier_module.VerifyResult(True, True, [], "", "", 1, None, "lean", True)
        pool.complete_job(job["job_id"], "matched", job["lease_epoch"], asdict(result), trusted=True)
        assert pending.result().ok


@pytest.mark.parametrize("sandbox", ["local-fixture", pytest.param("bwrap", marks=pytest.mark.skipif(
    os.name == "nt" or not lake_usable(), reason="requires Lean and Linux bwrap"))])
def test_audited_overlays_are_downloaded_and_old_tasks_keep_pins(db, tmp_path, monkeypatch, sandbox):
    project = tmp_path / "project"
    project.mkdir()
    (project / "lean-toolchain").write_text(TOOLCHAIN + "\n", encoding="utf-8")
    options = {"l1_sandbox": sandbox}
    if sandbox == "bwrap":
        version = subprocess.run(["lean", "--version"], cwd=project, capture_output=True, text=True, timeout=30)
        if "version 4.36.0," not in version.stdout:
            pytest.skip("requires installed Lean 4.36.0")
    if sandbox == "local-fixture":
        image_id = "sha256:" + "a" * 64
        options = {"l1_sandbox": "none", "unsafe_host_l1": True}
        inventory = dict(toolchain=TOOLCHAIN, modules=["Std"], module_builds=[])
        monkeypatch.setattr("proofmesh.worker.local_environment_id", lambda *args, **kwargs: image_id)
        monkeypatch.setattr("proofmesh.worker.local_inventory", lambda *args, **kwargs: dict(inventory))
        monkeypatch.setattr("proofmesh.worker.project_inventory", lambda *args, **kwargs: dict(inventory))

        def compile_overlay(self, source, output, relative, dependencies, **kwargs):
            (output / relative.with_suffix(".olean")).write_bytes((source / relative.with_suffix(".lean")).read_bytes())

        def compile_source(self, source, l2, allow_sorry, audit_target=None, **kwargs):
            paths = verifier_module._overlay_paths.get()
            if f"import {UPSTREAM}" in source:
                path, = paths
                assert verifier_module._overlay_image.get() == image_id
                artifact = path / Path(*UPSTREAM.split(".")).with_suffix(".olean")
                statement = "True" if "OverlayOld" in source else "1 = 1"
                assert statement in artifact.read_text(encoding="utf-8")
            else:
                assert not paths
            return [], True, None

        monkeypatch.setattr(verifier_module.Verifier, "compile_overlay", compile_overlay)
        monkeypatch.setattr(verifier_module.Verifier, "_compile", compile_source)
    keys, tokens = roster(operator="admin", verifier="verifier", prover="prover")
    cache = tmp_path / "overlay-cache"
    pool = RemoteVerifier(db, "lean", l1_timeout=25)
    service = ProofMeshService(db, pool)
    with team_server(service, tokens) as base:
        try:
            worker = VerifierWorker(base, token=keys["verifier"], backend="lean", project_dir=project,
                                    overlay_cache=cache, poll_wait=1, selfcheck_interval=0, **options)
        except ValueError as exc:
            if sandbox != "bwrap" or "bwrap requires" not in str(exc) or os.getenv("PROOFMESH_REQUIRE_OVERLAY_TEST") == "1":
                raise
            pytest.skip("requires bwrap and user cgroup limits")
        with worker:
            worker._heartbeat()

            def create(task_id, name, statement, imports=None):
                service.create_task(name, statement, imports=imports, task_id=task_id, root_node_id=task_id + "Root")

            def prove(task_id, proof):
                node = task_id + "Root"
                service.claim_node(node, "prover", model_id="gpt-5.4")
                result = service.submit_proof(node, "prover", proof)
                assert result["ok"], result["errors"]

            def publish(task_id):
                data = dict(task_id=task_id, toolchain=TOOLCHAIN)
                rejected(403, http, base, "/api/admin/modules", data, keys["prover"])
                return json.loads(http(base, "/api/admin/modules", data, keys["operator"])[1])["module_ref"]

            create("upOne", UPSTREAM, "True")
            rejected(400, http, base, "/api/admin/modules", dict(task_id="upOne", toolchain=TOOLCHAIN), keys["operator"])
            prove("upOne", "by trivial")
            first = publish("upOne")
            create("oldDown", "Conjectures.Demo.OverlayOld", "True", [UPSTREAM])
            create("upTwo", UPSTREAM, "1 = 1")
            prove("upTwo", "by rfl")
            second = publish("upTwo")
            assert first != second and publish("upOne") == first
            create("newDown", "Conjectures.Demo.OverlayNew", "1 = 1", [UPSTREAM])
            prove("newDown", f"by exact {UPSTREAM}")
            prove("oldDown", f"by exact {UPSTREAM}")
            assert {path.name for path in cache.iterdir()} == {first, second}
            assert not list(project.rglob("*olean"))
            worker._heartbeat()
            online = service.get_cluster_live()["leaderboards"]["verifiers"]
            assert set(online[0]["cached_overlays"]) == {first, second}
            route = "/api/modules/" + first
            rejected(401, http, base, route, None, None)
            rejected(403, http, base, route, None, keys["prover"])
            payload = json.loads(http(base, route, token=keys["verifier"])[1])
            assert sha256(payload["source"].encode()) == payload["content_sha256"]
            assert payload["version_sha256"] == first.partition("@")[2]
            with db.transaction(write=False) as conn:
                jobs = conn.execute("SELECT overlay_modules,allow_sorry FROM verification_jobs WHERE overlay_modules!='[]' ORDER BY seq").fetchall()
            assert [json.loads(row[0]) for row in jobs if row[1]] == [[first], [second]]
            assert [json.loads(row[0]) for row in jobs if not row[1]] == [[second], [first]]
