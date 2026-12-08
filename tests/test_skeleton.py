"""Named skeleton holes, collaborative dispatch, and real Lean closure checks."""

import json
import os
import secrets
import shutil
import subprocess
import threading
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from pathlib import Path

import pytest

from proofmesh.db import ProofMeshDB
from proofmesh.merger import check_split_quantifier_flip, check_split_universes, frozen_contract, obligation
from proofmesh.rpc import dispatch, tool_definition
from proofmesh.service import ProofMeshService, authenticated_as
from proofmesh.skeleton import expand_skeleton
from proofmesh.verifier import Verifier


MODULE = "Conjectures.Demo.EvenSumBound"
SKELETON = """by
  have h₁ : (0 : Nat) = 0 := by
    sorry
  have rightSide :
      ((fun (x : Nat) => x) 1 = 1) := sorry
  exact And.intro h₁ rightSide"""
GOAL = "(0 : Nat) = 0 ∧ (1 : Nat) = 1"
ONE = "by have h : True := sorry; exact And.intro h h"


def test_preserve_layout_comments_and_nested_assignment():
    source = """by
  have ordinary : True := by trivial
  have h :
      (let n := (0 : Nat)
       n = n) := by /- outer /- nested -/ -/
        sorry
  -- have fake : True := by trivial
  exact h"""
    children, glue = expand_skeleton(source)
    child, = children
    assert child["statement"] == "(let n := (0 : Nat)\n       n = n)"
    assert glue == source.replace("        sorry", "        exact " + child["node_id"])


def test_range_names_and_shared_imports():
    source = "\n".join(f"  have h{i} : True := sorry" for i in range(8))
    children, glue = expand_skeleton("by\n" + source + "\n  trivial", "normal", ["Fixture"])
    assert len({c["node_id"] for c in children}) == 8
    assert all(c["difficulty"] == "normal" and c["imports"] == ["Fixture"] for c in children)
    assert "sorry" not in glue


@pytest.mark.parametrize("source", [
    "by trivial", "by sorry", "by\n  -- have h : True := sorry\n  trivial",
    "by\n  /- outer /- nested -/ have h : True := by sorry -/\n  trivial",
    'by let s := "have h : True := sorry"; trivial',
    ONE + " -- sorry", ONE + " /- /- comment -/ sorry -/", ONE + "\n  exact sorry",
    "by have h : True := by -- sorry\n  trivial",
    "by have h : True := sorry; have h : True := by sorry; exact h",
    "by have 9h : True := sorry; trivial", "by have by : True := sorry; trivial",
    "by have h : True := by exact sorry", "by have h : True := (sorry)",
    "by have h : True := sorry True", "by have h : True\n  let other := sorry",
    "by\n" + "\n".join(f"  have h{i} : True := sorry" for i in range(9)),
])
def test_reject_invalid_skeleton(source):
    with pytest.raises(ValueError):
        expand_skeleton(source)


def start(service, goal=GOAL):
    service.create_task(MODULE, goal, task_id="toy", root_node_id="root")
    claim = service.claim_next_node("strong", model_id="gpt-6.2-astra")
    assert claim["node_id"] == "root" and claim["model_tier"] == "S"


def fill(service, name, barrier=None):
    claim = service.claim_next_node(name, model_id="deepseek-v4.1-flash")
    assert claim["model_tier"] == "C" and claim["node_difficulty"] == "chore"
    if barrier:
        barrier.wait(timeout=10)
    result = service.submit_proof(claim["node_id"], name, "by rfl")
    assert result["ok"], result
    return result


def test_concurrent_chore_dispatch(tmp_path):
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        service = ProofMeshService(db, Verifier("mock"))
        start(service)
        result = service.submit_skeleton("root", "strong", SKELETON, lease_epoch=1, submission_id="sample", input_tokens=12, output_tokens=6)
        assert result["ok"] and not result["compiler_checked"]
        nodes = service.get_task_overview("toy")["nodes"]
        root, *children = nodes
        assert root["status"] == "DECOMPOSED" and len(children) == 2
        assert all(n["parent_node_id"] == "root" and n["status"] == "OPEN" for n in children)
        with ThreadPoolExecutor(2) as workers:
            barrier = threading.Barrier(2)
            futures = [workers.submit(fill, service, name, barrier) for name in ("workerA", "workerB")]
            for future in futures:
                future.result()
        merged = service.get_merged_proof("toy")
        assert merged["status"] == "MERGED" and "sorry" not in merged["merged_source"]
        with db.transaction(write=False) as conn:
            tokens = conn.execute("SELECT reported_total_tokens FROM contribution_sessions WHERE node_id='root'").fetchone()
            assert int(tokens[0]) == 18


def test_schema_and_submission_boundaries(tmp_path):
    schema = tool_definition("submit_skeleton")["inputSchema"]
    assert schema["required"] == ["node_id", "agent_id", "skeleton_proof", "lease_epoch", "submission_id"]
    assert schema["properties"]["keep_hole"]["type"] == "string"
    deps = schema["properties"]["hole_dependencies"]
    assert deps["type"] == "object" and deps["additionalProperties"]["items"]["type"] == "string"
    difficulty = schema["properties"]["default_difficulty"]
    assert difficulty["default"] == "chore" and difficulty["enum"] == ["chore", "normal"]
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        service = ProofMeshService(db, Verifier("mock"))
        start(service, "True ∧ True")
        for options in [dict(default_difficulty="hard"), dict(imports=["Unknown.Module"]),
                        dict(imports="Mathlib"), dict(output_tokens=-1), dict(keep_hole="missing"), dict(keep_hole=[])]:
            with pytest.raises(ValueError):
                service.submit_skeleton("root", "strong", ONE, lease_epoch=1, submission_id="sample", **options)
        with pytest.raises(ValueError, match="lease"):
            service.submit_skeleton("root", "other", ONE, lease_epoch=1, submission_id="sample")
        assert len(service.get_task_overview("toy")["nodes"]) == 1
        # A user can reuse an existing node ID as a local hole name.
        assert service.submit_skeleton("root", "strong", "by have root : True := sorry; exact And.intro root root",
                                       lease_epoch=1, submission_id="sample", default_difficulty="normal")["ok"]
        _, child = service.get_task_overview("toy")["nodes"]
        assert child["difficulty"] == "normal" and child["node_id"] != "root"


def test_rpc_credential_rejected_before_commit(tmp_path):
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        service = ProofMeshService(db, Verifier("mock"))
        start(service, "True ∧ True")
        credential = "pm_" + secrets.token_urlsafe(32)
        args = dict(node_id="root", agent_id="strong", lease_epoch=1, submission_id="sample", skeleton_proof=ONE + " -- " + credential)
        request = dict(jsonrpc="2.0", id=1, method="tools/call",
                       params=dict(name="submit_skeleton", arguments=args))
        response = dispatch(service, request, member_id="strong", role="prover")["result"]
        assert response["isError"] and "credential" in response["content"][0]["text"]
        assert credential not in str(response)
        root, = service.get_task_overview("toy")["nodes"]
        assert root["status"] == "LEASED"


def test_reclaimed_lease_discards_inflight_glue(tmp_path, monkeypatch):
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        service = ProofMeshService(db, Verifier("mock"))
        start(service, "True ∧ True")
        verify = service.verifier.verify

        def reclaim_and_verify(*args, **kwargs):
            service.force_release_node("root")
            service.claim_node("root", "strong", model_id="gpt-5.4")
            return verify(*args, **kwargs)

        monkeypatch.setattr(service.verifier, "verify", reclaim_and_verify)
        with pytest.raises(ValueError, match="active lease"):
            service.submit_skeleton("root", "strong", ONE, lease_epoch=1, submission_id="sample", keep_hole="h")
        root, = service.get_task_overview("toy")["nodes"]
        assert root["status"] == "LEASED"


@pytest.fixture
def real_service(tmp_path):
    pinned = Path.home() / ".elan/toolchains/leanprover--lean4---v4.36.0/bin"
    lake = pinned / "lake" if (pinned / "lean").is_file() and (pinned / "lake").is_file() else shutil.which("lake")
    if not lake or not shutil.which("lean", path=str(Path(lake).parent)):
        if os.getenv("PROOFMESH_REQUIRE_TEST_LEAN") == "1":
            pytest.fail("Lean and Lake are required in this job")
        pytest.skip("requires Lean and Lake")
    (tmp_path / "lakefile.toml").write_text('name = "skeleton"\n', encoding="utf-8")
    # The production compiler sandbox mounts its project read-only.
    subprocess.run([lake, "update"], cwd=tmp_path, check=True, timeout=30)
    verifier = Verifier("lean", project_dir=tmp_path, lean_bin=Path(lake).parent)
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        yield ProofMeshService(db, verifier)


def test_real_lean_closed_holes_merge_and_axioms(real_service):
    service = real_service
    start(service)
    result = service.submit_skeleton("root", "strong", SKELETON, lease_epoch=1, submission_id="sample")
    assert result["ok"] and result["compiler_checked"], result
    for name in ("workerA", "workerB"):
        assert fill(service, name)["compiler_checked"]
    merged = service.get_merged_proof("toy")
    assert merged["status"] == "MERGED" and "sorry" not in merged["merged_source"]
    audit = service.verifier.check_axioms(merged["merged_source"], MODULE)
    assert audit.compiler_checked and audit.ok, audit.diagnostic


@pytest.mark.parametrize(("model", "tier"), [("deepseek-flash", "C"), ("unknown", "U")])
def test_real_lean_replan_only_dispatches_retained_skeleton_hole(real_service, model, tier):
    service = real_service
    start(service)
    receipt = service.submit_skeleton("root", "strong", SKELETON, lease_epoch=1, submission_id="split")
    assert receipt["ok"] and receipt["compiler_checked"]
    hole = receipt["holes"][0]["node_id"]
    service.replan_node("root", keep_children=[hole],
                        child_specs=[dict(node_id="extra", statement="(1 : Nat) = 1", difficulty="chore")],
                        glue_proof=f"by exact ⟨{hole}, extra⟩")
    service.set_node_routing(hole, min_tier="B")
    with pytest.raises(PermissionError, match="node requires model tier >= B"):
        service.claim_node(hole, "worker", model_id=model)
    service.set_node_routing(hole, min_tier="C")

    queue = service.get_dispatch_queue(model_id=model)
    assert [node["node_id"] for node in queue["queue"]] == [hole]
    assert queue["blocked_by_skeleton_scope"] == 1 and queue["blocked_by_min_tier"] == 0
    with pytest.raises(PermissionError, match=f"tier {tier} may only claim holes"):
        service.claim_node("extra", "worker", model_id=model)
    claim = service.claim_next_node("worker", model_id=model)
    assert (claim["node_id"], claim["model_tier"]) == (hole, tier)
    blocked = service.claim_next_node("peer", model_id=model)
    assert not blocked["dispatched"] and blocked["blocked_by_skeleton_scope"] == 1


@pytest.mark.parametrize("model", ["deepseek-flash", "unknown"])
def test_replanned_hole_loses_old_receipt_eligibility(tmp_path, model):
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        service = ProofMeshService(db, Verifier("mock"))
        start(service)
        receipt = service.submit_skeleton("root", "strong", SKELETON, lease_epoch=1, submission_id="split")
        replanned, intact = [hole["node_id"] for hole in receipt["holes"]]
        service.replan_node(replanned)
        assert [node["node_id"] for node in service.get_dispatch_queue(model_id=model)["queue"]] == [intact]
        assert service.claim_next_node("worker", model_id=model)["node_id"] == intact
        blocked = service.claim_next_node("worker", model_id=model)
        assert not blocked["dispatched"] and blocked["blocked_by_skeleton_scope"] == 1
        with authenticated_as("planner", "worker"):
            with pytest.raises(PermissionError, match="submit_skeleton"):
                service.claim_node(replanned, "worker", model_id=model)
            service.force_release_node(intact)
            service.set_node_routing(intact, min_tier="A")
            with pytest.raises(PermissionError, match="node requires model tier >= A"):
                service.claim_node(intact, "worker", model_id=model)
        with db.transaction(write=False) as conn:
            assert conn.execute("SELECT lease_epoch FROM nodes WHERE node_id=?", (replanned,)).fetchone()[0] == 0


def test_real_lean_free_variable_rejected_atomically(real_service):
    service = real_service
    start(service, "∀ n : Nat, n = n")
    result = service.submit_skeleton("root", "strong", """by
  intro localNat
  have closed : True := by sorry
  have dependent : localNat = localNat := sorry
  exact dependent""", lease_epoch=1, submission_id="sample", keep_hole="closed")
    assert not result["ok"] and result["compiler_checked"] and result["guard_ok"], result
    assert "kept_claim" not in result
    assert "unknown identifier" in result["diagnostic"].lower() and "localNat" in result["diagnostic"]
    root, = service.get_task_overview("toy")["nodes"]
    assert root["status"] == "LEASED" and root["claimed_by"] == "strong"


def exercise_async_pipeline(service):
    service.create_task(MODULE, GOAL, task_id="toy", root_node_id="root", child_specs=[
        dict(node_id="upstream", statement=GOAL, difficulty="hard", min_tier="A"),
        dict(node_id="downstream", statement=GOAL, difficulty="hard", depends_on=["upstream"]),
    ], glue_proof="by exact downstream")
    frontier = dict(model_id="gpt-6.2-astra", model_family="gpt", harness="codex", harness_version="1.2")
    before = {r["node_id"]: r for r in service.get_dispatch_queue(model_id=frontier["model_id"])["queue"]}
    assert not before["downstream"]["deps_ready"]
    parent = service.claim_next_node("strong", **frontier)
    assert parent["node_id"] == "upstream"
    result = service.submit_skeleton("upstream", "strong", SKELETON, lease_epoch=1, submission_id="sample", keep_hole="rightSide")
    assert result["ok"], result
    kept = result["kept_claim"]
    assert kept["lease_epoch"] == 1 and kept["lease_expires_at"] > 0
    assert "(fun (x : Nat) => x) 1 = 1" in kept["template"]
    assert all(kept[key] == parent[key] for key in frontier)
    nodes = service.get_task_overview("toy")["nodes"]
    leased, = [n for n in nodes if n["status"] == "LEASED"]
    assert (leased["node_id"], leased["claimed_by"], leased["difficulty"], leased["min_tier"]) == (
        kept["node_id"], "strong", "hard", "A")
    queued = service.get_dispatch_queue(model_id=frontier["model_id"])["queue"]
    assert queued[0]["node_id"] == "downstream" and queued[0]["deps_ready"]
    assert queued[1]["difficulty"] == "chore" and queued[1]["min_tier"] is None

    # Leave one independent leaf in flight until the downstream proof is accepted.
    claimed, finish = threading.Event(), threading.Event()

    def background():
        leaf = service.claim_next_node("flash", model_id="deepseek-v4.1-flash")
        assert leaf["node_id"] == queued[1]["node_id"]
        claimed.set()
        assert finish.wait(timeout=60)
        return service.submit_proof(leaf["node_id"], "flash", "by rfl")

    with ThreadPoolExecutor(1) as pool:
        leaf = pool.submit(background)
        try:
            assert claimed.wait(timeout=10)
            assert service.submit_proof(kept["node_id"], "strong", "by rfl")["ok"]
            claim = service.claim_next_node("strong", **frontier)
            assert claim["node_id"] == "downstream" and claim["dispatch_reason"]["deps_ready"]
            assert service.submit_proof("downstream", "strong", "by exact upstream")["ok"]
            pending = service.get_merged_proof("toy")
            assert pending["status"] == "ACTIVE" and pending["merged_source"] is None
        finally:
            finish.set()
        assert leaf.result()["ok"]
    merged = service.get_merged_proof("toy")
    assert merged["status"] == "MERGED" and "sorry" not in merged["merged_source"]
    return merged


def test_decomposed_dependency_and_kept_lease(tmp_path):
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        exercise_async_pipeline(ProofMeshService(db, Verifier("mock")))


def test_real_lean_async_pipeline(real_service):
    merged = exercise_async_pipeline(real_service)
    audit = real_service.verifier.check_axioms(merged["merged_source"], MODULE)
    assert audit.ok and audit.compiler_checked, audit.diagnostic


def test_keep_hole_replaces_authenticated_lease_at_quota(tmp_path):
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        service = ProofMeshService(db, Verifier("mock"), max_active_leases_per_member=1)
        service.create_task(MODULE, GOAL, task_id="toy", root_node_id="root")
        service.set_node_routing("root", min_tier="A")
        with authenticated_as("prover", "strong"):
            service.claim_node("root", "strong", model_id="gpt-6.2-astra")
            result = service.submit_skeleton("root", "strong", SKELETON, lease_epoch=1, submission_id="sample", keep_hole="h₁", default_difficulty="normal")
            root, kept, other = service.get_task_overview("toy")["nodes"]
            assert root["status"] == "DECOMPOSED" and root["claimed_by"] is None
            assert kept["node_id"] == result["kept_claim"]["node_id"] and kept["min_tier"] == "A"
            assert other["status"] == "OPEN" and other["difficulty"] == "normal"
            with pytest.raises(ValueError, match="active lease limit"):
                service.claim_node(other["node_id"], "strong:another", model_id="gpt-5.4")
        with db.transaction(write=False) as conn:
            sessions = conn.execute("SELECT node_id,outcome FROM contribution_sessions ORDER BY session_id")
            assert [tuple(row) for row in sessions] == [("root", "DECOMPOSED"), (kept["node_id"], "ACTIVE")]


@pytest.mark.parametrize("role", ["planner", "admin"])
def test_mcp_manual_takeover_can_keep_higher_floor_hole(tmp_path, role):
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        service = ProofMeshService(db, Verifier("mock"))
        service.create_task(MODULE, GOAL, task_id="toy", root_node_id="root")
        service.set_node_routing("root", min_tier="S")

        def call(name, **arguments):
            request = dict(jsonrpc="2.0", id=1, method="tools/call",
                           params=dict(name=name, arguments=dict(agent_id="operator", **arguments)))
            response = dispatch(service, request, member_id="operator", role=role)
            assert "error" not in response, response
            result = response["result"]
            assert not result["isError"], result
            return json.loads(result["content"][0]["text"])

        claim = call("claim_node", node_id="root", model_id="gpt-6-sol")
        args = dict(node_id="root", skeleton_proof=SKELETON, lease_epoch=claim["lease_epoch"],
                    submission_id="split", keep_hole="rightSide")
        result = call("submit_skeleton", **args)
        kept = result["kept_claim"]
        replay = call("submit_skeleton", **args)["kept_claim"]
        assert (replay["node_id"], replay["lease_epoch"]) == (kept["node_id"], kept["lease_epoch"])
        nodes = {node["node_id"]: node for node in service.get_task_overview("toy")["nodes"]}
        assert nodes["root"]["status"] == "DECOMPOSED"
        hole = nodes[kept["node_id"]]
        assert (hole["status"], hole["min_tier"], hole["claimed_by"]) == ("LEASED", "S", "operator")


@pytest.mark.parametrize("second", ["LOCAL_STUCK", "TACTIC_TIMEOUT", "OOM_BLOWUP"])
def test_chore_two_failed_leases_escalate_to_strong(tmp_path, second):
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        service = ProofMeshService(db, Verifier("mock"))
        start(service, "True ∧ True")
        assert service.submit_skeleton("root", "strong", ONE, lease_epoch=1, submission_id="sample")["ok"]
        for kind in ("LOCAL_STUCK", second):
            claim = service.claim_next_node("flash", model_id="deepseek-v4.1-flash")
            failed = service.report_failure(claim["node_id"], "flash", kind, "same strategy")
            if claim["lease_epoch"] == 1:
                assert not failed["escalated"] and failed["min_tier"] is None
        assert failed["status"] == "OPEN" and failed["escalated_min_tier"] == "A" and failed["difficulty"] == "hard"
        assert not service.claim_next_node("flash", model_id="deepseek-v4.1-flash")["dispatched"]
        recovered = service.claim_next_node("strong", model_id="gpt-6.1-terra")
        assert recovered["node_id"] == claim["node_id"] and recovered["model_tier"] == "A"
        assert service.submit_proof(recovered["node_id"], "strong", "by trivial")["ok"]
        assert service.get_merged_proof("toy")["status"] == "MERGED"


def test_chore_escalation_is_versioned_and_replan_wins(tmp_path, checked_failure):
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        service = ProofMeshService(db, Verifier("mock"))
        service.create_task(MODULE, "True", task_id="toy", root_node_id="root")
        service.set_node_routing("root", difficulty="chore")
        service.claim_node("root", "standard", model_id="qwen4-max")
        service.report_failure("root", "standard", "OOM_BLOWUP", "first version")
        service.replan_node("root")
        for kind in ("HYPOTHESIS_WEAK", "LOCAL_STUCK"):
            service.claim_node("root", "standard", model_id="qwen4-max")
            assert not service.report_failure("root", "standard", kind, kind)["escalated"]
        service.claim_node("root", "peer", model_id="gemini-4-neon")
        checked_failure(service, "root")
        result = service.report_failure("root", "peer", "TACTIC_TIMEOUT", "second stuck lease")
        assert result["status"] == "NEEDS_REPLAN" and result["min_tier"] is None
        assert not result["escalated"] and "escalated_min_tier" not in result


def test_escalation_raises_explicit_c_floor(tmp_path):
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        service = ProofMeshService(db, Verifier("mock"))
        start(service, "True ∧ True")
        receipt = service.submit_skeleton("root", "strong", ONE, lease_epoch=1, submission_id="split")
        hole, = receipt["holes"]
        node_id = hole["node_id"]
        service.set_node_routing(node_id, min_tier="C")
        for worker, model in [("first", "deepseek-flash"), ("second", "unknown")]:
            assert service.claim_next_node(worker, model_id=model)["node_id"] == node_id
            result = service.report_failure(node_id, worker, "LOCAL_STUCK", "stuck")
        assert result["escalated"] and result["min_tier"] == "A"
        assert service.claim_next_node("third", model_id="deepseek-flash")["blocked_by_min_tier"] == 1
        assert service.claim_next_node("strong", model_id="gpt-6.2-astra")["node_id"] == node_id


def test_model_demotion_during_split_blocks_commit_and_kept_lease(tmp_path, monkeypatch):
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        service = ProofMeshService(db, Verifier("mock"))
        start(service)
        verify = service.verifier.verify

        def demote(*args, **kwargs):
            service.tier_overrides = {"gpt-6.2-astra": "C"}
            return verify(*args, **kwargs)

        monkeypatch.setattr(service.verifier, "verify", demote)
        with pytest.raises(PermissionError, match="Only tiers S and A"):
            service.submit_skeleton("root", "strong", SKELETON, lease_epoch=1, submission_id="split",
                                    keep_hole="rightSide", keep_fallback="open")
        root, = service.get_task_overview("toy")["nodes"]
        assert root["status"] == "LEASED" and root["claimed_by"] == "strong"


def test_delayed_submission_cannot_consume_reacquired_lease(tmp_path, monkeypatch):
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        service = ProofMeshService(db, Verifier("mock"))
        start(service)
        service.force_release_node("root")
        new = service.claim_node("root", "strong", model_id="gpt-5.4")
        monkeypatch.setattr(service.verifier, "verify", lambda *a, **kw: pytest.fail("stale request compiled"))
        request = dict(jsonrpc="2.0", id=1, method="tools/call", params=dict(name="submit_skeleton",
                       arguments=dict(node_id="root", agent_id="strong", lease_epoch=1, submission_id="sample", skeleton_proof=SKELETON)))
        response = dispatch(service, request, member_id="strong", role="prover")["result"]
        assert response["isError"] and "active lease" in response["content"][0]["text"]
        root, = service.get_task_overview("toy")["nodes"]
        assert root["status"] == "LEASED" and root["claimed_by"] == "strong" and new["lease_epoch"] == 2


@pytest.mark.parametrize("fallback", ["open", "rollback"])
def test_tier_change_during_compile(tmp_path, monkeypatch, fallback):
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        service = ProofMeshService(db, Verifier("mock"))
        service.create_task(MODULE, GOAL, task_id="toy", root_node_id="root")
        verify = service.verifier.verify
        calls = []

        def reroute(*args, **kwargs):
            with authenticated_as("admin", None):
                service.set_node_routing("root", min_tier="S")
            calls.append(1)
            return verify(*args, **kwargs)

        monkeypatch.setattr(service.verifier, "verify", reroute)
        with authenticated_as("prover", "weak"):
            claim = service.claim_node("root", "weak", model_id="gpt-6-sol")
            args = dict(lease_epoch=claim["lease_epoch"], submission_id="sample", keep_hole="rightSide", keep_fallback=fallback)
            if fallback == "rollback":
                with pytest.raises(PermissionError, match="KEEP_TIER_CHANGED"):
                    service.submit_skeleton("root", "weak", SKELETON, **args)
                root, = service.get_task_overview("toy")["nodes"]
                assert root["status"] == "LEASED" and root["claimed_by"] == "weak"
            else:
                result = service.submit_skeleton("root", "weak", SKELETON, **args)
                assert result["ok"] and result["kept_claim"] is None
                mapping = {h["hole_name"]: h["node_id"] for h in result["holes"]}
                nodes = {n["node_id"]: n for n in service.get_task_overview("toy")["nodes"]}
                kept = nodes[mapping["rightSide"]]
                assert kept["status"] == "OPEN" and kept["min_tier"] == "S"
                assert nodes[mapping["h₁"]]["status"] == "OPEN"
            assert len(calls) == 1


def test_new_kept_budget_and_direct_handoff(tmp_path):
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        service = ProofMeshService(db, Verifier("mock"))
        start(service, "True")
        with pytest.raises(ValueError, match="save_checkpoint"):
            service.submit_skeleton("root", "strong", "by have h : True := by sorry; exact h", lease_epoch=1, submission_id="sample")
        proof = "by have h : 0 = 0 := sorry; trivial"
        result = service.submit_skeleton("root", "strong", proof, lease_epoch=1, submission_id="sample", keep_hole="h",
                                         available_minutes=1, max_verify_attempts=1, token_budget=23)
        kept = result["kept_claim"]
        assert result["holes"] == [dict(hole_name="h", node_id=kept["node_id"])]
        budget = kept["budget"]
        assert budget["remaining_seconds"] <= 60 and budget["session_deadline_at"] is not None
        assert budget["max_verify_attempts"] == 1 and budget["token_budget"] is None


def test_real_lean_hole_identifier_and_nested_have(real_service):
    start(real_service, "True ∧ True")
    proof = """by
  have left?_eq : True := sorry
  have right!_eq : (have witness : True := True.intro; True) := by sorry
  exact And.intro left?_eq right!_eq"""
    result = real_service.submit_skeleton("root", "strong", proof, lease_epoch=1, submission_id="sample")
    assert result["ok"] and result["compiler_checked"], result
    assert [h["hole_name"] for h in result["holes"]] == ["left?_eq", "right!_eq"]
    for hole in result["holes"]:
        node = hole["node_id"]
        real_service.claim_node(node, "peer", model_id="gpt-5.4")
        assert real_service.submit_proof(node, "peer", "by trivial")["ok"]
    merged = real_service.get_merged_proof("toy")
    assert merged["status"] == "MERGED"
    assert real_service.verifier.check_axioms(merged["merged_source"], MODULE).ok


def test_receipt_survives_restart_and_never_recreates_kept_lease(tmp_path, monkeypatch):
    path = tmp_path / "mesh.db"
    args = dict(node_id="root", agent_id="strong", skeleton_proof=SKELETON, keep_hole="rightSide",
                lease_epoch=1, submission_id="after-reconnect", input_tokens=19)
    with closing(ProofMeshDB(path)) as db:
        service = ProofMeshService(db, Verifier("mock"))
        start(service)
        original = service.submit_skeleton(**args)
        kept = original["kept_claim"]
        service.claim_node(original["holes"][0]["node_id"], "other", model_id="gpt-5.4")
    with closing(ProofMeshDB(path)) as db:
        service = ProofMeshService(db, Verifier("mock"))
        monkeypatch.setattr(service.verifier, "verify", lambda *a, **kw: pytest.fail("replay compiled"))
        with authenticated_as("prover", "other"):
            with pytest.raises(PermissionError):
                service.submit_skeleton(**args)
        with authenticated_as("prover", "strong"):
            replay = service.submit_skeleton(**args)
            assert replay["holes"] == original["holes"]
            claim = replay["kept_claim"]
            for key in ("node_id", "signature", "template", "lease_epoch", "lease_expires_at"):
                assert claim[key] == kept[key]
            with pytest.raises(ValueError, match="SUBMISSION_CONFLICT"):
                service.submit_skeleton(**dict(args, keep_hole=None))
            service.save_checkpoint(kept["node_id"], "strong", release=True)
            assert service.submit_skeleton(**args)["keep_status"] == "OPEN"
            service.claim_node(kept["node_id"], "strong", model_id="gpt-5.4")
            replay = service.submit_skeleton(**args)
            assert replay["keep_status"] == "LEASED" and replay["kept_claim"] is None
        with db.transaction(write=False) as conn:
            assert conn.execute("SELECT COUNT(*) FROM submission_receipts").fetchone()[0] == 1
            session = conn.execute("SELECT verify_calls,reported_total_tokens FROM contribution_sessions WHERE node_id='root'").fetchone()
            assert tuple(session) == (1, 19)


def test_concurrent_duplicate_skeleton_commits_once(tmp_path, monkeypatch):
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        service = ProofMeshService(db, Verifier("mock"))
        start(service)
        barrier = threading.Barrier(2)
        verify = service.verifier.verify

        def concurrent(*a, **kw):
            barrier.wait(timeout=10)
            return verify(*a, **kw)

        monkeypatch.setattr(service.verifier, "verify", concurrent)
        with ThreadPoolExecutor(2) as pool:
            submissions = [pool.submit(service.submit_skeleton, "root", "strong", SKELETON,
                                       lease_epoch=1, submission_id="concurrent") for _ in range(2)]
            first, second = [future.result() for future in submissions]
        assert first == second and len(first["holes"]) == 2
        with db.transaction(write=False) as conn:
            assert conn.execute("SELECT COUNT(*) FROM submission_receipts").fetchone()[0] == 1
            assert conn.execute("SELECT COUNT(*) FROM verifications WHERE node_id='root'").fetchone()[0] == 1


def test_real_lean_selected_parent_dependency_survives_merge(real_service):
    service = real_service
    upstream = "∀ n : Nat, n = n"
    goal = f"({upstream}) ∧ True"
    service.create_task(MODULE, goal, task_id="toy", root_node_id="root", child_specs=[
        dict(node_id="upstream", statement=upstream),
        dict(node_id="parent", statement=goal, depends_on=["upstream"]),
    ], glue_proof="by exact parent")
    service.claim_node("upstream", "peer", model_id="gpt-5.4")
    assert service.submit_proof("upstream", "peer", "by intro n; rfl")["ok"]
    parent = service.claim_node("parent", "strong", model_id="gpt-6-sol")
    args = dict(node_id="parent", agent_id="strong", lease_epoch=parent["lease_epoch"], submission_id="split",
                skeleton_proof=f"by\n  have h : {upstream} := sorry\n  have t : True := sorry\n  exact ⟨h, t⟩",
                keep_hole="h", hole_dependencies={"h": ["upstream"]})
    result = service.submit_skeleton(**args)
    assert result["ok"] and result["compiler_checked"], result
    kept = result["kept_claim"]
    assert kept["depends_on"] == ["upstream"]
    assert service.submit_skeleton(**args)["kept_claim"]["node_id"] == kept["node_id"]
    with pytest.raises(ValueError, match="SUBMISSION_CONFLICT"):
        service.submit_skeleton(**dict(args, hole_dependencies={"t": ["upstream"]}))
    assert service.submit_proof(kept["node_id"], "strong", "by exact upstream")["ok"]
    sibling = service.claim_next_node("peer", model_id="gpt-5.4")
    assert sibling["depends_on"] == []
    assert "upstream" not in sibling["signature"]
    unavailable = service.verify_draft(sibling["node_id"], "peer", "by exact upstream")
    assert unavailable["compiler_checked"] and not unavailable["ok"]
    assert "unknown identifier" in unavailable["diagnostic"].lower()
    assert service.submit_proof(sibling["node_id"], "peer", "by trivial")["ok"]
    merged = service.get_merged_proof("toy")
    assert merged["status"] == "MERGED"
    audit = service.verifier.check_axioms(merged["merged_source"], MODULE)
    assert audit.ok and audit.compiler_checked, audit.diagnostic


@pytest.mark.parametrize("mapping", [
    ["upstream"], {"missingHole": []}, {"h": "upstream"}, {"h": ["root"]}, {"h": ["unrelated"]},
])
def test_invalid_hole_dependencies_leave_parent_leased(tmp_path, mapping, monkeypatch):
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        service = ProofMeshService(db, Verifier("mock"))
        service.create_task(MODULE, "True ∧ True", task_id="toy", root_node_id="root", child_specs=[
            dict(node_id="unrelated", statement="True"), dict(node_id="parent", statement="True ∧ True"),
        ], glue_proof="by exact parent")
        claim = service.claim_node("parent", "strong", model_id="gpt-6-sol")
        monkeypatch.setattr(service.verifier, "verify", lambda *a, **kw: pytest.fail("invalid dependency compiled"))
        with pytest.raises(ValueError, match="hole_dependencies|depends_on"):
            service.submit_skeleton("parent", "strong", ONE, lease_epoch=claim["lease_epoch"],
                                    submission_id="invalid", hole_dependencies=mapping)
        with db.transaction(write=False) as conn:
            node = conn.execute("SELECT status,claimed_by FROM nodes WHERE node_id='parent'").fetchone()
            assert tuple(node) == ("LEASED", "strong")
            assert not conn.execute("SELECT 1 FROM nodes WHERE parent_node_id='parent'").fetchone()
            assert not conn.execute("SELECT 1 FROM submission_receipts").fetchone()


@pytest.mark.parametrize("operation", ["create_task", "replan_node", "submit_refinement", "submit_skeleton"])
def test_starred_parent_rejected_before_split_compilation(tmp_path, monkeypatch, operation):
    statement = "∀ (n : Nat)\n  (K : Type*), True"
    children = [dict(node_id="leftSide", statement="True"), dict(node_id="rightSide", statement="True")]
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        service = ProofMeshService(db, Verifier("mock"))
        if operation != "create_task":
            service.create_task(MODULE, statement, task_id="toy", root_node_id="root")
        if operation.startswith("submit_"):
            lease = service.claim_node("root", "strong", model_id="gpt-6.2-astra")
        monkeypatch.setattr(service.verifier, "verify", lambda *a, **kw: pytest.fail("unexpected compiler call"))
        monkeypatch.setattr(service.verifier, "verify_template", lambda *a, **kw: pytest.fail("unexpected template check"))
        with pytest.raises(ValueError) as error:
            if operation == "create_task":
                service.create_task(MODULE, statement, root_node_id="root", child_specs=children, glue_proof="by trivial")
            elif operation == "replan_node":
                service.replan_node("root", child_specs=children, glue_proof="by trivial")
            elif operation == "submit_refinement":
                service.submit_refinement("root", "strong", children, "by trivial")
            else:
                service.submit_skeleton("root", "strong", ONE, lease_epoch=lease["lease_epoch"], submission_id="star")
        message = str(error.value)
        assert "parent root statement, line 2, column 8" in message and "`Type*`" in message
        assert "fixed level" in message and "single node" in message
        if operation != "create_task":
            root, = service.get_task_overview("toy")["nodes"]
            assert root["status"] == ("LEASED" if operation.startswith("submit_") else "OPEN")


@pytest.mark.parametrize("sort", ["Type u", "Sort (u + 1)", "Type (max u v)", "Sort (max 1 (u + 1))"])
def test_skeleton_names_hole_with_unbound_universe(tmp_path, monkeypatch, sort):
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        service = ProofMeshService(db, Verifier("mock"))
        start(service, "True")
        skeleton = f"by\n  have h : ∀ (α : {sort}), True := sorry\n  trivial"
        monkeypatch.setattr(service.verifier, "verify", lambda *a, **kw: pytest.fail("unexpected compiler call"))
        with pytest.raises(ValueError) as error:
            service.submit_skeleton("root", "strong", skeleton, lease_epoch=1, submission_id="named")
        assert f"hole h statement, line 1, column 8: `{sort}`" in str(error.value)
        assert "single node" in str(error.value)


@pytest.mark.parametrize("statement", [
    '"Type*" = "Type*"',
    r'"\" /- Sort*" = r#"a " Type*"#',
    '∀ («/- (Type u) Sort*» : Nat), True',
    'True /- outer " /- Type* -/ Sort _ -/ -- (Type u)',
])
def test_split_universes_ignores_literals_names_and_comments(statement):
    check_split_universes("root", statement, [dict(node_id="part", statement=statement)])
    assert "(witness" not in frozen_contract("contract", statement)


def test_real_lean_split_with_starred_sort_in_string_literal(lean_project):
    # Test the generated Lean obligation separately from Goldbach's ban on quotes.
    project, lake = lean_project
    statement = '"Type*" = "Type*"'
    children = [dict(node_id="part", statement=statement)]
    check_split_universes("root", statement, children)
    source, _ = obligation("root", statement, [], "part", children)
    subprocess.run([lake.with_name("lean" + lake.suffix), "-DautoImplicit=false", "--stdin"],
                   input=source, text=True, cwd=project, check=True, timeout=30)


@pytest.mark.parametrize("sort", ["Type*", "Sort (u + 1)"])
def test_split_universe_location_after_masked_text(sort):
    statement = ('"Type* /-" = "Type* /-" ∧ -- «Sort*»\n'
                 f'  (∀ («K» : {sort}), True)')
    with pytest.raises(ValueError) as error:
        check_split_universes("root", "True", [dict(node_id="part", statement=statement)])
    assert f"child part statement, line 2, column 13: `{sort}`" in str(error.value)


def test_real_lean_inferred_parent_universe_with_fixed_universe_child(real_service):
    service = real_service
    start(service, "∀ (α : Type _) (x : α), x = x ∧ Nat = Nat")
    skeleton = "by\n  have h : ∀ (β : Type 1) (y : β), y = y := sorry\n  intro α x\n  exact ⟨rfl, h Type Nat⟩"
    result = service.submit_skeleton("root", "strong", skeleton, lease_epoch=1, submission_id="poly")
    assert result["ok"] and result["compiler_checked"], result
    child = service.claim_next_node("worker", model_id="deepseek-v4.1-flash")
    proof = service.submit_proof(child["node_id"], "worker", "by intro β y; rfl")
    assert proof["ok"] and proof["compiler_checked"], proof
    merged = service.get_merged_proof("toy")
    assert merged["status"] == "MERGED"
    audit = service.verifier.check_axioms(merged["merged_source"], MODULE)
    assert audit.ok and audit.compiler_checked, audit.diagnostic


@pytest.mark.parametrize("parent,bad_child,expected_binder", [
    (
        "∃ c : ℝ, 0 < c ∧ ∀ᶠ k : ℕ in Filter.atTop, c * (k : ℝ) ≤ (k : ℝ)",
        "∀ c : ℝ, 0 < c → ∀ᶠ k : ℕ in Filter.atTop, c * (k : ℝ) ≤ (k : ℝ)",
        "c : ℝ",
    ),
    (
        "(\nletI := Classical.propDecidable;\nlet f (n : ℕ) : ℕ := n;\n"
        "∀ p q : ℕ, 2 ≤ q → ∃ c : ℝ, 0 < c ∧ ∀ᶠ N : ℕ in Filter.atTop, c * (N : ℝ) ≤ (f N : ℝ)\n)",
        "( letI := Classical.propDecidable; let f (n : ℕ) : ℕ := n; "
        "∀ p q : ℕ, 2 ≤ q → ∀ c : ℝ, (0 < c) → ∀ᶠ N : ℕ in Filter.atTop, c * (N : ℝ) ≤ (f N : ℝ) )",
        "c : ℝ",
    ),
    (
        "( letI := Classical.propDecidable; ∃ C : ℕ, 1 ≤ C ∧ ∀ k : ℕ, 1 ≤ k → C * k ≥ k )",
        "( letI := Classical.propDecidable; ∀ C : ℕ, (1 ≤ C ) → ∀ k : ℕ, 1 ≤ k → C * k ≥ k )",
        "C : ℕ",
    ),
    (
        "∃ g : ℕ → ℝ, Filter.Tendsto g Filter.atTop Filter.atTop ∧ ∀ A : Set ℕ, A.Nonempty → True",
        "∀ (g : ℕ → ℝ), Filter.Tendsto g Filter.atTop Filter.atTop → ∀ A : Set ℕ, A.Nonempty → True",
        "g : ℕ → ℝ",
    ),
    (
        "∃ q : ℚ, 0 < q ∧ q + 1 < q ^ 2 ∧ ∀ k : ℕ, (q : ℝ) ^ k < (k : ℝ)",
        "∀ q : ℚ, 0 < q → q + 1 < q ^ 2 → ∀ k : ℕ, (q : ℝ) ^ k < (k : ℝ)",
        "q : ℚ",
    ),
    (
        "∃ q : ℚ, 0 < q ∧ q + 1 < q ^ 2 ∧ ∀ k : ℕ, (q : ℝ) ^ k < (k : ℝ)",
        "∀ q : ℚ, (0 < q ∧ q + 1 < q ^ 2) → ∀ k : ℕ, (q : ℝ) ^ k < (k : ℝ)",
        "q : ℚ",
    ),
    (
        "exists x : Nat, x > 0 /\\ x + 1 > 1",
        "forall x : Nat, x > 0 -> x + 1 > 1",
        "x : Nat",
    ),
    (
        "∃ x : Nat, x = 0",
        "∀ x : Nat, x = 0",
        "x : Nat",
    ),
    (
        "∃ a : Nat, ∃ b : Nat, a < b ∧ b < 10",
        "∃ a : Nat, ∀ b : Nat, a < b → b < 10",
        "b : Nat",
    ),
])
def test_split_quantifier_flip_rejects_existential_strengthening(parent, bad_child, expected_binder):
    children = [
        dict(node_id="exists_part", statement="∃ c : ℝ, 0 < c"),
        dict(node_id="property_part", statement=bad_child),
    ]
    with pytest.raises(ValueError) as error:
        check_split_quantifier_flip("root", parent, children)
    msg = str(error.value)
    assert "existential-to-universal quantifier flip" in msg
    assert "child property_part" in msg
    assert expected_binder in msg


@pytest.mark.parametrize("parent,children_stmts", [
    # Legitimate stronger intermediate predicate bridge
    (
        "∃ c : ℝ, 0 < c ∧ ∀ᶠ k : ℕ in Filter.atTop, c * (k : ℝ) ≤ (k : ℝ)",
        [
            "∃ c : ℝ, 0 < c ∧ c ≤ 1 / 2",
            "∀ c : ℝ, (0 < c ∧ c ≤ 1 / 2) → 0 < c ∧ ∀ᶠ k : ℕ in Filter.atTop, c * (k : ℝ) ≤ (k : ℝ)",
        ],
    ),
    # Legitimate rational-to-real modus ponens lift
    (
        "∃ r : ℝ, (1 + Real.sqrt 5) / 2 < r ∧ ∀ᶠ k : ℕ in Filter.atTop, r ^ k < (k : ℝ)",
        [
            "(∃ q : ℚ, 0 < q ∧ q + 1 < q ^ 2 ∧ ∀ᶠ k : ℕ in Filter.atTop, (q : ℝ) ^ k < (k : ℝ)) → "
            "(∃ r : ℝ, (1 + Real.sqrt 5) / 2 < r ∧ ∀ᶠ k : ℕ in Filter.atTop, r ^ k < (k : ℝ))",
            "∃ q : ℚ, 0 < q ∧ q + 1 < q ^ 2 ∧ ∀ᶠ k : ℕ in Filter.atTop, (q : ℝ) ^ k < (k : ℝ)",
        ],
    ),
    # Legitimate concrete witness split
    (
        "∃ c : ℝ, 0 < c ∧ ∀ n : ℕ, c ≤ (n : ℝ) + 1",
        ["(0 : ℝ) < 1 / 2", "∀ n : ℕ, (1 / 2 : ℝ) ≤ (n : ℝ) + 1"],
    ),
    # Legitimate case split preserving existential quantifier
    (
        "∀ n : ℕ, 3 ≤ n → ∃ s : ℕ, s < n ∧ s = 0",
        [
            "∀ (P : ℕ → Prop), ((∀ n : ℕ, 3 ≤ n → n ≤ 4 → P n) ∧ (∀ n : ℕ, 5 ≤ n → P n)) → (∀ n : ℕ, 3 ≤ n → P n)",
            "(∀ n : ℕ, 3 ≤ n → n ≤ 4 → ∃ s : ℕ, s < n ∧ s = 0) ∧ (∀ n : ℕ, 5 ≤ n → ∃ s : ℕ, s < n ∧ s = 0)",
        ],
    ),
    # Filter quantifiers ∀ᶠ / ∃ᶠ are not ordinary ∀ / ∃ flips
    (
        "∃ᶠ n : ℕ in Filter.atTop, 0 < n ∧ n = n",
        ["∀ᶠ n : ℕ in Filter.atTop, 0 < n → n = n"],
    ),
])
def test_split_quantifier_flip_allows_sound_decompositions(parent, children_stmts):
    children = [dict(node_id=f"c{i}", statement=s) for i, s in enumerate(children_stmts)]
    check_split_quantifier_flip("root", parent, children)


def test_service_rejects_quantifier_flip_across_all_split_entrypoints(tmp_path):
    with closing(ProofMeshDB(tmp_path / "mesh.db")) as db:
        service = ProofMeshService(db, Verifier("mock"))
        parent = "∃ c : Nat, 0 < c ∧ c < 10"
        bad_specs = [
            {"node_id": "bad_exists", "statement": "∃ c : Nat, 0 < c"},
            {"node_id": "bad_prop", "statement": "∀ c : Nat, 0 < c → c < 10"},
        ]
        glue = "by rcases bad_exists with ⟨c, hc⟩; exact ⟨c, hc, bad_prop c hc⟩"

        # 1. create_task initial split
        with pytest.raises(ValueError, match="existential-to-universal quantifier flip"):
            service.create_task(
                "Conjectures.Toy.Flip",
                parent,
                task_id="flip_init",
                root_node_id="root_flip_init",
                child_specs=bad_specs,
                glue_proof=glue,
            )

        # 2. replan_node
        start(service, parent)
        with pytest.raises(ValueError, match="existential-to-universal quantifier flip"):
            service.replan_node("root", child_specs=bad_specs, glue_proof=glue)

        # 3. submit_skeleton
        skeleton = (
            "by\n"
            "  have h_ex : ∃ c : Nat, 0 < c := sorry\n"
            "  have h_prop : ∀ c : Nat, 0 < c → c < 10 := sorry\n"
            "  rcases h_ex with ⟨c, hc⟩\n"
            "  exact ⟨c, hc, h_prop c hc⟩"
        )
        with pytest.raises(ValueError, match="existential-to-universal quantifier flip"):
            service.submit_skeleton("root", "strong", skeleton, lease_epoch=1, submission_id="flip-skel")
