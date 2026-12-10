"""Failure signals, transactional replans and the planner/prover review boundary."""

import json
import os
import secrets
import shlex
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing

import pytest

from suite_helpers import mock_service

from proofmesh import cli
from proofmesh.db import SCHEMA, ProofMeshDB
from proofmesh.local_config import discover_local_verifier_env
from proofmesh.rpc import dispatch, tool_definition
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


def _seed_tree(db, binary):
    with pytest.MonkeyPatch.context() as env:
        env.delenv("PROOFMESH_L2_IMAGE", raising=False)
        service = ProofMeshService(db, Verifier("lean", lean_bin=binary))
        service.create_task(**task("tree", owner_planner="owner"),
                            child_specs=[child(k) for k in ("A", "B", "D")],
                            glue_proof="by exact A")
        return service


@pytest.fixture(scope="module")
def checked_tree():
    binary = discover_local_verifier_env()["lean_bin"]
    if not binary:
        pytest.skip("Lean is required for compiler-checked replan tests")
    return binary


@pytest.fixture
def lean(checked_tree, tmp_path, monkeypatch):
    monkeypatch.setenv("PATH", str(checked_tree) + os.pathsep + os.environ["PATH"])
    monkeypatch.delenv("PROOFMESH_L2_IMAGE", raising=False)
    with closing(ProofMeshDB(tmp_path / "lean.db")) as db:
        yield _seed_tree(db, checked_tree)


def child(name, **fields):
    return {"node_id": name, "statement": "True", **fields}


def fail(svc, model, kind, approach, member="peer", checked_failure=None):
    svc.claim_node("treeRoot", member, model_id=model)
    if checked_failure:
        checked_failure(svc, "treeRoot")
    return svc.report_failure("treeRoot", member, kind, approach)


def test_second_distinct_failure_escalates(tmp_path):
    for difficulty, minimum in [("normal", None), ("normal", "C"), ("chore", "C")]:
        with mock_service(tmp_path / f"{difficulty}-{minimum}.db") as service:
            service.create_task(**task("tree"))
            service.set_node_routing("treeRoot", difficulty=difficulty, min_tier=minimum, preferred_tier="S")
            for _ in range(2):
                assert not fail(service, "gpt-5.4", "LOCAL_STUCK", "same idea")["escalated"]
            assert fail(service, "kimi-k3.1-pro", "OOM_BLOWUP", "other idea", member="peer2") == dict(
                status="OPEN", escalated=True, difficulty="hard", min_tier="A",
                replan_triggered=False, replan_reason=None)
            [node] = service.get_task_overview("tree")["nodes"]
            assert node["preferred_tier"] == "S"
            assert not service.list_verifications("tree")
            assert service.list_notes("tree")["notes"] == []


def test_stage_two_signals_and_authoritative_note(tmp_path, checked_failure):
    for reports, reason in [
        ([("gpt-5.4", "MISSING_HYPOTHESIS"), ("qwen4-max", "MISSING_HYPOTHESIS")], "MISSING_HYPOTHESIS"),
        ([("qwen4-max", "LOCAL_STUCK"), ("claude-opus-5", "TACTIC_TIMEOUT")], "Tier A"),
        ([("gpt-5.4", "LOCAL_STUCK"), ("gemini-4-neon", "OOM_BLOWUP")], "Tier S"),
        ([("qwen4-max", "HYPOTHESIS_WEAK")] * 3, "3 distinct failures"),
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
    service.claim_node("treeRoot", "peer", model_id="gpt-5.4")
    checked_failure(service, "treeRoot", duration_ms=900000)
    with service.db.transaction() as conn:
        conn.executemany("""INSERT INTO task_notes(task_id,kind,author_member,author_role,authority,content,created_at)
                            VALUES('tree','question','peer','prover','untrusted_peer','?',?)""", ((i,) for i in range(500)))
    service.report_failure("treeRoot", "peer", "LOCAL_STUCK", "one")
    result = fail(service, "gpt-5.4", "TACTIC_TIMEOUT", "two", member="peer2")
    assert result["replan_triggered"] and "900000 ms" in result["replan_reason"]
    assert not service.list_notes("tree", kind="blocker")["notes"]


def test_surgical_replacement_preserves_subtrees_and_sessions(lean):
    def prove(node):
        lean.claim_node(node, "author" + node, model_id="gpt-5.4")
        assert lean.submit_proof(node, "author" + node, "by exact helper", helpers="private theorem helper : True := by trivial")["ok"]

    with ThreadPoolExecutor(max_workers=2) as pool:
        list(pool.map(prove, ("A", "B")))
    lean.replan_node("D", child_specs=[child("E")], glue_proof="by exact E")
    lean.claim_node("E", "old", model_id="gpt-5.4")
    def retained():
        return [list(lean.db.conn.execute("SELECT * FROM " + table + " WHERE node_id IN ('A','B') ORDER BY node_id"))
                for table in ("nodes", "contribution_sessions")]
    before = retained()
    with pytest.raises(ValueError, match="E has an active lease"):
        lean.replan_node("treeRoot", keep_children=["A", "B"], glue_proof="by exact A")
    lean.save_checkpoint("E", "old", release=True)
    children = [child("Fresh", depends_on=["A"])]
    with pytest.raises(ValueError, match="D"):
        lean.replan_node("treeRoot", keep_children=["B", "A"], child_specs=children, glue_proof="by exact D")
    overview = lean.replan_node("treeRoot", keep_children=["B", "A"], child_specs=children,
                                glue_proof="by exact And.left (And.intro A (And.intro B Fresh))")
    assert retained() == before
    assert {n["node_id"]: n["status"] for n in overview["nodes"]} == {
        "treeRoot": "DECOMPOSED", "A": "VERIFIED", "B": "VERIFIED", "D": "PRUNED", "E": "PRUNED", "Fresh": "OPEN"}
    assert lean.db.conn.execute("SELECT outcome FROM contribution_sessions WHERE node_id='E'").fetchone()[0] == "CHECKPOINT"
    overview = lean.replan_node("treeRoot", keep_children=["A", "B"], child_specs=[], glue_proof="by exact B")
    assert overview["nodes"][0]["replan_count"] == 2 and retained() == before
    merged = lean.get_merged_proof("tree")
    assert merged["merged_source"] and "Node_Fresh" not in merged["merged_source"]
    assert all(check["tier"] != "L2" for check in lean.list_verifications("tree"))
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
    insertion_order = lean.db.conn.execute("SELECT proposal_id FROM replan_proposals ORDER BY seq DESC")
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
        accepted = lean.review_replan_proposal(second["proposal_id"], "approve",
                                              small_case="X is True, witnessed by True.intro", review_note="Accept X")
        assert accepted["proposal"]["status"] == "APPROVED" and accepted["proposal"]["reviewed_by"] == "owner"
        assert accepted["task"]["pending_proposals"] == []
        [superseded] = lean.list_replan_proposals("tree", "SUPERSEDED")["proposals"]
        assert superseded["proposal_id"] == third["proposal_id"]
        assert superseded["reviewed_by"] is superseded["reviewed_at"] is None
        with pytest.raises(ValueError, match="pending"):
            lean.review_replan_proposal(second["proposal_id"], "approve")
        with pytest.raises(ValueError, match="pending"):
            lean.review_replan_proposal(third["proposal_id"], "approve")
    [credit] = lean.get_task_credits("tree")["members"]
    assert credit["member"] == "author" and credit["accepted_decompositions"] == 1
    [session] = lean.db.conn.execute("SELECT * FROM contribution_sessions")
    assert tuple(session[k] for k in ("outcome", "member_key", "model_id", "model_family", "harness")) == (
        "DECOMPOSED", "author", "kimi-k3.1-pro", "kimi", "codex")


def test_direct_replan_frees_proposal_quota_and_preserves_kept_subtree(lean):
    with authenticated_as("planner", "owner"):
        lean.replan_node("B", child_specs=[child("BChild")], glue_proof="by exact BChild")
    with authenticated_as("prover", "peer"):
        root = lean.propose_replan("treeRoot", "by exact A", "keep A", keep_children=["A"])["proposal"]
    with authenticated_as("prover", "pruned"):
        branch = lean.propose_replan("B", "by exact BChild", "keep child", keep_children=["BChild"])["proposal"]
        descendant = lean.propose_replan("BChild", "by exact Nested", "split", child_specs=[child("Nested")])["proposal"]
    with authenticated_as("prover", "kept"):
        kept = lean.propose_replan("A", "by exact Kept", "split", child_specs=[child("Kept")])["proposal"]

    with authenticated_as("planner", "owner"):
        overview = lean.replan_node("treeRoot", keep_children=["A"], glue_proof="by exact A")
        assert overview["pending_proposals"] == [kept]
        superseded = lean.list_replan_proposals("tree", "SUPERSEDED")["proposals"]
        assert {proposal["proposal_id"] for proposal in superseded} == {
            root["proposal_id"], branch["proposal_id"], descendant["proposal_id"],
        }
        with pytest.raises(ValueError, match="pending"):
            lean.review_replan_proposal(descendant["proposal_id"], "reject")
    with authenticated_as("prover", "peer"):
        replacement = lean.propose_replan("treeRoot", "by exact A", "try again", keep_children=["A"])["proposal"]
        assert replacement["status"] == "PENDING" and replacement["target_version"] == 2


def test_migration_supersedes_stale_pending_proposals_on_existing_boards(tmp_path, capsys):
    path = tmp_path / "legacy.db"
    with closing(ProofMeshDB(path)) as seed, seed.transaction() as conn:
        conn.execute("""INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
                        VALUES('tree','Conjectures.Demo.Tree','True','[]','mock')""")
        conn.executemany("""INSERT INTO nodes(node_id,task_id,statement,imports,status,version)
                            VALUES(?,'tree','True','[]',?,?)""", [
            ("current", "OPEN", 2), ("removed", "PRUNED", 1),
        ])
        conn.executemany("""INSERT INTO replan_proposals(proposal_id,task_id,target_node_id,target_version,status,
                        proposer_member,child_specs,glue_proof,rationale,reviewed_by,created_at,reviewed_at)
                        VALUES(?,'tree',?,?,?,'peer','[]','by trivial','retained history',?,1,?)""", [
            ("old_version", "current", 1, "PENDING", None, None),
            ("pruned_node", "removed", 1, "PENDING", None, None),
            ("active", "current", 2, "PENDING", None, None),
            ("accepted", "removed", 1, "APPROVED", "owner", 2),
            ("denied", "current", 1, "REJECTED", "owner", 3),
        ])

    for _ in range(2):
        with closing(ProofMeshDB(path)) as db:
            assert "replan_proposals_task" in {
                row[0] for row in db.conn.execute(
                    "SELECT indexname FROM pg_indexes WHERE schemaname = current_schema() AND tablename = 'replan_proposals'"
                )
            }
            svc = ProofMeshService(db, Verifier("mock"))
            proposals = {row["proposal_id"]: row for row in svc.list_replan_proposals("tree")["proposals"]}
            assert {key: row["status"] for key, row in proposals.items()} == {
                "old_version": "SUPERSEDED", "pruned_node": "SUPERSEDED", "active": "PENDING",
                "accepted": "APPROVED", "denied": "REJECTED",
            }
            assert proposals["accepted"]["reviewed_by"] == "owner" and proposals["denied"]["reviewed_at"] == 3
            assert proposals["old_version"]["glue_proof"] == "by trivial"
    assert "SUPERSEDED" in tool_definition("list_replan_proposals")["inputSchema"]["properties"]["status"]["enum"]
    assert cli.main(["proposals", "list", "--db", str(path), "--task-id", "tree", "--status", "SUPERSEDED", "--json"]) == 0
    listed = json.loads(capsys.readouterr().out)["proposals"]
    assert {proposal["proposal_id"] for proposal in listed} == {"old_version", "pruned_node"}


def test_concurrent_changes_during_compile(lean, monkeypatch):
    verify = lean.verifier.verify
    def change_kept(*args, **kwargs):
        lean.claim_node("A", "new-lease", model_id="gpt-5.4")
        return verify(*args, **kwargs)
    monkeypatch.setattr(lean.verifier, "verify", change_kept)
    lean.replan_node("treeRoot", keep_children=["A"], glue_proof="by exact A")
    assert lean.renew_lease("A", "new-lease")["lease_expires_at"]
    monkeypatch.setattr(lean.verifier, "verify", verify)
    proposal = lean.propose_replan("treeRoot", "by exact A", "split", keep_children=["A"])["proposal"]
    def reject_during_compile(*args, **kwargs):
        lean.review_replan_proposal(proposal["proposal_id"], "reject")
        return verify(*args, **kwargs)
    monkeypatch.setattr(lean.verifier, "verify", reject_during_compile)
    with pytest.raises(ValueError, match="pending"):
        lean.review_replan_proposal(proposal["proposal_id"], "approve")
    assert lean.get_task_overview("tree")["nodes"][0]["version"] == 2


def test_rest_proposal_missing_required_argument_is_a_parameter_error(lean):
    keys, tokens = roster(peer="prover")
    route = "/api/tasks/tree/proposals"
    with team_server(lean, tokens) as base:
        # propose_replan() requires target_node_id; the MCP face rejects a missing argument via
        # signature binding (-32602). REST must not report the same mistake as a missing resource,
        # which is indistinguishable from the unknown-target 404 asserted below.
        status, reply = request(base, route, {"glue_proof": "by exact A", "rationale": "split"}, keys["peer"])
        assert status == 400, reply
        assert request(base, route, {"target_node_id": "no-such-node", "glue_proof": "by exact A",
                                     "rationale": "split"}, keys["peer"])[0] == 404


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


def test_auto_apply_records_checked_proposal_and_author(lean):
    lean.replan_approval = "none"
    with authenticated_as("prover", "author"):
        result = lean.propose_replan("treeRoot", "by exact X", "split", [child("X")])
    assert result["proposal"]["status"] == "APPROVED"
    assert result["proposal"]["reviewed_by"] == "host-policy"
    assert result["proposal"]["proposer_member"] == "author"
    assert not result["task"]["pending_proposals"]
    assert lean.get_task_credits("tree")["members"][0]["member"] == "author"


def test_auto_approval_with_pending_proposal_and_superseded_preflight(lean, monkeypatch):
    with authenticated_as("planner", "owner"):
        lean.replan_node("A", proof_body="by trivial")
    args = dict(target_node_id="treeRoot", glue_proof="by exact A", rationale="keep A", keep_children=["A"])
    with authenticated_as("prover", "author"):
        pending = lean.propose_replan(**args)["proposal"]
    lean.replan_approval = "none"
    monkeypatch.setattr(lean.verifier, "l2_image", "test-preflight")

    def change_during_preflight(*args, **kwargs):
        with authenticated_as("planner", "owner"):
            lean.replan_node("treeRoot", child_specs=[child("Y")], glue_proof="by exact Y")
        # The concurrent merge invalidates this check before its result can be recorded.

    monkeypatch.setattr(lean.verifier, "preflight", change_during_preflight)
    with authenticated_as("prover", "author"):
        result = lean.propose_replan(**args)
        with pytest.raises(ValueError, match="rate limit"):
            lean.propose_replan(**args)
    assert result["proposal"]["status"] == "APPROVED"
    assert result["preflight"]["status"] == "SUPERSEDED"
    assert result["task"]["status"] == "ACTIVE"
    assert [p["proposal_id"] for p in lean.list_replan_proposals("tree", "SUPERSEDED")["proposals"]] == [pending["proposal_id"]]


@pytest.mark.parametrize("transport", ["rest", "mcp"])
def test_auto_approval_rechecks_dynamic_member_after_lean(lean, monkeypatch, transport):
    _, tokens = roster(owner="planner")
    member = lean.redeem_invite(lean.create_invite()["code"], "author")
    verify = lean.verifier.verify

    def revoke_after_check(*args, **kwargs):
        result = verify(*args, **kwargs)
        assert result.ok and result.compiler_checked
        lean.revoke_member_token(member["token_id"])
        return result

    monkeypatch.setattr(lean.verifier, "verify", revoke_after_check)
    lean.replan_approval = "none"
    args = dict(target_node_id="treeRoot", glue_proof="by exact X", rationale="split", child_specs=[child("X")])
    with team_server(lean, tokens) as base:
        if transport == "rest":
            status, _ = request(base, "/api/tasks/tree/proposals", args, member["token"])
            assert status == 403
        else:
            msg = dict(jsonrpc="2.0", id=1, method="tools/call", params=dict(name="propose_replan", arguments=args))
            _, response = request(base, "/mcp", msg, member["token"])
            assert response["error"]["code"] == -32003
    with lean.db.transaction(write=False) as conn:
        assert conn.execute("SELECT version FROM nodes WHERE node_id='treeRoot'").fetchone()[0] == 1
        assert not conn.execute("SELECT 1 FROM nodes WHERE node_id='X'").fetchone()
        assert not conn.execute("SELECT 1 FROM replan_proposals").fetchone()


def test_review_polynomial_difference_bound_and_repair_existing_branch(lean):
    def polynomial(x):
        return x**3 - 9*x**2 + 23*x

    pairs = [(x, y) for x in range(1, 6) for y in range(1, 6) if polynomial(x) - polynomial(y) == -3]
    bound = 2 * sum(3 % d == 0 for d in range(1, 4))
    assert len(pairs) == 6 and bound == 4
    evidence = f"P(X)=X³−9X²+23X, A=1..5, n=−3: {pairs}; count=6 > 2τ(3)=4"
    count = """let p := fun (x : Int) => x^3 - 9*x^2 + 23*x
let a : List Int := [1,2,3,4,5]
(a.flatMap (fun x => a.filter (fun y => p x - p y == -3))).length"""
    wrong = [child("Wrong", statement=count + " ≤ 4")]
    lean.claim_node("A", "peer", model_id="gpt-5.4")
    assert lean.submit_proof("A", "peer", "by trivial")["compiler_checked"]
    proposal = lean.propose_replan("treeRoot", "by exact A", "bound", wrong, ["A"])["proposal"]
    pid = proposal["proposal_id"]
    with pytest.raises(ValueError, match="small_case"):
        lean.review_replan_proposal(pid, "approve", review_note="glue compiles")
    with pytest.raises(ValueError, match="rejection"):
        lean.review_replan_proposal(pid, "approve", counterexample=evidence)
    rejected = lean.review_replan_proposal(pid, "reject", counterexample=evidence, review_note="Replace the bound")
    assert evidence in rejected["proposal"]["review_note"]
    assert "Replace the bound" in rejected["proposal"]["review_note"]
    assert not lean.db.conn.execute("SELECT 1 FROM nodes WHERE node_id='Wrong'").fetchone()
    # Reproduce the already-published version, then replace only its false obligation.
    lean.replan_node("treeRoot", keep_children=["A"], child_specs=wrong, glue_proof="by exact A")
    nodes = {n["node_id"]: n for n in lean.get_task_overview("tree")["nodes"]}
    assert nodes["treeRoot"]["glue_check"] == "LEAN_CHECKED"
    assert nodes["Wrong"]["leaf_check"] == "UNVERIFIED"
    claim = lean.claim_node("Wrong", "counter", model_id="gpt-5.4")
    report = lean.report_failure("Wrong", "counter", "STATEMENT_FALSE", "Enumerated all pairs",
                                lease_epoch=claim["lease_epoch"], count_counterexample={
                                    "instance": "P(X)=X³−9X²+23X, A=1..5, n=−3",
                                    "reproduction": evidence,
                                    "lhs_lower_bound": len(pairs), "rhs_upper_bound": bound})
    assert report["status"] == "OPEN"
    lean.claim_node("Wrong", "another", model_id="gpt-5.4")
    with authenticated_as("prover", "another"):
        with pytest.raises(PermissionError):
            lean.review_count_counterexample("Wrong", report["failure_id"], "confirm", evidence)
    review = lean.review_count_counterexample("Wrong", report["failure_id"], "confirm", evidence)
    assert review["status"] == "NEEDS_REPLAN"
    with pytest.raises(ValueError, match="active lease"):
        lean.submit_proof("Wrong", "another", "by decide")
    assert not lean.list_open_nodes("tree")
    nodes = {n["node_id"]: n for n in lean.get_task_overview("tree")["nodes"]}
    assert nodes["treeRoot"]["glue_check"] == "LEAN_CHECKED"
    assert nodes["Wrong"]["leaf_check"] == "COUNTEREXAMPLE_CONFIRMED"
    before = lean.db.conn.execute("SELECT * FROM nodes WHERE node_id='A'").fetchone()
    changes = [dict(kind="added", after="P(X)=X³−9X²+23X"),
               dict(kind="weakened", before="count ≤ 4", after="count ≤ 6",
                    generalization_reason="Use the actual finite bound")]
    replacement = lean.propose_replan("treeRoot", "by exact A", "repair", [
        child("Six", statement=count + " = 6", hypothesis_changes=changes)],
                                      ["A"], agent_id="repair")["proposal"]
    assert replacement["glue_check"] == "LEAN_CHECKED"
    assert replacement["child_specs"][0]["leaf_check"] == "UNVERIFIED"
    assert replacement["child_specs"][0]["hypothesis_changes"][1]["generalization_reason"] == "Use the actual finite bound"
    overview = lean.review_replan_proposal(replacement["proposal_id"], "approve", small_case=evidence,
                                review_note="The replacement states the enumerated count for this input")["task"]
    assert next(n for n in overview["nodes"] if n["node_id"] == "Six")["hypothesis_changes"][0]["kind"] == "added"
    history = lean.list_failure_history("tree", node_id="Wrong")["entries"][0]
    assert (history["id"], history["version"]) == (report["failure_id"], report["version"])
    assert history["count_counterexample"]["disposition"] == "CONFIRMED"
    assert lean.db.conn.execute("SELECT * FROM nodes WHERE node_id='A'").fetchone() == before
    assert lean.claim_next_node("checker", model_id="gpt-5.4")["node_id"] == "Six"
    proof = lean.submit_proof("Six", "checker", "by decide")
    assert proof["ok"] and proof["compiler_checked"], proof["diagnostic"]


@pytest.mark.parametrize("transport", ["rest", "mcp"])
@pytest.mark.parametrize("rotation", ["remove", "reassign", "unrelated"])
def test_auto_replan_rechecks_rotated_static_roster(lean, monkeypatch, transport, rotation):
    from threading import Thread
    from proofmesh.server import ProofMeshHTTPServer

    keys, roster_before = roster(owner="planner", author="prover")
    roster_after = roster_before.copy()
    if rotation == "remove":
        del roster_after[keys["author"]]
    elif rotation == "reassign":
        roster_after[keys["author"]] = dict(member_id="another", role="prover")
    else:
        roster_after[secrets.token_urlsafe()] = dict(member_id="another", role="prover")

    with ProofMeshHTTPServer(("127.0.0.1", 0), lean, tokens=roster_before) as host:
        lean.replan_approval = "none"
        verify = lean.verifier.verify

        def rotate_after_check(*args, **kwargs):
            result = verify(*args, **kwargs)
            assert result.ok
            host.set_credentials(None, roster_after)
            return result

        monkeypatch.setattr(lean.verifier, "verify", rotate_after_check)
        thread = Thread(target=host.serve_forever, kwargs={"poll_interval": 0.01})
        thread.start()
        try:
            base = f"http://127.0.0.1:{host.server_port}"
            args = dict(target_node_id="treeRoot", glue_proof="by exact X", rationale="split", child_specs=[child("X")])
            accepted = rotation == "unrelated"
            if transport == "rest":
                status, reply = request(base, "/api/tasks/tree/proposals", args, keys["author"])
                assert status == (201 if accepted else 403), reply
            else:
                msg = dict(jsonrpc="2.0", id=1, method="tools/call", params=dict(name="propose_replan", arguments=args))
                _, reply = request(base, "/mcp", msg, keys["author"])
                if accepted:
                    assert not reply["result"]["isError"], reply
                else:
                    assert reply["error"]["code"] == -32003, reply
            with lean.db.transaction(write=False) as conn:
                assert conn.execute("SELECT version FROM nodes WHERE node_id='treeRoot'").fetchone()[0] == (2 if accepted else 1)
                assert bool(conn.execute("SELECT 1 FROM nodes WHERE node_id='X'").fetchone()) == accepted
                assert bool(conn.execute("SELECT 1 FROM replan_proposals").fetchone()) == accepted
        finally:
            host.shutdown()
            thread.join()


@pytest.mark.parametrize("transport,actor,allowed", [
    ("mcp", "owner", False), ("mcp", "ops", False), ("rest", "owner", False), ("rest", "ops", True),
])
def test_review_rechecks_host_policy_after_compile(lean, monkeypatch, transport, actor, allowed):
    keys, tokens = roster(owner="planner", ops="admin")
    with team_server(lean, tokens, allow_agent_approve_replan=True) as base:
        proposal = lean.propose_replan("treeRoot", "by exact X", "split", [child("X")], agent_id="author")
        pid = proposal["proposal"]["proposal_id"]
        verify = lean.verifier.verify

        def switch_policy(*args, **kwargs):
            result = verify(*args, **kwargs)
            monkeypatch.setattr(lean.verifier, "verify", verify)
            assert result.ok
            status, _ = request(base, "/api/admin/settings",
                                dict(key="replan_approval", expected="planner", value="host"), keys["ops"])
            assert status == 200
            return result

        monkeypatch.setattr(lean.verifier, "verify", switch_policy)
        args = dict(decision="approve", small_case="True.intro witnesses True", review_note="Accept X")
        if transport == "mcp":
            msg = dict(jsonrpc="2.0", id=1, method="tools/call",
                       params=dict(name="review_replan_proposal", arguments=dict(proposal_id=pid, **args)))
            _, reply = request(base, "/mcp", msg, keys[actor])
            assert reply["error"]["code"] == -32003, reply
        else:
            status, reply = request(base, f"/api/tasks/tree/proposals/{pid}/review", args, keys[actor])
            assert status == (200 if allowed else 403), reply
        assert lean.replan_approval == "host"
        with lean.db.transaction(write=False) as conn:
            assert conn.execute("SELECT status FROM replan_proposals WHERE proposal_id=?", (pid,)).fetchone()[0] == (
                "APPROVED" if allowed else "PENDING")
            assert bool(conn.execute("SELECT 1 FROM nodes WHERE node_id='X'").fetchone()) == allowed


def report_count_counterexample(service, member, model, checked_failure=None):
    claim = service.claim_node("treeRoot", member, model_id=model)
    if checked_failure:
        checked_failure(service, "treeRoot")
    return service.report_failure("treeRoot", member, "STATEMENT_FALSE", "Enumerate finite input",
                                  lease_epoch=claim["lease_epoch"], count_counterexample={
                                      "instance": "[1,2]", "reproduction": "Count both entries",
                                      "lhs_lower_bound": 2, "rhs_upper_bound": 1})


@pytest.mark.parametrize("split", ["refinement", "skeleton"])
def test_pending_count_counterexample_preserves_same_version_for_review(service, split):
    report = report_count_counterexample(service, "reporter", "gpt-5.4")
    claim = service.claim_node("treeRoot", "splitter", model_id="gpt-6-sol")
    submit = (lambda: service.submit_refinement(
        "treeRoot", "splitter", [child("left", statement="1 = 1"), child("right", statement="2 = 2")],
        "by trivial", lease_epoch=claim["lease_epoch"], submission_id="split")
    ) if split == "refinement" else (lambda: service.submit_skeleton(
        "treeRoot", "splitter", "by\n  have h : 1 = 1 := by sorry\n  trivial",
        lease_epoch=claim["lease_epoch"], submission_id="split"))
    with pytest.raises(ValueError, match="review pending count counterexamples"):
        submit()
    [root] = service.get_task_overview("tree")["nodes"]
    assert (root["status"], root["version"], root["leaf_check"]) == (
        "LEASED", report["version"], "COUNTEREXAMPLE_REPORTED")
    service.review_count_counterexample("treeRoot", report["failure_id"], "dismiss", "Report concerns a different bound")
    assert submit()["ok"]
    root, *_ = service.get_task_overview("tree")["nodes"]
    assert (root["status"], root["version"]) == ("DECOMPOSED", report["version"])


@pytest.mark.parametrize("dismiss", [False, True])
@pytest.mark.parametrize("second_structured", [False, True])
def test_count_counterexamples_do_not_trigger_automatic_replan(service, checked_failure, dismiss, second_structured):
    report = report_count_counterexample(service, "first", "gpt-5.4", checked_failure)
    assert report["status"] == "OPEN"
    if dismiss:
        service.review_count_counterexample("treeRoot", report["failure_id"], "dismiss", "Reported count is for another bound")
    if second_structured:
        second = report_count_counterexample(service, "second", "claude-opus-5", checked_failure)
    else:
        second = fail(service, "claude-opus-5", "STATEMENT_FALSE", "Ordinary report", member="second")
    assert second["status"] == "OPEN" and not second["replan_triggered"]
    first_family = service.db.conn.execute("SELECT first_false_family FROM nodes WHERE node_id='treeRoot'").fetchone()[0]
    assert first_family == (None if second_structured else "claude")
    assert service.claim_node("treeRoot", "next", model_id="gpt-5.4")["node_id"] == "treeRoot"
