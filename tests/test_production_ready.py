import json
import logging
import shutil
import subprocess
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing

import pytest

from test_v28_p0_security_2_4 import peer_value

from proofmesh.db import ProofMeshDB
from proofmesh.demo_task import MODULE
from proofmesh.merger import obligation
from proofmesh.rpc import tool_definition
from proofmesh.service import ProofMeshService, proposition
from proofmesh.verifier import Verifier, signature_present


STATEMENT = "∀ n : Nat,\n  let m := n + 1\n  m = n + 1"
LI_LIU = "ResearchSupport.Defs.LiLiu"
SIBLING_HELPERS = """private def bump (n : Nat) := n + 1
@[simp] private lemma aux (n : Nat) : bump n = n + 1 := rfl"""


def children(*names):
    return [{"node_id": n, "statement": STATEMENT} for n in names]


def test_frozen_multiline_contract():
    source, sig = obligation("goal", STATEMENT, [], "by trivial")
    assert signature_present(source, sig)
    assert not signature_present(source.replace("m = n + 1", "m = n + 2"), sig)
    assert not signature_present(f"/- nested /- ... -/\n{source}-/", sig)
    for helper in [sig + " := by trivial", "private theorem goal : True := by trivial"]:
        forged, _ = obligation("goal", STATEMENT, [], "by trivial", helpers=helper)
        assert not Verifier("mock").verify(forged, sig).ok
    with pytest.raises(ValueError, match="comment"):
        obligation("goal", STATEMENT, [], "by trivial", helpers="/- open comment")
    for bad in ("", "True -- x", "True /-", "True -/", "True) := by trivial\nexample : (True", "é" * 8193):
        with pytest.raises(ValueError):
            proposition(bad)
    assert proposition(" " + STATEMENT + "\r\n ") == STATEMENT
    assert len(proposition("True" + " " * (16384 - 8) + "→T").encode()) == 16384

    verifier = Verifier("mock")
    sig = "theorem goal : True"
    assert verifier.verify(sig + " := by trivial", sig).ok
    for source in ("theorem goal : False := by trivial",
                   f"/- /- nested -/\n{sig} :=\n-/\ntheorem goal : False := by trivial",
                   f"-- {sig} :=\ntheorem goal : False := by trivial"):
        assert not verifier.verify(source, sig).ok
    assert not verifier.verify(sig + " := by sorry", sig).guard_ok
    assert verifier.verify(sig + " := by sorry", sig, allow_sorry=True).ok


def test_mock_backend_requires_an_explicit_request(monkeypatch, caplog):
    """A host without Lean must fail loudly instead of quietly compiling nothing."""
    for name in ("PROOFMESH_LEAN_BIN", "PROOFMESH_L1_IMAGE", "PROOFMESH_L1_SANDBOX"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setattr(shutil, "which", lambda *args, **kwargs: None)
    with pytest.raises(ValueError, match="verifier-backend mock"):
        Verifier()
    with caplog.at_level(logging.WARNING):
        assert Verifier("mock").backend == "mock"
    assert "MOCK BACKEND" in caplog.text
    assert Verifier("lean", l1_sandbox="none", unsafe_host_l1=True).backend == "lean"


def test_service_default_verifier_follows_backend_selection(monkeypatch, tmp_path):
    """An omitted verifier must not pin the service to mock when a Lean toolchain is present."""
    for name in ("PROOFMESH_LEAN_BIN", "PROOFMESH_L1_IMAGE", "PROOFMESH_L1_SANDBOX", "PROOFMESH_L2_IMAGE",
                 "PROOFMESH_MODEL_TIERS_FILE"):
        monkeypatch.delenv(name, raising=False)
    with closing(ProofMeshDB(tmp_path / "svc.db")) as db:
        # A discoverable lake selects the Lean backend, so a service that creates tasks still compiles.
        monkeypatch.setattr(shutil, "which", lambda name, *args, **kwargs: "lake" if name == "lake" else None)
        assert ProofMeshService(db).verifier.backend == "lean"
        # Without a toolchain the same entry point refuses to start and points at the explicit mock.
        monkeypatch.setattr(shutil, "which", lambda *args, **kwargs: None)
        with pytest.raises(ValueError, match="verifier-backend mock"):
            ProofMeshService(db)
        assert ProofMeshService(db, Verifier("mock")).verifier.backend == "mock"


def test_helper_rpc_checkpoint_and_import_policy(monkeypatch):
    monkeypatch.delenv("PROOFMESH_L2_IMAGE", raising=False)
    for name in ("submit_proof", "verify_draft", "submit_refinement", "save_checkpoint"):
        schema = tool_definition(name)["inputSchema"]
        assert schema["properties"]["helpers"]["default"] == "" and "helpers" not in schema["required"]
    with closing(ProofMeshDB(":memory:")) as db:
        svc = ProofMeshService(db, Verifier("mock"))
        with pytest.raises(ValueError, match="is not allowed"):
            svc.create_task(MODULE, STATEMENT, imports=[MODULE])
        svc.create_task(MODULE, STATEMENT, imports=[LI_LIU], allowed_imports=["ResearchSupport.GRH"],
                        task_id="test", root_node_id="root")
        claim = svc.claim_node("root", "agent", model_id="gpt-6-sol")
        assert set(claim["allowed_imports"]) == {LI_LIU, "ResearchSupport.GRH"}
        specs = children("left", "right")
        specs[0]["imports"] = ["Sneaky.Mod"]
        with pytest.raises(ValueError, match=r"Sneaky.Mod is not allowed"):
            svc.submit_refinement("root", "agent", specs, "by exact left")
        specs[0]["imports"] = ["ResearchSupport.GRHSource.Example"]
        glue = "private theorem keep (p : Prop) (h : p) : p := h"
        assert svc.submit_refinement("root", "agent", specs, "by exact keep _ left", helpers=glue)["ok"]
        for node in ("left", "right"):
            svc.claim_node(node, "first", model_id="gpt-5.4")
            svc.save_checkpoint(node, "first", "by sorry", release=True, helpers=SIBLING_HELPERS)
            assert peer_value(svc.claim_node(node, "second", model_id="gpt-5.4")["draft_checkpoint"]["helpers"]) == SIBLING_HELPERS
            rejected = svc.verify_draft(node, "second", "by sorry", helpers="axiom helper : False")
            assert not rejected["guard_ok"] and "axiom" in rejected["diagnostic"]
            assert svc.submit_proof(node, "second", "by intro n; exact aux n", helpers=SIBLING_HELPERS)["ok"]
        merged = svc.get_merged_proof("test")
        assert merged["status"] == "MERGED" and merged["merged_source"].count("@[local simp]") == 2
        result = svc.run_preflight("test")
        assert result["guard_ok"] and "lake" in result["diagnostic"].lower()


def test_migrate_populated_database_twice(tmp_path):
    path = tmp_path / "legacy.db"
    with closing(ProofMeshDB(path)) as db:
        svc = ProofMeshService(db, Verifier("mock"))
        svc.create_task(MODULE, "True", imports=[LI_LIU], task_id="old", root_node_id="root")
        svc.claim_node("root", "agent", model_id="gpt-5.4")
        svc.save_checkpoint("root", "agent", "by trivial", release=True)
    for _ in range(2):
        with closing(ProofMeshDB(path)) as db:
            assert json.loads(db.conn.execute("SELECT allowed_imports FROM tasks").fetchone()[0]) == [LI_LIU]
            assert tuple(db.conn.execute("SELECT verified_helpers, glue_helpers FROM nodes").fetchone()) == ("", "")
    with closing(ProofMeshDB(path)) as db:
        svc = ProofMeshService(db, Verifier("mock"))
        checkpoint = svc.claim_node("root", "next", model_id="gpt-5.4")["draft_checkpoint"]
        assert svc.submit_proof("root", "next", peer_value(checkpoint["partial_code"]))["ok"]
        assert svc.get_merged_proof("old")["status"] == "MERGED"


def test_concurrent_compiles_and_live_diagnostics(monkeypatch):
    monkeypatch.setenv("PROOFMESH_MAX_CONCURRENT_CHECKS", "2")
    with pytest.raises(ValueError):
        Verifier("lean", max_concurrency=0)
    verifier = Verifier("lean")
    lock = threading.Lock()
    active = peak = 0
    overlap = threading.Event()
    raw = "type mismatch\n" + "  expected Nat\n" * 400

    def compile_error(source, l2, allow_sorry, audit_target=None):
        nonlocal active, peak
        with lock:
            active += 1
            peak = max(active, peak)
            if active == 2:
                overlap.set()
        try:
            assert overlap.wait(3)
            time.sleep(0.04)
            return [raw], True, None
        finally:
            with lock:
                active -= 1

    monkeypatch.setattr(verifier, "_compile", lambda *args: ([], True, None))
    with closing(ProofMeshDB(":memory:")) as db:
        svc = ProofMeshService(db, verifier)
        for i in range(6):
            svc.create_task(MODULE, "True", root_node_id=f"n{i}")
            svc.claim_node(f"n{i}", "a", model_id="gpt-5.4")
        monkeypatch.setattr(verifier, "_compile", compile_error)
        with ThreadPoolExecutor(max_workers=6) as pool:
            jobs = [pool.submit(svc.verify_draft if i % 2 else svc.submit_proof, f"n{i}", "a", "by trivial")
                    for i in range(6)]
            for job in jobs:
                result = job.result()
                assert result["diagnostic"] == raw[:4096]
                assert len(result["lean_error_digest"]) == 300
        assert peak == 2
        assert db.conn.execute("SELECT max(length(lean_error_digest)) FROM verifications").fetchone()[0] == 300
        svc.report_failure("n0", "a", "LOCAL_STUCK", "first try", lean_error_digest=raw)
        sizes = db.conn.execute("SELECT length(lean_error_digest), length(compiler_digest) FROM negative_cache")
        assert tuple(sizes.fetchone()) == (300, 300)


def test_lean_436_multiline_collision_and_merge(lean_project, tmp_path, monkeypatch):
    project, lake = lean_project
    monkeypatch.delenv("PROOFMESH_L2_IMAGE", raising=False)
    verifier = Verifier("lean", project_dir=project, lean_bin=lake.parent)
    with closing(ProofMeshDB(tmp_path / "real.db")) as db:
        svc = ProofMeshService(db, verifier)
        glue = "private theorem keep (p : Prop) (h : p) : p := h"
        svc.create_task(MODULE, STATEMENT, imports=["Fixture"], task_id="real", root_node_id="root",
                        child_specs=[*children("left", "right"), dict(node_id="leaf", statement="True")],
                        glue_proof="by exact (fun (_ : True) => keep _ left) leaf", helpers=glue)

        def prepare_replacement():
            svc.replan_node("leaf", child_specs=[dict(node_id="old", statement="True")], glue_proof="by exact old")
            with pytest.raises(ValueError):
                svc.replan_node("leaf", proof_body="by exact False.elim True.intro")

        with ThreadPoolExecutor(max_workers=3) as pool:
            replacement = pool.submit(prepare_replacement)
            svc.claim_node("left", "planner", model_id="gpt-6-sol")
            with pytest.raises(ValueError, match="unclosed"):
                svc.verify_draft("left", "planner", "by intro n; rfl", helpers="namespace Elsewhere")
            unknown = "missingLemma" + "X" * 500
            failed = svc.verify_draft("left", "planner", "by exact " + unknown)
            assert failed["compiler_checked"] and unknown in failed["diagnostic"]
            assert len(failed["lean_error_digest"]) == 300
            refinement = svc.submit_refinement("left", "planner", children("one", "two"), "by exact keep _ one", helpers=glue)
            assert refinement["compiler_checked"] and refinement["ok"], refinement["diagnostic"]
            proof = "by\n  intro n\n  exact aux n"

            def submit_leaf(node):
                svc.claim_node(node, "prover", model_id="gpt-5.4")
                result = svc.submit_proof(node, "prover", proof, helpers=SIBLING_HELPERS)
                assert result["ok"] and result["compiler_checked"], result["diagnostic"]

            list(pool.map(submit_leaf, ("one", "two", "right")))
            replacement.result()

        overview = svc.replan_node("leaf", proof_helpers="private theorem doneHere : True := True.intro",
                                   proof_body="by exact doneHere")
        assert overview["status"] == "MERGED"
        merged = svc.get_merged_proof("real")
        assert merged["status"] == "MERGED", merged["merge_error"]
        source = merged["merged_source"]
        assert "doneHere" in source and "Node_old" not in source
        assert source.count("@[local simp] private lemma aux") == 3
        assert source.count("private theorem keep") == 2
        sig = obligation(MODULE, STATEMENT, [], "by trivial")[1]
        final = verifier.verify(source, sig, target_module=MODULE, allowed_imports={"Fixture"})
        assert final.ok and final.compiler_checked, final.diagnostic

        # Also elaborate the saved standalone file through the project's Lake environment.
        path = tmp_path / "Merged.lean"
        path.write_text(source, encoding="utf-8")
        subprocess.run([lake, "env", "lean", str(path)],
                       cwd=project, check=True, timeout=120)
