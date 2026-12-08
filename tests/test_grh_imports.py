"""Tests for Goldbach pinned RH/GRH imports, signature discovery, and reflector guidance."""

import json
import time
from contextlib import closing

import pytest

from proofmesh.db import ProofMeshDB
from proofmesh.guard import GRH_PROVED_THEOREMS, is_base_import, is_grh_base_import
from proofmesh.reflector_static import has_grh_import, scan_static_import_closure_risk
from proofmesh.rpc import dispatch, tool_definition
from proofmesh.service import ProofMeshService, authenticated_as
from proofmesh.signatures import SignatureIndex, in_scope, index_module, signature_index_ready
from proofmesh.verifier import Verifier, VerifyResult
from proofmesh.verifier_pool import RemoteVerifier


TARGET = "Conjectures.Demo.GrhTarget"
SCHOENFELD_STMT = "∀ (x : ℝ), 73 ≤ x → |Chebyshev.psi x - x| ≤ Real.sqrt x * (Real.log x) ^ 2 / (8 * Real.pi)"


class RecordingMockVerifier(Verifier):
    """Capture generated Lean sources while delegating to the mock verifier."""

    def __init__(self):
        super().__init__("mock")
        self.seen_sources = []

    def verify(self, source, expected_signature, **kwargs):
        self.seen_sources.append(source)
        return super().verify(source, expected_signature, **kwargs)


def _rpc(service, name, arguments, role="prover"):
    return dispatch(
        service,
        {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}},
        role=role,
    )


def test_signature_index_allows_grh_base_and_source_modules(tmp_path):
    assert is_grh_base_import("Main")
    assert is_grh_base_import("Statements")
    assert is_grh_base_import("Lib.Analytic.ZeroFree")
    assert is_grh_base_import("New.Main")
    assert not is_grh_base_import("Mathlib")
    assert all(is_base_import(m) for m in ("Mathlib", "Mathlib.NumberTheory.LSeries.RiemannZeta", "Main", "Statements", "Lib.Foo", "New.Main"))
    assert all(index_module(m) for m in ("Main", "Statements", "Lib.Analytic.ZeroFree", "New.Main", "ResearchSupport.GRHSource.Main"))

    rh_decl = {"name": "riemannHypothesis", "type": "RiemannHypothesis", "axioms": ["propext", "Classical.choice", "Quot.sound"]}
    grh_decl = {"name": "LFunction_eq_zero_re", "type": "DirichletLZerosOnLine", "axioms": ["propext", "Classical.choice", "Quot.sound"]}
    stmt_decl = {"name": "DirichletLZerosOnLine", "type": "Prop", "axioms": []}
    new_decl = {"name": "New.grh", "type": "DirichletLNonvanishingRightOfHalf", "axioms": ["propext", "Classical.choice", "Quot.sound"]}
    src_decl = {"name": "ResearchSupport.GRHSource.riemannHypothesis", "type": "RiemannHypothesis"}

    index_path = tmp_path / "signatures.json"
    index_path.write_text(
        json.dumps(
            {
                "revision": "grh-v1",
                "modules": {
                    "Main": [rh_decl, grh_decl],
                    "Statements": [stmt_decl],
                    "New.Main": [new_decl],
                    "ResearchSupport.GRHSource.Main": [src_decl],
                    "ResearchSupport.Fixture": [{"name": "Fixture.ok", "type": "True"}],
                },
            }
        ),
        encoding="utf-8",
    )

    idx = SignatureIndex(index_path)
    assert signature_index_ready(idx, "Main")
    assert signature_index_ready(idx, "Statements")
    assert signature_index_ready(idx, "ResearchSupport.GRH")

    assert in_scope("Main", ["Mathlib"], TARGET)
    assert in_scope("Statements", ["Mathlib"], TARGET)
    assert in_scope("New.Main", ["Mathlib"], TARGET)
    assert in_scope("Lib.Analytic.ZeroFree", ["Mathlib"], TARGET)
    assert not in_scope("ResearchSupport.GRHSource.Main", ["Mathlib"], TARGET)
    assert in_scope("ResearchSupport.GRHSource.Main", ["ResearchSupport.GRH"], TARGET)
    assert not in_scope("Main", ["ResearchSupport.Fixture"], TARGET)

    with closing(ProofMeshDB(":memory:")) as db:
        svc = ProofMeshService(db, Verifier("mock"), import_signature_index=index_path)
        svc.create_task(TARGET, "True", task_id="goldbach_task", imports=["Mathlib"], allowed_imports=["Mathlib"])
        svc.create_task("Conjectures.Demo.LegacyGrh", "True", task_id="legacy_grh", allowed_imports=["ResearchSupport.GRH"])
        svc.create_task("Conjectures.Demo.NoMathlib", "True", task_id="no_mathlib", allowed_imports=["ResearchSupport.Fixture"])

        # Task with allowed_imports=["Mathlib"] can discover Main, Statements, and New.Main via both RPC tools.
        page = svc.get_allowed_import_signatures("goldbach_task", module_name="Main")
        assert [row["name"] for row in page["signatures"]] == ["LFunction_eq_zero_re", "riemannHypothesis"]

        found = svc.search_task_imports("goldbach_task", "riemannHypothesis")
        assert [(row["module"], row["name"]) for row in found["signatures"]] == [("Main", "riemannHypothesis")]

        stmt_found = svc.search_task_imports("goldbach_task", "DirichletLZerosOnLine", module_prefix="Statements")
        assert [(row["module"], row["name"]) for row in stmt_found["signatures"]] == [("Statements", "DirichletLZerosOnLine")]

        # ResearchSupport.GRHSource.* stays scoped to tasks allowing ResearchSupport.GRH.
        assert _rpc(svc, "get_allowed_import_signatures", {"task_id": "goldbach_task", "module_name": "ResearchSupport.GRHSource.Main"})["error"]["code"] == -32003
        legacy_page = svc.get_allowed_import_signatures("legacy_grh", module_name="ResearchSupport.GRHSource.Main")
        assert [row["name"] for row in legacy_page["signatures"]] == ["ResearchSupport.GRHSource.riemannHypothesis"]

        # Non-Mathlib tasks do not leak Main/Statements into signature scope.
        assert _rpc(svc, "get_allowed_import_signatures", {"task_id": "no_mathlib", "module_name": "Main"})["error"]["code"] == -32003


def test_prover_can_add_grh_imports_in_draft_proof_refinement_and_exploration():
    verifier = RecordingMockVerifier()
    with closing(ProofMeshDB(":memory:")) as db:
        svc = ProofMeshService(db, verifier)
        svc.create_task(
            TARGET,
            "True",
            task_id="task_leaf",
            root_node_id="leaf_root",
            imports=["Mathlib"],
            allowed_imports=["Mathlib"],
        )

        claim = svc.claim_node("leaf_root", "alice", model_id="gpt-5.4")
        epoch = claim["lease_epoch"]

        # Draft verification compiles with Main added, without mutating stored node imports.
        draft = svc.verify_draft("leaf_root", "alice", "by sorry", imports=["Main"], lease_epoch=epoch, submission_id="draft-1")
        assert draft["ok"]
        assert "import Main\nimport Mathlib\n" in verifier.seen_sources[-1]
        assert json.loads(db.conn.execute("SELECT imports FROM nodes WHERE node_id='leaf_root'").fetchone()[0]) == ["Mathlib"]

        # Disallowed imports and self-imports remain rejected.
        with pytest.raises(ValueError, match="not allowed"):
            svc.verify_draft("leaf_root", "alice", "by sorry", imports=["Private.Secret"])
        with pytest.raises(ValueError, match="not allowed"):
            svc.verify_draft("leaf_root", "alice", "by sorry", imports=[TARGET])
        with pytest.raises(ValueError, match="invalid imports"):
            svc.verify_draft("leaf_root", "alice", "by sorry", imports="Main")

        # Strict submit_proof persists added Main import and emits it in the merged proof.
        res = svc.submit_proof("leaf_root", "alice", "by trivial", imports=["Main"], lease_epoch=epoch, submission_id="submit-1")
        assert res["ok"]
        assert "import Main\nimport Mathlib\n" in verifier.seen_sources[-1]
        assert json.loads(db.conn.execute("SELECT imports FROM nodes WHERE node_id='leaf_root'").fetchone()[0]) == ["Main", "Mathlib"]

        merged = svc.get_merged_proof("task_leaf")
        assert merged["status"] == "MERGED"
        assert "import Main\nimport Mathlib\n" in merged["merged_source"]

        # Idempotent replay with identical imports succeeds; conflicting imports fails.
        replay = svc.submit_proof("leaf_root", "alice", "by trivial", imports=["Main"], lease_epoch=epoch, submission_id="submit-1")
        assert replay["ok"]
        with pytest.raises(ValueError, match="different arguments"):
            svc.submit_proof("leaf_root", "alice", "by trivial", imports=["Statements"], lease_epoch=epoch, submission_id="submit-1")


def test_submit_refinement_glue_can_add_grh_import_without_forcing_children():
    verifier = RecordingMockVerifier()
    with closing(ProofMeshDB(":memory:")) as db:
        svc = ProofMeshService(db, verifier)
        svc.create_task(
            "Conjectures.Demo.Refined",
            "True",
            task_id="task_ref",
            root_node_id="ref_root",
            imports=["Mathlib"],
            allowed_imports=["Mathlib"],
        )
        claim = svc.claim_node("ref_root", "alice", model_id="gpt-6.2-sol")
        res = svc.submit_refinement(
            "ref_root",
            "alice",
            child_specs=[
                {"node_id": "c1", "statement": "True"},
                {"node_id": "c2", "statement": "True"},
            ],
            glue_proof="by exact c1",
            imports=["Main"],
            lease_epoch=claim["lease_epoch"],
            submission_id="ref-1",
        )
        assert res["ok"]
        assert "import Main\nimport Mathlib\n" in verifier.seen_sources[-1]
        # Parent retains Main for glue/merge, while children stay lean pure-Mathlib.
        assert json.loads(db.conn.execute("SELECT imports FROM nodes WHERE node_id='ref_root'").fetchone()[0]) == ["Main", "Mathlib"]
        assert json.loads(db.conn.execute("SELECT imports FROM nodes WHERE node_id='c1'").fetchone()[0]) == ["Mathlib"]

        for cid in ("c1", "c2"):
            c_claim = svc.claim_node(cid, "bob", model_id="gpt-5.4")
            assert svc.submit_proof(cid, "bob", "by trivial", lease_epoch=c_claim["lease_epoch"], submission_id=f"sub-{cid}")["ok"]

        merged = svc.get_merged_proof("task_ref")
        assert merged["status"] == "MERGED"
        assert "import Main\nimport Mathlib\n" in merged["merged_source"]


def test_check_exploration_accepts_grh_imports_and_rejects_disallowed():
    verifier = RecordingMockVerifier()
    with closing(ProofMeshDB(":memory:")) as db:
        svc = ProofMeshService(db, verifier)
        with authenticated_as("admin", "lead"):
            svc.create_task(
                "Conjectures.Demo.ExpGrh",
                "True",
                task_id="exp_task",
                root_node_id="exp_root",
                imports=["Mathlib"],
                allowed_imports=["Mathlib"],
            )
            svc.update_task_policy("exp_task", owner_planner="lead", exploration_enabled=True, exploration_draft_limit=10)
            work_id = svc.delegate_exploration("exp_task", "exp_root", "lead", ["Try GRH route"])["work_ids"][0]
        with authenticated_as("prover", "researcher"):
            leased = svc.claim_exploration(work_id, "researcher:1", model_id="gpt-5.4")
            checked = svc.check_exploration(
                work_id, "researcher:1", leased["epoch"], "by trivial", imports=["Main"]
            )
            assert checked["ok"]
            assert "import Main\nimport Mathlib\n" in verifier.seen_sources[-1]
            with pytest.raises(ValueError, match="not allowed"):
                svc.check_exploration(work_id, "researcher:1", leased["epoch"], "by trivial", imports=["Private.Bad"])


def test_grh_support_advertised_only_when_observed_or_explicitly_allowed():
    with closing(ProofMeshDB(":memory:")) as db:
        # Local mock verifier: no false advertisement for Mathlib-only task, advertised when ResearchSupport.GRH is allowed.
        svc = ProofMeshService(db, Verifier("mock"))
        svc.create_task(TARGET, "True", task_id="plain", root_node_id="plain_root", imports=["Mathlib"], allowed_imports=["Mathlib"])
        svc.create_task(
            "Conjectures.Demo.ExplicitGrh",
            "True",
            task_id="explicit_grh",
            root_node_id="explicit_root",
            imports=["Mathlib"],
            allowed_imports=["Mathlib", "ResearchSupport.GRH"],
        )
        assert "grh_support" not in svc.get_task_overview("plain")
        assert "grh_support" not in svc.claim_node("plain_root", "alice", model_id="gpt-5.4")

        overview = svc.get_task_overview("explicit_grh")
        assert overview["grh_support"]["available"] is True
        assert overview["grh_support"]["verifier_ready_observed"] is False
        assert overview["grh_support"]["modules"] == ["ResearchSupport.GRH"]
        assert overview["grh_support"]["theorems"] == list(GRH_PROVED_THEOREMS)

    # Remote Lean RemoteVerifier: advertise Main/Statements strictly when an online authoritative L1 worker has them.
    with closing(ProofMeshDB(":memory:")) as db:
        ProofMeshService(db, Verifier("mock")).create_task(
            "Conjectures.Demo.RemoteGrh",
            "True",
            task_id="remote_grh",
            root_node_id="remote_root",
            imports=["Mathlib"],
            allowed_imports=["Mathlib"],
        )
        with db.transaction() as conn:
            conn.execute("UPDATE tasks SET backend='lean' WHERE task_id='remote_grh'")
        pool = RemoteVerifier(db, backend="lean")
        svc = ProofMeshService(db, pool)

        # Worker with only Mathlib (no Main/Statements): grh_support must NOT be advertised.
        pool.record_heartbeat(
            "w-mathlib",
            backend="lean",
            trusted=True,
            worker_version="2.12.1",
            capabilities={"kinds": ["L1"], "toolchain": "leanprover/lean4:v4.36.0", "mathlib_available": True, "modules": ["ResearchSupport.Defs"]},
        )
        assert "grh_support" not in svc.get_task_overview("remote_grh")

        # Worker with Goldbach GRH baseline (Main & Statements): grh_support IS observed & advertised.
        pool.record_heartbeat(
            "w-grh",
            backend="lean",
            trusted=True,
            worker_version="2.12.1",
            capabilities={
                "kinds": ["L1"],
                "toolchain": "leanprover/lean4:v4.36.0",
                "mathlib_available": True,
                "modules": ["Main", "Statements", "ResearchSupport.Defs"],
            },
        )
        overview = svc.get_task_overview("remote_grh")
        grh = overview["grh_support"]
        assert grh["available"] is True
        assert grh["verifier_ready_observed"] is True
        assert grh["modules"] == ["Main", "Statements"]
        assert grh["prefix_namespaces"] == ["Lib.", "New."]
        assert "riemannHypothesis" in grh["theorems"]


def test_reflector_guides_toward_main_import_instead_of_missing_rh_premise():
    assert has_grh_import(["Mathlib", "Main"])
    assert has_grh_import(["ResearchSupport.GRH"])
    assert not has_grh_import(["Mathlib"])

    # Static scan with grh_available=True points to imports=["Main"] and clears once Main is imported.
    hits = scan_static_import_closure_risk(SCHOENFELD_STMT, ["Mathlib"], node_imports=["Mathlib"], grh_available=True)
    assert [h["pattern"] for h in hits] == ["RIEMANN_HYPOTHESIS_TAIL_BOUND"]
    assert 'imports=["Main"]' in hits[0]["hint"]
    assert scan_static_import_closure_risk(SCHOENFELD_STMT, ["Mathlib"], node_imports=["Main", "Mathlib"], grh_available=True) == []

    # End-to-end reflect_route with an online Goldbach GRH Lean worker.
    with closing(ProofMeshDB(":memory:")) as db:
        # Create a Lean task via mock fixture + backend flip before registering the Lean worker.
        ProofMeshService(db, Verifier("mock")).create_task(
            "Conjectures.Demo.RhTail",
            SCHOENFELD_STMT,
            task_id="rh_tail",
            root_node_id="rh_root",
            imports=["Mathlib"],
            allowed_imports=["Mathlib"],
        )
        with db.transaction() as conn:
            conn.execute("UPDATE tasks SET backend='lean' WHERE task_id='rh_tail'")
        pool = RemoteVerifier(db, backend="lean")
        svc = ProofMeshService(db, pool)
        pool.record_heartbeat(
            "w-grh",
            backend="lean",
            trusted=True,
            worker_version="2.12.1",
            capabilities={
                "kinds": ["L1"],
                "toolchain": "leanprover/lean4:v4.36.0",
                "mathlib_available": True,
                "modules": ["Main", "Statements"],
            },
        )

        report = svc.reflect_route("rh_tail", node_id="rh_root")
        assert report["pre_assessment"]["grh_imports_available"] is True
        static_risk = next(r for r in report["risks"] if r["code"] == "STATIC_IMPORT_CLOSURE_RISK")
        assert 'imports=["Main"]' in static_risk["minimal_check"]
        assert "riemannHypothesis" in static_risk["minimal_check"]

        # Once the node adds Main, STATIC_IMPORT_CLOSURE_RISK disappears cleanly.
        with db.transaction() as conn:
            conn.execute("UPDATE nodes SET imports=? WHERE node_id='rh_root'", ('["Main", "Mathlib"]',))
        after = svc.reflect_route("rh_tail", node_id="rh_root")
        assert "STATIC_IMPORT_CLOSURE_RISK" not in {r["code"] for r in after["risks"]}


def test_tool_schemas_expose_imports_on_prover_and_exploration_tools():
    for name in ("verify_draft", "submit_proof", "submit_refinement", "check_exploration"):
        props = tool_definition(name)["inputSchema"]["properties"]
        assert props["imports"]["type"] == "array"
        assert props["imports"]["items"] == {"type": "string"}
        assert "Main" in props["imports"]["description"]
