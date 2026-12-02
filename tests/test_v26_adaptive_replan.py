"""Failure signals, transactional replans and the planner/prover review boundary."""

import json
import os
import secrets
import shlex
import shutil
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing

import pytest

from suite_helpers import mock_service

from proofmesh import cli
from proofmesh.db import ProofMeshDB
from proofmesh.local_config import discover_local_verifier_env
from proofmesh.rpc import dispatch
from proofmesh.service import ProofMeshService, authenticated_as
from proofmesh.verifier import Verifier
from test_v02_ops import team_server
from test_v20a_multi_planner_dispatch import roster, task
from test_v23_invites_and_hot_tokens import request


@pytest.fixture
def service(tmp_path):
    with closing(ProofMeshDB(tmp_path / "board.db")) as db:
        svc = ProofMeshService(db, Verifier("mock"))
        svc.create_task(**task("tree"))
        yield svc


@pytest.fixture(scope="module")
def checked_tree(tmp_path_factory):
    binary = discover_local_verifier_env()["lean_bin"]
    if not binary:
        pytest.skip("Lean is required for compiler-checked replan tests")
    path = tmp_path_factory.mktemp("replan") / "checked.db"
    with closing(ProofMeshDB(path)) as db, pytest.MonkeyPatch.context() as env:
        env.delenv("PROOFMESH_L2_IMAGE", raising=False)
        svc = ProofMeshService(db, Verifier("lean", lean_bin=binary))
        svc.create_task(**task("tree", owner_planner="owner"), child_specs=[child(k) for k in ("A", "B", "D")],
                        glue_proof="by exact A")
    return binary, path


@pytest.fixture
def lean(checked_tree, tmp_path, monkeypatch):
    binary, template = checked_tree
    monkeypatch.setenv("PATH", str(binary) + os.pathsep + os.environ["PATH"])
    monkeypatch.delenv("PROOFMESH_L2_IMAGE", raising=False)
    path = tmp_path / "lean.db"
    shutil.copyfile(template, path)
    with closing(ProofMeshDB(path)) as db:
        yield ProofMeshService(db, Verifier("lean", lean_bin=binary))


def child(name, **fields):
    return dict(node_id=name, statement="True", **fields)


def fail(svc, model, kind, approach, member="peer", checked_failure=None):
    svc.claim_node("treeRoot", member, model_id=model)
    if checked_failure:
        checked_failure(svc, "treeRoot")
    return svc.report_failure("treeRoot", member, kind, approach)


def test_second_distinct_failure_escalates(tmp_path):
    for difficulty, minimum in [("normal", None), ("chore", "C")]:
        with mock_service(tmp_path / f"{difficulty}.db") as service:
            service.create_task(**task("tree"))
            service.set_node_routing("treeRoot", difficulty=difficulty, min_tier=minimum)
            for _ in range(2):
                assert not fail(service, "deepseek-flash", "LOCAL_STUCK", "same idea")["escalated"]
            assert fail(service, "kimi-k3.1-pro", "OOM_BLOWUP", "other idea", member="peer2") == dict(
                status="OPEN", escalated=True, difficulty="hard", min_tier=minimum or "A",
                replan_triggered=False, replan_reason=None)
            assert service.list_notes("tree")["notes"] == []


def test_stage_two_signals_and_authoritative_note(tmp_path, checked_failure):
    for reports, reason in [
        ([("deepseek-flash", "MISSING_HYPOTHESIS"), ("qwen4-max", "MISSING_HYPOTHESIS")], "MISSING_HYPOTHESIS"),
        ([("qwen4-max", "LOCAL_STUCK"), ("deepseek-v4-pro-max", "TACTIC_TIMEOUT")], "Tier A"),
        ([("deepseek-flash", "LOCAL_STUCK"), ("gemini-4-neon", "OOM_BLOWUP")], "Tier S"),
        ([("unknown", "HYPOTHESIS_WEAK")] * 3, "3 distinct failures"),
    ]:
        with mock_service(tmp_path / f"{reason}.db") as service:
            service.create_task(**task("tree"))
            for i, (model, kind) in enumerate(reports):
                response = fail(service, model, kind, str(i), member=f"peer{i}", checked_failure=checked_failure)
            assert response["status"] == "NEEDS_REPLAN" and response["replan_triggered"] and not response["escalated"]
            assert reason in response["replan_reason"]
            [note] = service.list_notes("tree")["notes"]
            assert (note["author_member"], note["author_role"], note["authority"], note["kind"], note["node_id"]) == (
                "host", "admin", "authoritative", "blocker", "treeRoot")
            assert note["content"] == response["replan_reason"]
            service.replan_node("treeRoot")
            assert fail(service, "gemini-4-neon", "LOCAL_STUCK", "new version")["status"] == "OPEN"


def test_compile_time_trigger_and_full_bulletin(service, checked_failure):
    service.claim_node("treeRoot", "peer", model_id="deepseek-flash")
    checked_failure(service, "treeRoot", duration_ms=900000)
    with service.db.transaction() as conn:
        conn.executemany("""INSERT INTO task_notes(task_id,kind,author_member,author_role,authority,content,created_at)
                            VALUES('tree','question','peer','prover','untrusted_peer','?',?)""", ((i,) for i in range(500)))
    service.report_failure("treeRoot", "peer", "LOCAL_STUCK", "one")
    result = fail(service, "deepseek-flash", "TACTIC_TIMEOUT", "two", member="peer2")
    assert result["replan_triggered"] and "900000 ms" in result["replan_reason"]
    assert not service.list_notes("tree", kind="blocker")["notes"]


def test_surgical_replacement_preserves_subtrees_and_sessions(lean):
    def prove(node):
        lean.claim_node(node, "author" + node)
        assert lean.submit_proof(node, "author" + node, "by exact helper", helpers="private theorem helper : True := by trivial")["ok"]

    with ThreadPoolExecutor(max_workers=2) as pool:
        list(pool.map(prove, ("A", "B")))
    lean.replan_node("D", child_specs=[child("E")], glue_proof="by exact E")
    lean.claim_node("E", "old")
    def retained():
        return [list(lean.db.conn.execute("SELECT * FROM " + table + " WHERE node_id IN ('A','B') ORDER BY node_id"))
                for table in ("nodes", "contribution_sessions")]
    before = retained()
    children = [child("Fresh", depends_on=["A"])]
    with pytest.raises(ValueError, match="D"):
        lean.replan_node("treeRoot", keep_children=["B", "A"], child_specs=children, glue_proof="by exact D")
    overview = lean.replan_node("treeRoot", keep_children=["B", "A"], child_specs=children,
                                glue_proof="by exact And.left (And.intro A (And.intro B Fresh))")
    assert retained() == before
    assert {n["node_id"]: n["status"] for n in overview["nodes"]} == {
        "treeRoot": "DECOMPOSED", "A": "VERIFIED", "B": "VERIFIED", "D": "PRUNED", "E": "PRUNED", "Fresh": "OPEN"}
    assert lean.db.conn.execute("SELECT outcome FROM contribution_sessions WHERE node_id='E'").fetchone()[0] == "PRUNED_REPLANNED"
    overview = lean.replan_node("treeRoot", keep_children=["A", "B"], child_specs=[], glue_proof="by exact B")
    assert overview["nodes"][0]["replan_count"] == 2 and retained() == before
    merged = lean.get_merged_proof("tree")
    assert merged["merged_source"] and "Node_Fresh" not in merged["merged_source"]
    assert lean.list_verifications("tree")[0]["tier"] == "L2"
    assert lean.verifier.verify(merged["merged_source"], "theorem Conjectures.Demo.EvenSumBound : True").ok
    members = {m["member"]: m["verified_leaves"] for m in lean.get_task_credits("tree")["members"]}
    assert members["authorA"] == members["authorB"] == 1


def test_graph_checks_and_budget(lean):
    lean.replan_node("treeRoot", keep_children=["A", "D"], child_specs=[child("Keep", depends_on=["D"])],
                     glue_proof="by exact A")
    for index, (keep, specs, message) in enumerate([
        (["Keep"], [], "referenced by active"), (["A", "A"], [], "unique active"), (["B"], [], "active direct"),
        ([], [], "child specs"), (["A"], [child("A")], "duplicate"), (["A"], [child("X", depends_on=["treeRoot"])], "cycle"),
        (["A"], [child("X", depends_on=["D"])], "unknown dependency"), (["A"], [child("X" + str(i)) for i in range(8)], "child specs")
    ]):
        with pytest.raises(ValueError, match=message):
            lean.propose_replan("treeRoot", "by trivial", "split", specs, keep, agent_id=f"case{index}")
    overview = lean.replan_node("treeRoot", keep_children=["A"], child_specs=[
        child("After", depends_on=["Before"]), child("Before", depends_on=["A"])], glue_proof="by exact After")
    assert {n["node_id"] for n in overview["nodes"] if n["status"] == "OPEN"} == {"A", "After", "Before"}
    for _ in range(3):
        lean.replan_node("treeRoot")
    with pytest.raises(ValueError, match="node replan limit reached"):
        lean.replan_node("treeRoot")
    with pytest.raises(ValueError, match="node replan limit reached"):
        lean.propose_replan("treeRoot", "by trivial", "split", [child("X")])


def test_proposal_review_and_credit(lean):
    data = dict(target_node_id="treeRoot", glue_proof="by exact X", rationale="保留 A", keep_children=["A"],
                child_specs=[child("X", depends_on=["A"], preferred_tier="B", difficulty="hard")],
                model_id="kimi-k3.1-pro", harness="codex")
    with authenticated_as("prover", "invalid"):
        with pytest.raises(ValueError, match="notInScope"):
            lean.propose_replan(**{**data, "glue_proof": "by exact notInScope"})
        with pytest.raises(PermissionError):
            lean.propose_replan(**{**data, "child_specs": [child("X", min_tier="A")]})
        assert not lean.list_replan_proposals("tree")["proposals"]
    def propose(member):
        with authenticated_as("prover", member):
            return lean.propose_replan(**data)["proposal"]

    with ThreadPoolExecutor(max_workers=3) as pool:
        first, second, third = pool.map(propose, ("first", "author", "third"))
    proposals = {p["proposal_id"]: p for p in (first, second, third)}
    insertion_order = lean.db.conn.execute("SELECT proposal_id FROM replan_proposals ORDER BY rowid DESC")
    newest_first = [proposals[pid] for pid, in insertion_order]
    with authenticated_as("prover", "author"):
        assert first["target_version"] == 1 and first["proposer_tier"] == "B"
        listed = lean.list_replan_proposals("tree", "PENDING")
        delimiter = listed["untrusted_data_delimiter"]
        for actual, expected in zip(listed["proposals"], newest_first, strict=True):
            assert actual == dict(expected, rationale=f"<{delimiter}>\n保留 A\n</{delimiter}>")
        with pytest.raises(PermissionError):
            lean.review_replan_proposal(first["proposal_id"], "approve")
    with authenticated_as("planner", "other"), pytest.raises(PermissionError):
        lean.review_replan_proposal(first["proposal_id"], "reject")
    with authenticated_as("planner", "owner"):
        args = dict(proposal_id=first["proposal_id"], decision="reject", review_note="later")
        msg = dict(jsonrpc="2.0", method="tools/call", id=1, params=dict(name="review_replan_proposal", arguments=args))
        assert dispatch(lean, msg, member_id="owner")["error"]["code"] == -32003
        result = dispatch(lean, msg, member_id="owner", allow_agent_approve_replan=True)["result"]
        response = json.loads(result["content"][0]["text"])
        rejected = response["proposal"]
        delimiter = response["untrusted_data_delimiter"]
        assert rejected["status"] == "REJECTED" and rejected["review_note"] == f"<{delimiter}>\nlater\n</{delimiter}>"
        accepted = lean.review_replan_proposal(second["proposal_id"], "approve")
        assert accepted["proposal"]["status"] == "APPROVED" and accepted["proposal"]["reviewed_by"] == "owner"
        assert accepted["task"]["pending_proposals"] == [third]
        with pytest.raises(ValueError, match="pending"):
            lean.review_replan_proposal(second["proposal_id"], "approve")
        with pytest.raises(ValueError, match="target node changed since proposal was created"):
            lean.review_replan_proposal(third["proposal_id"], "approve")
    [credit] = lean.get_task_credits("tree")["members"]
    assert credit["member"] == "author" and credit["accepted_decompositions"] == 1
    [session] = lean.db.conn.execute("SELECT * FROM contribution_sessions")
    assert tuple(session[k] for k in ("outcome", "member_key", "model_id", "model_family", "harness")) == (
        "DECOMPOSED", "author", "kimi-k3.1-pro", "kimi", "codex")


def test_concurrent_changes_during_compile(lean, monkeypatch):
    verify = lean.verifier.verify
    def change_kept(*args, **kwargs):
        lean.claim_node("A", "new-lease")
        return verify(*args, **kwargs)
    monkeypatch.setattr(lean.verifier, "verify", change_kept)
    with pytest.raises(ValueError, match="children changed"):
        lean.replan_node("treeRoot", keep_children=["A"], glue_proof="by exact A")
    monkeypatch.setattr(lean.verifier, "verify", verify)
    proposal = lean.propose_replan("treeRoot", "by exact A", "split", keep_children=["A"])["proposal"]
    def reject_during_compile(*args, **kwargs):
        lean.review_replan_proposal(proposal["proposal_id"], "reject")
        return verify(*args, **kwargs)
    monkeypatch.setattr(lean.verifier, "verify", reject_during_compile)
    with pytest.raises(ValueError, match="pending"):
        lean.review_replan_proposal(proposal["proposal_id"], "approve")
    assert lean.get_task_overview("tree")["nodes"][0]["version"] == 1


def test_rest_cli_and_watch_event(lean, tmp_path, capsys, monkeypatch):
    keys, tokens = roster(owner="planner", peer="prover", worker="verifier", ops="admin")
    static_secret = secrets.token_urlsafe(18)
    tokens[static_secret] = {"member_id": "other", "role": "prover"}
    monkeypatch.setenv("PROOFMESH_PUBLIC_DASHBOARD", "1")
    data = dict(target_node_id="treeRoot", glue_proof="by exact A", rationale="split", keep_children=["A", "B"])
    route = "/api/tasks/tree/proposals"
    db_option = ["--db", str(tmp_path / "lean.db")]
    with team_server(lean, tokens) as base:
        for key in (keys["peer"], "pmi_" + secrets.token_urlsafe(18), static_secret):
            assert request(base, route, {**data, "rationale": key}, keys["peer"])[0] == 400
        assert request(base, route)[0] == 401
        assert request(base, route, token=keys["worker"])[0] == 403
        assert request(base, route.replace("/tree/", "/other/"), data, keys["peer"])[0] == 404
        status, reply = request(base, route, data, keys["peer"])
        assert status == 201
        pid = reply["proposal"]["proposal_id"]
        review = route + "/" + pid + "/review"
        assert request(base, review, {"decision": "approve"}, keys["peer"])[0] == 403
        assert request(base, review.replace("/tree/", "/other/"), {"decision": "approve"}, keys["ops"])[0] == 404
        assert request(base, review, {"decision": "reject", "review_note": static_secret}, keys["ops"])[0] == 400
        live = request(base, "/api/cluster/live")[1]
        assert live["outcomes"]["pending_replan_proposals"] == 1
        assert "PENDING_REPLAN_PROPOSALS" in {a["code"] for a in live["alerts"]}
        assert all(key not in json.dumps(live) for key in [*keys.values(), static_secret])
        assert request(base, route + "?status=REJECTED", token=keys["peer"])[1]["proposals"] == []
        url_option = ["--url", base, "--token", keys["owner"]]
        for options in (db_option, url_option):
            assert cli.main(["proposals", "list", *options, "--task-id", "tree", "--json"]) == 0
            assert json.loads(capsys.readouterr().out)["proposals"][0]["proposal_id"] == pid
        hook = tmp_path / "hook.py"
        hook.write_text("import os, pathlib\npathlib.Path(__file__).with_suffix('.json').write_text("
                        "os.environ['PROOFMESH_WATCH_EVENT_JSON'], encoding='utf-8')", encoding="utf-8")
        argv = [sys.executable, str(hook)]
        command = subprocess.list2cmdline(argv) if os.name == "nt" else shlex.join(argv)
        for options in (db_option, url_option):
            assert cli.main(["planner-watch", *options, "--once", "--json", "--on-event-cmd", command]) == 0
            summary = json.loads(capsys.readouterr().out)
            assert summary == json.loads(hook.with_suffix(".json").read_text(encoding="utf-8"))
            assert summary["pending_replan_proposals"] == [dict(proposal_id=pid, task_id="tree", target_node_id="treeRoot")]
        assert cli.main(["proposals", "reject", pid, "--url", base, "--token", keys["ops"], "--task-id", "tree", "--json"]) == 0
        assert json.loads(capsys.readouterr().out)["proposal"]["status"] == "REJECTED"
        _, reply = request(base, route, data, keys["peer"])
        assert cli.main(["proposals", "approve", "--proposal-id", reply["proposal"]["proposal_id"], *db_option,
                         "--task-id", "tree", "--json"]) == 0
        assert json.loads(capsys.readouterr().out)["proposal"]["status"] == "APPROVED"
        assert cli.main(["planner-watch", *url_option, "--once"]) == 0
        assert json.loads(capsys.readouterr().out) == dict(needs_replan_nodes=[], pending_replan_proposals=[])
